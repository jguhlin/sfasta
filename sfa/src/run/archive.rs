use std::{
    fs::{File, Metadata},
    io::{self, BufReader},
    ops::Range,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

use binseq::{BinseqReader, BinseqRecord, ParallelProcessor};
use libsfasta::prelude::{Sfasta, SfastaParser};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Format {
    Fasta = 1,
    Fastq = 2,
    Bq = 3,
    Vbq = 4,
    Cbq = 5,
}

impl Format {
    pub(super) fn from_byte(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Fasta),
            2 => Some(Self::Fastq),
            3 => Some(Self::Bq),
            4 => Some(Self::Vbq),
            5 => Some(Self::Cbq),
            _ => None,
        }
    }

    fn binseq(self, file: &File) -> binseq::Result<BinseqReader> {
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        match self {
            Self::Bq => binseq::bq::MmapReader::new(path).map(BinseqReader::Bq),
            Self::Vbq => {
                binseq::vbq::MmapReader::new(path).map(BinseqReader::Vbq)
            }
            Self::Cbq => {
                binseq::cbq::MmapReader::new(path).map(BinseqReader::Cbq)
            }
            _ => unreachable!(),
        }
    }
}

pub(super) struct Archive {
    sfasta: Option<Sfasta<'static>>,
    format: Format,
    source: File,
    metadata: Metadata,
    offsets: Vec<u64>,
    label: Vec<u8>,
}

fn invalid(
    message: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn push_offset(offsets: &mut Vec<u64>, len: u64) -> io::Result<()> {
    let offset = offsets
        .last()
        .unwrap()
        .checked_add(len)
        .filter(|&end| end <= i64::MAX as u64)
        .ok_or_else(|| {
            invalid("virtual file exceeds the Linux file size limit")
        })?;
    offsets.push(offset);
    Ok(())
}

impl Archive {
    pub(super) fn open(
        source: File,
        format: Format,
        cancelled: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let metadata = source.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let mut offsets = vec![0];
        let mut label = Vec::new();
        let sfasta = if matches!(format, Format::Fasta | Format::Fastq) {
            let advice = match std::env::var("SFASTA_PRELOAD_FADVISE")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str()
            {
                "off" => None,
                "sequential" => Some(libc::POSIX_FADV_SEQUENTIAL),
                _ => Some(libc::POSIX_FADV_RANDOM),
            };
            if let Some(advice) = advice {
                // The filesystem may ignore this hint.
                unsafe {
                    libc::posix_fadvise(source.as_raw_fd(), 0, 0, advice)
                };
            }
            let mut parsed = SfastaParser::open_from_buffer(BufReader::new(
                source.try_clone()?,
            ))
            .map_err(invalid)?;
            parsed.set_decoded_lane_cache_max_bytes(4 << 20);
            if format == Format::Fastq && !parsed.has_quality_scores() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "FASTQ requires quality scores",
                ));
            }
            for ordinal in 0..parsed.sequence_count() {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(io::Error::from_raw_os_error(libc::EINTR));
                }
                let (sequence, quality) = parsed
                    .text_record_metadata(
                        u32::try_from(ordinal)
                            .map_err(|_| invalid("record ordinal overflow"))?,
                        &mut label,
                    )
                    .map_err(invalid)?;
                let mut len = 3 + label.len() as u64 + u64::from(sequence);
                if format == Format::Fastq {
                    if sequence != quality {
                        return Err(invalid(
                            "FASTQ sequence and quality lengths differ",
                        ));
                    }
                    len += 3 + u64::from(quality);
                }
                push_offset(&mut offsets, len)?;
            }
            Some(parsed)
        } else {
            let reader = format
                .binseq(&source)
                .map_err(|error| invalid(error.to_string()))?;
            let count = reader
                .num_records()
                .map_err(|error| invalid(error.to_string()))?;
            if count != 0 {
                let index = Arc::new(Mutex::new(offsets));
                reader
                    .process_parallel_range(
                        BinseqIndex {
                            index: Arc::clone(&index),
                            cancelled,
                        },
                        1,
                        0..count,
                    )
                    .map_err(|error| invalid(error.to_string()))?;
                offsets = Arc::try_unwrap(index).unwrap().into_inner().unwrap();
                if offsets.len() - 1 != count {
                    return Err(invalid(
                        "BINSEQ record count differs from its index",
                    ));
                }
            }
            None
        };
        let archive = Self {
            sfasta,
            format,
            source,
            metadata,
            offsets,
            label,
        };
        archive.check_source()?;
        Ok(archive)
    }

    pub(super) fn size(&self) -> u64 {
        *self.offsets.last().unwrap()
    }

    fn check_source(&self) -> io::Result<()> {
        let current = self.source.metadata()?;
        let previous = &self.metadata;
        if (
            current.len(),
            current.mtime(),
            current.mtime_nsec(),
            current.ctime(),
            current.ctime_nsec(),
        ) != (
            previous.len(),
            previous.mtime(),
            previous.mtime_nsec(),
            previous.ctime(),
            previous.ctime_nsec(),
        ) {
            return Err(invalid("archive changed during sfa run"));
        }
        Ok(())
    }

    pub(super) fn read(
        &mut self,
        offset: u64,
        size: u32,
    ) -> io::Result<Vec<u8>> {
        self.check_source()?;
        let end = offset.saturating_add(u64::from(size)).min(self.size());
        if end <= offset {
            return Ok(Vec::new());
        }
        let first =
            self.offsets.partition_point(|&position| position <= offset) - 1;
        let last = self.offsets.partition_point(|&position| position < end);
        let mut out = Vec::with_capacity((end - offset) as usize);
        if let Some(sfasta) = &mut self.sfasta {
            for ordinal in first..last {
                let start = self.offsets[ordinal];
                let request = offset.saturating_sub(start)..end - start;
                let (sequence, quality) = sfasta
                    .text_record_metadata(ordinal as u32, &mut self.label)
                    .map_err(invalid)?;
                let fastq = self.format == Format::Fastq;
                let mut record = RecordRange {
                    request,
                    position: 0,
                    out: &mut out,
                };
                record.bytes(if fastq { b"@" } else { b">" });
                record.bytes(&self.label);
                record.bytes(b"\n");
                record.lane(sequence, |start, end| {
                    sfasta
                        .get_sequence_window_by_ordinal(
                            ordinal as u32,
                            start,
                            end,
                        )
                        .map_err(invalid)?
                        .ok_or_else(|| invalid("missing sequence window"))
                })?;
                if fastq {
                    record.bytes(b"\n+\n");
                    record.lane(quality, |start, end| {
                        sfasta
                            .get_quality_window_by_ordinal(
                                ordinal as u32,
                                start,
                                end,
                            )
                            .map_err(invalid)
                    })?;
                }
                record.bytes(b"\n");
            }
        } else {
            let state = Arc::new(Mutex::new(BinseqRange {
                remaining: offset - self.offsets[first]
                    ..end - self.offsets[first],
                out,
            }));
            self.format
                .binseq(&self.source)
                .map_err(|error| invalid(error.to_string()))?
                .process_parallel_range(
                    BinseqView(Arc::clone(&state)),
                    1,
                    first..last,
                )
                .map_err(|error| invalid(error.to_string()))?;
            out = Arc::try_unwrap(state).unwrap().into_inner().unwrap().out;
        }
        if out.len() as u64 != end - offset {
            return Err(invalid(
                "decoder returned an incomplete virtual range",
            ));
        }
        Ok(out)
    }
}

struct RecordRange<'a> {
    request: Range<u64>,
    position: u64,
    out: &'a mut Vec<u8>,
}

impl RecordRange<'_> {
    fn intersect(&mut self, len: u64) -> Range<u64> {
        let start = self.request.start.saturating_sub(self.position).min(len);
        let end = self.request.end.saturating_sub(self.position).min(len);
        self.position += len;
        start..end
    }

    fn bytes(&mut self, bytes: &[u8]) {
        let range = self.intersect(bytes.len() as u64);
        self.out.extend_from_slice(
            &bytes[range.start as usize..range.end as usize],
        );
    }

    fn lane(
        &mut self,
        len: u32,
        decode: impl FnOnce(u32, u32) -> io::Result<Vec<u8>>,
    ) -> io::Result<()> {
        let range = self.intersect(u64::from(len));
        if !range.is_empty() {
            let bytes = decode(range.start as u32, range.end as u32)?;
            if bytes.len() as u64 != range.end - range.start {
                return Err(invalid(
                    "decoder returned an incomplete lane window",
                ));
            }
            self.out.extend_from_slice(&bytes);
        }
        Ok(())
    }
}

#[derive(Clone)]
struct BinseqIndex {
    index: Arc<Mutex<Vec<u64>>>,
    cancelled: Arc<AtomicBool>,
}

fn binseq_label(record: &impl BinseqRecord, use_label: impl FnOnce(&[u8])) {
    let header = record.sheader();
    if header.is_empty() {
        use_label(record.index().to_string().as_bytes());
    } else {
        use_label(header);
    }
}

impl ParallelProcessor for BinseqIndex {
    fn process_record<R: BinseqRecord>(
        &mut self,
        record: R,
    ) -> binseq::Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::from_raw_os_error(libc::EINTR).into());
        }
        let mut label = 0;
        binseq_label(&record, |value| label = value.len() as u64);
        let sequence = record.sseq();
        let mut index = self.index.lock().unwrap();
        push_offset(
            &mut index,
            2 + label
                + sequence.len() as u64
                + u64::from(!sequence.ends_with(b"\n")),
        )?;
        Ok(())
    }
}

#[derive(Debug)]
struct BinseqRange {
    remaining: Range<u64>,
    out: Vec<u8>,
}

#[derive(Clone)]
struct BinseqView(Arc<Mutex<BinseqRange>>);

impl ParallelProcessor for BinseqView {
    fn process_record<R: BinseqRecord>(
        &mut self,
        record: R,
    ) -> binseq::Result<()> {
        let mut state = self.0.lock().unwrap();
        let mut selected = RecordRange {
            request: state.remaining.clone(),
            position: 0,
            out: &mut state.out,
        };
        selected.bytes(b">");
        binseq_label(&record, |value| selected.bytes(value));
        selected.bytes(b"\n");
        let sequence = record.sseq();
        selected.bytes(sequence);
        if !sequence.ends_with(b"\n") {
            selected.bytes(b"\n");
        }
        let consumed = selected.position;
        state.remaining = state.remaining.start.saturating_sub(consumed)
            ..state.remaining.end.saturating_sub(consumed);
        Ok(())
    }
}

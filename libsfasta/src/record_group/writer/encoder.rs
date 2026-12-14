use super::{
    super::{
        CHUNK_TABLE_ROW_BYTES, COMPRESSED_LANE_PREFIX_BYTES,
        GROUP_HEADER_BYTES, GROUP_MAGIC, LANE_CHUNK_TARGET_BYTES,
        PARALLEL_CHUNK_MIN_BYTES, PROTEIN_DICT_LANE_CHUNK_TARGET_BYTES,
        PROTEIN_LIKE_MAX_RECORD_LEN, RecordGroupCodecs,
        RecordGroupSizeAccounting, RecordMeta, VARIABLE_SEQUENCE_LEN,
        encode_record_metadata, encode_sequence_metadata, order2, validate_len,
        write_u32, write_u64,
    },
    EncodedRecordGroup, PreparedRecordGroup,
};
use crate::{
    datatypes::{RecordGroupCompressionProfile, RecordGroupRandomAccessLayout},
    libcompression::{CompressionConfig, CompressionTransform},
};
use rayon::prelude::*;
use std::io::{self, Cursor, Seek, Write};

pub(super) fn encode_prepared_record_group(
    codecs: &RecordGroupCodecs,
    profile: &RecordGroupCompressionProfile,
    prepared: PreparedRecordGroup,
    parallel: bool,
) -> io::Result<EncodedRecordGroup>
{
    let record_count = u32::try_from(prepared.records.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "record group contains too many records",
        )
    })?;
    if record_count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot encode an empty record group",
        ));
    }
    if prepared.ordinal_lengths.count() != prepared.records.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ordinal-length descriptor count does not match its record group",
        ));
    }

    let sequences = compress_sequence_chunks(
        codecs,
        profile,
        &prepared.records,
        &prepared.sequences,
        parallel,
    )?;
    let sequence_chunk_count =
        u32::try_from(sequences.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group has too many sequence chunks",
            )
        })?;
    let qualities = compress_quality_chunks(
        codecs,
        profile,
        &prepared.records,
        &prepared.qualities,
        parallel,
    )?;
    let fixed_sequence_len = prepared
        .ordinal_lengths
        .fixed_len()
        .unwrap_or(VARIABLE_SEQUENCE_LEN);
    let metadata =
        MetadataFrames::encode(codecs, &prepared, fixed_sequence_len)?;
    let mut output = Cursor::new(Vec::new());
    let (sequence_metadata_offset, accounting) = write_payload(
        &mut output,
        &prepared,
        record_count,
        sequence_chunk_count,
        &metadata,
        sequences,
        qualities,
    )?;
    Ok(EncodedRecordGroup {
        group_index: prepared.group_index,
        first_ordinal: prepared.first_ordinal,
        record_count,
        payload: output.into_inner(),
        sequences_len: prepared.sequences.len() as u32,
        sequence_metadata_len: metadata.sequence.decoded_len as u32,
        sequence_metadata_offset,
        sequence_metadata_compressed_len: u32::try_from(
            metadata.sequence.bytes.len(),
        )
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "compressed sequence metadata exceeds the 32-bit size limit",
            )
        })?,
        sequence_chunk_count,
        fixed_sequence_len,
        ordinal_lengths: prepared.ordinal_lengths,
        accounting,
    })
}

#[derive(Default)]
struct MetadataFrame
{
    decoded_len: u64,
    bytes: Vec<u8>,
}

impl MetadataFrame
{
    fn encode(codec: &CompressionConfig, input: &[u8]) -> io::Result<Self>
    {
        Ok(Self {
            decoded_len: input.len() as u64,
            bytes: codec.compress(input)?,
        })
    }

    fn stored_len(&self) -> io::Result<u64>
    {
        COMPRESSED_LANE_PREFIX_BYTES
            .checked_add(self.bytes.len() as u64)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "compressed metadata lane size overflow",
                )
            })
    }

    fn write_to(&self, output: &mut impl Write) -> io::Result<()>
    {
        write_u64(output, self.bytes.len() as u64)?;
        output.write_all(&self.bytes)
    }
}

struct MetadataFrames
{
    ids: MetadataFrame,
    headers: MetadataFrame,
    records: MetadataFrame,
    sequence: MetadataFrame,
}

impl MetadataFrames
{
    fn encode(
        codecs: &RecordGroupCodecs,
        group: &PreparedRecordGroup,
        fixed_sequence_len: u32,
    ) -> io::Result<Self>
    {
        let ids = MetadataFrame::encode(&codecs.ids, &group.ids)?;
        let headers = MetadataFrame::encode(&codecs.headers, &group.headers)?;
        let records = MetadataFrame::encode(
            &codecs.metadata,
            &encode_record_metadata(&group.records),
        )?;
        let sequence = if fixed_sequence_len == VARIABLE_SEQUENCE_LEN {
            MetadataFrame::encode(
                &codecs.metadata,
                &encode_sequence_metadata(&group.records),
            )?
        } else {
            MetadataFrame::default()
        };
        Ok(Self {
            ids,
            headers,
            records,
            sequence,
        })
    }
}

fn write_payload(
    output: &mut Cursor<Vec<u8>>,
    group: &PreparedRecordGroup,
    record_count: u32,
    sequence_chunk_count: u32,
    metadata: &MetadataFrames,
    sequences: Vec<EncodedChunk>,
    qualities: Vec<EncodedChunk>,
) -> io::Result<(u64, RecordGroupSizeAccounting)>
{
    let (sequence_chunk_metadata_bytes, sequence_payload_bytes) =
        encoded_chunk_accounting(&sequences)?;
    let (quality_chunk_metadata_bytes, quality_payload_bytes) =
        encoded_chunk_accounting(&qualities)?;
    output.write_all(GROUP_MAGIC)?;
    write_u32(output, record_count)?;
    write_u64(output, metadata.ids.decoded_len)?;
    write_u64(output, metadata.headers.decoded_len)?;
    write_u64(output, group.sequences.len() as u64)?;
    write_u64(output, group.qualities.len() as u64)?;
    write_u64(output, metadata.records.decoded_len)?;
    write_u64(output, metadata.sequence.decoded_len)?;
    write_u32(output, sequence_chunk_count)?;
    write_u32(output, qualities.len() as u32)?;
    metadata.ids.write_to(output)?;
    metadata.headers.write_to(output)?;
    metadata.records.write_to(output)?;
    let offset = output
        .position()
        .checked_add(COMPRESSED_LANE_PREFIX_BYTES)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group sequence metadata offset overflow",
            )
        })?;
    metadata.sequence.write_to(output)?;
    write_chunked_lane(output, sequences)?;
    write_chunked_lane(output, qualities)?;

    let mut accounting = RecordGroupSizeAccounting {
        group_header_bytes: GROUP_HEADER_BYTES,
        ids_bytes: metadata.ids.stored_len()?,
        headers_bytes: metadata.headers.stored_len()?,
        record_metadata_bytes: metadata.records.stored_len()?,
        sequence_metadata_bytes: metadata.sequence.stored_len()?,
        sequence_chunk_metadata_bytes,
        sequence_payload_bytes,
        quality_chunk_metadata_bytes,
        quality_payload_bytes,
        ..RecordGroupSizeAccounting::default()
    };
    accounting.accounted_bytes = accounting.group_payload_bytes()?;
    let encoded_len = u64::try_from(output.get_ref().len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "record-group payload length exceeds u64",
        )
    })?;
    if accounting.accounted_bytes != encoded_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "encoded record-group accounting does not reconcile",
        ));
    }
    Ok((offset, accounting))
}

pub(in crate::record_group) fn compress_sequence_chunks(
    codecs: &RecordGroupCodecs,
    profile: &RecordGroupCompressionProfile,
    records: &[RecordMeta],
    sequences: &[u8],
    parallel: bool,
) -> io::Result<Vec<EncodedChunk>>
{
    let target = match profile.random_access_layout {
        RecordGroupRandomAccessLayout::WholeGroup => usize::MAX,
        RecordGroupRandomAccessLayout::RecordSlabs => normalized_chunk_target(
            profile.sequence_chunk_bytes,
            LANE_CHUNK_TARGET_BYTES,
        ),
        RecordGroupRandomAccessLayout::ByteChunks
        | RecordGroupRandomAccessLayout::AdaptiveByteChunks => {
            choose_sequence_chunk_target(records, profile)
        }
    };
    compress_by_layout(
        &codecs.sequences,
        profile,
        records,
        sequences,
        target,
        |record| (record.sequence_start, record.sequence_len),
        parallel,
    )
}

pub(in crate::record_group) fn compress_quality_chunks(
    codecs: &RecordGroupCodecs,
    profile: &RecordGroupCompressionProfile,
    records: &[RecordMeta],
    qualities: &[u8],
    parallel: bool,
) -> io::Result<Vec<EncodedChunk>>
{
    if let Some(model) = &codecs.qualities.model {
        let lane =
            |record: RecordMeta| (record.quality_start, record.quality_len);
        let ranges = record_aligned_chunk_ranges(
            records,
            qualities.len(),
            order2::CHUNK_BYTES,
            lane,
        );
        return encode_chunk_ranges(
            qualities,
            ranges,
            parallel,
            |range, raw| {
                let start = range.uncompressed_start as usize;
                let end = start + raw.len();
                let first = records.partition_point(|r| {
                    (r.quality_start + r.quality_len) as usize <= start
                });
                let lengths: Vec<_> = records[first..]
                    .iter()
                    .take_while(|r| (r.quality_start as usize) < end)
                    .map(|r| {
                        end.min((r.quality_start + r.quality_len) as usize)
                            .saturating_sub(start.max(r.quality_start as usize))
                    })
                    .filter(|&len| len != 0)
                    .collect();
                validate_len(lengths.iter().sum(), raw.len())?;
                Ok(model.encode(raw, &lengths))
            },
        );
    }
    let target =
        normalized_chunk_target(profile.quality_chunk_bytes, usize::MAX);
    compress_by_layout(
        &codecs.qualities.config,
        profile,
        records,
        qualities,
        target,
        |record| (record.quality_start, record.quality_len),
        parallel,
    )
}

fn compress_by_layout(
    codec: &CompressionConfig,
    profile: &RecordGroupCompressionProfile,
    records: &[RecordMeta],
    bytes: &[u8],
    target: usize,
    lane_range: impl Fn(RecordMeta) -> (u32, u32),
    parallel: bool,
) -> io::Result<Vec<EncodedChunk>>
{
    match profile.random_access_layout {
        RecordGroupRandomAccessLayout::WholeGroup => {
            compress_lane_chunks(codec, bytes, usize::MAX, parallel)
        }
        RecordGroupRandomAccessLayout::ByteChunks => {
            compress_record_aligned_chunks(
                codec, records, bytes, target, lane_range, parallel,
            )
        }
        RecordGroupRandomAccessLayout::AdaptiveByteChunks => {
            compress_adaptive_record_aligned_chunks(
                codec, records, bytes, target, lane_range, parallel,
            )
        }
        RecordGroupRandomAccessLayout::RecordSlabs => compress_record_slabs(
            codec,
            records,
            bytes,
            profile.record_slab_records,
            target,
            lane_range,
            parallel,
        ),
    }
}

#[derive(Debug)]
pub(in crate::record_group) struct EncodedChunk
{
    pub(in crate::record_group) uncompressed_start: u32,
    pub(in crate::record_group) uncompressed_len: u32,
    pub(in crate::record_group) compressed: Vec<u8>,
}

fn encoded_chunk_accounting(chunks: &[EncodedChunk]) -> io::Result<(u64, u64)>
{
    let metadata_bytes = u64::try_from(chunks.len())
        .ok()
        .and_then(|count| count.checked_mul(CHUNK_TABLE_ROW_BYTES))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group chunk table size overflow",
            )
        })?;
    let payload_bytes = chunks.iter().try_fold(0u64, |total, chunk| {
        total
            .checked_add(chunk.compressed.len() as u64)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group chunk payload size overflow",
                )
            })
    })?;
    Ok((metadata_bytes, payload_bytes))
}

#[derive(Debug, Clone, Copy)]
struct ChunkRange
{
    uncompressed_start: u32,
    uncompressed_len: u32,
}

fn compress_chunk_ranges(
    codec: &CompressionConfig,
    bytes: &[u8],
    ranges: Vec<ChunkRange>,
    parallel: bool,
) -> io::Result<Vec<EncodedChunk>>
{
    encode_chunk_ranges(bytes, ranges, parallel, |_, raw| codec.compress(raw))
}

fn encode_chunk_ranges(
    bytes: &[u8],
    ranges: Vec<ChunkRange>,
    parallel: bool,
    compress: impl Fn(ChunkRange, &[u8]) -> io::Result<Vec<u8>> + Sync,
) -> io::Result<Vec<EncodedChunk>>
{
    let encode = |range: ChunkRange| {
        let start = range.uncompressed_start as usize;
        let end = start
            .checked_add(range.uncompressed_len as usize)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group chunk coordinate overflow",
                )
            })?;
        if end > bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group chunk exceeds its lane",
            ));
        }
        Ok(EncodedChunk {
            uncompressed_start: range.uncompressed_start,
            uncompressed_len: range.uncompressed_len,
            compressed: compress(range, &bytes[start..end])?,
        })
    };

    if parallel && bytes.len() >= PARALLEL_CHUNK_MIN_BYTES && ranges.len() > 1 {
        ranges
            .into_par_iter()
            .map(encode)
            .collect::<Vec<_>>()
            .into_iter()
            .collect()
    } else {
        ranges.into_iter().map(encode).collect()
    }
}

fn compress_lane_chunks(
    codec: &CompressionConfig,
    bytes: &[u8],
    chunk_target: usize,
    parallel: bool,
) -> io::Result<Vec<EncodedChunk>>
{
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let chunk_target = chunk_target.max(1);
    let mut ranges = Vec::new();
    let mut start = 0usize;
    while start < bytes.len() {
        let end = start.saturating_add(chunk_target).min(bytes.len());
        ranges.push(ChunkRange {
            uncompressed_start: start as u32,
            uncompressed_len: (end - start) as u32,
        });
        start = end;
    }
    compress_chunk_ranges(codec, bytes, ranges, parallel)
}

pub(in crate::record_group) fn compress_record_aligned_chunks(
    codec: &CompressionConfig,
    records: &[RecordMeta],
    bytes: &[u8],
    chunk_target: usize,
    lane_range: impl Fn(RecordMeta) -> (u32, u32),
    parallel: bool,
) -> io::Result<Vec<EncodedChunk>>
{
    let ranges = record_aligned_chunk_ranges(
        records,
        bytes.len(),
        chunk_target,
        lane_range,
    );
    compress_chunk_ranges(codec, bytes, ranges, parallel)
}

fn record_aligned_chunk_ranges(
    records: &[RecordMeta],
    lane_len: usize,
    chunk_target: usize,
    lane_range: impl Fn(RecordMeta) -> (u32, u32),
) -> Vec<ChunkRange>
{
    if lane_len == 0 {
        return Vec::new();
    }
    let chunk_target = chunk_target.max(1);
    let mut ranges = Vec::new();
    let mut chunk_start = 0usize;
    for &record in records {
        let (record_start, record_len) = lane_range(record);
        let record_start = record_start as usize;
        let record_end = record_start.saturating_add(record_len as usize);
        if record_len == 0 {
            continue;
        }

        if record_start > chunk_start
            && record_end.saturating_sub(chunk_start) > chunk_target
        {
            ranges.push(ChunkRange {
                uncompressed_start: chunk_start as u32,
                uncompressed_len: (record_start - chunk_start) as u32,
            });
            chunk_start = record_start;
        }
        while record_end.saturating_sub(chunk_start) > chunk_target {
            let chunk_end = chunk_start.saturating_add(chunk_target);
            ranges.push(ChunkRange {
                uncompressed_start: chunk_start as u32,
                uncompressed_len: (chunk_end - chunk_start) as u32,
            });
            chunk_start = chunk_end;
        }
    }
    if chunk_start < lane_len {
        ranges.push(ChunkRange {
            uncompressed_start: chunk_start as u32,
            uncompressed_len: (lane_len - chunk_start) as u32,
        });
    }
    ranges
}

pub(in crate::record_group) fn compress_adaptive_record_aligned_chunks(
    codec: &CompressionConfig,
    records: &[RecordMeta],
    bytes: &[u8],
    long_record_target: usize,
    lane_range: impl Fn(RecordMeta) -> (u32, u32),
    parallel: bool,
) -> io::Result<Vec<EncodedChunk>>
{
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let long_record_target = long_record_target.max(1);
    let short_record_target = if long_record_target.is_power_of_two() {
        long_record_target.saturating_mul(2)
    } else {
        long_record_target
            .checked_next_power_of_two()
            .unwrap_or(usize::MAX)
    };
    let mut ranges = Vec::new();
    let mut short_run_start = 0usize;
    for &record in records {
        let (record_start, record_len) = lane_range(record);
        let record_start = record_start as usize;
        let record_end = record_start.saturating_add(record_len as usize);
        if record_len == 0 {
            continue;
        }

        if record_len as usize > short_record_target {
            if record_start > short_run_start {
                ranges.push(ChunkRange {
                    uncompressed_start: short_run_start as u32,
                    uncompressed_len: (record_start - short_run_start) as u32,
                });
            }
            let mut chunk_start = record_start;
            while chunk_start < record_end {
                let chunk_end = chunk_start
                    .saturating_add(long_record_target)
                    .min(record_end);
                ranges.push(ChunkRange {
                    uncompressed_start: chunk_start as u32,
                    uncompressed_len: (chunk_end - chunk_start) as u32,
                });
                chunk_start = chunk_end;
            }
            short_run_start = record_end;
        } else if record_start > short_run_start
            && record_end.saturating_sub(short_run_start) > short_record_target
        {
            ranges.push(ChunkRange {
                uncompressed_start: short_run_start as u32,
                uncompressed_len: (record_start - short_run_start) as u32,
            });
            short_run_start = record_start;
        }
    }
    if short_run_start < bytes.len() {
        ranges.push(ChunkRange {
            uncompressed_start: short_run_start as u32,
            uncompressed_len: (bytes.len() - short_run_start) as u32,
        });
    }
    compress_chunk_ranges(codec, bytes, ranges, parallel)
}

fn compress_record_slabs(
    codec: &CompressionConfig,
    records: &[RecordMeta],
    bytes: &[u8],
    records_per_slab: usize,
    chunk_target: usize,
    lane_range: impl Fn(RecordMeta) -> (u32, u32),
    parallel: bool,
) -> io::Result<Vec<EncodedChunk>>
{
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let records_per_slab = records_per_slab.max(1);
    let chunk_target = chunk_target.max(1);
    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    while cursor < records.len() {
        let first = records[cursor];
        let end_record = (cursor + records_per_slab).min(records.len()) - 1;
        let last = records[end_record];
        let (start, _) = lane_range(first);
        let (end_start, end_len) = lane_range(last);
        let start = start as usize;
        let end = end_start as usize + end_len as usize;
        let mut chunk_start = start;
        while chunk_start < end {
            let chunk_end = chunk_start.saturating_add(chunk_target).min(end);
            ranges.push(ChunkRange {
                uncompressed_start: chunk_start as u32,
                uncompressed_len: (chunk_end - chunk_start) as u32,
            });
            chunk_start = chunk_end;
        }
        cursor += records_per_slab;
    }
    compress_chunk_ranges(codec, bytes, ranges, parallel)
}

fn normalized_chunk_target(value: usize, fallback: usize) -> usize
{
    if value == 0 { fallback } else { value }
}

pub(in crate::record_group) fn choose_sequence_chunk_target(
    records: &[RecordMeta],
    profile: &RecordGroupCompressionProfile,
) -> usize
{
    if records.is_empty() {
        return normalized_chunk_target(
            profile.sequence_chunk_bytes,
            LANE_CHUNK_TARGET_BYTES,
        );
    }

    let has_qualities = records.iter().any(|record| record.quality_len > 0);
    let max_record_len = records
        .iter()
        .map(|record| record.sequence_len)
        .max()
        .unwrap_or(0);
    let packed_nucleotide_lane = profile.sequences.pre_compression_transform
        != CompressionTransform::None;
    if !packed_nucleotide_lane
        && !has_qualities
        && max_record_len <= PROTEIN_LIKE_MAX_RECORD_LEN
    {
        let target = if profile.sequences.compression_dict.is_some() {
            normalized_chunk_target(
                profile.protein_dict_sequence_chunk_bytes,
                PROTEIN_DICT_LANE_CHUNK_TARGET_BYTES,
            )
        } else {
            normalized_chunk_target(
                profile.protein_sequence_chunk_bytes,
                usize::MAX,
            )
        };
        return target;
    }

    normalized_chunk_target(
        profile.sequence_chunk_bytes,
        LANE_CHUNK_TARGET_BYTES,
    )
}

fn write_chunked_lane<W>(
    output: &mut W,
    chunks: Vec<EncodedChunk>,
) -> io::Result<()>
where
    W: Write + Seek,
{
    if chunks
        .iter()
        .any(|chunk| u32::try_from(chunk.compressed.len()).is_err())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "compressed record-group chunk exceeds the 32-bit size limit",
        ));
    }
    let mut expected_uncompressed_start = 0u64;
    for chunk in &chunks {
        if u64::from(chunk.uncompressed_start) != expected_uncompressed_start {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group chunks are not contiguous",
            ));
        }
        write_u32(output, chunk.uncompressed_len)?;
        write_u32(output, chunk.compressed.len() as u32)?;
        expected_uncompressed_start = expected_uncompressed_start
            .checked_add(u64::from(chunk.uncompressed_len))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group chunk coordinate overflow",
                )
            })?;
    }
    for chunk in chunks {
        output.write_all(&chunk.compressed)?;
    }
    Ok(())
}

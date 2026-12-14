//! # Conversion Struct and Functions for FASTA/Q Files, with and without masking, scores, and indexing.
//!
//! Conversion functions for FASTA and FASTQ files. Multithreaded by
//! default.
#![allow(dead_code)]

// Easy, high-performance conversion functions
use crossbeam::utils::Backoff;
use humansize::{DECIMAL, make_format};
use needletail::parse_fastx_reader;

use std::{
    collections::{BTreeMap, BinaryHeap},
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    num::NonZeroU64,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    datatypes::*,
    formats::*,
    libcompression::*,
    record_group::{
        EncodedRecordGroup, PreparedRecordGroup, RecordGroupEncoder,
        RecordGroupRecord, RecordGroupWriter, order2,
    },
};
use std::cmp::Reverse;

type ProcessOutput = (
    SeqLocsStoreBuilder,
    Option<NonZeroU64>,
    Option<NonZeroU64>,
    Option<NonZeroU64>,
    Option<NonZeroU64>,
    Option<NonZeroU64>,
    IdIndexBuildInput,
);

/// Main conversion entry point for building `.sfasta` files from
/// FASTA/FASTQ input.
///
/// Follows a builder style pattern, with default settings
/// ```rust
/// use libsfasta::conversion::Converter;
///
/// let mut converter = Converter::default()
///    .with_threads(4);
/// ```
pub struct Converter
{
    index: bool,
    identifiers: bool,
    raw_sequences: bool,
    experimental_order2_quality: bool,
    threads: usize,
    dict: bool,
    dict_samples: u64,
    dict_size: u64,
    compression_profile: CompressionProfile,
    compression_profile_kind: CompressionProfileKind,
    parse_reader_buffer_bytes: usize,
    id_index_chunk_records: usize,
    id_index_chunk_records_was_set: bool,
    fixed_layout_min_run_len: usize,
    metadata: Option<Metadata>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// High-level page-shape presets for paged metadata stores used
/// during conversion.
pub enum PagedStoreGeometry
{
    /// Favor small pages and lower lookup latency.
    Random,
    /// Balance random access speed and on-disk size.
    Balanced,
    /// Favor larger pages and smaller metadata footprint.
    Archive,
}

impl PagedStoreGeometry
{
    /// Returns `(page_target_records, restart_interval)` for `SeqLoc`
    /// pages.
    pub const fn seqloc_geometry(self) -> (usize, usize)
    {
        match self {
            Self::Random => (128, 8),
            Self::Balanced => (256, 16),
            Self::Archive => (1024, 64),
        }
    }

    /// Returns `(page_target_records, restart_interval)` for
    /// ordinal-ID pages.
    pub const fn ordinal_id_geometry(self) -> (usize, usize)
    {
        match self {
            Self::Random => (128, 8),
            Self::Balanced => (256, 16),
            Self::Archive => (1024, 64),
        }
    }
}

const DEFAULT_ID_INDEX_CHUNK_RECORDS: usize = 1_000_000;
const SMALL_FILE_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;
const SMALL_FILE_ID_INDEX_CHUNK_RECORDS: usize = 10_000_000;
const DEFAULT_PARSE_READER_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_FIXED_LAYOUT_MIN_RUN_LEN: usize = 32;
const FIXED_LAYOUT_HEADER_BYTES_U64: u64 = 8;
const FIXED_LAYOUT_ENTRY_BYTES_U64: u64 = 28;
const FIXED_LAYOUT_REF_BYTES_U64: u64 = 8;
const LOC_BYTES_U64: u64 = 12;
const AUTO_SEQUENCE_TRANSFORM_SAMPLE_RECORDS: usize = 2048;
const AUTO_SEQUENCE_TRANSFORM_SAMPLE_BASES: usize = 4 * 1024 * 1024;
const AUTO_STORE_CODEC_SAMPLE_BYTES: usize = 512 * 1024;
const RECORD_GROUP_PIPELINE_DEPTH_PER_WORKER: usize = 2;
const RECORD_GROUP_PARALLEL_MIN_BYTES: usize = 1024 * 1024;

#[derive(Debug, Default, Clone)]
struct StoreCodecSamples
{
    ids: Vec<u8>,
    headers: Vec<u8>,
    masking: Vec<u8>,
}

impl StoreCodecSamples
{
    fn observe_record(&mut self, record: &BufferedInputRecord)
    {
        if self.ids.len() < AUTO_STORE_CODEC_SAMPLE_BYTES {
            let remaining =
                AUTO_STORE_CODEC_SAMPLE_BYTES.saturating_sub(self.ids.len());
            let take = remaining.min(record.seqid.len());
            self.ids.extend_from_slice(&record.seqid[..take]);
            self.ids.push(b'\n');
        }

        if let Some(header) = &record.header
            && self.headers.len() < AUTO_STORE_CODEC_SAMPLE_BYTES
        {
            let remaining = AUTO_STORE_CODEC_SAMPLE_BYTES
                .saturating_sub(self.headers.len());
            let take = remaining.min(header.len());
            self.headers.extend_from_slice(&header[..take]);
            self.headers.push(b'\n');
        }

        if self.masking.len() < AUTO_STORE_CODEC_SAMPLE_BYTES
            && let Some(payload) =
                crate::datatypes::stores::masking::encode_mask_payload(
                    &record.sequence,
                )
        {
            let remaining = AUTO_STORE_CODEC_SAMPLE_BYTES
                .saturating_sub(self.masking.len());
            let take = remaining.min(payload.len());
            self.masking.extend_from_slice(&payload[..take]);
            self.masking.push(0);
        }
    }
}

#[derive(Debug, Default, Clone)]
struct BufferedInputRecord
{
    seqid: Vec<u8>,
    header: Option<Vec<u8>>,
    sequence: Vec<u8>,
    qualities: Option<Vec<u8>>,
}

#[derive(Debug, Default, Clone, Copy)]
struct SequenceTransformSample
{
    records: usize,
    total_bases: usize,
    canonical_bases: usize,
    ambiguous_bases: usize,
    other_bases: usize,
    npos_incompatible_bases: usize,
    masked_escape_bases: usize,
    dna_run_bases: usize,
    dna_runs: usize,
    rna_masked_escape_bases: usize,
    thymine_bases: usize,
    uracil_bases: usize,
}

impl SequenceTransformSample
{
    fn observe(&mut self, sequence: &[u8])
    {
        self.records = self.records.saturating_add(1);
        self.total_bases = self.total_bases.saturating_add(sequence.len());
        let mut counts = [0usize; 256];
        for &base in sequence {
            counts[base as usize] += 1;
        }
        let count = |base: u8| counts[base as usize];
        let upper_acg = count(b'A') + count(b'C') + count(b'G');
        let upper_dna = upper_acg + count(b'T');
        let upper_rna = upper_acg + count(b'U');
        let thymine = count(b'T') + count(b't');
        let uracil = count(b'U') + count(b'u');
        let canonical = upper_acg
            + count(b'a')
            + count(b'c')
            + count(b'g')
            + thymine
            + uracil;
        let ambiguous = count(b'N') + count(b'n');
        self.canonical_bases = self.canonical_bases.saturating_add(canonical);
        self.ambiguous_bases = self.ambiguous_bases.saturating_add(ambiguous);
        self.other_bases = self
            .other_bases
            .saturating_add(sequence.len() - canonical - ambiguous);
        self.thymine_bases = self.thymine_bases.saturating_add(thymine);
        self.uracil_bases = self.uracil_bases.saturating_add(uracil);
        self.masked_escape_bases = self
            .masked_escape_bases
            .saturating_add(sequence.len() - upper_dna);
        self.rna_masked_escape_bases = self
            .rna_masked_escape_bases
            .saturating_add(sequence.len() - upper_rna);
        if upper_dna < sequence.len()
            && thymine >= uracil
            && sequence.len() - canonical - ambiguous <= sequence.len() / 200
        {
            let (edited, runs) = sample_dna_edits(sequence);
            self.dna_run_bases = self.dna_run_bases.saturating_add(edited);
            self.dna_runs = self.dna_runs.saturating_add(runs);
        }
        self.npos_incompatible_bases = self
            .npos_incompatible_bases
            .saturating_add(sequence.len() - upper_dna - count(b'N'));
    }

    fn should_stop(self) -> bool
    {
        self.records >= AUTO_SEQUENCE_TRANSFORM_SAMPLE_RECORDS
            || self.total_bases >= AUTO_SEQUENCE_TRANSFORM_SAMPLE_BASES
    }
}

fn choose_auto_sequence_transform(
    sample: SequenceTransformSample,
) -> CompressionTransform
{
    if sample.total_bases == 0 {
        return CompressionTransform::None;
    }

    let total = sample.total_bases as f64;
    let canonical_ratio = sample.canonical_bases as f64 / total;
    let ambiguous_ratio = sample.ambiguous_bases as f64 / total;
    let other_ratio = sample.other_bases as f64 / total;
    let rna_dominant = sample.uracil_bases > sample.thymine_bases;
    let masked_escape_bases = if rna_dominant {
        sample.rna_masked_escape_bases
    } else {
        sample.masked_escape_bases
    };
    let masked_escape_ratio = masked_escape_bases as f64 / total;
    let masked_transform = if rna_dominant {
        CompressionTransform::Pack2BitMaskedRna
    } else {
        CompressionTransform::Pack2BitMasked
    };

    if other_ratio > 0.005 {
        return CompressionTransform::None;
    }

    // A run costs at least two varints. Prefer the interval layout only
    // when there are enough edits and the average run spans at least
    // eight bases.
    if !rna_dominant
        && masked_escape_ratio >= 0.01
        && sample.dna_run_bases >= 64
        && sample.dna_runs != 0
        && sample.dna_runs <= sample.dna_run_bases / 8
    {
        return CompressionTransform::Pack2BitRuns;
    }

    if ambiguous_ratio > 0.0
        && ambiguous_ratio <= 0.05
        && other_ratio == 0.0
        && sample.npos_incompatible_bases == 0
    {
        // The sparse-N transform is not safe for a one-time prefix sample:
        // a later lowercase or RNA base would make conversion fail. The
        // masked transform is exact for every byte while retaining nearly
        // identical density on canonical DNA with sparse Ns.
        masked_transform
    } else if canonical_ratio >= 0.85
        && ambiguous_ratio <= 0.15
        && masked_escape_ratio <= 0.35
    {
        masked_transform
    } else {
        CompressionTransform::None
    }
}

fn choose_record_group_sequence_transform(
    profile: &CompressionProfile,
    sample: SequenceTransformSample,
) -> CompressionTransform
{
    let record_group_transform =
        profile.record_groups.sequences.pre_compression_transform;
    if record_group_transform != CompressionTransform::None {
        return record_group_transform;
    }

    // The named DNA profiles predate the record-group section and express
    // their sequence transform on the ordinary sequence lane. Honor that
    // setting when the record-group-specific codec did not override it.
    let data_transform = profile.data.sequence.pre_compression_transform;
    if data_transform != CompressionTransform::None {
        return data_transform;
    }

    choose_auto_sequence_transform(sample)
}

fn train_record_group_sequence_dictionary(
    records: &[RecordGroupRecord],
    sample_records: usize,
    dict_size: usize,
    transform: CompressionTransform,
) -> Option<Vec<u8>>
{
    if records.len() < 8 || sample_records < 8 || dict_size == 0 {
        return None;
    }

    // Record-group chunks are transformed before Zstd sees them. Training
    // on raw ASCII while compressing packed DNA produces a mismatched
    // dictionary and can make both size and decode latency worse. Use
    // the exact pre-compression representation as the training
    // corpus.
    let transformer = CompressionConfig::new()
        .with_compression_type(CompressionType::NONE)
        .with_pre_compression_transform(transform);
    let samples = records
        .iter()
        .filter(|record| !record.sequence.is_empty())
        .take(sample_records)
        .map(|record| transformer.compress(&record.sequence))
        .collect::<io::Result<Vec<_>>>()
        .map_err(|err| {
            log::warn!(
                "Unable to transform record-group dictionary samples: {err}"
            );
        })
        .ok()?;
    if samples.len() < 8 {
        return None;
    }

    match zstd::dict::from_samples(&samples, dict_size) {
        Ok(dictionary) => {
            log::info!("Record-group sequence dict size: {}", dictionary.len());
            Some(dictionary)
        }
        Err(err) => {
            log::warn!("Unable to train record-group sequence dict: {err}");
            None
        }
    }
}

fn archive_like_level(compression_type: CompressionType) -> i8
{
    match compression_type {
        CompressionType::XZ => 9,
        CompressionType::BROTLI => 11,
        CompressionType::ZSTD => 22,
        _ => 3,
    }
}

fn choose_smaller_store_codec(
    sample: &[u8],
    current: &CompressionConfig,
    candidates: &[CompressionType],
    min_improvement_ratio: f64,
) -> CompressionConfig
{
    if sample.len() < 16 * 1024 {
        return current.clone();
    }

    let baseline = match current.compress(sample) {
        Ok(compressed) => compressed.len(),
        Err(_) => return current.clone(),
    };

    let mut best = current.clone();
    let mut best_size = baseline;
    for compression_type in candidates {
        let candidate = current
            .clone()
            .with_compression_type(*compression_type)
            .with_compression_level(archive_like_level(*compression_type));
        let Ok(compressed) = candidate.compress(sample) else {
            continue;
        };
        if compressed.len() < best_size {
            best = candidate;
            best_size = compressed.len();
        }
    }

    if best_size >= baseline {
        return current.clone();
    }

    let improvement = (baseline - best_size) as f64 / baseline.max(1) as f64;
    if improvement < min_improvement_ratio {
        return current.clone();
    }

    best
}

#[derive(Debug)]
struct PendingFixedLayoutRecord
{
    seqid: Vec<u8>,
    seqloc: SeqLoc,
}

#[derive(Debug)]
struct PendingFixedLayoutRun
{
    sequence_len: u32,
    scores_len: u32,
    sequence_base_offset: u64,
    scores_base_offset: u64,
    records: Vec<PendingFixedLayoutRecord>,
}

#[derive(Debug, Default)]
struct FixedLayoutConversionStats
{
    run_count: usize,
    records_covered: usize,
    table_bytes: u64,
    ref_bytes: u64,
    avoided_loc_bytes: u64,
}

fn logical_offset_from_locs(locs: &[Loc], block_size: u32) -> u64
{
    if locs.is_empty() {
        return 0;
    }

    (u64::from(locs[0].block) * u64::from(block_size))
        .saturating_add(u64::from(locs[0].start))
}

fn count_loc_spans(base_offset: u64, len: u32, block_size: u32) -> u64
{
    if len == 0 {
        return 0;
    }

    let block_size = u64::from(block_size);
    let start_in_block = base_offset % block_size;
    1 + ((start_in_block + u64::from(len) - 1) / block_size)
}

/// Default settings for Converter
///
/// * threads: 4
/// * block_size: 512kb
/// * seqlocs_chunk_size: 128k
/// * index: on
/// * masking: off
/// * quality scores: off
/// * compression_type: ZSTD
/// * compression_level: Default (3 for ZSTD)
impl Default for Converter
{
    fn default() -> Self
    {
        Converter {
            threads: 8,
            index: true,
            identifiers: true,
            raw_sequences: false,
            experimental_order2_quality: false,
            dict: false,
            dict_samples: 100,
            dict_size: 110 * 1024,
            compression_profile: CompressionProfile::preset_default(),
            compression_profile_kind: CompressionProfileKind::Default,
            parse_reader_buffer_bytes: DEFAULT_PARSE_READER_BUFFER_BYTES,
            id_index_chunk_records: DEFAULT_ID_INDEX_CHUNK_RECORDS,
            id_index_chunk_records_was_set: false,
            fixed_layout_min_run_len: DEFAULT_FIXED_LAYOUT_MIN_RUN_LEN,
            metadata: None,
        }
    }
}

#[derive(Debug)]
pub(crate) enum IdIndexBuildInput
{
    InMemory(Vec<(Vec<u8>, u32)>),
    SortedRuns
    {
        run_paths: Vec<PathBuf>,
        temp_dir: PathBuf,
        _total_records: u64,
    },
}

impl IdIndexBuildInput
{
    fn sanitize_profile(
        profile: &IdIndexCompressionProfile,
    ) -> IdIndexCompressionProfile
    {
        let order = if profile.order < 2 { 2 } else { profile.order };
        let branch_factor = if profile.branch_factor < 2 {
            2
        } else {
            profile.branch_factor
        };
        let front_coded_restart = if profile.front_coded_restart < 1 {
            1
        } else {
            profile.front_coded_restart
        };
        IdIndexCompressionProfile {
            compression: profile.compression.clone(),
            order,
            branch_factor,
            front_coded_restart,
        }
    }

    fn write_id_index_tree<W, I>(
        out: &mut W,
        records: I,
        profile: &IdIndexCompressionProfile,
    ) -> io::Result<u64>
    where
        I: IntoIterator<Item = (Vec<u8>, u32)>,
        W: Write + Seek,
    {
        let profile = Self::sanitize_profile(profile);
        let mut builder = BPlusTreeBuilder::<Vec<u8>, u32>::new(
            profile.order,
            profile.branch_factor,
        )
        .with_front_coded_string_u32_leaves_with_restart(
            profile.front_coded_restart,
        )
        .with_tree_compression(profile.compression.clone());
        let mut prev_key: Option<Vec<u8>> = None;

        for (id, loc) in records {
            if let Some(prev) = prev_key.as_deref()
                && prev > id.as_slice()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "id index keys must be sorted",
                ));
            }

            builder.append_sorted(id.clone(), loc)?;
            prev_key = Some(id);
        }

        builder.write_to_buffer(out)
    }

    fn write_to_buffer<W>(
        self,
        mut out: &mut W,
        profile: &IdIndexCompressionProfile,
    ) -> io::Result<u64>
    where
        W: Write + Seek,
    {
        match self {
            IdIndexBuildInput::InMemory(mut entries) => {
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                Self::write_id_index_tree(out, entries, profile)
            }
            IdIndexBuildInput::SortedRuns {
                run_paths,
                temp_dir,
                ..
            } => {
                let mut readers = Vec::with_capacity(run_paths.len());
                for path in &run_paths {
                    match IdIndexRunReader::open(path) {
                        Ok(reader) => readers.push(reader),
                        Err(err) => {
                            for cleanup in run_paths.iter() {
                                let _ = fs::remove_file(cleanup);
                            }
                            let _ = fs::remove_dir_all(&temp_dir);
                            return Err(err);
                        }
                    }
                }

                let mut heap: BinaryHeap<Reverse<(Vec<u8>, usize, u32)>> =
                    BinaryHeap::new();
                for (idx, reader) in readers.iter_mut().enumerate() {
                    if let Some((id, loc)) = reader.next_pair()? {
                        heap.push(Reverse((id, idx, loc)));
                    }
                }

                let profile = Self::sanitize_profile(profile);
                let mut builder = BPlusTreeBuilder::<Vec<u8>, u32>::new(
                    profile.order,
                    profile.branch_factor,
                )
                .with_front_coded_string_u32_leaves_with_restart(
                    profile.front_coded_restart,
                )
                .with_tree_compression(profile.compression.clone());
                let mut prev_key: Option<Vec<u8>> = None;

                let write_result = loop {
                    let Some(Reverse((id, idx, loc))) = heap.pop() else {
                        break Ok(());
                    };

                    if let Some(prev) = prev_key.as_deref()
                        && prev > id.as_slice()
                    {
                        break Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "id index keys must be sorted",
                        ));
                    }
                    builder.append_sorted(id.clone(), loc)?;
                    prev_key = Some(id.clone());

                    match readers[idx].next_pair() {
                        Ok(Some((next_id, next_loc))) => {
                            heap.push(Reverse((next_id, idx, next_loc)));
                        }
                        Ok(None) => {}
                        Err(err) => {
                            break Err(err);
                        }
                    }
                };

                let result = write_result
                    .and_then(|_| builder.write_to_buffer(&mut out));

                for path in run_paths {
                    let _ = fs::remove_file(&path);
                }
                let _ = fs::remove_dir_all(&temp_dir);
                result
            }
        }
    }
}

#[derive(Debug)]
struct IdIndexBuildInputWriter
{
    chunk_size: usize,
    pending: Vec<(Vec<u8>, u32)>,
    total_records: u64,
    run_paths: Vec<PathBuf>,
    temp_dir: PathBuf,
    next_run_id: usize,
    cleaned: bool,
}

impl IdIndexBuildInputWriter
{
    fn new(chunk_size: usize) -> io::Result<Self>
    {
        assert!(chunk_size > 0, "chunk_size must be greater than 0");
        let temp_dir = Self::unique_temp_dir()?;
        fs::create_dir_all(&temp_dir)?;

        Ok(Self {
            chunk_size,
            pending: Vec::new(),
            total_records: 0,
            run_paths: Vec::new(),
            temp_dir,
            next_run_id: 0,
            cleaned: false,
        })
    }

    fn push(&mut self, id: Vec<u8>, loc: u32) -> io::Result<()>
    {
        self.pending.push((id, loc));
        self.total_records += 1;

        if self.pending.len() >= self.chunk_size {
            self.flush_run()?;
        }

        Ok(())
    }

    fn finish(mut self) -> io::Result<IdIndexBuildInput>
    {
        if !self.pending.is_empty() {
            self.flush_run()?;
        }

        if self.run_paths.is_empty() {
            let mut entries = Vec::new();
            std::mem::swap(&mut entries, &mut self.pending);
            self.cleaned = true;
            let _ = fs::remove_dir_all(&self.temp_dir);
            Ok(IdIndexBuildInput::InMemory(entries))
        } else {
            let run_paths = std::mem::take(&mut self.run_paths);
            let temp_dir = std::mem::take(&mut self.temp_dir);
            self.cleaned = true;
            Ok(IdIndexBuildInput::SortedRuns {
                run_paths,
                temp_dir,
                _total_records: self.total_records,
            })
        }
    }

    fn flush_run(&mut self) -> io::Result<()>
    {
        if self.pending.is_empty() {
            return Ok(());
        }

        self.pending.sort_by(|a, b| a.0.cmp(&b.0));
        let run_path = self.temp_run_path();
        self.next_run_id += 1;

        {
            let mut out = BufWriter::new(File::create(&run_path)?);

            let run_count =
                u64::try_from(self.pending.len()).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "id run chunk too large",
                    )
                })?;
            out.write_all(&run_count.to_le_bytes()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Unable to write id run count",
                )
            })?;

            for (id, loc) in self.pending.drain(..) {
                let id_len = u32::try_from(id.len()).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "id run key length exceeds u32",
                    )
                })?;
                out.write_all(&id_len.to_le_bytes()).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Unable to write id run length",
                    )
                })?;
                out.write_all(&id).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Unable to write id run bytes",
                    )
                })?;
                out.write_all(&loc.to_le_bytes()).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Unable to write id run location",
                    )
                })?;
            }
            out.flush()?;
        }

        self.run_paths.push(run_path);
        Ok(())
    }

    fn temp_run_path(&self) -> PathBuf
    {
        self.temp_dir
            .join(format!("sfasta_id_index_run_{:010}.dat", self.next_run_id))
    }

    fn unique_temp_dir() -> io::Result<PathBuf>
    {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "system clock before UNIX epoch",
                )
            })?
            .as_nanos();
        let pid = std::process::id();
        Ok(std::env::temp_dir()
            .join(format!("sfasta_id_index_tmp_{}_{}", pid, nanos)))
    }

    fn cleanup(&mut self)
    {
        if self.cleaned {
            return;
        }

        for path in self.run_paths.drain(..) {
            let _ = fs::remove_file(&path);
        }
        let _ = fs::remove_dir_all(&self.temp_dir);
        self.cleaned = true;
    }
}

impl Drop for IdIndexBuildInputWriter
{
    fn drop(&mut self)
    {
        self.cleanup();
    }
}

struct IdIndexRunReader
{
    remaining: u64,
    reader: BufReader<File>,
}

impl IdIndexRunReader
{
    fn open(path: &Path) -> io::Result<Self>
    {
        let mut reader = BufReader::new(File::open(path)?);
        let mut len_buf = [0u8; 8];
        reader.read_exact(&mut len_buf).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "unable to read id run count",
            )
        })?;
        let remaining = u64::from_le_bytes(len_buf);

        Ok(Self { remaining, reader })
    }

    fn next_pair(&mut self) -> io::Result<Option<(Vec<u8>, u32)>>
    {
        if self.remaining == 0 {
            return Ok(None);
        }

        let mut len_buf = [0u8; 4];
        self.reader.read_exact(&mut len_buf).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "unable to read id run key length",
            )
        })?;
        let id_len = u32::from_le_bytes(len_buf);

        let mut id = vec![
            0u8;
            usize::try_from(id_len).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "id run key length overflow",
                )
            })?
        ];
        self.reader.read_exact(&mut id).map_err(|_| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unable to read id run key bytes",
            )
        })?;

        let mut loc_buf = [0u8; 4];
        self.reader.read_exact(&mut loc_buf).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "unable to read id run location",
            )
        })?;
        let loc = u32::from_le_bytes(loc_buf);

        self.remaining -= 1;

        Ok(Some((id, loc)))
    }
}

type RecordGroupEncodeResult = (u32, io::Result<EncodedRecordGroup>);

struct RecordGroupConversionPipeline
{
    workers: usize,
    encoder: Arc<RecordGroupEncoder>,
    max_outstanding: usize,
    max_retained_bytes: usize,
    pool: Option<rayon::ThreadPool>,
    sender: Option<flume::Sender<RecordGroupEncodeResult>>,
    receiver: Option<flume::Receiver<RecordGroupEncodeResult>>,
    staged: Vec<PreparedRecordGroup>,
    staged_bytes: usize,
    ready: BTreeMap<u32, io::Result<EncodedRecordGroup>>,
    reservations: BTreeMap<u32, usize>,
    next_commit: u32,
    outstanding: usize,
    retained_bytes: usize,
}

impl RecordGroupConversionPipeline
{
    fn new(
        threads: usize,
        group_target_bytes: usize,
        encoder: RecordGroupEncoder,
    ) -> Self
    {
        let workers = threads.max(1);
        let max_outstanding = workers
            .saturating_mul(RECORD_GROUP_PIPELINE_DEPTH_PER_WORKER)
            .max(1);
        let max_retained_bytes =
            group_target_bytes.max(1).saturating_mul(max_outstanding);
        Self {
            workers,
            encoder: Arc::new(encoder),
            max_outstanding,
            max_retained_bytes,
            pool: None,
            sender: None,
            receiver: None,
            staged: Vec::new(),
            staged_bytes: 0,
            ready: BTreeMap::new(),
            reservations: BTreeMap::new(),
            next_commit: 0,
            outstanding: 0,
            retained_bytes: 0,
        }
    }

    fn push<W>(
        &mut self,
        writer: &mut RecordGroupWriter,
        output: &mut W,
        record: RecordGroupRecord,
    ) -> io::Result<()>
    where
        W: Write + Seek,
    {
        if self.workers == 1 {
            return writer.push(output, record);
        }
        if let Some(prepared) = writer.push_deferred(record)? {
            self.submit(writer, output, prepared)?;
        }
        Ok(())
    }

    fn activate(&mut self) -> io::Result<()>
    {
        if self.pool.is_some() {
            return Ok(());
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(self.workers)
            .thread_name(|index| format!("sfasta-record-group-{index}"))
            .build()
            .map_err(|reason| {
                io::Error::other(format!(
                    "unable to build record-group compression pool: {reason}"
                ))
            })?;
        let (sender, receiver) = flume::bounded(self.max_outstanding);
        self.pool = Some(pool);
        self.sender = Some(sender);
        self.receiver = Some(receiver);
        Ok(())
    }

    fn submit<W>(
        &mut self,
        writer: &mut RecordGroupWriter,
        output: &mut W,
        prepared: PreparedRecordGroup,
    ) -> io::Result<()>
    where
        W: Write + Seek,
    {
        if self.pool.is_none() {
            if self.staged.len() < self.workers
                && prepared.retained_bytes() < RECORD_GROUP_PARALLEL_MIN_BYTES
                && self.staged_bytes.saturating_add(prepared.retained_bytes())
                    <= self.max_retained_bytes
            {
                self.staged_bytes =
                    self.staged_bytes.saturating_add(prepared.retained_bytes());
                self.staged.push(prepared);
                return Ok(());
            }
            self.activate()?;
            let staged = std::mem::take(&mut self.staged);
            self.staged_bytes = 0;
            for staged in staged {
                self.dispatch(writer, output, staged)?;
            }
        }
        self.dispatch(writer, output, prepared)
    }

    fn dispatch<W>(
        &mut self,
        writer: &mut RecordGroupWriter,
        output: &mut W,
        prepared: PreparedRecordGroup,
    ) -> io::Result<()>
    where
        W: Write + Seek,
    {
        let group_index = prepared.group_index();
        let retained_bytes = prepared.retained_bytes();
        while self.outstanding != 0
            && (self.outstanding >= self.max_outstanding
                || self.retained_bytes.saturating_add(retained_bytes)
                    > self.max_retained_bytes)
        {
            self.receive_and_commit(writer, output)?;
        }

        let sender = self.sender.as_ref().ok_or_else(|| {
            io::Error::other("record-group compression channel is not active")
        })?;
        let pool = self.pool.as_ref().ok_or_else(|| {
            io::Error::other("record-group compression pool is not active")
        })?;
        if self
            .reservations
            .insert(group_index, retained_bytes)
            .is_some()
        {
            return Err(io::Error::other(
                "duplicate record-group compression job",
            ));
        }
        self.retained_bytes =
            self.retained_bytes.saturating_add(retained_bytes);
        self.outstanding += 1;

        let sender = sender.clone();
        let encoder = Arc::clone(&self.encoder);
        pool.spawn_fifo(move || {
            let result = match catch_unwind(AssertUnwindSafe(|| {
                encoder.encode(prepared, true)
            })) {
                Ok(result) => result,
                Err(payload) => Err(record_group_worker_panic(payload)),
            };
            let _ = sender.send((group_index, result));
        });
        Ok(())
    }

    fn receive_and_commit<W>(
        &mut self,
        writer: &mut RecordGroupWriter,
        output: &mut W,
    ) -> io::Result<()>
    where
        W: Write + Seek,
    {
        let receiver = self.receiver.as_ref().ok_or_else(|| {
            io::Error::other("record-group compression channel is not active")
        })?;
        let (group_index, result) = receiver.recv().map_err(|reason| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                format!("record-group compression worker stopped: {reason}"),
            )
        })?;
        if self.ready.insert(group_index, result).is_some() {
            return Err(io::Error::other(
                "record-group compression worker returned a duplicate result",
            ));
        }

        while let Some(result) = self.ready.remove(&self.next_commit) {
            let encoded = result?;
            writer.commit_encoded_group(output, encoded)?;
            let retained = self
                .reservations
                .remove(&self.next_commit)
                .ok_or_else(|| {
                    io::Error::other(
                        "record-group compression reservation is missing",
                    )
                })?;
            self.retained_bytes = self.retained_bytes.saturating_sub(retained);
            self.outstanding -= 1;
            self.next_commit =
                self.next_commit.checked_add(1).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "record-group commit count exceeds the 32-bit limit",
                    )
                })?;
        }
        Ok(())
    }

    fn finish<W>(
        mut self,
        mut writer: RecordGroupWriter,
        output: &mut W,
    ) -> io::Result<u64>
    where
        W: Write + Seek,
    {
        if self.workers == 1 {
            return writer.finish(output);
        }
        if let Some(prepared) = writer.take_pending_group()? {
            self.submit(&mut writer, output, prepared)?;
        }
        if self.pool.is_none() {
            let staged = std::mem::take(&mut self.staged);
            self.staged_bytes = 0;
            for prepared in staged {
                let encoded = self.encoder.encode(prepared, false)?;
                writer.commit_encoded_group(output, encoded)?;
            }
        } else {
            while self.outstanding != 0 {
                self.receive_and_commit(&mut writer, output)?;
            }
        }
        writer.finish(output)
    }
}

fn record_group_worker_panic(
    payload: Box<dyn std::any::Any + Send>,
) -> io::Error
{
    let message = if let Some(message) = payload.downcast_ref::<&str>() {
        *message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "unknown panic payload"
    };
    io::Error::other(format!(
        "record-group compression worker panicked: {message}"
    ))
}

impl Converter
{
    // Builder configuration functions...
    /// Specify a dictionary to use for compression. Untested.
    pub fn with_dict(&mut self, dict_samples: u64, dict_size: u64)
    -> &mut Self
    {
        self.dict = true;
        self.dict_samples = dict_samples;
        self.dict_size = dict_size;
        self
    }

    /// Disable dictionary
    pub fn without_dict(&mut self) -> &mut Self
    {
        self.dict = false;
        self
    }

    /// Enable seq index
    pub fn with_index(&mut self) -> &mut Self
    {
        self.index = true;
        self
    }

    /// Disable index
    pub fn without_index(&mut self) -> &mut Self
    {
        self.index = false;
        self
    }

    /// Omit sequence identifiers and header suffixes from the
    /// archive.
    ///
    /// Ordinal sequence access, length queries, and sequence-only
    /// batch APIs remain available. ID lookup is disabled because
    /// there are no IDs to index. This is useful for training
    /// corpora whose sample order is managed outside SFASTA.
    pub fn without_identifiers(&mut self) -> &mut Self
    {
        self.identifiers = false;
        self.index = false;
        self
    }

    /// Store identifiers and header suffixes (the default).
    pub fn with_identifiers(&mut self) -> &mut Self
    {
        self.identifiers = true;
        self
    }

    /// Store sequence bytes without a packing transform. The configured
    /// sequence codec still compresses those bytes.
    pub fn with_raw_sequences(&mut self) -> &mut Self
    {
        self.raw_sequences = true;
        self
    }

    /// Use the experimental previous-two rANS codec for FASTQ
    /// qualities.
    pub fn with_experimental_order2_quality(&mut self) -> &mut Self
    {
        self.experimental_order2_quality = true;
        self
    }

    /// Set the number of threads to use
    pub fn with_threads(&mut self, threads: usize) -> &mut Self
    {
        assert!(
            (1..u16::MAX as usize).contains(&threads),
            "Thread count must be between 1 and u16::MAX - 1"
        );
        self.threads = threads;
        self
    }

    pub fn threads(&self) -> usize
    {
        self.threads
    }

    /// Set the block size for the sequence blocks
    pub fn with_block_size(&mut self, block_size: usize) -> &mut Self
    {
        assert!(
            block_size <= (u32::MAX as usize - 1) / 1024,
            "Block size must be less than u32::MAX (~4Gb)"
        );

        self.compression_profile.block_size = block_size as u32;
        // The current format stores records in independently compressed
        // groups. Keep the long-standing block-size control meaningful by
        // applying the same KiB target to those groups.
        self.compression_profile.record_groups.group_target_bytes =
            block_size * 1024;
        self
    }

    /// Set the compression type
    pub fn with_compression(
        &mut self,
        ct: CompressionType,
        level: i8,
    ) -> &mut Self
    {
        log::info!("Setting compression to {:?} at level {}", ct, level);
        log::info!("Custom compression profiles often perform better...");
        let record_groups = self.compression_profile.record_groups.clone();
        self.compression_profile = CompressionProfile::set_global(ct, level);
        self.compression_profile.record_groups = record_groups.with_all_codecs(
            CompressionConfig::new()
                .with_compression_type(ct)
                .with_compression_level(level),
        );
        self.compression_profile_kind = CompressionProfileKind::Custom;
        self
    }

    /// Set the compression profile
    pub fn with_compression_profile(
        &mut self,
        profile: CompressionProfile,
    ) -> &mut Self
    {
        self.compression_profile = profile;
        self.compression_profile_kind = self.compression_profile.kind();
        self
    }

    pub fn with_record_group_preset(
        &mut self,
        preset: RecordGroupPreset,
    ) -> &mut Self
    {
        self.compression_profile.record_groups =
            RecordGroupCompressionProfile::from_preset(preset);
        self
    }

    /// Set the max number of ID index records to keep in memory
    /// before spilling sorted chunks to disk.
    pub fn with_id_index_chunk_records(
        &mut self,
        max_records: usize,
    ) -> &mut Self
    {
        assert!(
            max_records > 0,
            "id_index_chunk_records must be greater than 0"
        );
        self.id_index_chunk_records_was_set = true;
        self.id_index_chunk_records = max_records;
        self
    }

    pub fn with_fixed_layout_min_run_len(
        &mut self,
        min_records: usize,
    ) -> &mut Self
    {
        self.fixed_layout_min_run_len = min_records;
        self
    }

    pub fn with_seqloc_page_geometry(
        &mut self,
        page_target_records: usize,
        restart_interval: usize,
    ) -> &mut Self
    {
        self.compression_profile.seqloc_page_target_records =
            page_target_records.max(1);
        self.compression_profile.seqloc_restart_interval =
            restart_interval.max(1);
        self
    }

    pub fn with_ordinal_id_page_geometry(
        &mut self,
        page_target_records: usize,
        restart_interval: usize,
    ) -> &mut Self
    {
        self.compression_profile.ordinal_id_page_target_records =
            page_target_records.max(1);
        self.compression_profile.ordinal_id_restart_interval =
            restart_interval.max(1);
        self
    }

    pub fn seqloc_page_geometry(&self) -> (usize, usize)
    {
        (
            self.compression_profile.seqloc_page_target_records,
            self.compression_profile.seqloc_restart_interval,
        )
    }

    pub fn ordinal_id_page_geometry(&self) -> (usize, usize)
    {
        (
            self.compression_profile.ordinal_id_page_target_records,
            self.compression_profile.ordinal_id_restart_interval,
        )
    }

    pub fn with_id_index_geometry(
        &mut self,
        order: usize,
        branch_factor: usize,
        front_coded_restart: usize,
    ) -> &mut Self
    {
        self.compression_profile.id_index.order = order.max(1);
        self.compression_profile.id_index.branch_factor = branch_factor.max(2);
        self.compression_profile.id_index.front_coded_restart =
            front_coded_restart.max(1);
        self
    }

    pub fn id_index_geometry(&self) -> (usize, usize, usize)
    {
        (
            self.compression_profile.id_index.order,
            self.compression_profile.id_index.branch_factor,
            self.compression_profile.id_index.front_coded_restart,
        )
    }

    pub fn with_paged_store_geometry(
        &mut self,
        geometry: PagedStoreGeometry,
    ) -> &mut Self
    {
        let (seqloc_page_target_records, seqloc_restart_interval) =
            geometry.seqloc_geometry();
        let (ordinal_id_page_target_records, ordinal_id_restart_interval) =
            geometry.ordinal_id_geometry();
        self.with_seqloc_page_geometry(
            seqloc_page_target_records,
            seqloc_restart_interval,
        );
        self.with_ordinal_id_page_geometry(
            ordinal_id_page_target_records,
            ordinal_id_restart_interval,
        );
        self
    }

    /// Configure the parse reader buffer size in bytes.
    pub fn with_parse_reader_buffer_bytes(
        &mut self,
        parse_reader_buffer_bytes: usize,
    ) -> &mut Self
    {
        assert!(
            parse_reader_buffer_bytes > 0,
            "parse_reader_buffer_bytes must be greater than 0"
        );
        self.parse_reader_buffer_bytes = parse_reader_buffer_bytes;
        self
    }

    pub fn maybe_apply_small_file_heuristics(&mut self, input_bytes: u64)
    {
        if self.id_index_chunk_records_was_set {
            return;
        }

        if input_bytes <= SMALL_FILE_THRESHOLD_BYTES {
            self.id_index_chunk_records = SMALL_FILE_ID_INDEX_CHUNK_RECORDS;
        }
    }

    /// Set the metadata for the SFASTA file
    pub fn with_metadata(&mut self, metadata: Metadata) -> &mut Self
    {
        self.metadata = Some(metadata);
        self
    }

    /// Write the headers for the SFASTA file, and return the location
    /// of the headers (so they can be updated at the end)
    fn write_headers<W>(
        &self,
        mut out_fh: &mut W,
        sfasta: &Sfasta,
    ) -> io::Result<u64>
    where
        W: Write + Seek,
    {
        let loc = out_fh.stream_position()?;

        out_fh.write_all("sfasta".as_bytes())?;

        // Write the directory, parameters, and metadata structs out...

        // Write the version
        write_u64_le(&mut out_fh, sfasta.version)?;
        write_profile_id(&mut out_fh, self.compression_profile_kind)?;

        let dir: DirectoryOnDisk = sfasta.directory.clone().into();
        write_directory_on_disk(&mut out_fh, &dir)?;

        // Write the parameters
        write_parameters(&mut out_fh, sfasta.parameters.as_ref().unwrap())?;

        // Write the metadata
        write_metadata(&mut out_fh, sfasta.metadata.as_ref().unwrap())?;
        // Current record-group sections serialize their complete lane codec
        // configuration, transforms, and dictionaries in the section header.
        // Repeating the full conversion profile here only adds fixed overhead
        // (especially noticeable for tiny inputs); retain the versioned table
        // marker with zero entries for a stable top-level header layout.
        crate::formats::sfasta::write_profile_table(&mut out_fh, &[])?;

        Ok(loc)
    }

    /// Main conversion function for FASTA/Q files
    pub fn convert<'convert, W, R>(
        self,
        in_buf: &mut R,
        out_fh: Box<W>,
    ) -> Box<W>
    where
        W: WriteAndSeek + 'static + Send + Sync,
        R: Read + Send + 'convert,
    {
        self.try_convert(in_buf, out_fh)
            .expect("Unable to convert FASTA/Q input")
    }

    /// Fallible conversion entry point for FASTA/Q files.
    ///
    /// Unlike [`Converter::convert`], this method reports parser,
    /// compression, seek, and write failures to the caller.
    /// Applications using transactional output should prefer this
    /// method so failed work can be discarded instead of
    /// publishing partial data.
    pub fn try_convert<'convert, W, R>(
        self,
        in_buf: &mut R,
        out_fh: Box<W>,
    ) -> io::Result<Box<W>>
    where
        W: WriteAndSeek + 'static + Send + Sync,
        R: Read + Send + 'convert,
    {
        self.try_convert_inner(in_buf, out_fh, None)
    }

    /// Train an experimental previous-two rANS quality model on a
    /// bounded sample from the entire input, then rewind and
    /// convert in source order.
    pub fn try_convert_with_representative_quality<'convert, W, R>(
        self,
        in_buf: &mut R,
        out_fh: Box<W>,
    ) -> io::Result<Box<W>>
    where
        W: WriteAndSeek + 'static + Send + Sync,
        R: Read + Seek + Send + 'convert,
    {
        let position = in_buf.stream_position()?;
        let start = Instant::now();
        let model = order2::Model::train_representative(&mut *in_buf);
        in_buf.seek(SeekFrom::Start(position))?;
        let model = model?;
        log::info!(
            "Trained representative previous-two rANS quality model in {:.3} s",
            start.elapsed().as_secs_f64()
        );
        self.try_convert_inner(in_buf, out_fh, Some(model))
    }

    fn try_convert_inner<'convert, W, R>(
        mut self,
        in_buf: &mut R,
        mut out_fh: Box<W>,
        representative_model: Option<order2::Model>,
    ) -> io::Result<Box<W>>
    where
        W: WriteAndSeek + 'static + Send + Sync,
        R: Read + Send + 'convert,
    {
        if self.raw_sequences {
            self.compression_profile
                .data
                .sequence
                .pre_compression_transform = CompressionTransform::None;
            self.compression_profile
                .record_groups
                .sequences
                .pre_compression_transform = CompressionTransform::None;
            self.compression_profile_kind = self.compression_profile.kind();
        }
        let order2_quality = representative_model.is_some()
            || self.experimental_order2_quality
            || self
                .compression_profile
                .record_groups
                .qualities
                .compression_type
                == CompressionType::RansOrder2;
        if order2_quality {
            self.compression_profile_kind = CompressionProfileKind::Custom;
        }
        let mut sfasta = Sfasta::default()
            .conversion()
            .block_size(self.compression_profile.block_size);

        // Store masks as series of 0s and 1s... Vec<bool>
        // Compression seems to take care of the size. bitvec! and vec! seem
        // to have similar performance and on-disk storage
        // requirements

        sfasta.parameters.as_mut().unwrap().block_size =
            self.compression_profile.block_size;

        // Set dummy values for the directory
        sfasta.directory.dummy();

        if sfasta.metadata.is_none() {
            sfasta.metadata = Some(Metadata::default());
        }

        // Write the metadata
        if self.metadata.is_some() {
            sfasta.metadata = self.metadata.clone();
        }

        // epoch time is fine...
        let epoch_time =
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|reason| {
                    io::Error::other(format!(
                        "system clock is before the UNIX epoch: {reason}"
                    ))
                })?;

        sfasta.metadata.as_mut().unwrap().date_created = epoch_time.as_secs();

        // Store the location of the directory so we can update it later...
        // It's right after the SFASTA and version identifier...
        let directory_location = self.write_headers(&mut out_fh, &sfasta)?;

        log::info!(
            "Writing record groups start... {}",
            out_fh.stream_position()?
        );

        let parse_buffer =
            BufReader::with_capacity(self.parse_reader_buffer_bytes, in_buf);
        let mut reader =
            parse_fastx_reader(parse_buffer).map_err(|reason| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unable to parse FASTA/Q input: {reason}"),
                )
            })?;
        let mut buffered_records = Vec::new();
        let mut sequence_sample = SequenceTransformSample::default();

        while !sequence_sample.should_stop() {
            let Some(next) = reader.next() else {
                break;
            };
            match next {
                Ok(record) => {
                    let seq = record.seq();
                    let (seqid, header) = if self.identifiers {
                        let mut id = record.id().splitn(2, |x| *x == b' ');
                        (
                            id.next().unwrap_or_default().to_vec(),
                            id.next().map(|x| x.to_vec()),
                        )
                    } else {
                        (Vec::new(), None)
                    };
                    let qualities = record.qual().map(|x| x.to_vec());
                    sequence_sample.observe(&seq);
                    buffered_records.push(RecordGroupRecord {
                        id: seqid,
                        header,
                        sequence: seq.to_vec(),
                        qualities,
                    });
                }
                Err(reason) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unable to parse FASTA/Q record: {reason}"),
                    ));
                }
            }
        }

        let transform = if self.raw_sequences {
            CompressionTransform::None
        } else {
            choose_record_group_sequence_transform(
                &self.compression_profile,
                sequence_sample,
            )
        };
        log::info!(
            "Record-group sequence transform {:?} after sampling {} records / {} bases",
            transform,
            sequence_sample.records,
            sequence_sample.total_bases,
        );
        let sequence_dictionary = if self.dict
            && self
                .compression_profile
                .record_groups
                .sequences
                .compression_type
                == CompressionType::ZSTD
        {
            train_record_group_sequence_dictionary(
                &buffered_records,
                usize::try_from(self.dict_samples).unwrap_or(usize::MAX),
                self.dict_size as usize,
                transform,
            )
        } else {
            if self.dict {
                log::warn!(
                    "Ignoring --dict because record-group sequence codec {:?} does not support Zstd dictionaries",
                    self.compression_profile
                        .record_groups
                        .sequences
                        .compression_type,
                );
            }
            None
        };
        let mut record_groups = RecordGroupWriter::with_profile(
            self.compression_profile.record_groups.clone(),
            transform,
        )
        .with_hash_index(self.index);
        if sequence_dictionary.is_some() {
            record_groups =
                record_groups.with_sequence_dictionary(sequence_dictionary);
        }
        if let Some(model) = representative_model {
            record_groups =
                record_groups.with_experimental_order2_model(model)?;
        } else if order2_quality {
            record_groups = record_groups
                .with_experimental_order2_qualities(&buffered_records)?;
        }
        let mut record_group_pipeline = RecordGroupConversionPipeline::new(
            self.threads,
            self.compression_profile.record_groups.group_target_bytes,
            record_groups.encoder(),
        );
        for record in buffered_records {
            record_group_pipeline.push(
                &mut record_groups,
                &mut out_fh,
                record,
            )?;
        }
        while let Some(next) = reader.next() {
            match next {
                Ok(record) => {
                    let seq = record.seq();
                    let (seqid, header) = if self.identifiers {
                        let mut id = record.id().splitn(2, |x| *x == b' ');
                        (
                            id.next().unwrap_or_default().to_vec(),
                            id.next().map(|x| x.to_vec()),
                        )
                    } else {
                        (Vec::new(), None)
                    };
                    let qualities = record.qual().map(|x| x.to_vec());
                    record_group_pipeline.push(
                        &mut record_groups,
                        &mut out_fh,
                        RecordGroupRecord {
                            id: seqid,
                            header,
                            sequence: seq.to_vec(),
                            qualities,
                        },
                    )?;
                }
                Err(reason) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unable to parse FASTA/Q record: {reason}"),
                    ));
                }
            }
        }
        let record_groups_location =
            record_group_pipeline.finish(record_groups, &mut out_fh)?;

        sfasta.directory.sequences_loc =
            NonZeroU64::new(record_groups_location);

        // Go to the beginning, and write the location of the index

        out_fh.seek(SeekFrom::Start(directory_location))?;

        // Here we re-write the directory information at the start of the
        // file, allowing for easy jumps to important areas while
        // keeping everything in a single file

        self.write_headers(&mut out_fh, &sfasta)?;

        out_fh.flush()?;
        Ok(out_fh)
    }

    /// Process buffer that outputs Seq objects
    pub(crate) fn process<'convert, W, R>(
        &mut self,
        in_buf: &mut R,
        out_fh: Arc<Mutex<Box<W>>>,
        block_size: u32,
    ) -> ProcessOutput
    where
        W: WriteAndSeek + 'convert + Send + Sync + 'static,
        R: Read + Send + 'convert,
    {
        let threads = self.threads;
        let archive_like = matches!(
            self.compression_profile_kind,
            CompressionProfileKind::Archive
                | CompressionProfileKind::ArchiveXz
                | CompressionProfileKind::ArchiveDna
        ) || self.compression_profile.block_size >= 8 * 1024;
        let compression_threads = if archive_like {
            threads.clamp(1, 2)
        } else {
            threads.clamp(1, 4)
        };
        let output_queue_depth = if archive_like {
            compression_threads * 2
        } else {
            compression_threads * 4
        };
        let compression_queue_depth = if archive_like {
            compression_threads
        } else {
            compression_threads * 2
        };

        let output_buffer = Arc::clone(&out_fh);

        // Start the output I/O...
        let mut output_worker = crate::io::worker::Worker::new(output_buffer)
            .with_buffer_size(output_queue_depth);

        debug_assert!(output_worker.buffer_size() > 0, "Buffer size is 0");
        debug_assert!(output_worker.buffer_size() == output_queue_depth);

        output_worker.start();
        let output_queue = output_worker.get_queue();

        // Start the compression workers
        let mut compression_workers = CompressionWorker::new()
            .with_buffer_size(compression_queue_depth)
            .with_threads(compression_threads as u16)
            .with_output_queue(Arc::clone(&output_queue));

        compression_workers.start();
        let compression_workers = Arc::new(compression_workers);

        // Some defaults
        let headers_location;
        let masking_location;
        let sequences_location;
        let scores_location;

        let mut ids_to_locs =
            IdIndexBuildInputWriter::new(self.id_index_chunk_records)
                .expect("Unable to create id index spill writer");

        let mut reader = parse_fastx_reader(std::io::BufReader::with_capacity(
            self.parse_reader_buffer_bytes,
            in_buf,
        ))
        .unwrap();

        let mut buffered_records = Vec::<BufferedInputRecord>::new();
        let mut store_codec_samples = StoreCodecSamples::default();
        let auto_sequence_profile = matches!(
            self.compression_profile_kind,
            CompressionProfileKind::Default
                | CompressionProfileKind::Archive
                | CompressionProfileKind::ArchiveDna
        );
        let sequence_transform_was_explicit = self
            .compression_profile
            .data
            .sequence
            .pre_compression_transform
            != CompressionTransform::None;
        if auto_sequence_profile {
            let mut sample = SequenceTransformSample::default();
            while !sample.should_stop() {
                let Some(record) = reader.next() else {
                    break;
                };
                let record = record.expect("Unable to read FASTA/Q record");
                let mut id = record.id().splitn(2, |x| *x == b' ');
                let seqid = id.next().unwrap().to_vec();
                let header = id.next().map(|x| x.to_vec());
                let sequence = record.seq().to_vec();
                let qualities = record.qual().map(|q| q.to_vec());
                sample.observe(&sequence);
                let buffered = BufferedInputRecord {
                    seqid,
                    header,
                    sequence,
                    qualities,
                };
                store_codec_samples.observe_record(&buffered);
                buffered_records.push(buffered);
            }

            if !sequence_transform_was_explicit {
                let transform = choose_auto_sequence_transform(sample);
                if transform
                    != self
                        .compression_profile
                        .data
                        .sequence
                        .pre_compression_transform
                {
                    self.compression_profile
                        .data
                        .sequence
                        .pre_compression_transform = transform;
                    self.compression_profile_kind =
                        match self.compression_profile_kind {
                            CompressionProfileKind::Default
                                if transform
                                    == CompressionTransform::Pack2BitMasked =>
                            {
                                CompressionProfileKind::DefaultDna
                            }
                            CompressionProfileKind::Archive
                                if transform
                                    == CompressionTransform::Pack2BitMasked =>
                            {
                                CompressionProfileKind::ArchiveDna
                            }
                            _ => CompressionProfileKind::Custom,
                        };
                }
                log::info!(
                    "Auto-selected sequence transform {:?} after sampling {} records / {} bases (canonical={} ambiguous={} other={} masked_escapes={})",
                    transform,
                    sample.records,
                    sample.total_bases,
                    sample.canonical_bases,
                    sample.ambiguous_bases,
                    sample.other_bases,
                    sample.masked_escape_bases,
                );
            }
        }

        if matches!(
            self.compression_profile_kind,
            CompressionProfileKind::Archive
                | CompressionProfileKind::ArchiveDna
        ) {
            let chosen_ids = choose_smaller_store_codec(
                &store_codec_samples.ids,
                &self.compression_profile.data.ids,
                &[CompressionType::XZ],
                0.04,
            );
            if chosen_ids != self.compression_profile.data.ids {
                log::info!(
                    "Auto-selected ids codec {:?} level {} from sample {} bytes",
                    chosen_ids.compression_type,
                    chosen_ids.compression_level,
                    store_codec_samples.ids.len(),
                );
                self.compression_profile.data.ids = chosen_ids;
            }

            let chosen_headers = choose_smaller_store_codec(
                &store_codec_samples.headers,
                &self.compression_profile.data.headers,
                &[CompressionType::XZ],
                0.04,
            );
            if chosen_headers != self.compression_profile.data.headers {
                log::info!(
                    "Auto-selected headers codec {:?} level {} from sample {} bytes",
                    chosen_headers.compression_type,
                    chosen_headers.compression_level,
                    store_codec_samples.headers.len(),
                );
                self.compression_profile.data.headers = chosen_headers;
            }

            let chosen_masking = choose_smaller_store_codec(
                &store_codec_samples.masking,
                &self.compression_profile.data.masking,
                &[CompressionType::XZ],
                0.10,
            );
            if chosen_masking != self.compression_profile.data.masking {
                log::info!(
                    "Auto-selected masking codec {:?} level {} from sample {} bytes",
                    chosen_masking.compression_type,
                    chosen_masking.compression_level,
                    store_codec_samples.masking.len(),
                );
                self.compression_profile.data.masking = chosen_masking;
            }
        }

        // NOTE: multithread this part -- maybe, now with compression logic
        // into a threadpool maybe not... Idea: split into queue's for
        // headers, IDs, sequence, etc.... Thread that handles the
        // heavy lifting of the incoming Seq structs
        // NOTE: set compression handling in this section.
        // And batch this part...

        let compression_workers_thread = Arc::clone(&compression_workers);

        let mut seqlocs = SeqLocsStoreBuilder::default();
        seqlocs = seqlocs
            .with_compression(self.compression_profile.seqlocs.clone())
            .with_page_target_records(
                self.compression_profile.seqloc_page_target_records,
            )
            .with_restart_interval(
                self.compression_profile.seqloc_restart_interval,
            );

        // NOTE: lots of clones below...

        let mut headers = StringBlockStoreBuilder::default()
            .with_block_size(block_size as usize)
            .without_record_index()
            .with_compression(self.compression_profile.data.headers.clone())
            .with_tree_compression(
                self.compression_profile.index.headers.clone(),
            )
            .with_compression_worker(Arc::clone(&compression_workers_thread));

        let mut ids = OrdinalIdStoreBuilder::default()
            .with_compression(self.compression_profile.data.ids.clone())
            .with_page_target_records(
                self.compression_profile.ordinal_id_page_target_records,
            )
            .with_restart_interval(
                self.compression_profile.ordinal_id_restart_interval,
            );

        let mut masking = MaskingStoreBuilder::default()
            .with_compression_worker(Arc::clone(&compression_workers_thread))
            .with_compression(self.compression_profile.data.masking.clone())
            .with_tree_compression(
                self.compression_profile.index.masking.clone(),
            )
            .with_block_size(block_size as usize);

        let mut sequences = BytesBlockStoreBuilder::default()
            .with_block_size(block_size as usize)
            .with_compression(self.compression_profile.data.sequence.clone())
            .with_compression_worker(Arc::clone(&compression_workers_thread));

        log::info!("Block Size: {}", block_size);

        let mut scores = BytesBlockStoreBuilder::default()
            .with_block_size(block_size as usize)
            .with_compression(self.compression_profile.data.quality.clone())
            .with_tree_compression(
                self.compression_profile.index.quality.clone(),
            )
            .with_compression_worker(Arc::clone(&compression_workers_thread));

        if self.dict {
            headers = headers
                .with_dict()
                .with_dict_samples(self.dict_samples)
                .with_dict_size(self.dict_size);
            masking = masking
                .with_dict()
                .with_dict_samples(self.dict_samples)
                .with_dict_size(self.dict_size);
            sequences = sequences
                .with_dict()
                .with_dict_samples(self.dict_samples)
                .with_dict_size(self.dict_size);
            scores = scores
                .with_dict()
                .with_dict_samples(self.dict_samples)
                .with_dict_size(self.dict_size);
        }

        let mut pending_fixed_run: Option<PendingFixedLayoutRun> = None;
        let mut fixed_layout_stats = FixedLayoutConversionStats::default();
        let flush_pending_run =
            |pending: &mut Option<PendingFixedLayoutRun>,
             seqlocs: &mut SeqLocsStoreBuilder,
             ids_to_locs: &mut IdIndexBuildInputWriter,
             fixed_layout_stats: &mut FixedLayoutConversionStats| {
                let Some(mut run) = pending.take() else {
                    return;
                };

                if self.fixed_layout_min_run_len > 0
                    && run.records.len() >= self.fixed_layout_min_run_len
                {
                    fixed_layout_stats.run_count =
                        fixed_layout_stats.run_count.saturating_add(1);
                    fixed_layout_stats.records_covered = fixed_layout_stats
                        .records_covered
                        .saturating_add(run.records.len());
                    if fixed_layout_stats.run_count == 1 {
                        fixed_layout_stats.table_bytes =
                            FIXED_LAYOUT_HEADER_BYTES_U64;
                    }
                    fixed_layout_stats.table_bytes = fixed_layout_stats
                        .table_bytes
                        .saturating_add(FIXED_LAYOUT_ENTRY_BYTES_U64);
                    fixed_layout_stats.ref_bytes =
                        fixed_layout_stats.ref_bytes.saturating_add(
                            u64::try_from(run.records.len()).unwrap()
                                * FIXED_LAYOUT_REF_BYTES_U64,
                        );
                    for record_index in
                        0..u32::try_from(run.records.len()).unwrap()
                    {
                        let seq_offset =
                            run.sequence_base_offset.saturating_add(
                                u64::from(record_index)
                                    * u64::from(run.sequence_len),
                            );
                        let score_offset =
                            run.scores_base_offset.saturating_add(
                                u64::from(record_index)
                                    * u64::from(run.scores_len),
                            );
                        fixed_layout_stats.avoided_loc_bytes =
                            fixed_layout_stats
                                .avoided_loc_bytes
                                .saturating_add(
                                    (count_loc_spans(
                                        seq_offset,
                                        run.sequence_len,
                                        block_size,
                                    ) + count_loc_spans(
                                        score_offset,
                                        run.scores_len,
                                        block_size,
                                    )) * LOC_BYTES_U64,
                                );
                    }

                    let layout_id =
                        seqlocs.add_fixed_layout(FixedRecordLayout {
                            sequence_len: run.sequence_len,
                            scores_len: run.scores_len,
                            sequence_base_offset: run.sequence_base_offset,
                            scores_base_offset: run.scores_base_offset,
                            record_count: u32::try_from(run.records.len())
                                .expect("Too many records in fixed layout run"),
                        });

                    for (record_index, mut record) in
                        run.records.drain(..).enumerate()
                    {
                        record.seqloc.set_fixed_layout(
                            layout_id,
                            u32::try_from(record_index)
                                .expect("fixed layout record index overflow"),
                            run.sequence_base_offset,
                            run.sequence_len,
                            run.scores_base_offset,
                            run.scores_len,
                        );
                        let loc = seqlocs.add_to_index(record.seqloc);
                        ids_to_locs
                            .push(record.seqid, loc)
                            .expect("Unable to buffer id index pair");
                    }
                } else {
                    for record in run.records.drain(..) {
                        let loc = seqlocs.add_to_index(record.seqloc);
                        ids_to_locs
                            .push(record.seqid, loc)
                            .expect("Unable to buffer id index pair");
                    }
                }
            };

        let mut process_record =
            |seqid: &[u8],
             seqheader: Option<&[u8]>,
             seq: &[u8],
             quals: Option<&[u8]>| {
                let score_locs = if let Some(quals) = quals {
                    let loc = scores.add_bytes(quals);
                    loc.unwrap()
                } else {
                    vec![]
                };

                let masking_locs = masking.add_bytes(seq);

                let loc = sequences.add_ascii_uppercase_bytes(seq);
                let sequence_locs = loc.unwrap();

                ids.add_bytes(seqid);

                let headers_loc = if let Some(x) = seqheader {
                    headers.add_bytes(x)
                } else {
                    vec![]
                };

                let mut seqloc = SeqLoc::new();
                seqloc.add_locs(
                    &[],
                    &sequence_locs,
                    &masking_locs,
                    &score_locs,
                    &headers_loc,
                    &[],
                    &[],
                );
                let sequence_len =
                    u32::try_from(seq.len()).expect("sequence too long");
                let scores_len = quals
                    .map(|q| u32::try_from(q.len()).expect("score too long"))
                    .unwrap_or(0);
                let sequence_base_offset =
                    logical_offset_from_locs(&sequence_locs, block_size);
                let scores_base_offset =
                    logical_offset_from_locs(&score_locs, block_size);

                let record = PendingFixedLayoutRecord {
                    seqid: seqid.to_vec(),
                    seqloc,
                };

                match pending_fixed_run.as_mut() {
                    Some(run)
                        if run.sequence_len == sequence_len
                            && run.scores_len == scores_len
                            && run.sequence_base_offset
                                + (u64::try_from(run.records.len())
                                    .unwrap()
                                    * u64::from(run.sequence_len))
                                == sequence_base_offset
                            && (run.scores_len == 0
                                || run.scores_base_offset
                                    + (u64::try_from(run.records.len())
                                        .unwrap()
                                        * u64::from(run.scores_len))
                                    == scores_base_offset) =>
                    {
                        run.records.push(record);
                    }
                    Some(_) => {
                        flush_pending_run(
                            &mut pending_fixed_run,
                            &mut seqlocs,
                            &mut ids_to_locs,
                            &mut fixed_layout_stats,
                        );
                        pending_fixed_run = Some(PendingFixedLayoutRun {
                            sequence_len,
                            scores_len,
                            sequence_base_offset,
                            scores_base_offset,
                            records: vec![record],
                        });
                    }
                    None => {
                        pending_fixed_run = Some(PendingFixedLayoutRun {
                            sequence_len,
                            scores_len,
                            sequence_base_offset,
                            scores_base_offset,
                            records: vec![record],
                        });
                    }
                }
            };

        for record in buffered_records {
            process_record(
                &record.seqid,
                record.header.as_deref(),
                &record.sequence,
                record.qualities.as_deref(),
            );
        }

        while let Some(x) = reader.next() {
            match x {
                Ok(x) => {
                    let seq = x.seq();
                    let mut id = x.id().splitn(2, |x| *x == b' ');
                    let seqid = id.next().unwrap();
                    let seqheader = id.next();
                    let quals = x.qual();
                    process_record(seqid, seqheader, &seq, quals);
                }
                Err(x) => {
                    log::error!("Error parsing sequence: {:?}", x);
                }
            }
        }

        flush_pending_run(
            &mut pending_fixed_run,
            &mut seqlocs,
            &mut ids_to_locs,
            &mut fixed_layout_stats,
        );

        log::info!("Finished reading sequences");
        if fixed_layout_stats.run_count > 0 {
            log::debug!(
                "Fixed-layout SeqLoc compaction: runs={} covered_records={} table_bytes={} ref_bytes={} avoided_loc_bytes={} min_run={}",
                fixed_layout_stats.run_count,
                fixed_layout_stats.records_covered,
                fixed_layout_stats.table_bytes,
                fixed_layout_stats.ref_bytes,
                fixed_layout_stats.avoided_loc_bytes,
                self.fixed_layout_min_run_len,
            );
        } else {
            log::debug!(
                "Fixed-layout SeqLoc compaction: disabled_or_unused min_run={}",
                self.fixed_layout_min_run_len
            );
        }

        // let mut headers = headers.join().unwrap();
        // let mut ids = ids.join().unwrap();
        // let mut masking = masking.join().unwrap();
        // let mut sequences = sequences.join().unwrap();
        // let mut scores = scores.join().unwrap();

        // Wait for all the workers to finish...
        headers.finalize();
        masking
            .finalize()
            .expect("Unable to finalize masking store");
        sequences
            .finalize()
            .expect("Unable to finalize sequences store");
        scores.finalize().expect("Unable to finalize scores store");

        let backoff = Backoff::new();
        while !compression_workers.is_empty() || !output_worker.is_empty() {
            backoff.snooze();
            if backoff.is_completed() {
                std::thread::sleep(std::time::Duration::from_millis(20));
                log::debug!(
                    "Compression Length: {} Output Worker Length: {}",
                    compression_workers.len(),
                    output_worker.len()
                );
                backoff.reset();
            }
        }

        output_worker.shutdown();
        drop(output_worker);

        let formatter = make_format(DECIMAL);
        let mut out_buffer = out_fh.lock().unwrap();

        let start = out_buffer.stream_position().unwrap();

        let mut headers = match headers.write_block_locations(&mut *out_buffer)
        {
            Ok(_) => Some(headers),
            Err(x) => match x {
                BlockStoreError::Empty => None,
                _ => panic!("Error writing headers: {:?}", x),
            },
        };

        let end = out_buffer.stream_position().unwrap();
        log::info!("Headers block index size: {}", formatter(end - start));

        let start = out_buffer.stream_position().unwrap();
        let ids_location = if ids.count() > 0 {
            Some(
                NonZeroU64::new(
                    ids.write_to_buffer(&mut *out_buffer)
                        .expect("Error writing ordinal ids"),
                )
                .expect("ordinal id location must be non-zero"),
            )
        } else {
            None
        };
        let end = out_buffer.stream_position().unwrap();
        log::info!("IDs store size: {}", formatter(end - start));

        let start = out_buffer.stream_position().unwrap();
        let mut masking = match masking.write_block_locations(&mut *out_buffer)
        {
            Ok(_) => Some(masking),
            Err(x) => match x {
                BlockStoreError::Empty => None,
                _ => panic!("Error writing masking: {:?}", x),
            },
        };
        let end = out_buffer.stream_position().unwrap();
        log::info!("Masking block index size: {}", formatter(end - start));

        let start = out_buffer.stream_position().unwrap();
        let mut sequences =
            match sequences.write_block_locations(&mut *out_buffer) {
                Ok(_) => Some(sequences),
                Err(x) => match x {
                    BlockStoreError::Empty => None,
                    _ => panic!("Error writing sequences: {:?}", x),
                },
            };
        let end = out_buffer.stream_position().unwrap();
        log::info!("Sequences block index size: {}", formatter(end - start));

        let start = out_buffer.stream_position().unwrap();
        let mut scores = match scores.write_block_locations(&mut *out_buffer) {
            Ok(_) => Some(scores),
            Err(x) => match x {
                BlockStoreError::Empty => None,
                _ => panic!("Error writing scores: {:?}", x),
            },
        };
        let end = out_buffer.stream_position().unwrap();
        log::info!("Scores block index size: {}", formatter(end - start));

        // Write the headers for each store...
        if let Some(x) = headers.as_mut() {
            headers_location =
                NonZeroU64::new(out_buffer.stream_position().unwrap());
            x.write_header_with_profile_id(
                headers_location.unwrap().get(),
                &mut *out_buffer,
                0,
            );
        } else {
            headers_location = None;
        }

        if let Some(x) = masking.as_mut() {
            masking_location =
                NonZeroU64::new(out_buffer.stream_position().unwrap());
            x.write_header_with_profile_id(
                masking_location.unwrap().get(),
                &mut *out_buffer,
                0,
            );
        } else {
            masking_location = None;
        }

        if let Some(x) = sequences.as_mut() {
            sequences_location =
                NonZeroU64::new(out_buffer.stream_position().unwrap());
            x.write_header_with_profile_id(
                sequences_location.unwrap().get(),
                &mut *out_buffer,
                Some(0),
            );
        } else {
            sequences_location = None;
        }

        if let Some(x) = scores.as_mut() {
            scores_location =
                NonZeroU64::new(out_buffer.stream_position().unwrap());
            x.write_header_with_profile_id(
                scores_location.unwrap().get(),
                &mut *out_buffer,
                Some(0),
            );
        } else {
            scores_location = None;
        }

        // let seqlocs = seqlocs.join().unwrap();

        out_buffer.flush().expect("Unable to flush output buffer");

        let ids_to_locs = ids_to_locs
            .finish()
            .expect("Unable to finalize id index spill state");

        (
            seqlocs,
            headers_location,
            ids_location,
            masking_location,
            sequences_location,
            scores_location,
            ids_to_locs,
        )
    }
}

#[cfg(test)]
mod tests
{
    use super::*;
    use std::{
        fs::File,
        io::{BufReader, Cursor, Read, Seek, SeekFrom},
    };

    fn init()
    {
        let _ = env_logger::builder().is_test(true).try_init();
    }

    #[test]
    pub fn test_id_index_write_input_sorted_spill()
    {
        init();
        let mut writer = IdIndexBuildInputWriter::new(2)
            .expect("Unable to create id index spill writer");

        writer
            .push(b"zeta".to_vec(), 3)
            .expect("Unable to push pair");
        writer
            .push(b"alpha".to_vec(), 1)
            .expect("Unable to push pair");
        writer
            .push(b"mid".to_vec(), 2)
            .expect("Unable to push pair");

        let ids = writer.finish().expect("Unable to finish writer");
        let mut output = Cursor::new(Vec::new());
        let compression = CompressionProfile::preset_default().id_index;
        let index_pos = ids
            .write_to_buffer(&mut output, &compression)
            .expect("Unable to write sorted id index");
        let mut cursor = output;
        let index = IdIndex::from_buffer(&mut cursor, index_pos)
            .expect("Unable to read id index");

        cursor
            .seek(SeekFrom::Start(index_pos))
            .expect("seek to index");
        let (meta, pages) =
            BPlusTreeMeta::decode_from_reader(&mut cursor, index_pos)
                .expect("decode meta");
        let _root = pages
            .iter()
            .find(|page| page.page_id == meta.root_page)
            .expect("root page");

        assert_eq!(index.len(), 3);
        assert_eq!(index.find_in_buffer(&mut cursor, "alpha"), Some(1));
        assert_eq!(index.find_in_buffer(&mut cursor, "mid"), Some(2));
        assert_eq!(index.find_in_buffer(&mut cursor, "zeta"), Some(3));
    }

    #[test]
    pub fn test_id_index_duplicates_and_missing_key()
    {
        let mut writer = IdIndexBuildInputWriter::new(2)
            .expect("Unable to create id index spill writer");

        writer
            .push(b"dup".to_vec(), 10)
            .expect("Unable to push pair");
        writer
            .push(b"dup".to_vec(), 20)
            .expect("Unable to push pair");
        writer
            .push(b"zzz".to_vec(), 30)
            .expect("Unable to push pair");

        let ids = writer.finish().expect("Unable to finalize id index");
        let mut output = Cursor::new(Vec::new());
        let compression = CompressionProfile::preset_default().id_index;
        let index_pos = ids
            .write_to_buffer(&mut output, &compression)
            .expect("Unable to write sorted id index");

        let mut cursor = output;
        let index = IdIndex::from_buffer(&mut cursor, index_pos)
            .expect("Unable to read id index");

        cursor
            .seek(SeekFrom::Start(index_pos))
            .expect("seek to index");
        assert_eq!(index.len(), 3);
        assert!(index.find_in_buffer(&mut cursor, "dup").is_some());
        assert_eq!(index.find_in_buffer(&mut cursor, "missing"), None);
    }

    #[test]
    pub fn test_convert_open_find_duplicate_and_missing_keys()
    {
        let mut in_buf = BufReader::new(Cursor::new(
            b">dup first\nACGT\n>dup second\nTTAA\n>other\nGG\n".to_vec(),
        ));

        let mut converter = Converter::default();
        converter.with_threads(1).with_index();

        let out_buf =
            converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
        let mut out_buf = out_buf;

        out_buf
            .seek(SeekFrom::Start(0))
            .expect("Unable to seek to start of output");

        let mut sfasta = SfastaParser::open_from_buffer(out_buf)
            .expect("Unable to open converted sfasta");
        sfasta.index_load().expect("Unable to load index");

        assert!(sfasta.lookup_ordinal("dup").unwrap().is_some());
        assert_eq!(sfasta.lookup_ordinal("missing").unwrap(), None);
    }

    #[test]
    fn try_convert_rejects_malformed_fastq()
    {
        let mut input = Cursor::new(
            b"@valid\nACGT\n+\nIIII\n@truncated\nACGT\n+\nII\n".to_vec(),
        );
        let mut converter = Converter::default();
        converter.with_threads(2);

        let error = converter
            .try_convert(&mut input, Box::new(Cursor::new(Vec::new())))
            .expect_err("malformed FASTQ must fail conversion");

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("parse FASTA/Q record"));
    }

    #[test]
    fn test_convert_preserves_full_header_suffix_after_first_space()
    {
        let mut in_buf = BufReader::new(Cursor::new(
            b">seq1 first second third\nACGT\n".to_vec(),
        ));

        let mut converter = Converter::default();
        converter.with_threads(1).with_index();

        let mut out_buf =
            converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
        out_buf
            .seek(SeekFrom::Start(0))
            .expect("Unable to seek converted sfasta");

        let mut sfasta = SfastaParser::open_from_buffer(out_buf)
            .expect("Unable to open converted sfasta");
        sfasta.index_load().expect("Unable to load index");

        let sequence = sfasta
            .get_sequence_by_id("seq1")
            .expect("lookup failed")
            .expect("missing sequence");

        assert_eq!(
            sequence.header.as_deref(),
            Some(&b"first second third"[..])
        );
    }

    #[test]
    fn ordinal_only_conversion_omits_identifiers_but_keeps_sequences()
    {
        let source = b">very-long-training-identifier-0001 descriptive metadata that is external\nACGTACGT\n>very-long-training-identifier-0002 more external metadata\nTTGGCCAA\n";

        let mut ordinary = Converter::default();
        ordinary.with_threads(1);
        let ordinary_bytes = ordinary
            .convert(
                &mut Cursor::new(source),
                Box::new(Cursor::new(Vec::new())),
            )
            .into_inner();

        let mut ordinal_only = Converter::default();
        ordinal_only.with_threads(1).without_identifiers();
        let encoded = ordinal_only
            .convert(
                &mut Cursor::new(source),
                Box::new(Cursor::new(Vec::new())),
            )
            .into_inner();
        assert!(encoded.len() < ordinary_bytes.len());

        let mut sfasta = SfastaParser::open_from_buffer(Cursor::new(encoded))
            .expect("open ordinal-only conversion");
        assert_eq!(sfasta.len(), 2);
        assert_eq!(
            sfasta
                .get_sequence_bytes_by_ordinals(&[0, 1])
                .expect("read sequences"),
            vec![Some(b"ACGTACGT".to_vec()), Some(b"TTGGCCAA".to_vec()),],
        );
        assert_eq!(sfasta.get_id_by_ordinal(0).unwrap(), "");
    }

    #[test]
    pub fn test_create_sfasta()
    {
        init();

        let out_buf = Box::new(Cursor::new(Vec::new()));

        println!("test_data/test_convert.fasta");
        let mut in_buf = std::io::BufReader::new(
            File::open("test_data/test_convert.fasta")
                .expect("Unable to open testing file"),
        );

        let mut converter = Converter::default();
        converter.with_threads(6).with_block_size(8);

        assert!(converter.threads() == 6);

        let mut out_buf = converter.convert(&mut in_buf, out_buf);

        if let Err(x) = out_buf.seek(SeekFrom::Start(0)) {
            panic!("Unable to seek to start of file, {:#?}", x)
        };

        let mut sfasta_marker: [u8; 6] = [0; 6];
        out_buf
            .read_exact(&mut sfasta_marker)
            .expect("Unable to read SFASTA Marker");
        assert!(sfasta_marker == "sfasta".as_bytes());

        let version = {
            let mut bytes = [0u8; 8];
            out_buf
                .read_exact(&mut bytes)
                .expect("Unable to read SFASTA version");
            u64::from_le_bytes(bytes)
        };
        assert_eq!(version, 1);

        let _profile = {
            read_profile_id(&mut out_buf)
                .expect("Unable to read SFASTA profile id")
        };

        let _directory = read_directory_on_disk(&mut out_buf).unwrap();

        let parameters: Parameters = read_parameters(&mut out_buf).unwrap();
        println!("{:?}", parameters);
        assert!(parameters.block_size == 8);

        let _metadata: Metadata = read_metadata(&mut out_buf).unwrap();

        // NOTE: add more tests for conversion edge cases
    }

    #[test]
    fn test_fixed_layout_run_is_used_for_uniform_fastq_reads()
    {
        init();

        let mut fastq = Vec::new();
        for i in 0..40u32 {
            fastq.extend_from_slice(format!("@read{i}\n").as_bytes());
            fastq.extend_from_slice(b"ACGTACGTACGTACGT\n+\nFFFFFFFFFFFFFFFF\n");
        }

        let mut in_buf = BufReader::new(Cursor::new(fastq));
        let mut converter = Converter::default();
        converter.with_threads(1).with_block_size(8).with_index();

        let mut out_buf =
            converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
        out_buf
            .seek(SeekFrom::Start(0))
            .expect("Unable to seek converted sfasta");

        let mut sfasta = SfastaParser::open_from_buffer(out_buf)
            .expect("Unable to open converted sfasta");
        sfasta.index_load().expect("Unable to load id index");

        let first = sfasta
            .get_sequence_by_index(0)
            .expect("Unable to load first record")
            .expect("Missing first record");
        assert_eq!(first.sequence.as_deref(), Some(&b"ACGTACGTACGTACGT"[..]));
        assert_eq!(first.scores.as_deref(), Some(&b"FFFFFFFFFFFFFFFF"[..]));

        let last = sfasta
            .get_sequence_by_id("read39")
            .expect("Unable to find final read")
            .expect("Missing final read");
        assert_eq!(last.sequence.as_deref(), Some(&b"ACGTACGTACGTACGT"[..]));
        assert_eq!(last.scores.as_deref(), Some(&b"FFFFFFFFFFFFFFFF"[..]));
    }

    #[test]
    fn test_fixed_layout_can_be_disabled()
    {
        init();

        let mut fastq = Vec::new();
        for i in 0..40u32 {
            fastq.extend_from_slice(format!("@read{i}\n").as_bytes());
            fastq.extend_from_slice(b"ACGTACGTACGTACGT\n+\nFFFFFFFFFFFFFFFF\n");
        }

        let mut in_buf = BufReader::new(Cursor::new(fastq));
        let mut converter = Converter::default();
        converter
            .with_threads(1)
            .with_block_size(8)
            .with_index()
            .with_fixed_layout_min_run_len(0);

        let mut out_buf =
            converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
        out_buf
            .seek(SeekFrom::Start(0))
            .expect("Unable to seek converted sfasta");

        let mut sfasta = SfastaParser::open_from_buffer(out_buf)
            .expect("Unable to open converted sfasta");
        sfasta.index_load().expect("Unable to load id index");

        let first = sfasta
            .get_sequence_by_index(0)
            .expect("Unable to load first record")
            .expect("Missing first record");
        assert_eq!(first.sequence.as_deref(), Some(&b"ACGTACGTACGTACGT"[..]));
        assert_eq!(first.scores.as_deref(), Some(&b"FFFFFFFFFFFFFFFF"[..]));
    }

    #[test]
    fn test_auto_sequence_transform_prefers_masked_2bit_for_dna()
    {
        let mut sample = SequenceTransformSample::default();
        sample.observe(b"ACGTNACGTACGTACGTACGTACGT");
        sample.observe(b"TTTTCCCCAAAAGGGGAAAACCCC");
        assert_eq!(
            choose_auto_sequence_transform(sample),
            CompressionTransform::Pack2BitMasked
        );
    }

    #[test]
    fn test_auto_sequence_transform_uses_rna_masked_packing()
    {
        let mut sample = SequenceTransformSample::default();
        sample.observe(b"AUGCUUUGCAUUGC");
        sample.observe(b"AAUUNNAUGCUU");
        assert_eq!(
            choose_auto_sequence_transform(sample),
            CompressionTransform::Pack2BitMaskedRna
        );

        let mut sparse_n = SequenceTransformSample::default();
        sparse_n.observe(b"AUGCAUGCAUGCAUGCAUGCAUGCAUGCAUGCAUGCAUGCAUGCAUGCN");
        assert_eq!(
            choose_auto_sequence_transform(sparse_n),
            CompressionTransform::Pack2BitMaskedRna,
        );

        let mut mixed_dna_dominant = SequenceTransformSample::default();
        mixed_dna_dominant.observe(b"ACGTACGTACGTACGU");
        assert_eq!(
            choose_auto_sequence_transform(mixed_dna_dominant),
            CompressionTransform::Pack2BitMasked,
        );
    }

    #[test]
    fn auto_sequence_transform_avoids_dense_escape_streams()
    {
        let mut softmasked = SequenceTransformSample::default();
        softmasked.observe(b"acgtacgtacgtacgtacgtacgtacgtacgt");
        assert_eq!(
            choose_auto_sequence_transform(softmasked),
            CompressionTransform::None,
        );

        let mut sparsely_masked = SequenceTransformSample::default();
        sparsely_masked.observe(b"ACGTACGTACGTACGTACGTACGTACGTacgt");
        assert_eq!(
            choose_auto_sequence_transform(sparsely_masked),
            CompressionTransform::Pack2BitMasked,
        );
    }

    #[test]
    fn auto_sequence_transform_distinguishes_runs_from_scattered_edits()
    {
        let mut runs = b"ACGT".repeat(128);
        runs.extend_from_slice(&b"acgt".repeat(32));
        runs.extend_from_slice(&[b'N'; 32]);
        runs.push(b'R');
        let mut sample = SequenceTransformSample::default();
        sample.observe(&runs);
        assert_eq!(
            choose_auto_sequence_transform(sample),
            CompressionTransform::Pack2BitRuns,
        );

        let mut scattered = SequenceTransformSample::default();
        scattered.observe(&b"ACGTACGn".repeat(128));
        assert_eq!(
            choose_auto_sequence_transform(scattered),
            CompressionTransform::Pack2BitMasked,
        );
    }

    #[test]
    fn record_group_transform_honors_profile_overrides()
    {
        let mut profile = CompressionProfile::preset_default();
        profile.data.sequence.pre_compression_transform =
            CompressionTransform::Pack2BitMasked;
        let mut sample = SequenceTransformSample::default();
        sample.observe(b"MTEYKLVVVGAGGVGKSALTIQLIQ");
        assert_eq!(
            choose_record_group_sequence_transform(&profile, sample),
            CompressionTransform::Pack2BitMasked,
        );

        profile.record_groups.sequences.pre_compression_transform =
            CompressionTransform::Pack3Bit;
        assert_eq!(
            choose_record_group_sequence_transform(&profile, sample),
            CompressionTransform::Pack3Bit,
        );
    }

    #[test]
    fn auto_record_group_transform_preserves_rna_and_softmask()
    {
        let original = b"AUuGtAUuGtAUuGtAUuGtAUuGt";
        let mut fasta = b">rna\n".to_vec();
        fasta.extend_from_slice(original);
        fasta.push(b'\n');

        let mut input = BufReader::new(Cursor::new(fasta));
        let mut converter = Converter::default();
        converter.with_threads(1);
        let mut output = converter
            .convert(&mut input, Box::new(Cursor::new(Vec::<u8>::new())));
        output.seek(SeekFrom::Start(0)).expect("rewind output");

        let mut sfasta =
            SfastaParser::open_from_buffer(output).expect("open converted");
        let decoded = sfasta
            .get_sequence_bytes_by_ordinals(&[0])
            .expect("decode sequence");
        assert_eq!(decoded[0].as_deref(), Some(original.as_slice()));
    }

    #[test]
    fn runs_selected_from_prefix_preserve_later_mixed_records()
    {
        let mut fasta = Vec::new();
        let lowercase = b"acgt".repeat(32);
        for ordinal in 0..AUTO_SEQUENCE_TRANSFORM_SAMPLE_RECORDS {
            writeln!(fasta, ">dna{ordinal}").unwrap();
            fasta.extend_from_slice(&lowercase);
            fasta.push(b'\n');
        }
        let mixed = b"RyNuaUTc".repeat(20_000);
        fasta.extend_from_slice(b">late\n");
        fasta.extend_from_slice(&mixed);
        fasta.push(b'\n');

        let mut input = BufReader::new(Cursor::new(fasta));
        let mut converter = Converter::default();
        converter.with_threads(1).with_index();
        let mut output = converter
            .convert(&mut input, Box::new(Cursor::new(Vec::<u8>::new())));
        output.rewind().unwrap();
        let mut archive = SfastaParser::open_from_buffer(output).unwrap();
        let slices = archive
            .get_sequence_slices_by_ids(&[SequenceSliceRequest {
                id: "late",
                start: 65_530,
                end: 65_550,
            }])
            .unwrap();
        assert_eq!(slices[0].as_deref(), Some(&mixed[65_530..65_550]));
        let records = archive
            .get_sequence_bytes_by_ordinals(&[
                0,
                AUTO_SEQUENCE_TRANSFORM_SAMPLE_RECORDS as u32,
            ])
            .unwrap();
        assert_eq!(records[0].as_deref(), Some(lowercase.as_slice()));
        assert_eq!(records[1].as_deref(), Some(mixed.as_slice()));
    }

    fn encode_record_group_section(
        threads: usize,
        profile: RecordGroupCompressionProfile,
        transform: CompressionTransform,
        records: &[RecordGroupRecord],
    ) -> Vec<u8>
    {
        let mut writer =
            RecordGroupWriter::with_profile(profile.clone(), transform);
        let mut pipeline = RecordGroupConversionPipeline::new(
            threads,
            profile.group_target_bytes,
            writer.encoder(),
        );
        let mut output = Cursor::new(Vec::new());
        for record in records.iter().cloned() {
            pipeline
                .push(&mut writer, &mut output, record)
                .expect("pipeline record");
        }
        pipeline
            .finish(writer, &mut output)
            .expect("finish record-group pipeline");
        output.into_inner()
    }

    #[test]
    fn bounded_parallel_pipeline_matches_serial_section_bytes()
    {
        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.group_target_bytes = 240;
        profile.sequence_chunk_bytes = 23;
        profile.quality_chunk_bytes = 19;
        let records = (0..48usize)
            .map(|ordinal| {
                let sequence = (0..67 + ordinal % 31)
                    .map(|offset| b"ACGTN"[(ordinal * 3 + offset) % 5])
                    .collect::<Vec<_>>();
                RecordGroupRecord {
                    id: format!("pipeline-{ordinal:03}").into_bytes(),
                    header: Some(format!("batch {ordinal}").into_bytes()),
                    qualities: Some(vec![
                        b'!' + (ordinal % 40) as u8;
                        sequence.len()
                    ]),
                    sequence,
                }
            })
            .collect::<Vec<_>>();
        let serial = encode_record_group_section(
            1,
            profile.clone(),
            CompressionTransform::Pack2BitMasked,
            &records,
        );
        let parallel = encode_record_group_section(
            4,
            profile,
            CompressionTransform::Pack2BitMasked,
            &records,
        );
        assert_eq!(parallel, serial);
    }

    #[test]
    fn single_large_record_pipeline_matches_serial_section_bytes()
    {
        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.sequence_chunk_bytes = 32 * 1024;
        let sequence = (0..2 * 1024 * 1024usize)
            .map(|offset| b"ACGTNacgt"[(offset * 11 + offset / 17) % 9])
            .collect::<Vec<_>>();
        let records = vec![RecordGroupRecord {
            id: b"large-chromosome".to_vec(),
            header: Some(b"single record".to_vec()),
            sequence,
            qualities: None,
        }];
        let serial = encode_record_group_section(
            1,
            profile.clone(),
            CompressionTransform::Pack2BitMasked,
            &records,
        );
        let parallel = encode_record_group_section(
            4,
            profile,
            CompressionTransform::Pack2BitMasked,
            &records,
        );
        assert_eq!(parallel, serial);
    }

    #[test]
    fn small_archives_do_not_pay_parallel_pool_startup()
    {
        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.group_target_bytes = 256;
        let records = (0..4u32)
            .map(|ordinal| RecordGroupRecord {
                id: format!("small-{ordinal}").into_bytes(),
                sequence: vec![b'A'; 256],
                ..RecordGroupRecord::default()
            })
            .collect::<Vec<_>>();
        let serial = encode_record_group_section(
            1,
            profile.clone(),
            CompressionTransform::Pack2Bit,
            &records,
        );

        let mut writer = RecordGroupWriter::with_profile(
            profile.clone(),
            CompressionTransform::Pack2Bit,
        );
        let mut pipeline = RecordGroupConversionPipeline::new(
            4,
            profile.group_target_bytes,
            writer.encoder(),
        );
        let mut output = Cursor::new(Vec::new());
        for record in records {
            pipeline
                .push(&mut writer, &mut output, record)
                .expect("stage small group");
        }
        assert!(pipeline.pool.is_none());
        assert_eq!(pipeline.staged.len(), 4);
        pipeline
            .finish(writer, &mut output)
            .expect("finish serial small groups");
        assert_eq!(output.into_inner(), serial);
    }

    #[test]
    fn oversized_jobs_remain_bounded_and_worker_errors_do_not_deadlock()
    {
        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.group_target_bytes = 64 * 1024;
        profile.sequence_chunk_bytes = 32 * 1024;
        let mut writer = RecordGroupWriter::with_profile(
            profile.clone(),
            CompressionTransform::Pack2BitMasked,
        );
        let mut pipeline = RecordGroupConversionPipeline::new(
            4,
            profile.group_target_bytes,
            writer.encoder(),
        );
        let mut output = Cursor::new(Vec::new());
        for ordinal in 0..2u32 {
            let sequence = vec![b'A'; RECORD_GROUP_PARALLEL_MIN_BYTES + 1];
            pipeline
                .push(
                    &mut writer,
                    &mut output,
                    RecordGroupRecord {
                        id: format!("invalid-{ordinal}").into_bytes(),
                        sequence,
                        ..RecordGroupRecord::default()
                    },
                )
                .expect("dispatch oversized job");
            assert!(pipeline.outstanding <= 1);
            assert!(pipeline.ready.len() <= pipeline.max_outstanding);
        }
        pipeline
            .finish(writer, &mut output)
            .expect("finish bounded oversized jobs");

        profile.group_target_bytes = 512 * 1024;
        let mut writer = RecordGroupWriter::with_profile(
            profile.clone(),
            CompressionTransform::Pack2Bit,
        );
        let mut pipeline = RecordGroupConversionPipeline::new(
            4,
            profile.group_target_bytes,
            writer.encoder(),
        );
        let mut output = Cursor::new(Vec::new());
        for ordinal in 0..2u32 {
            let mut sequence = vec![b'A'; RECORD_GROUP_PARALLEL_MIN_BYTES + 1];
            sequence[ordinal as usize] = b'N';
            pipeline
                .push(
                    &mut writer,
                    &mut output,
                    RecordGroupRecord {
                        id: format!("invalid-{ordinal}").into_bytes(),
                        sequence,
                        ..RecordGroupRecord::default()
                    },
                )
                .expect("dispatch invalid worker job");
        }
        assert_eq!(pipeline.outstanding, 2);
        let error = pipeline
            .finish(writer, &mut output)
            .expect_err("invalid packed base must reach the coordinator");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn test_auto_sequence_transform_rejects_protein_like_alphabet()
    {
        let mut sample = SequenceTransformSample::default();
        sample.observe(b"MTEYKLVVVGAGGVGKSALTIQLIQ");
        sample.observe(b"RDLATVYVDEYDPTIEDSYRKQ");
        assert_eq!(
            choose_auto_sequence_transform(sample),
            CompressionTransform::None
        );
    }

    fn compression_profiles_for_regression()
    -> Vec<(CompressionProfile, CompressionProfileKind)>
    {
        vec![
            (
                CompressionProfile::preset_default(),
                CompressionProfileKind::Default,
            ),
            (CompressionProfile::fast(), CompressionProfileKind::Fast),
            (
                CompressionProfile::fastest(),
                CompressionProfileKind::Fastest,
            ),
            (CompressionProfile::small(), CompressionProfileKind::Small),
            (
                CompressionProfile::smallest(),
                CompressionProfileKind::Smallest,
            ),
            (
                CompressionProfile::archive(),
                CompressionProfileKind::Archive,
            ),
            (
                CompressionProfile::archive_xz(),
                CompressionProfileKind::ArchiveXz,
            ),
            (
                CompressionProfile::archive_dna(),
                CompressionProfileKind::ArchiveDna,
            ),
        ]
    }

    fn sample_fasta_bytes() -> &'static [u8]
    {
        b">seq_alpha\nACGTACGTN\n\
>seq_beta\nTTTTAAAACCCGGG\n\
>seq_gamma\nNNNNAAAACCCCGGTT\n\
"
    }

    fn assert_profile_roundtrip(
        profile: CompressionProfile,
        expected_kind: CompressionProfileKind,
    )
    {
        let mut converter = Converter::default();
        converter
            .with_threads(1)
            .with_compression_profile(profile)
            .with_index();

        let mut sfasta = SfastaParser::open_from_buffer(converter.convert(
            &mut Cursor::new(sample_fasta_bytes()),
            Box::new(Cursor::new(Vec::new())),
        ))
        .expect("Unable to open converted sfasta");

        assert_eq!(sfasta.compression_profile, expected_kind);
        let params = sfasta
            .parameters
            .as_ref()
            .expect("Expected parser parameters to be present");
        assert!(params.block_size > 0);

        let sequences = sfasta
            .get_sequence_by_ids(&[
                "seq_alpha",
                "seq_beta",
                "seq_gamma",
                "missing",
            ])
            .expect("Unable to read sequences");

        assert_eq!(
            sequences[0]
                .as_ref()
                .expect("Missing seq_alpha")
                .sequence
                .as_ref()
                .expect("Missing seq_alpha payload"),
            b"ACGTACGTN"
        );
        assert_eq!(
            sequences[1]
                .as_ref()
                .expect("Missing seq_beta")
                .sequence
                .as_ref()
                .expect("Missing seq_beta payload"),
            b"TTTTAAAACCCGGG"
        );
        assert_eq!(
            sequences[2]
                .as_ref()
                .expect("Missing seq_gamma")
                .sequence
                .as_ref()
                .expect("Missing seq_gamma payload"),
            b"NNNNAAAACCCCGGTT"
        );
        assert!(sequences[3].is_none());
    }

    #[test]
    fn test_preset_profile_roundtrip_regression()
    {
        init();

        for (profile, kind) in compression_profiles_for_regression() {
            assert_profile_roundtrip(profile, kind);
        }
    }

    #[test]
    fn test_default_profile_does_not_auto_promote_for_protein_like_input()
    {
        init();

        let mut converter = Converter::default();
        converter.with_threads(1).with_index();

        let protein = b">p1 protein\nMTEYKLVVVGAGGVGKSALTIQLIQNHFVDEYDPTIE\n";
        let sfasta = SfastaParser::open_from_buffer(converter.convert(
            &mut Cursor::new(protein.as_slice()),
            Box::new(Cursor::new(Vec::new())),
        ))
        .expect("Unable to open converted sfasta");

        assert_eq!(sfasta.compression_profile, CompressionProfileKind::Default);
    }

    #[test]
    fn test_custom_rle_profile_roundtrip_regression()
    {
        init();

        let rle = CompressionConfig::new()
            .with_compression_type(CompressionType::RLE)
            .with_compression_level(0);

        let profile = CompressionProfile {
            block_size: 32,
            data: DataCompressionProfile {
                ids: rle.clone(),
                headers: rle.clone(),
                sequence: rle.clone(),
                masking: rle.clone(),
                quality: rle.clone(),
                signals: rle.clone(),
                modifications: rle.clone(),
            },
            index: IndexCompressionProfile {
                ids: rle.clone(),
                headers: rle.clone(),
                sequence: rle.clone(),
                masking: rle.clone(),
                quality: rle.clone(),
                signals: rle.clone(),
                modifications: rle.clone(),
            },
            seqlocs: rle.clone(),
            seqloc_page_target_records: 256,
            seqloc_restart_interval: 16,
            ordinal_id_page_target_records: 256,
            ordinal_id_restart_interval: 16,
            id_index: IdIndexCompressionProfile {
                compression: rle.clone(),
                order: 128,
                branch_factor: 128,
                front_coded_restart: 2,
            },
            record_groups: Default::default(),
        };

        let mut converter = Converter::default();
        converter
            .with_threads(1)
            .with_compression_profile(profile)
            .with_index();

        let mut sfasta = SfastaParser::open_from_buffer(converter.convert(
            &mut Cursor::new(sample_fasta_bytes()),
            Box::new(Cursor::new(Vec::new())),
        ))
        .expect("Unable to open converted sfasta");

        assert_eq!(sfasta.compression_profile, CompressionProfileKind::Custom);

        let sequences = sfasta
            .get_sequence_by_ids(&["seq_alpha", "seq_beta", "seq_gamma"])
            .expect("Unable to read sequences");

        assert_eq!(
            sequences[0]
                .as_ref()
                .expect("Missing seq_alpha")
                .sequence
                .as_ref()
                .expect("Missing seq_alpha payload"),
            b"ACGTACGTN"
        );

        assert!(
            sfasta
                .compression_profile
                .compatibility_matrix()
                .decode_supported
        );
    }

    #[test]
    fn test_small_file_heuristic_adjusts_id_index_chunk_records()
    {
        let mut converter = Converter::default();
        assert_eq!(
            converter.id_index_chunk_records,
            DEFAULT_ID_INDEX_CHUNK_RECORDS
        );

        converter
            .maybe_apply_small_file_heuristics(SMALL_FILE_THRESHOLD_BYTES - 1);
        assert_eq!(
            converter.id_index_chunk_records,
            SMALL_FILE_ID_INDEX_CHUNK_RECORDS
        );

        let mut converter = Converter::default();
        converter.with_id_index_chunk_records(222);
        converter
            .maybe_apply_small_file_heuristics(SMALL_FILE_THRESHOLD_BYTES - 1);
        assert_eq!(converter.id_index_chunk_records, 222);
    }
}

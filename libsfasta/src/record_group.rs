use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    mem::{ManuallyDrop, MaybeUninit, size_of},
    ops::Deref,
    ptr,
    sync::Arc,
};

use rayon::prelude::*;
use xxhash_rust::xxh3::xxh3_64;

use crate::{
    datatypes::{
        Sequence,
        compression_profile::{
            RecordGroupCompressionProfile, RecordGroupRandomAccessLayout,
        },
    },
    libcompression::{
        CompressionConfig, CompressionTransform, CompressionType,
        read_compression_config, write_compression_config,
    },
};

mod accounting_summary;
mod hash_deltas;
pub(crate) mod order2;
pub(crate) use order2::MAX_MODEL_BYTES as MAX_ORDER2_MODEL_BYTES;
mod ordinal_lengths;

use accounting_summary::{
    RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES, read_accounting_summary,
    write_accounting_summary,
};
pub(crate) use ordinal_lengths::EligibleOrdinalLengthRanks;
use ordinal_lengths::{
    ORDINAL_LENGTH_FOOTER_BYTES, OrdinalLengthIndex, OrdinalLengthIndexBuilder,
};

const MAGIC: &[u8; 4] = b"SFRG";
const GROUP_MAGIC: &[u8; 4] = b"SFGP";
const HASH_MAGIC: &[u8; 4] = b"SFHI";
const LEGACY_VERSION: u32 = 4;
const LENGTH_INDEX_VERSION: u32 = 5;
const VERSION: u32 = 6;
const GROUP_HEADER_BYTES: u64 = 64;
const GROUP_TABLE_ROW_BYTES: u64 = 52;
const HASH_HEADER_BYTES: u64 = 16;
const HASH_BUCKET_ROW_BYTES: u64 = 8;
const LEGACY_HASH_ENTRY_ROW_BYTES: u64 = 8;
const HASH_ENTRY_ROW_BYTES: u64 = 6;
const COMPRESSED_LANE_PREFIX_BYTES: u64 = 8;
const CHUNK_TABLE_ROW_BYTES: u64 = 8;
const VARIABLE_SEQUENCE_LEN: u32 = u32::MAX;
const LANE_CHUNK_TARGET_BYTES: usize = 128 * 1024;
const PROTEIN_DICT_LANE_CHUNK_TARGET_BYTES: usize = 256 * 1024;
const PROTEIN_LIKE_MAX_RECORD_LEN: u32 = 8 * 1024;
const MAX_RECORDS_PER_GROUP: usize = 4096;
const HASH_BUCKET_TARGET: u64 = 128;
const HASH_FULL_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const HASH_RANDOM_READ_AMPLIFICATION_BYTES: usize = 8 * 1024;
const DECODED_LANE_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const DECODED_LANE_CACHE_MAX_ENTRIES: usize = 4096;
const COMPRESSED_SCRATCH_MAX_RETAINED_BYTES: usize = 8 * 1024 * 1024;
const STREAM_OUTPUT_BUFFER_BYTES: usize = 1024 * 1024;
const GROUP_CORE_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const GROUP_CORE_CACHE_MAX_GROUPS: usize = 64;
const PARTIAL_TRANSFORM_MIN_BATCH: usize = 64;
const PARTIAL_TRANSFORM_MAX_FRACTION_DENOMINATOR: usize = 4;
const PARALLEL_CHUNK_MIN_BYTES: usize = 1024 * 1024;
const ORDINAL_LENGTH_INDEX_MIN_RECORDS: u32 = 65_536;

/// Compact writer-side hash state: low 32 hash bits for bucket
/// selection, followed by the high 16 bits used as the v5
/// fingerprint.
type HashBuildRecord = [u8; HASH_ENTRY_ROW_BYTES as usize];
/// Compact v5 on-disk hash row: 16-bit fingerprint followed by
/// ordinal.
type HashEntryV5Row = [u8; HASH_ENTRY_ROW_BYTES as usize];

const _: () = assert!(size_of::<HashBuildRecord>() == 6);
const _: () = assert!(size_of::<HashEntryV5Row>() == 6);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HashFingerprintPolicy
{
    LegacyFp32,
    Fp16,
}

impl HashFingerprintPolicy
{
    fn for_record_group_version(version: u32) -> Self
    {
        if version == LEGACY_VERSION {
            Self::LegacyFp32
        } else {
            Self::Fp16
        }
    }

    fn fingerprint(self, hash: u64) -> u32
    {
        match self {
            Self::LegacyFp32 => (hash >> 32) as u32,
            Self::Fp16 => u32::from((hash >> 48) as u16),
        }
    }
}

fn encode_hash_build_record(hash: u64) -> HashBuildRecord
{
    let mut encoded = [0u8; HASH_ENTRY_ROW_BYTES as usize];
    encoded[..4].copy_from_slice(&(hash as u32).to_le_bytes());
    encoded[4..].copy_from_slice(&((hash >> 48) as u16).to_le_bytes());
    encoded
}

fn hash_build_bucket(record: &HashBuildRecord, bucket_count: usize) -> usize
{
    let low32 = u32::from_le_bytes(record[..4].try_into().unwrap());
    (u64::from(low32) % bucket_count as u64) as usize
}

fn hash_build_fingerprint(record: &HashBuildRecord) -> u16
{
    u16::from_le_bytes(record[4..].try_into().unwrap())
}

fn encode_hash_entry_v5(fingerprint: u16, ordinal: u32) -> HashEntryV5Row
{
    let mut encoded = [0u8; HASH_ENTRY_ROW_BYTES as usize];
    encoded[..2].copy_from_slice(&fingerprint.to_le_bytes());
    encoded[2..].copy_from_slice(&ordinal.to_le_bytes());
    encoded
}

fn hash_bucket_count_for_entries(entry_count: usize) -> usize
{
    (entry_count as u64)
        .div_ceil(HASH_BUCKET_TARGET)
        .next_power_of_two()
        .max(1) as usize
}

fn should_write_ordinal_length_index(
    record_count: u32,
    min_records: u32,
    all_groups_fixed_length: bool,
) -> bool
{
    record_count > min_records && !all_groups_fixed_length
}

#[derive(Debug, Clone)]
pub struct RecordGroupCodecs
{
    ids: Arc<CompressionConfig>,
    headers: Arc<CompressionConfig>,
    sequences: Arc<CompressionConfig>,
    qualities: Arc<QualityCodec>,
    metadata: Arc<CompressionConfig>,
}

#[derive(Debug)]
struct QualityCodec
{
    config: CompressionConfig,
    model: Option<order2::Model>,
}

impl QualityCodec
{
    fn ordinary(config: CompressionConfig) -> Self
    {
        Self {
            config,
            model: None,
        }
    }

    fn from_file(config: CompressionConfig) -> io::Result<Self>
    {
        let model = (config.compression_type == CompressionType::RansOrder2)
            .then(|| order2::Model::from_config(&config))
            .transpose()?;
        Ok(Self { config, model })
    }
}

impl Default for RecordGroupCodecs
{
    fn default() -> Self
    {
        Self {
            ids: Arc::new(CompressionConfig::new().with_compression_level(6)),
            headers: Arc::new(
                CompressionConfig::new().with_compression_level(6),
            ),
            sequences: Arc::new(
                CompressionConfig::new().with_compression_level(9),
            ),
            qualities: Arc::new(QualityCodec::ordinary(
                CompressionConfig::new().with_compression_level(9),
            )),
            metadata: Arc::new(
                CompressionConfig::new().with_compression_level(1),
            ),
        }
    }
}

impl From<&RecordGroupCompressionProfile> for RecordGroupCodecs
{
    fn from(profile: &RecordGroupCompressionProfile) -> Self
    {
        Self {
            ids: Arc::new(profile.ids.clone()),
            headers: Arc::new(profile.headers.clone()),
            sequences: Arc::new(profile.sequences.clone()),
            qualities: Arc::new(QualityCodec::ordinary(
                profile.qualities.clone(),
            )),
            metadata: Arc::new(profile.metadata.clone()),
        }
    }
}

fn record_group_dictionary_bytes(codecs: &RecordGroupCodecs)
-> io::Result<u64>
{
    [
        codecs.ids.as_ref(),
        codecs.headers.as_ref(),
        codecs.sequences.as_ref(),
        &codecs.qualities.config,
        codecs.metadata.as_ref(),
    ]
    .iter()
    .try_fold(0u64, |total, codec| {
        let bytes =
            u64::try_from(codec.compression_dict.as_ref().map_or(0, Vec::len))
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group dictionary length exceeds u64",
                    )
                })?;
        total.checked_add(bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group dictionary size overflow",
            )
        })
    })
}

#[derive(Debug, Clone, Default)]
pub struct RecordGroupRecord
{
    pub id: Vec<u8>,
    pub header: Option<Vec<u8>>,
    pub sequence: Vec<u8>,
    pub qualities: Option<Vec<u8>>,
}

/// Fixed-stride sequence windows for zero-copy reshaping by callers.
///
/// Row `i` occupies
/// `bytes[i * window_len..(i + 1) * window_len]`. Invalid ordinals
/// and windows extending past a sequence are left filled with the
/// caller's padding byte and have `valid[i] == false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedWindowBatch
{
    pub bytes: Vec<u8>,
    pub valid: Vec<bool>,
    pub window_len: u32,
}

impl FixedWindowBatch
{
    pub(crate) fn padded(
        rows: usize,
        window_len: u32,
        padding: u8,
    ) -> io::Result<Self>
    {
        let row_len = window_len as usize;
        let output_len = rows.checked_mul(row_len).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "fixed-window output size overflow",
            )
        })?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(output_len).map_err(|_| {
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                "unable to allocate fixed-window output",
            )
        })?;
        bytes.resize(output_len, padding);
        Ok(Self {
            bytes,
            valid: vec![false; rows],
            window_len,
        })
    }

    /// Number of rows in the batch.
    pub fn len(&self) -> usize
    {
        self.valid.len()
    }

    /// Whether the batch contains no rows.
    pub fn is_empty(&self) -> bool
    {
        self.valid.is_empty()
    }
}

/// Builds a flat batch without first writing padding into rows that
/// will immediately be replaced by decoded sequence bytes.
///
/// `valid[i]` is set only after the decoder has initialized every
/// byte in row `i`. `finish` initializes every remaining row with
/// padding before converting the allocation to `Vec<u8>`.
#[derive(Debug)]
struct FixedWindowBatchBuilder
{
    bytes: Vec<MaybeUninit<u8>>,
    valid: Vec<bool>,
    window_len: u32,
    padding: u8,
}

impl FixedWindowBatchBuilder
{
    fn new(rows: usize, window_len: u32, padding: u8) -> io::Result<Self>
    {
        let row_len = window_len as usize;
        let output_len = rows.checked_mul(row_len).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "fixed-window output size overflow",
            )
        })?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(output_len).map_err(|_| {
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                "unable to allocate fixed-window output",
            )
        })?;
        bytes.resize_with(output_len, MaybeUninit::uninit);
        Ok(Self {
            bytes,
            valid: vec![false; rows],
            window_len,
            padding,
        })
    }

    /// # Safety
    ///
    /// Returning `Ok(())` from `initialize` must mean that every byte
    /// in the supplied row has been initialized. Returning `Err`
    /// may leave any prefix initialized; the row remains invalid
    /// and is never exposed.
    unsafe fn initialize_row(
        &mut self,
        row: usize,
        initialize: impl FnOnce(&mut [MaybeUninit<u8>]) -> io::Result<()>,
    ) -> io::Result<()>
    {
        let row_len = self.window_len as usize;
        let row_start = row * row_len;
        initialize(&mut self.bytes[row_start..row_start + row_len])?;
        self.valid[row] = true;
        Ok(())
    }

    fn finish(mut self) -> FixedWindowBatch
    {
        let row_len = self.window_len as usize;
        for row in 0..self.valid.len() {
            if self.valid[row] {
                continue;
            }
            let row_start = row * row_len;
            for byte in &mut self.bytes[row_start..row_start + row_len] {
                byte.write(self.padding);
            }
        }

        // SAFETY: successful rows are marked valid only after
        // `read_lane_range_cached_into` writes and validates the full
        // row. Every non-valid row is initialized with `padding` just
        // above. `MaybeUninit<u8>` has the same layout and alignment as
        // `u8`, so ownership of the unchanged allocation can be
        // transferred without copying.
        let mut bytes = ManuallyDrop::new(self.bytes);
        let bytes = unsafe {
            Vec::from_raw_parts(
                bytes.as_mut_ptr().cast::<u8>(),
                bytes.len(),
                bytes.capacity(),
            )
        };
        FixedWindowBatch {
            bytes,
            valid: self.valid,
            window_len: self.window_len,
        }
    }
}

#[derive(Debug, Clone)]
struct GroupMeta
{
    first_ordinal: u32,
    record_count: u32,
    payload_offset: u64,
    payload_len: u64,
    sequences_len: u32,
    sequence_metadata_len: u32,
    sequence_metadata_offset: u64,
    sequence_metadata_compressed_len: u32,
    sequence_chunk_count: u32,
    fixed_sequence_len: u32,
}

impl GroupMeta
{
    // Checked against the group bounds when the directory is opened.
    fn sequence_payload_offset(&self) -> u64
    {
        self.sequence_metadata_offset
            + u64::from(self.sequence_metadata_compressed_len)
            + u64::from(self.sequence_chunk_count) * CHUNK_TABLE_ROW_BYTES
    }
}

fn validate_fixed_group_sequence_layout(group: &GroupMeta) -> io::Result<()>
{
    if group.sequence_metadata_len != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "fixed-length group contains sequence metadata",
        ));
    }
    let covered_len = u64::from(group.fixed_sequence_len)
        .checked_mul(u64::from(group.record_count))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "fixed sequence coordinate overflow",
            )
        })?;
    if covered_len != u64::from(group.sequences_len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "fixed sequence lengths do not cover the sequence lane",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct RecordMeta
{
    id_start: u32,
    id_len: u32,
    header_start: u32,
    header_len: u32,
    sequence_start: u32,
    sequence_len: u32,
    quality_start: u32,
    quality_len: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SequenceRecordMeta
{
    sequence_start: u32,
    sequence_len: u32,
}

impl From<RecordMeta> for SequenceRecordMeta
{
    fn from(record: RecordMeta) -> Self
    {
        Self {
            sequence_start: record.sequence_start,
            sequence_len: record.sequence_len,
        }
    }
}

#[derive(Debug, Clone)]
enum SequenceRecordMetadata
{
    Fixed
    {
        len: u32,
        count: usize,
    },
    Variable(Vec<SequenceRecordMeta>),
}

/// A compact, ordinal-ordered pool of records eligible for
/// length-based sampling.
///
/// Fixed-length record groups remain a single run. Variable-length
/// groups contribute only their qualifying `(ordinal, len)` entries.
/// `get` exposes the same logical ordering as a fully expanded
/// `Vec<(u32, u32)>`, which keeps seeded sampling behavior stable
/// without paying the per-record setup cost for fixed groups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompactOrdinalLengths
{
    segments: Vec<CompactOrdinalLengthSegment>,
    len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CompactOrdinalLengthSegment
{
    Fixed
    {
        eligible_start: usize,
        first_ordinal: u32,
        count: u32,
        len: u32,
    },
    Explicit
    {
        eligible_start: usize,
        records: Vec<(u32, u32)>,
    },
}

impl CompactOrdinalLengthSegment
{
    fn eligible_start(&self) -> usize
    {
        match self {
            Self::Fixed { eligible_start, .. }
            | Self::Explicit { eligible_start, .. } => *eligible_start,
        }
    }
}

impl CompactOrdinalLengths
{
    pub(crate) fn new() -> Self
    {
        Self {
            segments: Vec::new(),
            len: 0,
        }
    }

    pub(crate) fn push_fixed(
        &mut self,
        first_ordinal: u32,
        count: u32,
        len: u32,
    ) -> io::Result<()>
    {
        if count == 0 {
            return Ok(());
        }
        let count_usize = usize::try_from(count).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "eligible record count exceeds platform limits",
            )
        })?;
        let next_len = self.len.checked_add(count_usize).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "eligible record count overflow",
            )
        })?;
        if let Some(CompactOrdinalLengthSegment::Fixed {
            first_ordinal: previous_first,
            count: previous_count,
            len: previous_len,
            ..
        }) = self.segments.last_mut()
        {
            let previous_end =
                u64::from(*previous_first) + u64::from(*previous_count);
            let combined_count = u64::from(*previous_count) + u64::from(count);
            if *previous_len == len
                && previous_end == u64::from(first_ordinal)
                && combined_count <= u64::from(u32::MAX)
            {
                *previous_count = combined_count as u32;
                self.len = next_len;
                return Ok(());
            }
        }
        self.segments.push(CompactOrdinalLengthSegment::Fixed {
            eligible_start: self.len,
            first_ordinal,
            count,
            len,
        });
        self.len = next_len;
        Ok(())
    }

    pub(crate) fn push_explicit(
        &mut self,
        records: Vec<(u32, u32)>,
    ) -> io::Result<()>
    {
        if records.is_empty() {
            return Ok(());
        }
        let next_len =
            self.len.checked_add(records.len()).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "eligible record count overflow",
                )
            })?;
        self.segments.push(CompactOrdinalLengthSegment::Explicit {
            eligible_start: self.len,
            records,
        });
        self.len = next_len;
        Ok(())
    }

    pub(crate) fn len(&self) -> usize
    {
        self.len
    }

    pub(crate) fn get(&self, index: usize) -> Option<(u32, u32)>
    {
        if index >= self.len {
            return None;
        }
        let segment_index = self
            .segments
            .partition_point(|segment| segment.eligible_start() <= index)
            .checked_sub(1)?;
        match &self.segments[segment_index] {
            CompactOrdinalLengthSegment::Fixed {
                eligible_start,
                first_ordinal,
                count,
                len,
            } => {
                let local = index.checked_sub(*eligible_start)?;
                if local >= *count as usize {
                    return None;
                }
                let local = u32::try_from(local).ok()?;
                Some((first_ordinal.checked_add(local)?, *len))
            }
            CompactOrdinalLengthSegment::Explicit {
                eligible_start,
                records,
            } => records.get(index.checked_sub(*eligible_start)?).copied(),
        }
    }

    fn into_expanded(self) -> io::Result<Vec<(u32, u32)>>
    {
        let mut out = Vec::new();
        out.try_reserve_exact(self.len).map_err(|_| {
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                "unable to allocate eligible ordinal list",
            )
        })?;
        for segment in self.segments {
            match segment {
                CompactOrdinalLengthSegment::Fixed {
                    first_ordinal,
                    count,
                    len,
                    ..
                } => {
                    for local in 0..count {
                        out.push((
                            first_ordinal.checked_add(local).ok_or_else(
                                || {
                                    io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "record-group ordinal overflow",
                                    )
                                },
                            )?,
                            len,
                        ));
                    }
                }
                CompactOrdinalLengthSegment::Explicit { records, .. } => {
                    out.extend(records);
                }
            }
        }
        debug_assert_eq!(out.len(), self.len);
        Ok(out)
    }
}

impl SequenceRecordMetadata
{
    fn from_records(records: &[RecordMeta]) -> Self
    {
        let Some(first) = records.first() else {
            return Self::Fixed { len: 0, count: 0 };
        };
        if records
            .iter()
            .all(|record| record.sequence_len == first.sequence_len)
        {
            Self::Fixed {
                len: first.sequence_len,
                count: records.len(),
            }
        } else {
            Self::Variable(
                records
                    .iter()
                    .copied()
                    .map(SequenceRecordMeta::from)
                    .collect(),
            )
        }
    }

    fn len(&self) -> usize
    {
        match self {
            Self::Fixed { count, .. } => *count,
            Self::Variable(records) => records.len(),
        }
    }

    fn get(&self, index: usize) -> Option<SequenceRecordMeta>
    {
        match self {
            Self::Fixed { len, count } if index < *count => {
                let sequence_start =
                    u64::try_from(index).ok()?.checked_mul(u64::from(*len))?;
                Some(SequenceRecordMeta {
                    sequence_start: u32::try_from(sequence_start).ok()?,
                    sequence_len: *len,
                })
            }
            Self::Fixed { .. } => None,
            Self::Variable(records) => records.get(index).copied(),
        }
    }

    fn retained_bytes(&self) -> usize
    {
        match self {
            Self::Fixed { .. } => 0,
            Self::Variable(records) => records
                .len()
                .saturating_mul(size_of::<SequenceRecordMeta>()),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct HashBucket
{
    start: u32,
    count: u32,
}

#[derive(Debug, Clone)]
struct HashEntry
{
    fingerprint: u32,
    ordinal: u32,
}

#[derive(Debug, Clone)]
struct ChunkMeta
{
    uncompressed_start: u32,
    uncompressed_len: u32,
    payload_offset: u64,
    compressed_len: u32,
}

#[derive(Debug, Clone)]
struct GroupCore
{
    group_index: usize,
    ids: Vec<u8>,
    headers: Vec<u8>,
    records: Vec<RecordMeta>,
    sequence_chunks: Vec<ChunkMeta>,
    quality_chunks: Vec<ChunkMeta>,
}

#[derive(Debug, Clone)]
struct SequenceGroupCore
{
    group_index: usize,
    records: SequenceRecordMetadata,
    sequence_chunks: Vec<ChunkMeta>,
}

impl SequenceGroupCore
{
    fn record(&self, index: usize) -> SequenceRecordMeta
    {
        self.records
            .get(index)
            .expect("validated record-group local ordinal")
    }
}

#[derive(Debug, Clone)]
struct IdSequenceGroupCore
{
    group_index: usize,
    ids: Vec<u8>,
    records: Vec<RecordMeta>,
    sequence_chunks: Vec<ChunkMeta>,
}

trait CoreCacheEntry
{
    fn retained_bytes(&self) -> usize;
}

impl CoreCacheEntry for GroupCore
{
    fn retained_bytes(&self) -> usize
    {
        self.ids
            .len()
            .saturating_add(self.headers.len())
            .saturating_add(
                self.records.len().saturating_mul(size_of::<RecordMeta>()),
            )
            .saturating_add(
                self.sequence_chunks
                    .len()
                    .saturating_mul(size_of::<ChunkMeta>()),
            )
            .saturating_add(
                self.quality_chunks
                    .len()
                    .saturating_mul(size_of::<ChunkMeta>()),
            )
    }
}

impl CoreCacheEntry for SequenceGroupCore
{
    fn retained_bytes(&self) -> usize
    {
        self.records.retained_bytes().saturating_add(
            self.sequence_chunks
                .len()
                .saturating_mul(size_of::<ChunkMeta>()),
        )
    }
}

impl CoreCacheEntry for IdSequenceGroupCore
{
    fn retained_bytes(&self) -> usize
    {
        self.ids
            .len()
            .saturating_add(
                self.records.len().saturating_mul(size_of::<RecordMeta>()),
            )
            .saturating_add(
                self.sequence_chunks
                    .len()
                    .saturating_mul(size_of::<ChunkMeta>()),
            )
    }
}

fn promote_core_cache_entry<T>(
    cache: &mut VecDeque<T>,
    matches: impl FnMut(&T) -> bool,
) -> bool
{
    let Some(position) = cache.iter().position(matches) else {
        return false;
    };
    let Some(entry) = cache.remove(position) else {
        return false;
    };
    cache.push_back(entry);
    true
}

fn trim_core_cache<T>(cache: &mut VecDeque<T>)
where
    T: CoreCacheEntry,
{
    while cache.len() > 1
        && (cache.len() > GROUP_CORE_CACHE_MAX_GROUPS
            || cache.iter().fold(0usize, |total, entry| {
                total.saturating_add(entry.retained_bytes())
            }) > GROUP_CORE_CACHE_MAX_BYTES)
    {
        cache.pop_front();
    }
}

#[derive(Debug, Clone)]
struct DecodedLaneCache
{
    active_group: Option<(usize, usize)>,
    chunks: HashMap<(usize, usize), Vec<u8>>,
    lru: VecDeque<(usize, usize)>,
    partially_decoded: HashSet<(usize, usize)>,
    partial_lru: VecDeque<(usize, usize)>,
    transformed_key: Option<(usize, usize)>,
    rescanned_escape_bytes: usize,
    transformed_scratch: Vec<u8>,
    retain_oversized_transformed_scratch: bool,
    range_scratch: Vec<u8>,
    decoded_bytes: usize,
    max_bytes: usize,
}

impl Default for DecodedLaneCache
{
    fn default() -> Self
    {
        Self {
            active_group: None,
            chunks: HashMap::new(),
            lru: VecDeque::new(),
            partially_decoded: HashSet::new(),
            partial_lru: VecDeque::new(),
            transformed_key: None,
            rescanned_escape_bytes: 0,
            transformed_scratch: Vec::new(),
            retain_oversized_transformed_scratch: false,
            range_scratch: Vec::new(),
            decoded_bytes: 0,
            max_bytes: DECODED_LANE_CACHE_MAX_BYTES,
        }
    }
}

impl DecodedLaneCache
{
    fn empty_batch_epoch() -> Self
    {
        Self {
            // The decode pass raises this to the largest touched frame in
            // each group. Sorted windows then reuse the current frame
            // without maintaining an LRU working set that preflight already
            // proved is too large for the persistent cache.
            max_bytes: 0,
            // This cache is discarded at the end of one oversized fixed
            // batch. Keep its single current transformed frame even when
            // the codec reserved more than the persistent scratch limit.
            retain_oversized_transformed_scratch: true,
            ..Self::default()
        }
    }

    fn prepare(&mut self, group_index: usize, chunk_count: usize)
    {
        self.active_group = Some((group_index, chunk_count));
    }

    fn active_key(&self, chunk_idx: usize) -> Option<(usize, usize)>
    {
        let (group_index, chunk_count) = self.active_group?;
        (chunk_idx < chunk_count).then_some((group_index, chunk_idx))
    }

    fn touch(&mut self, key: (usize, usize))
    {
        if self.lru.back().copied() == Some(key) {
            return;
        }
        if let Some(position) =
            self.lru.iter().position(|&cached| cached == key)
        {
            self.lru.remove(position);
        }
        self.lru.push_back(key);
    }

    fn record_partial_decode(&mut self, chunk_idx: usize)
    {
        let Some(key) = self.active_key(chunk_idx) else {
            return;
        };
        if !self.partially_decoded.insert(key) {
            return;
        }
        self.partial_lru.push_back(key);
        while self.partially_decoded.len() > DECODED_LANE_CACHE_MAX_ENTRIES {
            let Some(evicted) = self.partial_lru.pop_front() else {
                break;
            };
            self.partially_decoded.remove(&evicted);
        }
    }

    fn remove_partial_decode(&mut self, key: (usize, usize))
    {
        if !self.partially_decoded.remove(&key) {
            return;
        }
        if let Some(position) = self
            .partial_lru
            .iter()
            .position(|&partially_decoded| partially_decoded == key)
        {
            self.partial_lru.remove(position);
        }
    }

    fn insert(&mut self, chunk_idx: usize, decoded: Vec<u8>) -> bool
    {
        let Some(key) = self.active_key(chunk_idx) else {
            return false;
        };
        if decoded.len() > self.max_bytes {
            return false;
        }
        if self.transformed_key == Some(key) {
            self.transformed_key = None;
            self.transformed_scratch.clear();
        }
        self.remove_partial_decode(key);
        if let Some(previous) = self.chunks.remove(&key) {
            self.decoded_bytes =
                self.decoded_bytes.saturating_sub(previous.len());
            if let Some(position) =
                self.lru.iter().position(|&cached| cached == key)
            {
                self.lru.remove(position);
            }
        }
        while self.decoded_bytes.saturating_add(decoded.len()) > self.max_bytes
            || self.chunks.len() >= DECODED_LANE_CACHE_MAX_ENTRIES
        {
            let Some(evicted_key) = self.lru.pop_front() else {
                break;
            };
            if let Some(evicted) = self.chunks.remove(&evicted_key) {
                self.decoded_bytes =
                    self.decoded_bytes.saturating_sub(evicted.len());
            }
        }
        self.decoded_bytes = self.decoded_bytes.saturating_add(decoded.len());
        self.chunks.insert(key, decoded);
        self.touch(key);
        true
    }

    fn set_max_bytes(&mut self, max_bytes: usize)
    {
        self.max_bytes = max_bytes;
        while self.decoded_bytes > self.max_bytes {
            let Some(evicted_key) = self.lru.pop_front() else {
                break;
            };
            if let Some(evicted) = self.chunks.remove(&evicted_key) {
                self.decoded_bytes =
                    self.decoded_bytes.saturating_sub(evicted.len());
            }
        }
    }

    fn contains_or_promote_masked_chunk(
        &mut self,
        key: (usize, usize),
        codec: &CompressionConfig,
        chunk_len: usize,
    ) -> io::Result<bool>
    {
        if self.transformed_key != Some(key) {
            return Ok(self.chunks.contains_key(&key));
        }
        if chunk_len > self.max_bytes {
            return Ok(false);
        }
        // The first partial read validates all escapes. Subsequent partial
        // reads scan them again. Once those rescans have cost a frame's
        // worth of bytes, expand it once from the retained bytes.
        if self.rescanned_escape_bytes < chunk_len {
            let scanned =
                codec.pre_compression_transform.masked_escape_payload_len(
                    self.transformed_scratch.len(),
                    chunk_len,
                );
            self.rescanned_escape_bytes =
                self.rescanned_escape_bytes.saturating_add(scanned);
            return Ok(false);
        }
        let mut decoded = Vec::new();
        codec.reverse_range_into(
            &self.transformed_scratch,
            chunk_len,
            0,
            chunk_len,
            &mut decoded,
        )?;
        Ok(self.insert(key.1, decoded))
    }

    fn retain_transformed_chunk(&mut self, key: (usize, usize))
    {
        self.rescanned_escape_bytes = 0;
        if self.transformed_scratch_exceeds_retention_limit() {
            self.transformed_scratch = Vec::new();
            self.transformed_key = None;
        } else {
            self.transformed_key = Some(key);
        }
    }

    fn transformed_scratch_exceeds_retention_limit(&self) -> bool
    {
        !self.retain_oversized_transformed_scratch
            && (self.transformed_scratch.len() > self.max_bytes
                || self.transformed_scratch.capacity()
                    > COMPRESSED_SCRATCH_MAX_RETAINED_BYTES)
    }
}

struct StreamingGroup
{
    ids: Vec<u8>,
    headers: Vec<u8>,
    records: Vec<RecordMeta>,
    sequences: Vec<u8>,
    qualities: Vec<u8>,
}

/// Immutable metadata parsed once for a record-group section.
///
/// This is public only because it is the [`Deref`] target of
/// [`RecordGroupStore`]; its fields remain private implementation
/// details. Worker stores share one instance while retaining
/// independent mutable decode and lookup caches.
#[doc(hidden)]
#[derive(Debug)]
pub struct RecordGroupStatic
{
    offset: u64,
    total_bytes: u64,
    section_header_bytes: u64,
    dictionary_bytes: u64,
    record_count: u64,
    has_qualities: bool,
    codecs: RecordGroupCodecs,
    groups: Vec<GroupMeta>,
    hash_index_offset: u64,
    hash_buckets_offset: u64,
    hash_entries_offset: u64,
    hash_bucket_count: usize,
    hash_entry_count: usize,
    hash_entry_row_bytes: u64,
    hash_fingerprint_policy: HashFingerprintPolicy,
    hash_index_present: bool,
    /// Cache-free parsed prototype. Workers clone its Arc-backed page
    /// directory and start with independent decoded-page caches.
    ordinal_lengths: Option<OrdinalLengthIndex>,
    persisted_accounting: Option<RecordGroupSizeAccounting>,
}

impl RecordGroupStatic
{
    fn validate_persisted_accounting(&self) -> io::Result<()>
    {
        let Some(accounting) = self.persisted_accounting else {
            return Ok(());
        };
        let expect = |description: &str, actual: u64, expected: u64| {
            if actual == expected {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "record-group accounting {description} mismatch: stored {actual}, expected {expected}"
                    ),
                ))
            }
        };

        expect(
            "section header",
            accounting.section_header_bytes,
            self.section_header_bytes,
        )?;
        expect(
            "dictionary",
            accounting.dictionary_bytes,
            self.dictionary_bytes,
        )?;
        expect(
            "group headers",
            accounting.group_header_bytes,
            (self.groups.len() as u64)
                .checked_mul(GROUP_HEADER_BYTES)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group header accounting overflow",
                    )
                })?,
        )?;
        let group_payload_bytes =
            self.groups.iter().try_fold(0u64, |total, group| {
                total.checked_add(group.payload_len).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group payload accounting overflow",
                    )
                })
            })?;
        expect(
            "group payload",
            accounting.group_payload_bytes()?,
            group_payload_bytes,
        )?;
        let sequence_chunk_metadata_bytes =
            self.groups.iter().try_fold(0u64, |total, group| {
                u64::from(group.sequence_chunk_count)
                    .checked_mul(CHUNK_TABLE_ROW_BYTES)
                    .and_then(|bytes| total.checked_add(bytes))
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "sequence chunk-table accounting overflow",
                        )
                    })
            })?;
        expect(
            "sequence chunk tables",
            accounting.sequence_chunk_metadata_bytes,
            sequence_chunk_metadata_bytes,
        )?;
        expect(
            "group table",
            accounting.group_table_bytes,
            (self.groups.len() as u64)
                .checked_mul(GROUP_TABLE_ROW_BYTES)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group table accounting overflow",
                    )
                })?,
        )?;
        expect(
            "hash header",
            accounting.hash_header_bytes,
            if self.hash_index_present {
                HASH_HEADER_BYTES
            } else {
                0
            },
        )?;
        expect(
            "hash buckets",
            accounting.hash_bucket_bytes,
            (self.hash_bucket_count as u64)
                .checked_mul(HASH_BUCKET_ROW_BYTES)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group hash bucket accounting overflow",
                    )
                })?,
        )?;
        expect(
            "hash entries",
            accounting.hash_entry_bytes,
            (self.hash_entry_count as u64)
                .checked_mul(self.hash_entry_row_bytes)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group hash entry accounting overflow",
                    )
                })?,
        )?;

        let (
            length_payload,
            length_directory,
            length_footer,
            length_logical,
            length_fixed,
            length_packed,
        ) = self
            .ordinal_lengths
            .as_ref()
            .map_or((0, 0, 0, 0, 0, 0), |index| {
                (
                    index.payload_bytes(),
                    index.directory_bytes(),
                    ORDINAL_LENGTH_FOOTER_BYTES as u64,
                    self.record_count.saturating_mul(size_of::<u32>() as u64),
                    index.fixed_page_count() as u64,
                    index.packed_page_count() as u64,
                )
            });
        for (description, actual, expected) in [
            (
                "ordinal-length payload",
                accounting.length_index_payload_bytes,
                length_payload,
            ),
            (
                "ordinal-length directory",
                accounting.length_index_directory_bytes,
                length_directory,
            ),
            (
                "ordinal-length footer",
                accounting.length_index_footer_bytes,
                length_footer,
            ),
            (
                "ordinal-length logical bytes",
                accounting.length_index_logical_bytes,
                length_logical,
            ),
            (
                "ordinal-length fixed pages",
                accounting.length_index_fixed_pages,
                length_fixed,
            ),
            (
                "ordinal-length packed pages",
                accounting.length_index_packed_pages,
                length_packed,
            ),
        ] {
            expect(description, actual, expected)?;
        }
        expect(
            "summary footer",
            accounting.accounting_footer_bytes,
            RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64,
        )?;
        expect("total", accounting.accounted_bytes, self.total_bytes)?;
        expect("residual", accounting.residual_bytes, 0)
    }
}

#[derive(Debug)]
pub struct RecordGroupStore
{
    pub(crate) read_ahead: Option<crate::io::ReadAhead>,
    shared: Arc<RecordGroupStatic>,
    buckets: Option<Vec<HashBucket>>,
    bucket_rows: HashMap<usize, HashBucket>,
    bucket_entries: HashMap<usize, Vec<HashEntry>>,
    full_hash_entries: Option<Vec<HashEntry>>,
    cache: VecDeque<GroupCore>,
    sequence_cache: VecDeque<SequenceGroupCore>,
    id_sequence_cache: VecDeque<IdSequenceGroupCore>,
    decoded_sequence_chunks: DecodedLaneCache,
    decoded_quality_chunks: DecodedLaneCache,
    compressed_scratch: Vec<u8>,
    ordinal_lengths: Option<OrdinalLengthIndex>,
}

impl Deref for RecordGroupStore
{
    type Target = RecordGroupStatic;

    fn deref(&self) -> &Self::Target
    {
        &self.shared
    }
}

impl Clone for RecordGroupStore
{
    /// Clone immutable metadata while deliberately starting with
    /// fresh worker-local caches. Use [`Self::fresh_worker`] when
    /// that intent should be explicit at the call site.
    fn clone(&self) -> Self
    {
        self.fresh_worker()
    }
}

/// Exact on-disk byte accounting for a record-group section.
///
/// Compressed lane byte counts include their eight-byte
/// compressed-length prefix. `section_header_bytes` excludes codec
/// dictionaries, which are reported separately. The accounted and
/// residual byte counts always sum to the section's `total_bytes`;
/// valid writer output has no residual bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RecordGroupSizeAccounting
{
    pub section_header_bytes: u64,
    pub dictionary_bytes: u64,
    pub group_header_bytes: u64,
    pub ids_bytes: u64,
    pub headers_bytes: u64,
    pub record_metadata_bytes: u64,
    pub sequence_metadata_bytes: u64,
    pub sequence_chunk_metadata_bytes: u64,
    pub sequence_payload_bytes: u64,
    pub quality_chunk_metadata_bytes: u64,
    pub quality_payload_bytes: u64,
    /// Packed ordinal-length payload bytes.
    pub length_index_payload_bytes: u64,
    /// Fixed-size ordinal-length page-directory bytes.
    pub length_index_directory_bytes: u64,
    /// SFLI footer bytes.
    pub length_index_footer_bytes: u64,
    /// Uncompressed `u32` length bytes represented by the index.
    /// Diagnostic only; it is not part of on-disk reconciliation.
    pub length_index_logical_bytes: u64,
    pub length_index_fixed_pages: u64,
    pub length_index_packed_pages: u64,
    pub group_table_bytes: u64,
    pub hash_header_bytes: u64,
    pub hash_bucket_bytes: u64,
    pub hash_entry_bytes: u64,
    /// Fixed-size checksummed accounting summary. Present in v6+.
    pub accounting_footer_bytes: u64,
    pub accounted_bytes: u64,
    pub residual_bytes: u64,
}

impl RecordGroupSizeAccounting
{
    pub(crate) fn group_payload_bytes(&self) -> io::Result<u64>
    {
        checked_sum_bytes(&[
            self.group_header_bytes,
            self.ids_bytes,
            self.headers_bytes,
            self.record_metadata_bytes,
            self.sequence_metadata_bytes,
            self.sequence_chunk_metadata_bytes,
            self.sequence_payload_bytes,
            self.quality_chunk_metadata_bytes,
            self.quality_payload_bytes,
        ])
    }

    fn component_bytes(&self) -> io::Result<u64>
    {
        checked_sum_bytes(&[
            self.section_header_bytes,
            self.dictionary_bytes,
            self.group_payload_bytes()?,
            self.length_index_payload_bytes,
            self.length_index_directory_bytes,
            self.length_index_footer_bytes,
            self.group_table_bytes,
            self.hash_header_bytes,
            self.hash_bucket_bytes,
            self.hash_entry_bytes,
            self.accounting_footer_bytes,
        ])
    }

    fn add_group(&mut self, group: &Self) -> io::Result<()>
    {
        for (total, value) in [
            (&mut self.group_header_bytes, group.group_header_bytes),
            (&mut self.ids_bytes, group.ids_bytes),
            (&mut self.headers_bytes, group.headers_bytes),
            (&mut self.record_metadata_bytes, group.record_metadata_bytes),
            (
                &mut self.sequence_metadata_bytes,
                group.sequence_metadata_bytes,
            ),
            (
                &mut self.sequence_chunk_metadata_bytes,
                group.sequence_chunk_metadata_bytes,
            ),
            (
                &mut self.sequence_payload_bytes,
                group.sequence_payload_bytes,
            ),
            (
                &mut self.quality_chunk_metadata_bytes,
                group.quality_chunk_metadata_bytes,
            ),
            (&mut self.quality_payload_bytes, group.quality_payload_bytes),
        ] {
            add_accounted_bytes(total, value)?;
        }
        Ok(())
    }
}

fn checked_sum_bytes(values: &[u64]) -> io::Result<u64>
{
    values.iter().try_fold(0u64, |total, &value| {
        total.checked_add(value).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group size accounting overflow",
            )
        })
    })
}

fn add_accounted_bytes(total: &mut u64, value: u64) -> io::Result<()>
{
    *total = total.checked_add(value).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "record-group size accounting overflow",
        )
    })?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct CompressedLaneAccounting
{
    payload_offset: u64,
    compressed_bytes: u64,
    total_bytes: u64,
}

fn account_compressed_lane<R>(
    input: &mut R,
    payload_end: u64,
    description: &str,
) -> io::Result<CompressedLaneAccounting>
where
    R: Read + Seek,
{
    let compressed_bytes = read_u64(input)?;
    let payload_offset = input.stream_position()?;
    let lane_end =
        payload_offset
            .checked_add(compressed_bytes)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("record-group {description} lane range overflow"),
                )
            })?;
    if lane_end > payload_end {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("record-group {description} lane exceeds its group"),
        ));
    }
    input.seek(SeekFrom::Start(lane_end))?;
    Ok(CompressedLaneAccounting {
        payload_offset,
        compressed_bytes,
        total_bytes: COMPRESSED_LANE_PREFIX_BYTES
            .checked_add(compressed_bytes)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group compressed lane size overflow",
                )
            })?,
    })
}

#[derive(Debug, Clone, Copy)]
struct ChunkLaneAccounting
{
    metadata_bytes: u64,
    payload_bytes: u64,
    uncompressed_bytes: u64,
}

fn account_chunked_lane<R>(
    input: &mut R,
    chunk_count: usize,
    payload_end: u64,
    description: &str,
) -> io::Result<ChunkLaneAccounting>
where
    R: Read + Seek,
{
    let metadata_bytes = u64::try_from(chunk_count)
        .ok()
        .and_then(|count| count.checked_mul(CHUNK_TABLE_ROW_BYTES))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("record-group {description} chunk table is too large"),
            )
        })?;
    let table_end = input
        .stream_position()?
        .checked_add(metadata_bytes)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("record-group {description} chunk table overflow"),
            )
        })?;
    if table_end > payload_end {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("record-group {description} chunk table exceeds its group"),
        ));
    }

    let mut uncompressed_bytes = 0u64;
    let mut compressed_bytes = 0u64;
    for _ in 0..chunk_count {
        add_accounted_bytes(
            &mut uncompressed_bytes,
            u64::from(read_u32(input)?),
        )?;
        add_accounted_bytes(
            &mut compressed_bytes,
            u64::from(read_u32(input)?),
        )?;
    }
    debug_assert_eq!(input.stream_position()?, table_end);

    let chunk_payload_end =
        table_end.checked_add(compressed_bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("record-group {description} chunk payload overflow"),
            )
        })?;
    if chunk_payload_end > payload_end {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("record-group {description} chunks exceed their group"),
        ));
    }
    input.seek(SeekFrom::Start(chunk_payload_end))?;
    Ok(ChunkLaneAccounting {
        metadata_bytes,
        payload_bytes: compressed_bytes,
        uncompressed_bytes,
    })
}

#[derive(Debug, Clone, Copy)]
pub struct RecordGroupQueryHit
{
    pub query_index: usize,
    pub group_index: usize,
    pub ordinal: u32,
}

impl RecordGroupStore
{
    pub fn from_reader<R>(input: &mut R, offset: u64) -> io::Result<Self>
    where
        R: Read + Seek,
    {
        let file_len = input.seek(SeekFrom::End(0))?;
        input.seek(SeekFrom::Start(offset))?;
        expect_magic(input, MAGIC)?;
        let version = read_u32(input)?;
        if version != LEGACY_VERSION
            && version != LENGTH_INDEX_VERSION
            && version != VERSION
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported record-group version",
            ));
        }
        let record_count = read_u64(input)?;
        let group_count = read_u32(input)? as usize;
        let has_qualities = read_u8(input)? != 0;
        let codecs = RecordGroupCodecs {
            ids: Arc::new(read_compression_config(input)?),
            headers: Arc::new(read_compression_config(input)?),
            sequences: Arc::new(read_compression_config(input)?),
            qualities: Arc::new(QualityCodec::from_file(
                read_compression_config(input)?,
            )?),
            metadata: Arc::new(read_compression_config(input)?),
        };
        let group_table_offset = read_u64(input)?;
        let hash_index_offset = read_u64(input)?;
        let length_index_footer_offset = if version >= LENGTH_INDEX_VERSION {
            read_u64(input)?
        } else {
            0
        };
        let accounting_footer_offset = if version >= VERSION {
            read_u64(input)?
        } else {
            0
        };
        let header_end = input.stream_position()?;
        let dictionary_bytes = record_group_dictionary_bytes(&codecs)?;
        let section_header_bytes = header_end
            .checked_sub(offset)
            .and_then(|bytes| bytes.checked_sub(dictionary_bytes))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group section header size is inconsistent",
                )
            })?;

        let group_table_bytes = u64::try_from(group_count)
            .ok()
            .and_then(|count| count.checked_mul(GROUP_TABLE_ROW_BYTES))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group table is too large",
                )
            })?;
        let expected_group_table_end = group_table_offset
            .checked_add(group_table_bytes)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group table offset overflow",
                )
            })?;
        if expected_group_table_end > file_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group table exceeds the input length",
            ));
        }

        input.seek(SeekFrom::Start(group_table_offset))?;
        let mut groups = Vec::with_capacity(group_count);
        // The hash header normally follows the group directory. A bounded
        // buffer covers both on a cold open, including through generic
        // readers.
        let capacity = group_table_bytes
            .saturating_add(HASH_HEADER_BYTES)
            .min(64 * 1024) as usize;
        let mut directory =
            std::io::BufReader::with_capacity(capacity, &mut *input);
        for _ in 0..group_count {
            groups.push(GroupMeta {
                first_ordinal: read_u32(&mut directory)?,
                record_count: read_u32(&mut directory)?,
                payload_offset: read_u64(&mut directory)?,
                payload_len: read_u64(&mut directory)?,
                sequences_len: read_u32(&mut directory)?,
                sequence_metadata_len: read_u32(&mut directory)?,
                sequence_metadata_offset: read_u64(&mut directory)?,
                sequence_metadata_compressed_len: read_u32(&mut directory)?,
                sequence_chunk_count: read_u32(&mut directory)?,
                fixed_sequence_len: read_u32(&mut directory)?,
            });
        }
        let mut expected_first_ordinal = 0u64;
        for group in &groups {
            if u64::from(group.first_ordinal) != expected_first_ordinal {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group ordinal ranges are not contiguous",
                ));
            }
            expected_first_ordinal = expected_first_ordinal
                .checked_add(u64::from(group.record_count))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group ordinal range overflow",
                    )
                })?;
            let payload_end = group
                .payload_offset
                .checked_add(group.payload_len)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group payload range overflow",
                    )
                })?;
            if payload_end > file_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group payload exceeds the input length",
                ));
            }
            let sequence_metadata_end = group
                .sequence_metadata_offset
                .checked_add(u64::from(group.sequence_metadata_compressed_len))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group sequence metadata range overflow",
                    )
                })?;
            let sequence_table_end = u64::from(group.sequence_chunk_count)
                .checked_mul(8)
                .and_then(|table_bytes| {
                    sequence_metadata_end.checked_add(table_bytes)
                })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group sequence table range overflow",
                    )
                })?;
            if group.sequence_metadata_offset < group.payload_offset
                || sequence_table_end > payload_end
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group sequence directory exceeds its payload",
                ));
            }
        }
        if expected_first_ordinal != record_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group counts do not match the file record count",
            ));
        }

        let hash_fingerprint_policy =
            HashFingerprintPolicy::for_record_group_version(version);
        // A v5 writer with hashing disabled places the section footer
        // immediately after the group table and stores a zero hash offset.
        // The group-table-end check preserves the historically valid test
        // case in which an indexed empty section itself begins at offset
        // zero.
        let section_data_end = if version >= VERSION {
            accounting_footer_offset
        } else {
            offset
        };
        let hash_index_present = !(version >= LENGTH_INDEX_VERSION
            && hash_index_offset == 0
            && expected_group_table_end == section_data_end);
        let (
            bucket_count,
            entry_count,
            hash_header_end,
            hash_entries_offset,
            hash_index_end,
            hash_entry_row_bytes,
        ) = if hash_index_present {
            if expected_group_table_end != hash_index_offset {
                directory.seek(SeekFrom::Start(hash_index_offset))?;
            }
            let mut magic = [0u8; 4];
            directory.read_exact(&mut magic)?;
            let hash_entry_row_bytes = hash_deltas::row_bytes(magic, version)?;
            let bucket_count = read_u32(&mut directory)? as usize;
            let entry_count = usize::try_from(read_u64(&mut directory)?)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group hash entry count exceeds platform limits",
                    )
                })?;
            if !bucket_count.is_power_of_two()
                || bucket_count > entry_count.max(1)
                || u64::try_from(entry_count).unwrap_or(u64::MAX) > record_count
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group hash index counts are inconsistent",
                ));
            }
            let hash_header_end = directory.stream_position()?;
            let bucket_table_bytes = u64::try_from(bucket_count)
                .ok()
                .and_then(|count| count.checked_mul(HASH_BUCKET_ROW_BYTES))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group hash bucket table is too large",
                    )
                })?;
            let entry_table_bytes = u64::try_from(entry_count)
                .ok()
                .and_then(|count| count.checked_mul(hash_entry_row_bytes))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group hash entry table is too large",
                    )
                })?;
            let hash_entries_offset = hash_header_end
                .checked_add(bucket_table_bytes)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group hash entry offset overflow",
                    )
                })?;
            let hash_index_end = hash_entries_offset
                .checked_add(entry_table_bytes)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group hash index length overflow",
                    )
                })?;
            if hash_index_end > file_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group hash index exceeds the input length",
                ));
            }
            (
                bucket_count,
                entry_count,
                hash_header_end,
                hash_entries_offset,
                hash_index_end,
                hash_entry_row_bytes,
            )
        } else {
            (0, 0, 0, 0, 0, 0)
        };
        let ordinal_lengths = if length_index_footer_offset == 0 {
            None
        } else {
            let index = OrdinalLengthIndex::read_from(
                input,
                length_index_footer_offset,
                record_count,
            )?;
            let length_index_end = length_index_footer_offset
                .checked_add(ORDINAL_LENGTH_FOOTER_BYTES as u64)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ordinal-length index range overflow",
                    )
                })?;
            if length_index_end != group_table_offset {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ordinal-length index does not end at the group table",
                ));
            }
            let group_payload_end = groups
                .iter()
                .map(|group| {
                    group.payload_offset.saturating_add(group.payload_len)
                })
                .max()
                .unwrap_or(index.payload_offset());
            if index.payload_offset() < group_payload_end {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ordinal-length index overlaps a record-group payload",
                ));
            }
            Some(index)
        };
        let has_accounting_summary = version >= VERSION;
        let mut persisted_accounting = if !has_accounting_summary {
            None
        } else {
            let accounting_end = accounting_footer_offset
                .checked_add(RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group accounting footer range overflow",
                    )
                })?;
            if accounting_end != offset {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group accounting footer is not adjacent to the section header",
                ));
            }
            let expected_accounting_offset = if hash_index_present {
                hash_index_end
            } else {
                expected_group_table_end
            };
            if accounting_footer_offset != expected_accounting_offset {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group accounting footer does not follow the section data",
                ));
            }
            Some(read_accounting_summary(input, accounting_footer_offset)?)
        };
        let data_start = groups
            .iter()
            .map(|group| group.payload_offset)
            .chain(
                ordinal_lengths
                    .as_ref()
                    .map(OrdinalLengthIndex::payload_offset),
            )
            .chain([group_table_offset, offset])
            .chain(hash_index_present.then_some(hash_index_offset))
            .chain(has_accounting_summary.then_some(accounting_footer_offset))
            .min()
            .unwrap_or(offset);
        let data_end = groups
            .iter()
            .map(|group| group.payload_offset.saturating_add(group.payload_len))
            .chain(ordinal_lengths.as_ref().map(|index| {
                index
                    .footer_offset()
                    .saturating_add(ORDINAL_LENGTH_FOOTER_BYTES as u64)
            }))
            .chain([expected_group_table_end, hash_index_end, header_end])
            .chain(has_accounting_summary.then_some(
                accounting_footer_offset.saturating_add(
                    RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64,
                ),
            ))
            .max()
            .unwrap_or(header_end);

        let total_bytes = data_end.saturating_sub(data_start);
        if let Some(accounting) = persisted_accounting.as_mut() {
            accounting.accounted_bytes = accounting.component_bytes()?;
            accounting.residual_bytes = total_bytes
                .checked_sub(accounting.accounted_bytes)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group accounting exceeds the section length",
                    )
                })?;
        }

        let shared = Arc::new(RecordGroupStatic {
            offset,
            total_bytes,
            section_header_bytes,
            dictionary_bytes,
            record_count,
            has_qualities,
            codecs,
            groups,
            hash_index_offset,
            hash_buckets_offset: hash_header_end,
            hash_entries_offset,
            hash_bucket_count: bucket_count,
            hash_entry_count: entry_count,
            hash_entry_row_bytes,
            hash_fingerprint_policy,
            hash_index_present,
            ordinal_lengths: ordinal_lengths.clone(),
            persisted_accounting,
        });

        shared.validate_persisted_accounting()?;

        Ok(Self {
            shared,
            read_ahead: None,
            buckets: None,
            bucket_rows: HashMap::new(),
            bucket_entries: HashMap::new(),
            full_hash_entries: None,
            cache: VecDeque::new(),
            sequence_cache: VecDeque::new(),
            id_sequence_cache: VecDeque::new(),
            decoded_sequence_chunks: DecodedLaneCache::default(),
            decoded_quality_chunks: DecodedLaneCache::default(),
            compressed_scratch: Vec::new(),
            ordinal_lengths,
        })
    }

    /// Create a cheap worker-local store over the same validated
    /// section metadata.
    ///
    /// Hash, group-core, decoded-lane, and scratch caches start
    /// empty. The configured decoded-lane cache limits are copied
    /// so callers can tune a coordinator before creating its
    /// workers without sharing mutable cache state between
    /// threads.
    pub fn fresh_worker(&self) -> Self
    {
        let mut decoded_sequence_chunks = DecodedLaneCache::default();
        decoded_sequence_chunks
            .set_max_bytes(self.decoded_sequence_chunks.max_bytes);
        let mut decoded_quality_chunks = DecodedLaneCache::default();
        decoded_quality_chunks
            .set_max_bytes(self.decoded_quality_chunks.max_bytes);

        Self {
            shared: Arc::clone(&self.shared),
            read_ahead: self.read_ahead.clone(),
            buckets: None,
            bucket_rows: HashMap::new(),
            bucket_entries: HashMap::new(),
            full_hash_entries: None,
            cache: VecDeque::new(),
            sequence_cache: VecDeque::new(),
            id_sequence_cache: VecDeque::new(),
            decoded_sequence_chunks,
            decoded_quality_chunks,
            compressed_scratch: Vec::new(),
            // Cloning the coordinator's cache-free index preserves a
            // caller-tuned budget while still sharing only immutable page
            // metadata and starting with no decoded pages.
            ordinal_lengths: self.ordinal_lengths.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn shares_static_metadata_with(&self, other: &Self) -> bool
    {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    pub fn len(&self) -> usize
    {
        usize::try_from(self.record_count).unwrap_or(usize::MAX)
    }

    /// Sets the maximum decoded bytes retained independently for each
    /// sequence and quality lane cache. A value of zero disables
    /// decoded chunk caching without changing range-read
    pub fn set_decoded_lane_cache_max_bytes(&mut self, max_bytes: usize)
    {
        self.decoded_sequence_chunks.set_max_bytes(max_bytes);
        self.decoded_quality_chunks.set_max_bytes(max_bytes);
    }

    /// Returns the per-lane decoded chunk-cache budget.
    pub fn decoded_lane_cache_max_bytes(&self) -> usize
    {
        self.decoded_sequence_chunks.max_bytes
    }

    fn with_sequence_decode_state<T>(
        &mut self,
        operation: impl FnOnce(
            &mut Self,
            &mut DecodedLaneCache,
            &mut Vec<u8>,
        ) -> io::Result<T>,
    ) -> io::Result<T>
    {
        let mut cache = std::mem::take(&mut self.decoded_sequence_chunks);
        let mut compressed = std::mem::take(&mut self.compressed_scratch);
        let result = operation(self, &mut cache, &mut compressed);
        self.decoded_sequence_chunks = cache;
        self.compressed_scratch = compressed;
        result
    }

    pub fn has_qualities(&self) -> bool
    {
        self.has_qualities
    }

    pub fn section_offset(&self) -> u64
    {
        self.offset
    }

    pub fn total_bytes(&self) -> u64
    {
        self.total_bytes
    }

    /// Returns persisted accounting when available, falling back to
    /// the exact directory scan for older record-group versions.
    pub(crate) fn size_accounting_fast<R>(
        &self,
        input: &mut R,
    ) -> io::Result<RecordGroupSizeAccounting>
    where
        R: Read + Seek,
    {
        self.persisted_accounting
            .map_or_else(|| self.size_accounting(input), Ok)
    }

    /// Scans record-group lane directories without decompressing
    /// payloads and returns exact on-disk byte accounting for the
    /// section. For v6+, the scan must exactly match the persisted
    /// checksummed summary.
    pub(crate) fn size_accounting<R>(
        &self,
        input: &mut R,
    ) -> io::Result<RecordGroupSizeAccounting>
    where
        R: Read + Seek,
    {
        let group_table_bytes = u64::try_from(self.groups.len())
            .ok()
            .and_then(|count| count.checked_mul(GROUP_TABLE_ROW_BYTES))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group table size overflow",
                )
            })?;
        let hash_bucket_bytes = u64::try_from(self.hash_bucket_count)
            .ok()
            .and_then(|count| count.checked_mul(HASH_BUCKET_ROW_BYTES))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group hash bucket size overflow",
                )
            })?;
        let hash_entry_bytes = u64::try_from(self.hash_entry_count)
            .ok()
            .and_then(|count| count.checked_mul(self.hash_entry_row_bytes))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group hash entry size overflow",
                )
            })?;
        let mut accounting = RecordGroupSizeAccounting {
            section_header_bytes: self.section_header_bytes,
            dictionary_bytes: self.dictionary_bytes,
            group_table_bytes,
            hash_header_bytes: if self.hash_index_present {
                HASH_HEADER_BYTES
            } else {
                0
            },
            hash_bucket_bytes,
            hash_entry_bytes,
            accounting_footer_bytes: self
                .persisted_accounting
                .map_or(0, |_| RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64),
            ..RecordGroupSizeAccounting::default()
        };
        if let Some(index) = &self.shared.ordinal_lengths {
            accounting.length_index_payload_bytes = index.payload_bytes();
            accounting.length_index_directory_bytes = index.directory_bytes();
            accounting.length_index_footer_bytes =
                ORDINAL_LENGTH_FOOTER_BYTES as u64;
            accounting.length_index_logical_bytes = self
                .record_count
                .checked_mul(size_of::<u32>() as u64)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ordinal-length logical size overflow",
                    )
                })?;
            accounting.length_index_fixed_pages =
                index.fixed_page_count() as u64;
            accounting.length_index_packed_pages =
                index.packed_page_count() as u64;
            let accounted_index_bytes = checked_sum_bytes(&[
                accounting.length_index_payload_bytes,
                accounting.length_index_directory_bytes,
                accounting.length_index_footer_bytes,
            ])?;
            if accounted_index_bytes != index.total_bytes()? {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ordinal-length index accounting does not reconcile",
                ));
            }
        }

        for group in &self.groups {
            let payload_end = group
                .payload_offset
                .checked_add(group.payload_len)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group payload range overflow",
                    )
                })?;
            input.seek(SeekFrom::Start(group.payload_offset))?;
            expect_magic(input, GROUP_MAGIC)?;
            let record_count = read_u32(input)?;
            let _ids_len = read_u64(input)?;
            let _headers_len = read_u64(input)?;
            let sequences_len = read_u64(input)?;
            let qualities_len = read_u64(input)?;
            let _record_metadata_len = read_u64(input)?;
            let sequence_metadata_len = read_u64(input)?;
            let sequence_chunk_count = read_u32(input)? as usize;
            let quality_chunk_count = read_u32(input)? as usize;

            let expected_header_end = group
                .payload_offset
                .checked_add(GROUP_HEADER_BYTES)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group header range overflow",
                    )
                })?;
            if input.stream_position()? != expected_header_end
                || expected_header_end > payload_end
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group header exceeds its payload",
                ));
            }
            if record_count != group.record_count
                || sequences_len != u64::from(group.sequences_len)
                || sequence_metadata_len
                    != u64::from(group.sequence_metadata_len)
                || sequence_chunk_count != group.sequence_chunk_count as usize
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group header does not match its table row",
                ));
            }

            let ids = account_compressed_lane(input, payload_end, "ID")?;
            let headers =
                account_compressed_lane(input, payload_end, "header")?;
            let record_metadata =
                account_compressed_lane(input, payload_end, "metadata")?;
            let sequence_metadata = account_compressed_lane(
                input,
                payload_end,
                "sequence metadata",
            )?;
            if sequence_metadata.payload_offset
                != group.sequence_metadata_offset
                || sequence_metadata.compressed_bytes
                    != u64::from(group.sequence_metadata_compressed_len)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group sequence metadata does not match its table row",
                ));
            }

            let sequences = account_chunked_lane(
                input,
                sequence_chunk_count,
                payload_end,
                "sequence",
            )?;
            if sequences.uncompressed_bytes != sequences_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group sequence chunks do not cover their lane",
                ));
            }
            let qualities = account_chunked_lane(
                input,
                quality_chunk_count,
                payload_end,
                "quality",
            )?;
            if qualities.uncompressed_bytes != qualities_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group quality chunks do not cover their lane",
                ));
            }
            if input.stream_position()? != payload_end {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group payload length does not match its lanes",
                ));
            }

            let accounted_group_bytes = checked_sum_bytes(&[
                GROUP_HEADER_BYTES,
                ids.total_bytes,
                headers.total_bytes,
                record_metadata.total_bytes,
                sequence_metadata.total_bytes,
                sequences.metadata_bytes,
                sequences.payload_bytes,
                qualities.metadata_bytes,
                qualities.payload_bytes,
            ])?;
            if accounted_group_bytes != group.payload_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group payload accounting does not reconcile",
                ));
            }

            add_accounted_bytes(
                &mut accounting.group_header_bytes,
                GROUP_HEADER_BYTES,
            )?;
            add_accounted_bytes(&mut accounting.ids_bytes, ids.total_bytes)?;
            add_accounted_bytes(
                &mut accounting.headers_bytes,
                headers.total_bytes,
            )?;
            add_accounted_bytes(
                &mut accounting.record_metadata_bytes,
                record_metadata.total_bytes,
            )?;
            add_accounted_bytes(
                &mut accounting.sequence_metadata_bytes,
                sequence_metadata.total_bytes,
            )?;
            add_accounted_bytes(
                &mut accounting.sequence_chunk_metadata_bytes,
                sequences.metadata_bytes,
            )?;
            add_accounted_bytes(
                &mut accounting.sequence_payload_bytes,
                sequences.payload_bytes,
            )?;
            add_accounted_bytes(
                &mut accounting.quality_chunk_metadata_bytes,
                qualities.metadata_bytes,
            )?;
            add_accounted_bytes(
                &mut accounting.quality_payload_bytes,
                qualities.payload_bytes,
            )?;
        }

        accounting.accounted_bytes = accounting.component_bytes()?;
        accounting.residual_bytes = self
            .total_bytes
            .checked_sub(accounting.accounted_bytes)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group components exceed the section size",
                )
            })?;
        if let Some(expected) = self.persisted_accounting
            && accounting != expected
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "exact record-group accounting does not match the persisted summary",
            ));
        }
        Ok(accounting)
    }

    pub fn group_count(&self) -> usize
    {
        self.groups.len()
    }

    pub fn group_ordinal_ranges(&self) -> Vec<(usize, usize)>
    {
        self.group_ranges_with_sequence_bytes()
            .map(|(range, _)| (range.start, range.end))
            .collect()
    }

    /// Group boundaries and uncompressed sequence sizes in archive
    /// order.
    pub fn group_ranges_with_sequence_bytes(
        &self,
    ) -> impl Iterator<Item = (std::ops::Range<usize>, u32)> + '_
    {
        self.groups.iter().map(|group| {
            let start = group.first_ordinal as usize;
            (
                start..start.saturating_add(group.record_count as usize),
                group.sequences_len,
            )
        })
    }

    pub fn hash_entry_count(&self) -> usize
    {
        self.hash_entry_count
    }

    pub fn hash_bucket_count(&self) -> usize
    {
        self.hash_bucket_count
    }

    pub fn lookup_ordinal<R>(
        &mut self,
        input: &mut R,
        id: &str,
    ) -> io::Result<Option<u32>>
    where
        R: Read + Seek,
    {
        if self.hash_bucket_count == 0 {
            return Ok(None);
        }
        let hash = xxh3_64(id.as_bytes());
        let bucket_idx = (hash % self.hash_bucket_count as u64) as usize;
        let fingerprint = self.hash_fingerprint_policy.fingerprint(hash);
        let candidates = self
            .load_hash_bucket_entries(input, bucket_idx)?
            .iter()
            .filter(|entry| entry.fingerprint == fingerprint)
            .map(|entry| entry.ordinal)
            .collect::<Vec<_>>();
        for ordinal in candidates {
            let candidate_id = self.id_by_ordinal(input, ordinal)?;
            if candidate_id.as_bytes() == id.as_bytes() {
                return Ok(Some(ordinal));
            }
        }
        Ok(None)
    }

    pub fn lookup_ordinals<R>(
        &mut self,
        input: &mut R,
        ids: &[&str],
    ) -> io::Result<Vec<Option<u32>>>
    where
        R: Read + Seek,
    {
        if ids.is_empty() || self.hash_bucket_count == 0 {
            return Ok(vec![None; ids.len()]);
        }

        let candidates = self.lookup_candidate_ordinals(input, ids)?;
        let mut hits = Vec::new();
        for (query_idx, ordinals) in candidates.into_iter().enumerate() {
            for ordinal in ordinals {
                hits.push((
                    self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                    query_idx,
                ));
            }
        }
        hits.sort_unstable_by_key(|(group_idx, ordinal, query_idx)| {
            (*group_idx, *ordinal, *query_idx)
        });
        self.advise_id_groups(hits.iter().map(|hit| hit.0), false);

        let mut out = vec![None; ids.len()];
        let mut cursor = 0usize;
        while cursor < hits.len() {
            let group_idx = hits[cursor].0;
            let first_ordinal = self.groups[group_idx].first_ordinal;
            let core = self.load_group_id_sequence_core(input, group_idx)?;

            while cursor < hits.len() && hits[cursor].0 == group_idx {
                let (_, ordinal, query_idx) = hits[cursor];
                if out[query_idx].is_none() {
                    let local = (ordinal - first_ordinal) as usize;
                    let meta = core.records[local];
                    if slice(&core.ids, meta.id_start, meta.id_len)
                        == ids[query_idx].as_bytes()
                    {
                        out[query_idx] = Some(ordinal);
                    }
                }
                cursor += 1;
            }
        }
        Ok(out)
    }

    fn advise_id_groups(
        &self,
        indices: impl ExactSizeIterator<Item = usize>,
        with_sequences: bool,
    )
    {
        if indices.len() >= 16
            && let Some(ahead) = &self.read_ahead
        {
            let mut previous = None;
            let ranges = indices
                .filter(|&index| previous.replace(index) != Some(index))
                .filter(|&index| {
                    !self
                        .id_sequence_cache
                        .iter()
                        .any(|core| core.group_index == index)
                        && !self
                            .cache
                            .iter()
                            .any(|core| core.group_index == index)
                })
                .map(|index| {
                    let g = &self.groups[index];
                    let end = g.sequence_payload_offset();
                    let end = if with_sequences {
                        end.saturating_add(64 * 1024)
                            .min(g.payload_offset + g.payload_len)
                    } else {
                        end
                    };
                    g.payload_offset..end
                });
            ahead.request_dense_ranges(ranges, 224 * 1024);
        }
    }

    fn lookup_candidate_ordinals<R>(
        &mut self,
        input: &mut R,
        ids: &[&str],
    ) -> io::Result<Vec<Vec<u32>>>
    where
        R: Read + Seek,
    {
        if ids.is_empty() || self.hash_bucket_count == 0 {
            return Ok(vec![Vec::new(); ids.len()]);
        }

        let mut queries = ids
            .iter()
            .enumerate()
            .map(|(position, id)| {
                let hash = xxh3_64(id.as_bytes());
                (
                    (hash % self.hash_bucket_count as u64) as usize,
                    self.hash_fingerprint_policy.fingerprint(hash),
                    position,
                )
            })
            .collect::<Vec<_>>();
        queries.sort_unstable_by_key(|query| query.0);
        let by_bucket = || queries.chunk_by(|a, b| a.0 == b.0);

        let sparse_read_bytes = by_bucket()
            .count()
            .saturating_mul(HASH_RANDOM_READ_AMPLIFICATION_BYTES);
        // The cache holds expanded entries. Compact rows reduce I/O, but
        // expanding the whole table still costs one HashEntry per ordinal.
        let decoded_bytes =
            self.hash_entry_count.saturating_mul(size_of::<HashEntry>());
        if decoded_bytes <= HASH_FULL_CACHE_MAX_BYTES
            && sparse_read_bytes >= decoded_bytes.saturating_mul(3)
        {
            self.load_full_hash_entries(input)?;
        } else if self.buckets.is_none()
            && sparse_read_bytes
                >= self
                    .hash_bucket_count
                    .saturating_mul(HASH_BUCKET_ROW_BYTES as usize)
        {
            self.load_hash_buckets(input)?;
        }

        if queries.len() >= 16
            && self.full_hash_entries.is_none()
            && let (Some(buckets), Some(ahead)) =
                (&self.buckets, &self.read_ahead)
        {
            // Only requested buckets are decoded. For a dense batch, the
            // kernel can fetch nearby rows before the first synchronous seek.
            let ranges = by_bucket()
                .map(|g| g[0].0)
                .filter(|index| !self.bucket_entries.contains_key(index))
                .map(|index| {
                    let bucket = buckets[index];
                    let start = self.hash_entries_offset
                        + u64::from(bucket.start) * self.hash_entry_row_bytes;
                    let len =
                        u64::from(bucket.count) * self.hash_entry_row_bytes;
                    start..start + len
                });
            ahead.request_dense_ranges(ranges, 64 * 1024);
        }

        let mut out = vec![Vec::new(); ids.len()];
        for group in by_bucket() {
            let entries = self.load_hash_bucket_entries(input, group[0].0)?;
            for &(_, fingerprint, position) in group {
                out[position].extend(
                    entries
                        .iter()
                        .filter(|entry| entry.fingerprint == fingerprint)
                        .map(|entry| entry.ordinal),
                );
            }
        }
        Ok(out)
    }

    fn load_hash_buckets<R>(&mut self, input: &mut R) -> io::Result<()>
    where
        R: Read + Seek,
    {
        if self.buckets.is_some() {
            return Ok(());
        }

        input.seek(SeekFrom::Start(self.hash_index_offset))?;
        expect_magic(input, hash_deltas::magic(self.hash_entry_row_bytes))?;
        let bucket_count = read_u32(input)? as usize;
        let entry_count = read_usize(input, "hash entry count")?;
        if bucket_count != self.hash_bucket_count
            || entry_count != self.hash_entry_count
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group hash index header changed while reading",
            ));
        }

        let mut buckets = Vec::with_capacity(bucket_count);
        let mut expected_start = 0usize;
        let mut block = [0u8; 4096];
        while buckets.len() < bucket_count {
            let rows = (bucket_count - buckets.len()).min(block.len() / 8);
            let bytes = &mut block[..rows * 8];
            input.read_exact(bytes)?;
            for row in bytes.as_chunks::<8>().0 {
                let start = u32::from_le_bytes(row[..4].try_into().unwrap());
                let count = u32::from_le_bytes(row[4..].try_into().unwrap());
                if start as usize != expected_start {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group hash bucket ranges are not contiguous",
                    ));
                }
                expected_start = expected_start
                    .checked_add(count as usize)
                    .filter(|&end| end <= self.hash_entry_count)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "record-group hash bucket exceeds the entry table",
                        )
                    })?;
                buckets.push(HashBucket { start, count });
            }
        }
        if expected_start != self.hash_entry_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group hash buckets do not cover the entry table",
            ));
        }
        self.bucket_rows.clear();
        self.buckets = Some(buckets);
        Ok(())
    }

    fn load_hash_bucket<R>(
        &mut self,
        input: &mut R,
        bucket_idx: usize,
    ) -> io::Result<HashBucket>
    where
        R: Read + Seek,
    {
        if bucket_idx >= self.hash_bucket_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group hash bucket is out of range",
            ));
        }
        if let Some(bucket) = self
            .buckets
            .as_ref()
            .and_then(|buckets| buckets.get(bucket_idx))
        {
            return Ok(*bucket);
        }
        if let Some(bucket) = self.bucket_rows.get(&bucket_idx) {
            return Ok(*bucket);
        }

        let table_bytes = self.hash_bucket_count.saturating_mul(8);
        if self
            .bucket_rows
            .len()
            .saturating_add(1)
            .saturating_mul(HASH_RANDOM_READ_AMPLIFICATION_BYTES)
            >= table_bytes
        {
            self.load_hash_buckets(input)?;
            return self
                .buckets
                .as_ref()
                .and_then(|buckets| buckets.get(bucket_idx))
                .copied()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group hash bucket is out of range",
                    )
                });
        }

        let byte_offset = u64::try_from(bucket_idx)
            .ok()
            .and_then(|index| index.checked_mul(8))
            .and_then(|offset| self.hash_buckets_offset.checked_add(offset))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group hash bucket offset overflow",
                )
            })?;
        input.seek(SeekFrom::Start(byte_offset))?;
        let bucket = HashBucket {
            start: read_u32(input)?,
            count: read_u32(input)?,
        };
        let end = (bucket.start as usize)
            .checked_add(bucket.count as usize)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group hash bucket range overflow",
                )
            })?;
        if end > self.hash_entry_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group hash bucket exceeds the entry table",
            ));
        }
        self.bucket_rows.insert(bucket_idx, bucket);
        Ok(bucket)
    }

    fn load_hash_bucket_entries<R>(
        &mut self,
        input: &mut R,
        bucket_idx: usize,
    ) -> io::Result<&[HashEntry]>
    where
        R: Read + Seek,
    {
        let bucket = self.load_hash_bucket(input, bucket_idx)?;
        let bucket_start = bucket.start as usize;
        let bucket_end = bucket_start
            .checked_add(bucket.count as usize)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group hash bucket range overflow",
                )
            })?;
        if bucket_end > self.hash_entry_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group hash bucket exceeds the entry table",
            ));
        }

        if let Some(entries) = self.full_hash_entries.as_ref() {
            return Ok(&entries[bucket_start..bucket_end]);
        }

        if !self.bucket_entries.contains_key(&bucket_idx) {
            let byte_offset = u64::from(bucket.start)
                .checked_mul(self.hash_entry_row_bytes)
                .and_then(|offset| self.hash_entries_offset.checked_add(offset))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group hash bucket offset overflow",
                    )
                })?;
            input.seek(SeekFrom::Start(byte_offset))?;
            let entries =
                self.read_hash_entries(input, bucket.count as usize)?;
            self.bucket_entries.insert(bucket_idx, entries);
        }

        Ok(self
            .bucket_entries
            .get(&bucket_idx)
            .map(Vec::as_slice)
            .unwrap_or_default())
    }

    fn load_full_hash_entries<R>(&mut self, input: &mut R) -> io::Result<()>
    where
        R: Read + Seek,
    {
        if self.full_hash_entries.is_some() {
            return Ok(());
        }
        self.load_hash_buckets(input)?;
        input.seek(SeekFrom::Start(self.hash_entries_offset))?;
        let entries = if self.hash_entry_row_bytes < HASH_ENTRY_ROW_BYTES {
            let mut entries = Vec::with_capacity(self.hash_entry_count);
            for bucket in self.buckets.as_deref().unwrap() {
                hash_deltas::read_bucket(
                    input,
                    bucket.count as usize,
                    self.hash_entry_row_bytes as usize,
                    self.record_count,
                    &mut entries,
                )?;
            }
            entries
        } else {
            self.read_hash_entries(input, self.hash_entry_count)?
        };
        self.bucket_entries.clear();
        self.full_hash_entries = Some(entries);
        Ok(())
    }

    fn read_hash_entries<R: Read>(
        &self,
        input: &mut R,
        count: usize,
    ) -> io::Result<Vec<HashEntry>>
    {
        let row_bytes =
            usize::try_from(self.hash_entry_row_bytes).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group hash row size exceeds platform limits",
                )
            })?;
        if self.hash_entry_row_bytes < HASH_ENTRY_ROW_BYTES {
            let mut entries = Vec::with_capacity(count);
            hash_deltas::read_bucket(
                input,
                count,
                row_bytes,
                self.record_count,
                &mut entries,
            )?;
            return Ok(entries);
        }
        // A sparse bucket and a full table share the same row format. Read
        // whole rows in blocks so temporary storage is independent of table
        // size.
        let mut encoded = [0u8; 3072];
        let mut entries = Vec::with_capacity(count);
        while entries.len() < count {
            let rows = (count - entries.len()).min(encoded.len() / row_bytes);
            let block = &mut encoded[..rows * row_bytes];
            input.read_exact(block)?;
            for bytes in block.chunks_exact(row_bytes) {
                let entry = match self.hash_fingerprint_policy {
                    HashFingerprintPolicy::LegacyFp32 => HashEntry {
                        fingerprint: u32::from_le_bytes(
                            bytes[..4].try_into().unwrap(),
                        ),
                        ordinal: u32::from_le_bytes(
                            bytes[4..8].try_into().unwrap(),
                        ),
                    },
                    HashFingerprintPolicy::Fp16 => HashEntry {
                        fingerprint: u32::from(u16::from_le_bytes(
                            bytes[..2].try_into().unwrap(),
                        )),
                        ordinal: u32::from_le_bytes(
                            bytes[2..6].try_into().unwrap(),
                        ),
                    },
                };
                if u64::from(entry.ordinal) >= self.record_count {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group hash entry ordinal is out of range",
                    ));
                }
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    pub fn lookup_query_hits_by_group<R>(
        &mut self,
        input: &mut R,
        ids: &[&str],
    ) -> io::Result<Vec<RecordGroupQueryHit>>
    where
        R: Read + Seek,
    {
        let candidates = self.lookup_candidate_ordinals(input, ids)?;
        let mut hits = Vec::new();
        for (query_index, ordinals) in candidates.into_iter().enumerate() {
            for ordinal in ordinals {
                hits.push(RecordGroupQueryHit {
                    query_index,
                    group_index: self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                });
            }
        }
        hits.sort_unstable_by_key(|hit| (hit.query_index, hit.ordinal));
        hits.dedup_by_key(|hit| (hit.query_index, hit.ordinal));
        Ok(hits)
    }

    pub fn id_by_ordinal<R>(
        &mut self,
        input: &mut R,
        ordinal: u32,
    ) -> io::Result<String>
    where
        R: Read + Seek,
    {
        let group_idx = self.group_index_for_ordinal(ordinal)?;
        let first_ordinal = self.groups[group_idx].first_ordinal;
        let group = self.load_group_id_sequence_core(input, group_idx)?;
        let local = (ordinal - first_ordinal) as usize;
        let meta = group.records[local];
        let bytes = &group.ids
            [meta.id_start as usize..(meta.id_start + meta.id_len) as usize];
        String::from_utf8(bytes.to_vec()).map_err(|err| {
            io::Error::new(io::ErrorKind::InvalidData, err.to_string())
        })
    }

    pub fn sequence_by_ordinal<R>(
        &mut self,
        input: &mut R,
        ordinal: u32,
    ) -> io::Result<Option<Sequence>>
    where
        R: Read + Seek,
    {
        self.sequence_by_ordinal_projected(
            input, ordinal, true, true, true, true,
        )
    }

    pub(crate) fn sequence_by_ordinal_projected<R>(
        &mut self,
        input: &mut R,
        ordinal: u32,
        include_id: bool,
        include_header: bool,
        include_sequence: bool,
        include_scores: bool,
    ) -> io::Result<Option<Sequence>>
    where
        R: Read + Seek,
    {
        if ordinal as u64 >= self.record_count {
            return Ok(None);
        }

        if !(include_id || include_header || include_sequence || include_scores)
        {
            return Ok(Some(Sequence {
                id: None,
                header: None,
                sequence: None,
                scores: None,
                offset: 0,
            }));
        }

        let group_idx = self.group_index_for_ordinal(ordinal)?;
        let first_ordinal = self.groups[group_idx].first_ordinal;
        let sequence_codec = self.codecs.sequences.clone();
        let quality_codec = self.codecs.qualities.clone();

        let mut sequence_chunk_cache =
            std::mem::take(&mut self.decoded_sequence_chunks);
        let mut quality_chunk_cache =
            std::mem::take(&mut self.decoded_quality_chunks);
        let mut compressed_scratch =
            std::mem::take(&mut self.compressed_scratch);

        let result = if include_header || include_scores {
            (|| {
                let group = self.load_group_core(input, group_idx)?;
                let local = (ordinal - first_ordinal) as usize;
                let meta = group.records[local];
                let id = include_id.then(|| {
                    slice(&group.ids, meta.id_start, meta.id_len).to_vec()
                });
                let header =
                    (include_header && meta.header_len != 0).then(|| {
                        slice(
                            &group.headers,
                            meta.header_start,
                            meta.header_len,
                        )
                        .to_vec()
                    });
                let sequence = if include_sequence {
                    sequence_chunk_cache
                        .prepare(group_idx, group.sequence_chunks.len());
                    Some(read_lane_range_cached(
                        input,
                        &sequence_codec,
                        &group.sequence_chunks,
                        meta.sequence_start,
                        meta.sequence_len,
                        &mut sequence_chunk_cache,
                        &mut compressed_scratch,
                    )?)
                } else {
                    None
                };
                let scores = if include_scores && meta.quality_len != 0 {
                    quality_chunk_cache
                        .prepare(group_idx, group.quality_chunks.len());
                    Some(read_lane_range_cached(
                        input,
                        &quality_codec,
                        &group.quality_chunks,
                        meta.quality_start,
                        meta.quality_len,
                        &mut quality_chunk_cache,
                        &mut compressed_scratch,
                    )?)
                } else {
                    None
                };
                Ok(Some(Sequence {
                    id,
                    header,
                    sequence,
                    scores,
                    offset: 0,
                }))
            })()
        } else if include_id {
            (|| {
                let group =
                    self.load_group_id_sequence_core(input, group_idx)?;
                let local = (ordinal - first_ordinal) as usize;
                let meta = group.records[local];
                let id = Some(
                    slice(&group.ids, meta.id_start, meta.id_len).to_vec(),
                );
                let sequence = if include_sequence {
                    sequence_chunk_cache
                        .prepare(group_idx, group.sequence_chunks.len());
                    Some(read_lane_range_cached(
                        input,
                        &sequence_codec,
                        &group.sequence_chunks,
                        meta.sequence_start,
                        meta.sequence_len,
                        &mut sequence_chunk_cache,
                        &mut compressed_scratch,
                    )?)
                } else {
                    None
                };
                Ok(Some(Sequence {
                    id,
                    header: None,
                    sequence,
                    scores: None,
                    offset: 0,
                }))
            })()
        } else {
            (|| {
                let group = self.load_group_sequence_core(input, group_idx)?;
                let local = (ordinal - first_ordinal) as usize;
                let meta = group.record(local);
                sequence_chunk_cache
                    .prepare(group_idx, group.sequence_chunks.len());
                let sequence = read_lane_range_cached(
                    input,
                    &sequence_codec,
                    &group.sequence_chunks,
                    meta.sequence_start,
                    meta.sequence_len,
                    &mut sequence_chunk_cache,
                    &mut compressed_scratch,
                )?;
                Ok(Some(Sequence {
                    id: None,
                    header: None,
                    sequence: Some(sequence),
                    scores: None,
                    offset: 0,
                }))
            })()
        };

        self.decoded_sequence_chunks = sequence_chunk_cache;
        self.decoded_quality_chunks = quality_chunk_cache;
        self.compressed_scratch = compressed_scratch;
        result
    }

    pub fn sequence_bytes_by_ordinal<R>(
        &mut self,
        input: &mut R,
        ordinal: u32,
    ) -> io::Result<Option<Vec<u8>>>
    where
        R: Read + Seek,
    {
        if ordinal as u64 >= self.record_count {
            return Ok(None);
        }
        let group_idx = self.group_index_for_ordinal(ordinal)?;
        let first_ordinal = self.groups[group_idx].first_ordinal;
        let codec = self.codecs.sequences.clone();
        let mut chunk_cache = std::mem::take(&mut self.decoded_sequence_chunks);
        let mut compressed_scratch =
            std::mem::take(&mut self.compressed_scratch);
        let result = (|| {
            let group = self.load_group_sequence_core(input, group_idx)?;
            let local = (ordinal - first_ordinal) as usize;
            let meta = group.record(local);
            chunk_cache.prepare(group_idx, group.sequence_chunks.len());
            read_lane_range_cached(
                input,
                &codec,
                &group.sequence_chunks,
                meta.sequence_start,
                meta.sequence_len,
                &mut chunk_cache,
                &mut compressed_scratch,
            )
            .map(Some)
        })();
        self.decoded_sequence_chunks = chunk_cache;
        self.compressed_scratch = compressed_scratch;
        result
    }

    pub fn sequence_bytes_by_ordinals<R>(
        &mut self,
        input: &mut R,
        ordinals: &[u32],
    ) -> io::Result<Vec<Option<Vec<u8>>>>
    where
        R: Read + Seek,
    {
        let mut hits = Vec::new();
        for (query_idx, &ordinal) in ordinals.iter().enumerate() {
            if u64::from(ordinal) < self.record_count {
                hits.push((
                    self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                    query_idx,
                ));
            }
        }
        hits.sort_unstable_by_key(|(group_idx, ordinal, _)| {
            (*group_idx, *ordinal)
        });

        let sequence_codec = self.codecs.sequences.clone();
        self.with_sequence_decode_state(|store, chunk_cache, compressed| {
            let mut out = vec![None; ordinals.len()];
            let mut cursor = 0usize;
            while cursor < hits.len() {
                let group_idx = hits[cursor].0;
                let first_ordinal = store.groups[group_idx].first_ordinal;
                let core = store.load_group_sequence_core(input, group_idx)?;
                chunk_cache.prepare(group_idx, core.sequence_chunks.len());

                while cursor < hits.len() && hits[cursor].0 == group_idx {
                    let (_, ordinal, query_idx) = hits[cursor];
                    let local = (ordinal - first_ordinal) as usize;
                    let meta = core.record(local);
                    out[query_idx] = Some(read_lane_range_cached(
                        input,
                        &sequence_codec,
                        &core.sequence_chunks,
                        meta.sequence_start,
                        meta.sequence_len,
                        chunk_cache,
                        compressed,
                    )?);
                    cursor += 1;
                }
            }
            Ok(out)
        })
    }

    pub fn sequence_bytes_by_ids<R>(
        &mut self,
        input: &mut R,
        ids: &[&str],
    ) -> io::Result<Vec<Option<Vec<u8>>>>
    where
        R: Read + Seek,
    {
        let candidates = self.lookup_candidate_ordinals(input, ids)?;
        let mut hits = Vec::new();
        for (query_idx, ordinals) in candidates.into_iter().enumerate() {
            for ordinal in ordinals {
                hits.push((
                    self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                    query_idx,
                ));
            }
        }
        hits.sort_unstable_by_key(|(group_idx, ordinal, query_idx)| {
            (*group_idx, *ordinal, *query_idx)
        });
        self.advise_id_groups(hits.iter().map(|hit| hit.0), true);

        let sequence_codec = self.codecs.sequences.clone();
        self.with_sequence_decode_state(|store, chunk_cache, compressed| {
            let mut out = vec![None; ids.len()];
            let mut cursor = 0usize;
            while cursor < hits.len() {
                let group_idx = hits[cursor].0;
                let first_ordinal = store.groups[group_idx].first_ordinal;
                let core =
                    store.load_group_id_sequence_core(input, group_idx)?;
                chunk_cache.prepare(group_idx, core.sequence_chunks.len());

                while cursor < hits.len() && hits[cursor].0 == group_idx {
                    let (_, ordinal, query_idx) = hits[cursor];
                    if out[query_idx].is_none() {
                        let local = (ordinal - first_ordinal) as usize;
                        let meta = core.records[local];
                        if slice(&core.ids, meta.id_start, meta.id_len)
                            == ids[query_idx].as_bytes()
                        {
                            out[query_idx] = Some(read_lane_range_cached(
                                input,
                                &sequence_codec,
                                &core.sequence_chunks,
                                meta.sequence_start,
                                meta.sequence_len,
                                chunk_cache,
                                compressed,
                            )?);
                        }
                    }
                    cursor += 1;
                }
            }
            Ok(out)
        })
    }

    pub fn sequences_by_ordinals<R>(
        &mut self,
        input: &mut R,
        ordinals: &[u32],
    ) -> io::Result<Vec<Option<Sequence>>>
    where
        R: Read + Seek,
    {
        let mut hits = Vec::new();
        for (query_idx, &ordinal) in ordinals.iter().enumerate() {
            if u64::from(ordinal) < self.record_count {
                hits.push((
                    self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                    query_idx,
                ));
            }
        }
        hits.sort_unstable_by_key(|&(group_idx, ordinal, query_idx)| {
            (group_idx, ordinal, query_idx)
        });

        let sequence_codec = self.codecs.sequences.clone();
        let quality_codec = self.codecs.qualities.clone();
        let mut sequence_cache =
            std::mem::take(&mut self.decoded_sequence_chunks);
        let mut quality_cache =
            std::mem::take(&mut self.decoded_quality_chunks);
        let mut compressed_scratch =
            std::mem::take(&mut self.compressed_scratch);
        let result = (|| {
            let mut out = vec![None; ordinals.len()];
            let mut cursor = 0usize;
            while cursor < hits.len() {
                let group_idx = hits[cursor].0;
                let first_ordinal = self.groups[group_idx].first_ordinal;
                let group = self.load_group_core(input, group_idx)?;
                let mut previous = None::<(u32, Sequence)>;

                while cursor < hits.len() && hits[cursor].0 == group_idx {
                    let (_, ordinal, query_idx) = hits[cursor];
                    let sequence = if let Some((previous_ordinal, sequence)) =
                        previous.as_ref()
                        && *previous_ordinal == ordinal
                    {
                        sequence.clone()
                    } else {
                        let local = (ordinal - first_ordinal) as usize;
                        let sequence = decode_full_group_record(
                            input,
                            &sequence_codec,
                            &quality_codec,
                            group_idx,
                            group,
                            group.records[local],
                            &mut sequence_cache,
                            &mut quality_cache,
                            &mut compressed_scratch,
                        )?;
                        previous = Some((ordinal, sequence.clone()));
                        sequence
                    };
                    out[query_idx] = Some(sequence);
                    cursor += 1;
                }
            }
            Ok(out)
        })();
        self.decoded_sequence_chunks = sequence_cache;
        self.decoded_quality_chunks = quality_cache;
        self.compressed_scratch = compressed_scratch;
        result
    }

    pub(crate) fn sequence_bytes_by_id_candidates<R>(
        &mut self,
        input: &mut R,
        requests: &[(&str, u32)],
    ) -> io::Result<Vec<Option<Vec<u8>>>>
    where
        R: Read + Seek,
    {
        let mut hits = Vec::with_capacity(requests.len());
        for (query_idx, &(_, ordinal)) in requests.iter().enumerate() {
            if u64::from(ordinal) < self.record_count {
                hits.push((
                    self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                    query_idx,
                ));
            }
        }
        hits.sort_unstable_by_key(|(group_idx, ordinal, query_idx)| {
            (*group_idx, *ordinal, *query_idx)
        });

        let mut out = vec![None; requests.len()];
        let sequence_codec = self.codecs.sequences.clone();
        let mut compressed_scratch = Vec::new();
        let mut cursor = 0usize;
        while cursor < hits.len() {
            let group_idx = hits[cursor].0;
            let first_ordinal = self.groups[group_idx].first_ordinal;
            let core = self.load_group_id_sequence_core(input, group_idx)?;
            let mut sequence_chunk_cache = DecodedLaneCache::default();
            sequence_chunk_cache.prepare(group_idx, core.sequence_chunks.len());

            while cursor < hits.len() && hits[cursor].0 == group_idx {
                let (_, ordinal, query_idx) = hits[cursor];
                let local = (ordinal - first_ordinal) as usize;
                let meta = core.records[local];
                if slice(&core.ids, meta.id_start, meta.id_len)
                    == requests[query_idx].0.as_bytes()
                {
                    out[query_idx] = Some(read_lane_range_cached(
                        input,
                        &sequence_codec,
                        &core.sequence_chunks,
                        meta.sequence_start,
                        meta.sequence_len,
                        &mut sequence_chunk_cache,
                        &mut compressed_scratch,
                    )?);
                }
                cursor += 1;
            }
        }
        Ok(out)
    }

    pub fn sequence_len_by_ordinal<R>(
        &mut self,
        input: &mut R,
        ordinal: u32,
    ) -> io::Result<Option<usize>>
    where
        R: Read + Seek,
    {
        if let Some(index) = &mut self.ordinal_lengths {
            return index
                .sequence_len_by_ordinal(input, ordinal)
                .map(|length| length.map(|length| length as usize));
        }
        if ordinal as u64 >= self.record_count {
            return Ok(None);
        }
        let group_idx = self.group_index_for_ordinal(ordinal)?;
        let first_ordinal = self.groups[group_idx].first_ordinal;
        let local = (ordinal - first_ordinal) as usize;
        let core = self.load_group_sequence_core(input, group_idx)?;
        Ok(core
            .records
            .get(local)
            .map(|record| record.sequence_len as usize))
    }

    /// Whether this section contains the compact ordinal-length
    /// sidecar.
    pub fn has_ordinal_length_index(&self) -> bool
    {
        self.ordinal_lengths.is_some()
    }

    /// Set the worker-local decoded ordinal-length page cache budget.
    ///
    /// A zero-byte budget retains only the active page (at most 4
    /// KiB).
    pub fn set_ordinal_length_cache_max_bytes(&mut self, max_bytes: usize)
    {
        if let Some(index) = &mut self.ordinal_lengths {
            index.set_cache_max_bytes(max_bytes);
        }
    }

    /// Return the worker-local decoded ordinal-length cache budget
    /// when this archive contains the optional sidecar.
    pub fn ordinal_length_cache_max_bytes(&self) -> Option<usize>
    {
        self.ordinal_lengths
            .as_ref()
            .map(|index| index.cache_max_bytes())
    }

    /// Return sequence lengths for several ordinals without decoding
    /// ID, header, quality, or sequence lanes.
    pub fn sequence_lens_by_ordinals<R>(
        &mut self,
        input: &mut R,
        ordinals: &[u32],
    ) -> io::Result<Vec<Option<usize>>>
    where
        R: Read + Seek,
    {
        if let Some(index) = &mut self.ordinal_lengths {
            return index.sequence_lens_by_ordinals(input, ordinals).map(
                |lengths| {
                    lengths
                        .into_iter()
                        .map(|length| length.map(|length| length as usize))
                        .collect()
                },
            );
        }
        let mut output = Vec::with_capacity(ordinals.len());
        for &ordinal in ordinals {
            output.push(self.sequence_len_by_ordinal(input, ordinal)?);
        }
        Ok(output)
    }

    /// Build compact per-page prefix counts for exact uniform
    /// sampling.
    ///
    /// `None` means this archive predates or automatically omitted
    /// SFLI; callers should use the existing group-metadata
    /// fallback.
    pub(crate) fn eligible_ordinal_length_ranks<R>(
        &mut self,
        input: &mut R,
        required_len: u32,
    ) -> io::Result<Option<EligibleOrdinalLengthRanks>>
    where
        R: Read + Seek,
    {
        self.ordinal_lengths
            .as_mut()
            .map(|index| index.plan_eligible(input, required_len))
            .transpose()
    }

    /// Resolve one logical eligible rank in ascending ordinal order.
    ///
    /// This performs no RNG operations, allowing callers to retain
    /// the exact seeded call sequence of the existing sampler.
    pub(crate) fn ordinal_length_at_eligible_rank<R>(
        &mut self,
        input: &mut R,
        ranks: &EligibleOrdinalLengthRanks,
        rank: usize,
    ) -> io::Result<Option<(u32, u32)>>
    where
        R: Read + Seek,
    {
        let index = self.ordinal_lengths.as_mut().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group section has no ordinal-length index",
            )
        })?;
        index.ordinal_length_at_eligible_rank(input, ranks, rank)
    }

    /// Force validation of every SFLI payload page when one is
    /// present.
    pub(crate) fn validate_ordinal_length_index<R>(
        &mut self,
        input: &mut R,
    ) -> io::Result<()>
    where
        R: Read + Seek,
    {
        if let Some(index) = &mut self.ordinal_lengths {
            index.validate_all(input)?;
        }
        Ok(())
    }

    pub fn ordinal_lengths_at_least<R>(
        &mut self,
        input: &mut R,
        min_len: u32,
    ) -> io::Result<Vec<(u32, u32)>>
    where
        R: Read + Seek,
    {
        if let Some(index) = &mut self.ordinal_lengths {
            return index.ordinal_lengths_at_least(input, min_len);
        }
        self.compact_ordinal_lengths_at_least(input, min_len)?
            .into_expanded()
    }

    pub(crate) fn compact_ordinal_lengths_at_least<R>(
        &mut self,
        input: &mut R,
        min_len: u32,
    ) -> io::Result<CompactOrdinalLengths>
    where
        R: Read + Seek,
    {
        let mut out = CompactOrdinalLengths::new();
        for group_idx in 0..self.groups.len() {
            let group = &self.groups[group_idx];
            let first_ordinal = group.first_ordinal;
            if group.fixed_sequence_len != VARIABLE_SEQUENCE_LEN {
                validate_fixed_group_sequence_layout(group)?;
                if group.fixed_sequence_len >= min_len {
                    out.push_fixed(
                        first_ordinal,
                        group.record_count,
                        group.fixed_sequence_len,
                    )?;
                }
                continue;
            }

            let core = self.load_group_sequence_core(input, group_idx)?;
            let mut records = Vec::new();
            for local in 0..core.records.len() {
                let record = core.record(local);
                if record.sequence_len < min_len {
                    continue;
                }
                let local = u32::try_from(local).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group local ordinal exceeds u32",
                    )
                })?;
                records.push((
                    first_ordinal.checked_add(local).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "record-group ordinal overflow",
                        )
                    })?,
                    record.sequence_len,
                ));
            }
            out.push_explicit(records)?;
        }
        Ok(out)
    }

    pub fn sequences_by_ids<R>(
        &mut self,
        input: &mut R,
        ids: &[&str],
    ) -> io::Result<Vec<Option<Sequence>>>
    where
        R: Read + Seek,
    {
        let candidates = self.lookup_candidate_ordinals(input, ids)?;
        let mut hits = Vec::new();
        for (query_idx, ordinals) in candidates.into_iter().enumerate() {
            for ordinal in ordinals {
                hits.push((
                    self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                    query_idx,
                ));
            }
        }
        hits.sort_unstable_by_key(|(group_idx, ordinal, query_idx)| {
            (*group_idx, *ordinal, *query_idx)
        });

        self.advise_id_groups(hits.iter().map(|hit| hit.0), true);

        let sequence_codec = self.codecs.sequences.clone();
        let quality_codec = self.codecs.qualities.clone();
        let mut sequence_cache =
            std::mem::take(&mut self.decoded_sequence_chunks);
        let mut quality_cache =
            std::mem::take(&mut self.decoded_quality_chunks);
        let mut compressed_scratch =
            std::mem::take(&mut self.compressed_scratch);
        let result = (|| {
            let mut out = vec![None; ids.len()];
            let mut cursor = 0usize;
            while cursor < hits.len() {
                let group_idx = hits[cursor].0;
                let first_ordinal = self.groups[group_idx].first_ordinal;
                let core = self.load_group_core(input, group_idx)?;

                while cursor < hits.len() && hits[cursor].0 == group_idx {
                    let (_, ordinal, query_idx) = hits[cursor];
                    if out[query_idx].is_none() {
                        let local = (ordinal - first_ordinal) as usize;
                        let meta = core.records[local];
                        let id_bytes =
                            slice(&core.ids, meta.id_start, meta.id_len);
                        if id_bytes == ids[query_idx].as_bytes() {
                            out[query_idx] = Some(decode_full_group_record(
                                input,
                                &sequence_codec,
                                &quality_codec,
                                group_idx,
                                core,
                                meta,
                                &mut sequence_cache,
                                &mut quality_cache,
                                &mut compressed_scratch,
                            )?);
                        }
                    }
                    cursor += 1;
                }
            }
            Ok(out)
        })();
        self.decoded_sequence_chunks = sequence_cache;
        self.decoded_quality_chunks = quality_cache;
        self.compressed_scratch = compressed_scratch;
        result
    }

    pub(crate) fn sequences_by_id_candidates<R>(
        &mut self,
        input: &mut R,
        requests: &[(&str, u32)],
    ) -> io::Result<Vec<Option<Sequence>>>
    where
        R: Read + Seek,
    {
        let mut hits = Vec::with_capacity(requests.len());
        for (query_idx, &(_, ordinal)) in requests.iter().enumerate() {
            if u64::from(ordinal) < self.record_count {
                hits.push((
                    self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                    query_idx,
                ));
            }
        }
        hits.sort_unstable_by_key(|(group_idx, ordinal, query_idx)| {
            (*group_idx, *ordinal, *query_idx)
        });

        let sequence_codec = self.codecs.sequences.clone();
        let quality_codec = self.codecs.qualities.clone();
        let mut out = vec![None; requests.len()];
        let mut compressed_scratch = Vec::new();
        let mut sequence_cache = DecodedLaneCache::default();
        let mut quality_cache = DecodedLaneCache::default();
        let mut cursor = 0usize;
        while cursor < hits.len() {
            let group_idx = hits[cursor].0;
            let first_ordinal = self.groups[group_idx].first_ordinal;
            let core = self.load_group_core(input, group_idx)?;

            while cursor < hits.len() && hits[cursor].0 == group_idx {
                let (_, ordinal, query_idx) = hits[cursor];
                let local = (ordinal - first_ordinal) as usize;
                let meta = core.records[local];
                let id_bytes = slice(&core.ids, meta.id_start, meta.id_len);
                if id_bytes == requests[query_idx].0.as_bytes() {
                    out[query_idx] = Some(decode_full_group_record(
                        input,
                        &sequence_codec,
                        &quality_codec,
                        group_idx,
                        core,
                        meta,
                        &mut sequence_cache,
                        &mut quality_cache,
                        &mut compressed_scratch,
                    )?);
                }
                cursor += 1;
            }
        }
        Ok(out)
    }

    pub fn sequence_windows_by_ordinals<R>(
        &mut self,
        input: &mut R,
        requests: &[(u32, u32, u32)],
    ) -> io::Result<Vec<Option<Vec<u8>>>>
    where
        R: Read + Seek,
    {
        let mut hits = Vec::new();
        for (query_idx, &(ordinal, start, end)) in requests.iter().enumerate() {
            if u64::from(ordinal) < self.record_count {
                hits.push((
                    self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                    start,
                    end,
                    query_idx,
                ));
            }
        }
        hits.sort_unstable_by_key(
            |(group_idx, ordinal, start, end, query_idx)| {
                (*group_idx, *ordinal, *start, *end, *query_idx)
            },
        );

        let sequence_codec = self.codecs.sequences.clone();
        let mut sequence_chunk_cache =
            std::mem::take(&mut self.decoded_sequence_chunks);
        let mut compressed_scratch =
            std::mem::take(&mut self.compressed_scratch);
        let result = (|| {
            let mut out = vec![None; requests.len()];
            let mut cursor = 0usize;
            while cursor < hits.len() {
                let group_idx = hits[cursor].0;
                let first_ordinal = self.groups[group_idx].first_ordinal;
                let core = self.load_group_sequence_core(input, group_idx)?;
                sequence_chunk_cache
                    .prepare(group_idx, core.sequence_chunks.len());

                while cursor < hits.len() && hits[cursor].0 == group_idx {
                    let (_, ordinal, start, end, query_idx) = hits[cursor];
                    let local = (ordinal - first_ordinal) as usize;
                    let meta = core.record(local);
                    let start = start.min(meta.sequence_len);
                    let end = end.min(meta.sequence_len).max(start);
                    out[query_idx] = Some(read_lane_range_cached(
                        input,
                        &sequence_codec,
                        &core.sequence_chunks,
                        meta.sequence_start.saturating_add(start),
                        end.saturating_sub(start),
                        &mut sequence_chunk_cache,
                        &mut compressed_scratch,
                    )?);
                    cursor += 1;
                }
            }
            Ok(out)
        })();
        self.decoded_sequence_chunks = sequence_chunk_cache;
        self.compressed_scratch = compressed_scratch;
        result
    }

    fn fixed_sequence_batch_requires_epoch<R>(
        &mut self,
        input: &mut R,
        hits: &[(usize, u32, u32, usize)],
        window_len: u32,
        persistent_cache: &DecodedLaneCache,
    ) -> io::Result<bool>
    where
        R: Read + Seek,
    {
        let mut working_set_bytes = persistent_cache
            .decoded_bytes
            .saturating_add(persistent_cache.transformed_scratch.capacity());
        let mut working_set_chunks =
            persistent_cache.chunks.len().saturating_add(usize::from(
                persistent_cache.transformed_key.is_some(),
            ));
        let mut cursor = 0usize;
        while cursor < hits.len() {
            let group_idx = hits[cursor].0;
            let first_ordinal = self.groups[group_idx].first_ordinal;
            let core = self.load_group_sequence_core(input, group_idx)?;
            let group_end = cursor
                + hits[cursor..].partition_point(|hit| hit.0 == group_idx);
            let mut chunk_uses = vec![0u32; core.sequence_chunks.len()];
            for &(_, ordinal, start, _) in &hits[cursor..group_end] {
                let local = (ordinal - first_ordinal) as usize;
                let meta = core.record(local);
                let Some(end) = start.checked_add(window_len) else {
                    continue;
                };
                if end > meta.sequence_len {
                    continue;
                }
                let absolute_start = meta
                    .sequence_start
                    .checked_add(start)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "sequence window offset overflow",
                        )
                    })?;
                let mut exceeds_persistent_cache = false;
                increment_lane_chunk_uses(
                    &core.sequence_chunks,
                    absolute_start,
                    window_len,
                    &mut chunk_uses,
                    |chunk_idx, chunk| {
                        if persistent_cache
                            .chunks
                            .contains_key(&(group_idx, chunk_idx))
                            || persistent_cache.transformed_key
                                == Some((group_idx, chunk_idx))
                        {
                            return;
                        }
                        working_set_bytes = working_set_bytes
                            .saturating_add(chunk.uncompressed_len as usize);
                        working_set_chunks =
                            working_set_chunks.saturating_add(1);
                        exceeds_persistent_cache = working_set_bytes
                            > persistent_cache.max_bytes
                            || working_set_chunks
                                > DECODED_LANE_CACHE_MAX_ENTRIES;
                    },
                )?;
                if exceeds_persistent_cache {
                    // Every addition is an exact first touch of a physical
                    // frame absent from the persistent cache. Once the
                    // retained-plus-batch union crosses either hard bound,
                    // later hits cannot make it cache-safe again.
                    return Ok(true);
                }
            }
            cursor = group_end;
        }
        Ok(false)
    }

    /// Retrieve exact-width sequence windows into one flat output
    /// allocation. Only sequence metadata and sequence chunks are
    /// read; ID, header, and quality lanes are not decoded.
    pub fn fixed_sequence_windows_by_ordinals<R>(
        &mut self,
        input: &mut R,
        requests: &[(u32, u32)],
        window_len: u32,
        padding: u8,
    ) -> io::Result<FixedWindowBatch>
    where
        R: Read + Seek,
    {
        let mut output =
            FixedWindowBatchBuilder::new(requests.len(), window_len, padding)?;
        let mut hits = Vec::with_capacity(requests.len());
        for (query_idx, &(ordinal, start)) in requests.iter().enumerate() {
            if u64::from(ordinal) < self.record_count {
                hits.push((
                    self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                    start,
                    query_idx,
                ));
            }
        }
        hits.sort_unstable_by_key(|(group_idx, ordinal, start, query_idx)| {
            (*group_idx, *ordinal, *start, *query_idx)
        });

        let sequence_codec = self.codecs.sequences.clone();
        let raw_direct_ranges = sequence_codec.compression_type
            == CompressionType::NONE
            && sequence_codec.pre_compression_transform
                == CompressionTransform::None;
        self.with_sequence_decode_state(|store, chunk_cache, compressed| {
            let batch_scoped_cache = if raw_direct_ranges {
                // Raw ranges are read directly into their output rows and
                // never enter the decoded-frame cache, so planning a cache
                // epoch would only duplicate metadata traversal.
                false
            } else {
                store.fixed_sequence_batch_requires_epoch(
                    input,
                    &hits,
                    window_len,
                    chunk_cache,
                )?
            };
            let partial_transform_batch = requests.len()
                >= PARTIAL_TRANSFORM_MIN_BATCH
                && sequence_codec.pre_compression_transform
                    != CompressionTransform::None;
            let mut range_scratch = Vec::new();
            let parked_cache = batch_scoped_cache.then(|| {
                let local = DecodedLaneCache::empty_batch_epoch();
                std::mem::replace(chunk_cache, local)
            });
            let result = (|| {
                let mut cursor = 0usize;
                while cursor < hits.len() {
                    let group_idx = hits[cursor].0;
                    let first_ordinal = store.groups[group_idx].first_ordinal;
                    let core =
                        store.load_group_sequence_core(input, group_idx)?;
                    let group_end = cursor
                        + hits[cursor..]
                            .partition_point(|hit| hit.0 == group_idx);
                    let mut planned = Vec::with_capacity(group_end - cursor);
                    let mut chunk_uses = (partial_transform_batch
                        || batch_scoped_cache)
                        .then(|| vec![0u32; core.sequence_chunks.len()]);
                    for &(_, ordinal, start, query_idx) in
                        &hits[cursor..group_end]
                    {
                        let local = (ordinal - first_ordinal) as usize;
                        let meta = core.record(local);
                        let Some(end) = start.checked_add(window_len) else {
                            continue;
                        };
                        if end > meta.sequence_len {
                            continue;
                        }
                        let absolute_start = meta
                            .sequence_start
                            .checked_add(start)
                            .ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "sequence window offset overflow",
                                )
                            })?;
                        if let Some(chunk_uses) = &mut chunk_uses {
                            increment_lane_chunk_uses(
                                &core.sequence_chunks,
                                absolute_start,
                                window_len,
                                chunk_uses,
                                |_, _| {},
                            )?;
                        }
                        planned.push((absolute_start, query_idx));
                    }

                    if batch_scoped_cache {
                        let largest_touched_chunk = core
                            .sequence_chunks
                            .iter()
                            .zip(chunk_uses.as_deref().unwrap_or_default())
                            .filter_map(|(chunk, &uses)| {
                                (uses != 0)
                                    .then_some(chunk.uncompressed_len as usize)
                            })
                            .max()
                            .unwrap_or(0);
                        chunk_cache.set_max_bytes(largest_touched_chunk);
                    }
                    chunk_cache.prepare(group_idx, core.sequence_chunks.len());
                    let partial_chunk_uses = if partial_transform_batch {
                        chunk_uses.as_deref()
                    } else {
                        None
                    };

                    for (absolute_start, query_idx) in planned {
                        // SAFETY: `read_lane_range_cached_into` returns
                        // success only after validating that it wrote the
                        // complete row.
                        unsafe {
                            output.initialize_row(query_idx, |row| {
                                read_lane_range_cached_into(
                                    input,
                                    &sequence_codec,
                                    &core.sequence_chunks,
                                    absolute_start,
                                    row,
                                    chunk_cache,
                                    compressed,
                                    partial_chunk_uses,
                                    &mut range_scratch,
                                )
                            })?;
                        }
                    }
                    cursor = group_end;
                }
                Ok(())
            })();
            if let Some(mut persistent) = parked_cache {
                std::mem::swap(chunk_cache, &mut persistent);
            }
            result
        })?;
        Ok(output.finish())
    }

    pub fn sequence_windows_by_ids<R>(
        &mut self,
        input: &mut R,
        requests: &[(&str, u32, u32)],
    ) -> io::Result<Vec<Option<Vec<u8>>>>
    where
        R: Read + Seek,
    {
        let ids = requests.iter().map(|(id, _, _)| *id).collect::<Vec<_>>();
        let candidates = self.lookup_candidate_ordinals(input, &ids)?;
        let mut hits = Vec::new();
        for (query_idx, ordinals) in candidates.into_iter().enumerate() {
            for ordinal in ordinals {
                let (_, start, end) = requests[query_idx];
                hits.push((
                    self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                    start,
                    end,
                    query_idx,
                ));
            }
        }
        hits.sort_unstable_by_key(
            |(group_idx, ordinal, start, end, query_idx)| {
                (*group_idx, *ordinal, *start, *end, *query_idx)
            },
        );
        self.advise_id_groups(hits.iter().map(|hit| hit.0), true);

        let sequence_codec = self.codecs.sequences.clone();
        let mut sequence_chunk_cache =
            std::mem::take(&mut self.decoded_sequence_chunks);
        let mut compressed_scratch =
            std::mem::take(&mut self.compressed_scratch);
        let result = (|| {
            let mut out = vec![None; requests.len()];
            let mut cursor = 0usize;
            while cursor < hits.len() {
                let group_idx = hits[cursor].0;
                let first_ordinal = self.groups[group_idx].first_ordinal;
                let core =
                    self.load_group_id_sequence_core(input, group_idx)?;
                sequence_chunk_cache
                    .prepare(group_idx, core.sequence_chunks.len());

                while cursor < hits.len() && hits[cursor].0 == group_idx {
                    let (_, ordinal, start, end, query_idx) = hits[cursor];
                    if out[query_idx].is_none() {
                        let local = (ordinal - first_ordinal) as usize;
                        let meta = core.records[local];
                        if slice(&core.ids, meta.id_start, meta.id_len)
                            == requests[query_idx].0.as_bytes()
                        {
                            let start = start.min(meta.sequence_len);
                            let end = end.min(meta.sequence_len).max(start);
                            out[query_idx] = Some(read_lane_range_cached(
                                input,
                                &sequence_codec,
                                &core.sequence_chunks,
                                meta.sequence_start.saturating_add(start),
                                end.saturating_sub(start),
                                &mut sequence_chunk_cache,
                                &mut compressed_scratch,
                            )?);
                        }
                    }
                    cursor += 1;
                }
            }
            Ok(out)
        })();
        self.decoded_sequence_chunks = sequence_chunk_cache;
        self.compressed_scratch = compressed_scratch;
        result
    }

    pub(crate) fn sequence_windows_by_id_candidates<R>(
        &mut self,
        input: &mut R,
        requests: &[(&str, u32, u32, u32)],
    ) -> io::Result<Vec<Option<Vec<u8>>>>
    where
        R: Read + Seek,
    {
        let mut hits = Vec::with_capacity(requests.len());
        for (query_idx, &(_, ordinal, start, end)) in
            requests.iter().enumerate()
        {
            if u64::from(ordinal) < self.record_count {
                hits.push((
                    self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                    start,
                    end,
                    query_idx,
                ));
            }
        }
        hits.sort_unstable_by_key(
            |(group_idx, ordinal, start, end, query_idx)| {
                (*group_idx, *ordinal, *start, *end, *query_idx)
            },
        );

        let mut out = vec![None; requests.len()];
        let sequence_codec = self.codecs.sequences.clone();
        let mut compressed_scratch = Vec::new();
        let mut cursor = 0usize;
        while cursor < hits.len() {
            let group_idx = hits[cursor].0;
            let first_ordinal = self.groups[group_idx].first_ordinal;
            let core = self.load_group_id_sequence_core(input, group_idx)?;
            let mut sequence_chunk_cache = DecodedLaneCache::default();
            sequence_chunk_cache.prepare(group_idx, core.sequence_chunks.len());

            while cursor < hits.len() && hits[cursor].0 == group_idx {
                let (_, ordinal, start, end, query_idx) = hits[cursor];
                let local = (ordinal - first_ordinal) as usize;
                let meta = core.records[local];
                if slice(&core.ids, meta.id_start, meta.id_len)
                    == requests[query_idx].0.as_bytes()
                {
                    let start = start.min(meta.sequence_len);
                    let end = end.min(meta.sequence_len).max(start);
                    out[query_idx] = Some(read_lane_range_cached(
                        input,
                        &sequence_codec,
                        &core.sequence_chunks,
                        meta.sequence_start.saturating_add(start),
                        end.saturating_sub(start),
                        &mut sequence_chunk_cache,
                        &mut compressed_scratch,
                    )?);
                }
                cursor += 1;
            }
        }
        Ok(out)
    }

    pub fn sequence_window_by_ordinal<R>(
        &mut self,
        input: &mut R,
        ordinal: u32,
        start: u32,
        end: u32,
    ) -> io::Result<Option<Vec<u8>>>
    where
        R: Read + Seek,
    {
        if ordinal as u64 >= self.record_count {
            return Ok(None);
        };
        let group_idx = self.group_index_for_ordinal(ordinal)?;
        let first_ordinal = self.groups[group_idx].first_ordinal;
        let codec = self.codecs.sequences.clone();
        let mut chunk_cache = std::mem::take(&mut self.decoded_sequence_chunks);
        let mut compressed_scratch =
            std::mem::take(&mut self.compressed_scratch);
        let result = (|| {
            let group = self.load_group_sequence_core(input, group_idx)?;
            let local = (ordinal - first_ordinal) as usize;
            let meta = group.record(local);
            let sequence_len = meta.sequence_len;
            let start = start.min(sequence_len);
            let end = end.min(sequence_len).max(start);
            chunk_cache.prepare(group_idx, group.sequence_chunks.len());
            read_lane_range_cached(
                input,
                &codec,
                &group.sequence_chunks,
                meta.sequence_start.saturating_add(start),
                end.saturating_sub(start),
                &mut chunk_cache,
                &mut compressed_scratch,
            )
            .map(Some)
        })();
        self.decoded_sequence_chunks = chunk_cache;
        self.compressed_scratch = compressed_scratch;
        result
    }

    pub(crate) fn text_record_metadata<R: Read + Seek>(
        &mut self,
        input: &mut R,
        ordinal: u32,
        label: &mut Vec<u8>,
    ) -> io::Result<(u32, u32)> {
        let group_index = self.group_index_for_ordinal(ordinal)?;
        let local = (ordinal - self.groups[group_index].first_ordinal) as usize;
        let group = self.load_group_core(input, group_index)?;
        let record = group.records[local];
        label.clear();
        label.extend_from_slice(slice(
            &group.ids,
            record.id_start,
            record.id_len,
        ));
        if record.header_len > 0 {
            label.push(b' ');
            label.extend_from_slice(slice(
                &group.headers,
                record.header_start,
                record.header_len,
            ));
        }
        Ok((record.sequence_len, record.quality_len))
    }

    pub(crate) fn quality_window<R: Read + Seek>(
        &mut self,
        input: &mut R,
        ordinal: u32,
        start: u32,
        end: u32,
    ) -> io::Result<Vec<u8>> {
        let group_index = self.group_index_for_ordinal(ordinal)?;
        let local = (ordinal - self.groups[group_index].first_ordinal) as usize;
        let codec = self.codecs.qualities.clone();
        let mut cache = std::mem::take(&mut self.decoded_quality_chunks);
        let mut scratch = std::mem::take(&mut self.compressed_scratch);
        let result = (|| {
            let group = self.load_group_core(input, group_index)?;
            let record = group.records[local];
            if start > end || end > record.quality_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid quality range",
                ));
            }
            if start == end {
                return Ok(Vec::new());
            }
            cache.prepare(group_index, group.quality_chunks.len());
            read_lane_range_cached(
                input,
                &codec,
                &group.quality_chunks,
                record.quality_start + start,
                end - start,
                &mut cache,
                &mut scratch,
            )
        })();
        self.decoded_quality_chunks = cache;
        self.compressed_scratch = scratch;
        result
    }

    pub fn write_fasta_range<R, W>(
        &mut self,
        input: &mut R,
        writer: &mut W,
        start: usize,
        end: usize,
        line_length: usize,
    ) -> io::Result<()>
    where
        R: Read + Seek,
        W: Write,
    {
        if line_length == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "FASTA line length must be greater than zero",
            ));
        }
        let mut out = Vec::with_capacity(STREAM_OUTPUT_BUFFER_BYTES);
        let end = end.min(self.len());
        let sequence_codec = self.codecs.sequences.clone();
        for group_idx in 0..self.groups.len() {
            let first = self.groups[group_idx].first_ordinal as usize;
            let group_end =
                first + self.groups[group_idx].record_count as usize;
            if group_end <= start || first >= end {
                continue;
            }
            let local_start = start.saturating_sub(first);
            let local_end = (end.min(group_end)).saturating_sub(first);
            let group = self.load_group_core(input, group_idx)?;
            let mut sequences = StreamingSequenceChunks::new(
                input,
                &sequence_codec,
                &group.sequence_chunks,
            );
            for local in local_start..local_end {
                let record = group.records[local];
                append_fasta_header(writer, &mut out, group, record)?;
                sequences.write_range(
                    writer,
                    &mut out,
                    record,
                    0..record.sequence_len,
                    line_length,
                )?;
            }
        }
        if !out.is_empty() {
            writer.write_all(&out)?;
        }
        Ok(())
    }

    /// Write a fragment of the formatted FASTA record. Coordinates
    /// are zero-based, end-exclusive sequence positions. Adjacent
    /// fragments concatenate to the same bytes as a whole-record
    /// export, including the header, wrapping and final newline.
    pub fn write_fasta_record_fragment<R: Read + Seek, W: Write>(
        &mut self,
        input: &mut R,
        writer: &mut W,
        ordinal: u32,
        bases: std::ops::Range<u32>,
        line_length: usize,
    ) -> io::Result<()>
    {
        if line_length == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "FASTA line length must be greater than zero",
            ));
        }
        let group_idx = self.group_index_for_ordinal(ordinal)?;
        let local = (ordinal - self.groups[group_idx].first_ordinal) as usize;
        let codec = self.codecs.sequences.clone();
        let group = self.load_group_core(input, group_idx)?;
        let record = group.records[local];
        if bases.start > bases.end || bases.end > record.sequence_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "FASTA fragment exceeds its record",
            ));
        }
        if bases.is_empty() && record.sequence_len != 0 {
            return Ok(());
        }
        let mut out = Vec::with_capacity(STREAM_OUTPUT_BUFFER_BYTES);
        if bases.start == 0 {
            append_fasta_header(writer, &mut out, group, record)?;
        }
        StreamingSequenceChunks::new(input, &codec, &group.sequence_chunks)
            .write_range(writer, &mut out, record, bases, line_length)?;
        flush_stream_output(writer, &mut out)
    }

    pub fn write_fastq_range<R, W>(
        &mut self,
        input: &mut R,
        writer: &mut W,
        start: usize,
        end: usize,
    ) -> io::Result<()>
    where
        R: Read + Seek,
        W: Write,
    {
        if !self.has_qualities {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "FASTQ output requires quality scores",
            ));
        }
        let mut out = Vec::with_capacity(1 << 20);
        let end = end.min(self.len());
        for group_idx in 0..self.groups.len() {
            let first = self.groups[group_idx].first_ordinal as usize;
            let group_end =
                first + self.groups[group_idx].record_count as usize;
            if group_end <= start || first >= end {
                continue;
            }
            let local_start = start.saturating_sub(first);
            let local_end = (end.min(group_end)).saturating_sub(first);
            let group = self.load_group_streaming(input, group_idx, true)?;
            for local in local_start..local_end {
                let record = group.records[local];
                out.push(b'@');
                out.extend_from_slice(slice(
                    &group.ids,
                    record.id_start,
                    record.id_len,
                ));
                if record.header_len > 0 {
                    out.push(b' ');
                    out.extend_from_slice(slice(
                        &group.headers,
                        record.header_start,
                        record.header_len,
                    ));
                }
                out.push(b'\n');
                out.extend_from_slice(slice(
                    &group.sequences,
                    record.sequence_start,
                    record.sequence_len,
                ));
                out.extend_from_slice(b"\n+\n");
                out.extend_from_slice(slice(
                    &group.qualities,
                    record.quality_start,
                    record.quality_len,
                ));
                out.push(b'\n');
                if out.len() >= 1 << 20 {
                    writer.write_all(&out)?;
                    out.clear();
                }
            }
        }
        if !out.is_empty() {
            writer.write_all(&out)?;
        }
        Ok(())
    }

    fn group_index_for_ordinal(&self, ordinal: u32) -> io::Result<usize>
    {
        if ordinal as u64 >= self.record_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ordinal out of range",
            ));
        }
        self.groups
            .binary_search_by(|group| {
                let start = group.first_ordinal;
                let end = start.saturating_add(group.record_count);
                if ordinal < start {
                    std::cmp::Ordering::Greater
                } else if ordinal >= end {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "missing group")
            })
    }

    fn load_group_core<R>(
        &mut self,
        input: &mut R,
        group_index: usize,
    ) -> io::Result<&GroupCore>
    where
        R: Read + Seek,
    {
        if promote_core_cache_entry(&mut self.cache, |cached| {
            cached.group_index == group_index
        }) {
            return Ok(self.cache.back().unwrap());
        }

        let meta = &self.groups[group_index];
        input.seek(SeekFrom::Start(meta.payload_offset))?;
        expect_magic(input, GROUP_MAGIC)?;
        let record_count = read_u32(input)? as usize;
        validate_len(record_count, meta.record_count as usize)?;
        let ids_len = read_usize(input, "ID lane length")?;
        let headers_len = read_usize(input, "header lane length")?;
        let sequences_len = read_usize(input, "sequence lane length")?;
        let qualities_len = read_usize(input, "quality lane length")?;
        let metadata_len = read_usize(input, "metadata lane length")?;
        let _sequence_metadata_len =
            read_usize(input, "sequence metadata lane length")?;
        let sequence_chunk_count = read_u32(input)? as usize;
        let quality_chunk_count = read_u32(input)? as usize;
        let ids = read_compressed_lane(input, &self.codecs.ids, ids_len)?;
        let headers =
            read_compressed_lane(input, &self.codecs.headers, headers_len)?;
        let metadata =
            read_compressed_lane(input, &self.codecs.metadata, metadata_len)?;
        skip_compressed_lane(input)?;
        let sequence_chunks = read_chunk_table(input, sequence_chunk_count)?;
        let payload_end = meta
            .payload_offset
            .checked_add(meta.payload_len)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group payload range overflow",
                )
            })?;
        let sequence_payload_start = input.stream_position()?;
        let sequence_payload_end = validate_chunk_layout(
            &sequence_chunks,
            sequences_len,
            sequence_payload_start,
            payload_end,
        )?;
        input.seek(SeekFrom::Start(sequence_payload_end))?;
        let quality_chunks = read_chunk_table(input, quality_chunk_count)?;
        let quality_payload_start = input.stream_position()?;
        let quality_payload_end = validate_chunk_layout(
            &quality_chunks,
            qualities_len,
            quality_payload_start,
            payload_end,
        )?;
        if quality_payload_end != payload_end {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group payload length does not match its lanes",
            ));
        }
        validate_len(ids.len(), ids_len)?;
        validate_len(headers.len(), headers_len)?;
        validate_len(metadata.len(), metadata_len)?;
        let records = decode_record_metadata(&metadata, record_count)?;
        validate_record_metadata_lanes(
            &records,
            ids_len,
            headers_len,
            sequences_len,
            qualities_len,
        )?;

        self.cache.push_back(GroupCore {
            group_index,
            ids,
            headers,
            records,
            sequence_chunks,
            quality_chunks,
        });
        trim_core_cache(&mut self.cache);
        Ok(self.cache.back().unwrap())
    }

    fn load_group_sequence_core<R>(
        &mut self,
        input: &mut R,
        group_index: usize,
    ) -> io::Result<&SequenceGroupCore>
    where
        R: Read + Seek,
    {
        if promote_core_cache_entry(&mut self.sequence_cache, |cached| {
            cached.group_index == group_index
        }) {
            return Ok(self.sequence_cache.back().unwrap());
        }

        if let Some(cached) = self
            .cache
            .iter()
            .find(|cached| cached.group_index == group_index)
        {
            self.sequence_cache.push_back(SequenceGroupCore {
                group_index,
                records: SequenceRecordMetadata::from_records(&cached.records),
                sequence_chunks: cached.sequence_chunks.clone(),
            });
            trim_core_cache(&mut self.sequence_cache);
            return Ok(self.sequence_cache.back().unwrap());
        }

        if let Some(cached) = self
            .id_sequence_cache
            .iter()
            .find(|cached| cached.group_index == group_index)
        {
            self.sequence_cache.push_back(SequenceGroupCore {
                group_index,
                records: SequenceRecordMetadata::from_records(&cached.records),
                sequence_chunks: cached.sequence_chunks.clone(),
            });
            trim_core_cache(&mut self.sequence_cache);
            return Ok(self.sequence_cache.back().unwrap());
        }

        let meta = self.groups[group_index].clone();
        let sequence_table_offset = meta
            .sequence_metadata_offset
            .checked_add(u64::from(meta.sequence_metadata_compressed_len))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group sequence table offset overflow",
                )
            })?;
        let records = if meta.fixed_sequence_len != VARIABLE_SEQUENCE_LEN {
            validate_fixed_group_sequence_layout(&meta)?;
            input.seek(SeekFrom::Start(sequence_table_offset))?;
            SequenceRecordMetadata::Fixed {
                len: meta.fixed_sequence_len,
                count: meta.record_count as usize,
            }
        } else {
            input.seek(SeekFrom::Start(meta.sequence_metadata_offset))?;
            let sequence_metadata = read_compressed_lane_payload(
                input,
                &self.codecs.metadata,
                meta.sequence_metadata_len as usize,
                meta.sequence_metadata_compressed_len as usize,
            )?;
            validate_len(
                sequence_metadata.len(),
                meta.sequence_metadata_len as usize,
            )?;
            SequenceRecordMetadata::Variable(decode_sequence_metadata(
                &sequence_metadata,
                meta.record_count as usize,
                meta.sequences_len as usize,
            )?)
        };
        let sequence_chunks =
            read_chunk_table(input, meta.sequence_chunk_count as usize)?;
        let payload_end = meta
            .payload_offset
            .checked_add(meta.payload_len)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group payload range overflow",
                )
            })?;
        validate_chunk_layout(
            &sequence_chunks,
            meta.sequences_len as usize,
            input.stream_position()?,
            payload_end,
        )?;

        self.sequence_cache.push_back(SequenceGroupCore {
            group_index,
            records,
            sequence_chunks,
        });
        trim_core_cache(&mut self.sequence_cache);
        Ok(self.sequence_cache.back().unwrap())
    }

    fn load_group_id_sequence_core<R>(
        &mut self,
        input: &mut R,
        group_index: usize,
    ) -> io::Result<&IdSequenceGroupCore>
    where
        R: Read + Seek,
    {
        if promote_core_cache_entry(&mut self.id_sequence_cache, |cached| {
            cached.group_index == group_index
        }) {
            return Ok(self.id_sequence_cache.back().unwrap());
        }

        if let Some(cached) = self
            .cache
            .iter()
            .find(|cached| cached.group_index == group_index)
        {
            self.id_sequence_cache.push_back(IdSequenceGroupCore {
                group_index,
                ids: cached.ids.clone(),
                records: cached.records.clone(),
                sequence_chunks: cached.sequence_chunks.clone(),
            });
            trim_core_cache(&mut self.id_sequence_cache);
            return Ok(self.id_sequence_cache.back().unwrap());
        }

        let meta = &self.groups[group_index];
        input.seek(SeekFrom::Start(meta.payload_offset))?;
        // For split headers, one read avoids repeated cold seeks across the
        // compressed ID, metadata and chunk-table fields. Stream unusually
        // large prefixes so a sparse lookup cannot force a large allocation.
        let prefix_len = meta.sequence_payload_offset() - meta.payload_offset;
        let core = if prefix_len > 8 * 1024 && prefix_len <= 64 * 1024 {
            let mut bytes = vec![0; prefix_len as usize];
            input.read_exact(&mut bytes)?;
            read_id_sequence_core(
                &mut Cursor::new(bytes),
                meta.payload_offset,
                group_index,
                meta,
                &self.codecs,
            )?
        } else {
            read_id_sequence_core(input, 0, group_index, meta, &self.codecs)?
        };
        self.id_sequence_cache.push_back(core);
        trim_core_cache(&mut self.id_sequence_cache);
        Ok(self.id_sequence_cache.back().unwrap())
    }

    fn load_group_streaming<R>(
        &self,
        input: &mut R,
        group_index: usize,
        include_qualities: bool,
    ) -> io::Result<StreamingGroup>
    where
        R: Read + Seek,
    {
        let meta = &self.groups[group_index];
        input.seek(SeekFrom::Start(meta.payload_offset))?;
        expect_magic(input, GROUP_MAGIC)?;
        let record_count = read_u32(input)? as usize;
        let ids_len = read_usize(input, "ID lane length")?;
        let headers_len = read_usize(input, "header lane length")?;
        let sequences_len = read_usize(input, "sequence lane length")?;
        let qualities_len = read_usize(input, "quality lane length")?;
        let metadata_len = read_usize(input, "metadata lane length")?;
        let _sequence_metadata_len =
            read_usize(input, "sequence metadata lane length")?;
        let sequence_chunk_count = read_u32(input)? as usize;
        let quality_chunk_count = read_u32(input)? as usize;
        let ids = read_compressed_lane(input, &self.codecs.ids, ids_len)?;
        let headers =
            read_compressed_lane(input, &self.codecs.headers, headers_len)?;
        let metadata =
            read_compressed_lane(input, &self.codecs.metadata, metadata_len)?;
        skip_compressed_lane(input)?;
        validate_len(ids.len(), ids_len)?;
        validate_len(headers.len(), headers_len)?;
        validate_len(metadata.len(), metadata_len)?;
        let records = decode_record_metadata(&metadata, record_count)?;
        validate_record_metadata_lanes(
            &records,
            ids_len,
            headers_len,
            sequences_len,
            qualities_len,
        )?;

        let sequence_chunks = read_chunk_table(input, sequence_chunk_count)?;
        let payload_end = meta
            .payload_offset
            .checked_add(meta.payload_len)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group payload range overflow",
                )
            })?;
        let sequence_payload_start = input.stream_position()?;
        let sequence_payload_end = validate_chunk_layout(
            &sequence_chunks,
            sequences_len,
            sequence_payload_start,
            payload_end,
        )?;
        let sequences = read_full_lane_from_current_chunks(
            input,
            &self.codecs.sequences,
            sequences_len,
            &sequence_chunks,
        )?;
        debug_assert_eq!(input.stream_position()?, sequence_payload_end);

        let quality_chunks = read_chunk_table(input, quality_chunk_count)?;
        let quality_payload_start = input.stream_position()?;
        let quality_payload_end = validate_chunk_layout(
            &quality_chunks,
            qualities_len,
            quality_payload_start,
            payload_end,
        )?;
        if quality_payload_end != payload_end {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group payload length does not match its lanes",
            ));
        }
        let qualities = if include_qualities {
            read_full_lane_from_current_chunks(
                input,
                &self.codecs.qualities,
                qualities_len,
                &quality_chunks,
            )?
        } else {
            Vec::new()
        };

        Ok(StreamingGroup {
            ids,
            headers,
            records,
            sequences,
            qualities,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum EncodedOrdinalLengths
{
    Fixed
    {
        len: u32,
        count: u32,
    },
    Explicit(Vec<u32>),
}

impl EncodedOrdinalLengths
{
    fn from_records(records: &[RecordMeta]) -> io::Result<Self>
    {
        let count = u32::try_from(records.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "record group contains too many ordinal lengths",
            )
        })?;
        let Some(first) = records.first() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot describe lengths for an empty record group",
            ));
        };
        if first.sequence_len != VARIABLE_SEQUENCE_LEN
            && records
                .iter()
                .all(|record| record.sequence_len == first.sequence_len)
        {
            Ok(Self::Fixed {
                len: first.sequence_len,
                count,
            })
        } else {
            Ok(Self::Explicit(
                records.iter().map(|record| record.sequence_len).collect(),
            ))
        }
    }

    fn count(&self) -> usize
    {
        match self {
            Self::Fixed { count, .. } => *count as usize,
            Self::Explicit(lengths) => lengths.len(),
        }
    }

    fn fixed_len(&self) -> Option<u32>
    {
        match self {
            Self::Fixed { len, .. } => Some(*len),
            Self::Explicit(_) => None,
        }
    }

    fn retained_bytes(&self) -> usize
    {
        match self {
            Self::Fixed { .. } => 0,
            Self::Explicit(lengths) => {
                lengths.capacity().saturating_mul(size_of::<u32>())
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct PreparedRecordGroup
{
    group_index: u32,
    first_ordinal: u32,
    ids: Vec<u8>,
    headers: Vec<u8>,
    sequences: Vec<u8>,
    qualities: Vec<u8>,
    records: Vec<RecordMeta>,
    ordinal_lengths: EncodedOrdinalLengths,
}

impl PreparedRecordGroup
{
    pub(crate) fn group_index(&self) -> u32
    {
        self.group_index
    }

    pub(crate) fn retained_bytes(&self) -> usize
    {
        self.ids
            .capacity()
            .saturating_add(self.headers.capacity())
            .saturating_add(self.sequences.capacity())
            .saturating_add(self.qualities.capacity())
            .saturating_add(
                self.records
                    .capacity()
                    .saturating_mul(size_of::<RecordMeta>()),
            )
            .saturating_add(self.ordinal_lengths.retained_bytes())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EncodedRecordGroup
{
    group_index: u32,
    first_ordinal: u32,
    record_count: u32,
    payload: Vec<u8>,
    sequences_len: u32,
    sequence_metadata_len: u32,
    sequence_metadata_offset: u64,
    sequence_metadata_compressed_len: u32,
    sequence_chunk_count: u32,
    fixed_sequence_len: u32,
    ordinal_lengths: EncodedOrdinalLengths,
    accounting: RecordGroupSizeAccounting,
}

#[derive(Debug, Clone)]
pub(crate) struct RecordGroupEncoder
{
    codecs: RecordGroupCodecs,
    profile: RecordGroupCompressionProfile,
}

impl RecordGroupEncoder
{
    pub(crate) fn encode(
        &self,
        prepared: PreparedRecordGroup,
        parallel_chunks: bool,
    ) -> io::Result<EncodedRecordGroup>
    {
        encode_prepared_record_group(
            &self.codecs,
            &self.profile,
            prepared,
            parallel_chunks,
        )
    }
}

pub struct RecordGroupWriter
{
    codecs: RecordGroupCodecs,
    profile: RecordGroupCompressionProfile,
    groups: Vec<GroupMeta>,
    hash_records: Vec<HashBuildRecord>,
    build_hash_index: bool,
    pending: Vec<RecordGroupRecord>,
    pending_bytes: usize,
    next_ordinal: u32,
    next_group_index: u32,
    has_qualities: bool,
    quality_mode: Option<bool>,
    ordinal_length_builder: Option<OrdinalLengthIndexBuilder>,
    all_groups_fixed_length: bool,
    ordinal_length_index_min_records: u32,
    accounting: RecordGroupSizeAccounting,
}

impl RecordGroupWriter
{
    pub fn new(sequence_transform: CompressionTransform) -> Self
    {
        let mut profile = RecordGroupCompressionProfile::default();
        profile.sequences.pre_compression_transform = sequence_transform;
        let codecs = RecordGroupCodecs::from(&profile);
        Self::from_profile(profile, codecs)
    }

    pub fn with_profile(
        mut profile: RecordGroupCompressionProfile,
        sequence_transform: CompressionTransform,
    ) -> Self
    {
        profile.sequences.pre_compression_transform = sequence_transform;
        let codecs = RecordGroupCodecs::from(&profile);
        Self::from_profile(profile, codecs)
    }

    fn from_profile(
        profile: RecordGroupCompressionProfile,
        codecs: RecordGroupCodecs,
    ) -> Self
    {
        Self {
            codecs,
            profile,
            groups: Vec::new(),
            hash_records: Vec::new(),
            build_hash_index: true,
            pending: Vec::new(),
            pending_bytes: 0,
            next_ordinal: 0,
            next_group_index: 0,
            has_qualities: false,
            quality_mode: None,
            ordinal_length_builder: None,
            all_groups_fixed_length: true,
            ordinal_length_index_min_records: ORDINAL_LENGTH_INDEX_MIN_RECORDS,
            accounting: RecordGroupSizeAccounting::default(),
        }
    }

    #[cfg(test)]
    fn with_ordinal_length_index_min_records(mut self, min_records: u32)
    -> Self
    {
        self.ordinal_length_index_min_records = min_records;
        self
    }

    pub(crate) fn with_experimental_order2_qualities(
        self,
        records: &[RecordGroupRecord],
    ) -> io::Result<Self>
    {
        let model = order2::Model::train(
            records
                .iter()
                .filter_map(|record| record.qualities.as_deref()),
        )?;
        self.with_experimental_order2_model(model)
    }

    pub(crate) fn with_experimental_order2_model(
        mut self,
        model: order2::Model,
    ) -> io::Result<Self>
    {
        self.codecs.qualities = Arc::new(QualityCodec {
            config: model.to_config()?,
            model: Some(model),
        });
        Ok(self)
    }

    pub fn with_sequence_dictionary(
        mut self,
        dictionary: Option<Vec<u8>>,
    ) -> Self
    {
        let sequences = self
            .codecs
            .sequences
            .as_ref()
            .clone()
            .with_compression_dict(dictionary);
        self.profile.sequences = sequences.clone();
        self.codecs.sequences = Arc::new(sequences);
        self
    }

    /// Enable or disable the ID hash index. Ordinal and linear reads
    /// remain available when the index is disabled.
    pub fn with_hash_index(mut self, enabled: bool) -> Self
    {
        self.build_hash_index = enabled;
        if !enabled {
            self.hash_records.clear();
        }
        self
    }

    pub(crate) fn encoder(&self) -> RecordGroupEncoder
    {
        RecordGroupEncoder {
            codecs: self.codecs.clone(),
            profile: self.profile.clone(),
        }
    }

    pub(crate) fn push_deferred(
        &mut self,
        record: RecordGroupRecord,
    ) -> io::Result<Option<PreparedRecordGroup>>
    {
        let record_has_qualities = record.qualities.is_some();
        if let Some(qualities) = &record.qualities
            && qualities.len() != record.sequence.len()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group quality length must match sequence length",
            ));
        }
        if let Some(expected) = self.quality_mode
            && expected != record_has_qualities
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group records must consistently include qualities",
            ));
        }
        self.quality_mode = Some(record_has_qualities);
        self.pending_bytes = self.pending_bytes.saturating_add(
            record.id.len()
                + record.header.as_ref().map_or(0, Vec::len)
                + record.sequence.len()
                + record.qualities.as_ref().map_or(0, Vec::len),
        );
        self.has_qualities = record_has_qualities;
        self.pending.push(record);
        if self.pending_bytes >= self.profile.group_target_bytes
            || self.pending.len() >= MAX_RECORDS_PER_GROUP
        {
            self.prepare_pending_group()
        } else {
            Ok(None)
        }
    }

    pub(crate) fn take_pending_group(
        &mut self,
    ) -> io::Result<Option<PreparedRecordGroup>>
    {
        self.prepare_pending_group()
    }

    pub fn push<W>(
        &mut self,
        output: &mut W,
        record: RecordGroupRecord,
    ) -> io::Result<()>
    where
        W: Write + Seek,
    {
        if let Some(prepared) = self.push_deferred(record)? {
            let encoded = encode_prepared_record_group(
                &self.codecs,
                &self.profile,
                prepared,
                false,
            )?;
            self.commit_encoded_group(output, encoded)?;
        }
        Ok(())
    }

    pub fn finish<W>(mut self, output: &mut W) -> io::Result<u64>
    where
        W: Write + Seek,
    {
        self.flush_group(output)?;
        let write_ordinal_lengths = should_write_ordinal_length_index(
            self.next_ordinal,
            self.ordinal_length_index_min_records,
            self.all_groups_fixed_length,
        );
        let length_index_footer_offset = if write_ordinal_lengths {
            let builder =
                self.ordinal_length_builder.take().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group lengths are missing their index builder",
                    )
                })?;
            if builder.record_count() != u64::from(self.next_ordinal) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ordinal-length builder does not match the record count",
                ));
            }
            let written = builder.write_sidecar(output)?;
            self.accounting.length_index_payload_bytes = written.payload_bytes;
            self.accounting.length_index_directory_bytes =
                written.directory_bytes;
            self.accounting.length_index_footer_bytes =
                ORDINAL_LENGTH_FOOTER_BYTES as u64;
            self.accounting.length_index_logical_bytes = written
                .record_count
                .checked_mul(size_of::<u32>() as u64)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "ordinal-length logical size overflow",
                    )
                })?;
            self.accounting.length_index_fixed_pages =
                u64::from(written.fixed_page_count);
            self.accounting.length_index_packed_pages =
                u64::from(written.packed_page_count);
            written.footer_offset
        } else {
            // Dropping an unused builder also removes any spill file.
            self.ordinal_length_builder.take();
            0
        };
        let group_table_offset = output.stream_position()?;
        for group in &self.groups {
            write_u32(output, group.first_ordinal)?;
            write_u32(output, group.record_count)?;
            write_u64(output, group.payload_offset)?;
            write_u64(output, group.payload_len)?;
            write_u32(output, group.sequences_len)?;
            write_u32(output, group.sequence_metadata_len)?;
            write_u64(output, group.sequence_metadata_offset)?;
            write_u32(output, group.sequence_metadata_compressed_len)?;
            write_u32(output, group.sequence_chunk_count)?;
            write_u32(output, group.fixed_sequence_len)?;
        }
        self.accounting.group_table_bytes = u64::try_from(self.groups.len())
            .ok()
            .and_then(|count| count.checked_mul(GROUP_TABLE_ROW_BYTES))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group table size overflow",
                )
            })?;
        let hash_index_offset = if self.build_hash_index {
            let offset = output.stream_position()?;
            let bucket_count =
                hash_bucket_count_for_entries(self.hash_records.len());
            self.accounting.hash_header_bytes = HASH_HEADER_BYTES;
            self.accounting.hash_bucket_bytes = (bucket_count as u64)
                .checked_mul(HASH_BUCKET_ROW_BYTES)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "record-group hash bucket size overflow",
                    )
                })?;
            self.accounting.hash_entry_bytes = self.write_hash_index(output)?;
            offset
        } else {
            0
        };

        let accounting_footer_offset = output.stream_position()?;
        let mut section_header = Vec::new();
        section_header.write_all(MAGIC)?;
        write_u32(&mut section_header, VERSION)?;
        write_u64(&mut section_header, u64::from(self.next_ordinal))?;
        write_u32(&mut section_header, self.groups.len() as u32)?;
        write_u8(&mut section_header, u8::from(self.has_qualities))?;
        write_compression_config(&mut section_header, &self.codecs.ids)?;
        write_compression_config(&mut section_header, &self.codecs.headers)?;
        write_compression_config(&mut section_header, &self.codecs.sequences)?;
        write_compression_config(
            &mut section_header,
            &self.codecs.qualities.config,
        )?;
        write_compression_config(&mut section_header, &self.codecs.metadata)?;
        write_u64(&mut section_header, group_table_offset)?;
        write_u64(&mut section_header, hash_index_offset)?;
        write_u64(&mut section_header, length_index_footer_offset)?;
        write_u64(&mut section_header, accounting_footer_offset)?;

        self.accounting.dictionary_bytes =
            record_group_dictionary_bytes(&self.codecs)?;
        self.accounting.section_header_bytes =
            u64::try_from(section_header.len())
                .ok()
                .and_then(|bytes| {
                    bytes.checked_sub(self.accounting.dictionary_bytes)
                })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group section header size is inconsistent",
                    )
                })?;
        self.accounting.accounting_footer_bytes =
            RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64;
        self.accounting.accounted_bytes = self.accounting.component_bytes()?;
        self.accounting.residual_bytes = 0;
        write_accounting_summary(output, self.accounting)?;

        let section_offset = output.stream_position()?;
        output.write_all(&section_header)?;
        let data_start = self
            .groups
            .first()
            .map_or(group_table_offset, |group| group.payload_offset);
        let written_bytes = output
            .stream_position()?
            .checked_sub(data_start)
            .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group section byte range is inconsistent",
            )
        })?;
        if written_bytes != self.accounting.accounted_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group writer accounting does not reconcile",
            ));
        }
        Ok(section_offset)
    }

    fn flush_group<W>(&mut self, output: &mut W) -> io::Result<()>
    where
        W: Write + Seek,
    {
        let Some(prepared) = self.prepare_pending_group()? else {
            return Ok(());
        };
        let encoded = encode_prepared_record_group(
            &self.codecs,
            &self.profile,
            prepared,
            false,
        )?;
        self.commit_encoded_group(output, encoded)
    }

    fn prepare_pending_group(
        &mut self,
    ) -> io::Result<Option<PreparedRecordGroup>>
    {
        if self.pending.is_empty() {
            return Ok(None);
        }

        let pending_count =
            u32::try_from(self.pending.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record group contains too many records",
                )
            })?;
        let next_ordinal = self
            .next_ordinal
            .checked_add(pending_count)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record count exceeds the 32-bit ordinal limit",
                )
            })?;
        let next_group_index =
            self.next_group_index.checked_add(1).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group count exceeds the 32-bit limit",
                )
            })?;

        let mut lane_totals = [0u64; 4];
        for record in &self.pending {
            let lengths = [
                record.id.len(),
                record.header.as_ref().map_or(0, Vec::len),
                record.sequence.len(),
                record.qualities.as_ref().map_or(0, Vec::len),
            ];
            for (total, len) in lane_totals.iter_mut().zip(lengths) {
                let len = u64::try_from(len).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "record-group lane length exceeds platform limits",
                    )
                })?;
                *total = total.checked_add(len).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "record-group lane length overflow",
                    )
                })?;
                if *total > u64::from(u32::MAX) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "record-group lane exceeds the 32-bit coordinate limit",
                    ));
                }
            }
        }

        let first_ordinal = self.next_ordinal;
        if self.build_hash_index
            && self.hash_records.len() != first_ordinal as usize
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group hash ordinals are not contiguous",
            ));
        }

        let mut ids = Vec::with_capacity(lane_totals[0] as usize);
        let mut headers = Vec::with_capacity(lane_totals[1] as usize);
        let mut sequences = Vec::with_capacity(lane_totals[2] as usize);
        let mut qualities = Vec::with_capacity(lane_totals[3] as usize);
        let mut records = Vec::with_capacity(self.pending.len());

        for record in self.pending.drain(..) {
            if self.build_hash_index {
                self.hash_records
                    .push(encode_hash_build_record(xxh3_64(&record.id)));
            }
            let id_start = ids.len() as u32;
            ids.extend_from_slice(&record.id);
            let header_start = headers.len() as u32;
            if let Some(header) = &record.header {
                headers.extend_from_slice(header);
            }
            let sequence_start = sequences.len() as u32;
            sequences.extend_from_slice(&record.sequence);
            let quality_start = qualities.len() as u32;
            if let Some(quality) = &record.qualities {
                qualities.extend_from_slice(quality);
            }
            records.push(RecordMeta {
                id_start,
                id_len: record.id.len() as u32,
                header_start,
                header_len: record
                    .header
                    .as_ref()
                    .map_or(0, |header| header.len() as u32),
                sequence_start,
                sequence_len: record.sequence.len() as u32,
                quality_start,
                quality_len: record
                    .qualities
                    .as_ref()
                    .map_or(0, |quality| quality.len() as u32),
            });
        }

        self.next_ordinal = next_ordinal;
        self.next_group_index = next_group_index;
        self.pending_bytes = 0;
        let ordinal_lengths = EncodedOrdinalLengths::from_records(&records)?;
        Ok(Some(PreparedRecordGroup {
            group_index: next_group_index - 1,
            first_ordinal,
            ids,
            headers,
            sequences,
            qualities,
            records,
            ordinal_lengths,
        }))
    }

    pub(crate) fn commit_encoded_group<W>(
        &mut self,
        output: &mut W,
        encoded: EncodedRecordGroup,
    ) -> io::Result<()>
    where
        W: Write + Seek,
    {
        let expected_group_index =
            u32::try_from(self.groups.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group count exceeds the 32-bit limit",
                )
            })?;
        if encoded.group_index != expected_group_index {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "encoded record groups must be committed in input order",
            ));
        }
        let expected_first_ordinal =
            self.groups.last().map_or(Ok(0), |group| {
                group
                    .first_ordinal
                    .checked_add(group.record_count)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "committed record-group ordinal overflow",
                        )
                    })
            })?;
        if encoded.first_ordinal != expected_first_ordinal {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "encoded record-group ordinals are not contiguous",
            ));
        }
        if encoded.ordinal_lengths.count() != encoded.record_count as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "encoded ordinal lengths do not match the record count",
            ));
        }
        if encoded.ordinal_lengths.fixed_len()
            != (encoded.fixed_sequence_len != VARIABLE_SEQUENCE_LEN)
                .then_some(encoded.fixed_sequence_len)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "encoded ordinal lengths do not match the group layout",
            ));
        }

        if self.ordinal_length_builder.is_none() {
            self.ordinal_length_builder =
                Some(OrdinalLengthIndexBuilder::new(None)?);
        }
        let builder = self.ordinal_length_builder.as_mut().unwrap();
        match &encoded.ordinal_lengths {
            EncodedOrdinalLengths::Fixed { len, count } => {
                builder.push_constant(*len, *count)?;
            }
            EncodedOrdinalLengths::Explicit(lengths) => {
                self.all_groups_fixed_length = false;
                builder.push_explicit(lengths)?;
            }
        }

        let payload_offset = output.stream_position()?;
        self.accounting.add_group(&encoded.accounting)?;
        output.write_all(&encoded.payload)?;
        let payload_len =
            u64::try_from(encoded.payload.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group payload exceeds platform limits",
                )
            })?;
        let sequence_metadata_offset = payload_offset
            .checked_add(encoded.sequence_metadata_offset)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record-group sequence metadata offset overflow",
                )
            })?;
        self.groups.push(GroupMeta {
            first_ordinal: encoded.first_ordinal,
            record_count: encoded.record_count,
            payload_offset,
            payload_len,
            sequences_len: encoded.sequences_len,
            sequence_metadata_len: encoded.sequence_metadata_len,
            sequence_metadata_offset,
            sequence_metadata_compressed_len: encoded
                .sequence_metadata_compressed_len,
            sequence_chunk_count: encoded.sequence_chunk_count,
            fixed_sequence_len: encoded.fixed_sequence_len,
        });
        Ok(())
    }

    fn write_hash_index<W>(&mut self, output: &mut W) -> io::Result<u64>
    where
        W: Write,
    {
        let bucket_count =
            hash_bucket_count_for_entries(self.hash_records.len());
        let mut buckets = vec![HashBucket { start: 0, count: 0 }; bucket_count];
        for hash in &self.hash_records {
            let bucket = hash_build_bucket(hash, bucket_count);
            buckets[bucket].count =
                buckets[bucket].count.checked_add(1).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "record-group hash bucket exceeds the 32-bit limit",
                    )
                })?;
        }
        let mut entry_count = 0u32;
        for bucket in &mut buckets {
            bucket.start = entry_count;
            entry_count =
                entry_count.checked_add(bucket.count).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "record-group hash index exceeds the 32-bit limit",
                    )
                })?;
        }
        let mut next_entry = buckets
            .iter()
            .map(|bucket| bucket.start)
            .collect::<Vec<_>>();
        let hashes = std::mem::take(&mut self.hash_records);
        let mut entries: Vec<HashEntryV5Row> =
            vec![[0u8; HASH_ENTRY_ROW_BYTES as usize]; hashes.len()];
        let mut max_gap = 0u32;
        let mut previous = vec![0u32; bucket_count];
        for (ordinal, hash) in hashes.iter().enumerate() {
            let bucket = hash_build_bucket(hash, bucket_count);
            let ordinal = ordinal as u32; // The prefix sum above fits in u32.
            max_gap = max_gap.max(ordinal - previous[bucket]);
            previous[bucket] = ordinal;
            entries[next_entry[bucket] as usize] =
                encode_hash_entry_v5(hash_build_fingerprint(hash), ordinal);
            next_entry[bucket] += 1;
        }
        drop(hashes);

        // Keep the small single-bucket layout and fall back to absolute
        // ordinals when gaps would require all four bytes.
        let row_bytes = if bucket_count == 1 {
            HASH_ENTRY_ROW_BYTES
        } else {
            2 + u64::from((32 - max_gap.leading_zeros()).div_ceil(8).max(1))
        };
        output.write_all(hash_deltas::magic(row_bytes))?;
        write_u32(output, buckets.len() as u32)?;
        write_u64(output, entries.len() as u64)?;
        for bucket in &buckets {
            write_u32(output, bucket.start)?;
            write_u32(output, bucket.count)?;
        }
        hash_deltas::write_entries(
            output,
            &buckets,
            &entries,
            row_bytes as usize,
        )?;
        Ok(entries.len() as u64 * row_bytes)
    }
}

fn encode_prepared_record_group(
    codecs: &RecordGroupCodecs,
    profile: &RecordGroupCompressionProfile,
    prepared: PreparedRecordGroup,
    parallel_chunks: bool,
) -> io::Result<EncodedRecordGroup>
{
    let PreparedRecordGroup {
        group_index,
        first_ordinal,
        ids,
        headers,
        sequences,
        qualities,
        records,
        ordinal_lengths,
    } = prepared;
    let record_count = u32::try_from(records.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "record group contains too many records",
        )
    })?;
    if records.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot encode an empty record group",
        ));
    }

    let sequence_chunks = compress_sequence_chunks(
        codecs,
        profile,
        &records,
        &sequences,
        parallel_chunks,
    )?;
    let sequence_chunk_count =
        u32::try_from(sequence_chunks.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group has too many sequence chunks",
            )
        })?;
    let quality_chunks = compress_quality_chunks(
        codecs,
        profile,
        &records,
        &qualities,
        parallel_chunks,
    )?;
    let metadata = encode_record_metadata(&records);
    if ordinal_lengths.count() != records.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ordinal-length descriptor count does not match its record group",
        ));
    }
    let fixed_sequence_len =
        ordinal_lengths.fixed_len().unwrap_or(VARIABLE_SEQUENCE_LEN);
    let sequence_metadata = if fixed_sequence_len == VARIABLE_SEQUENCE_LEN {
        encode_sequence_metadata(&records)
    } else {
        Vec::new()
    };
    let (sequence_chunk_metadata_bytes, sequence_payload_bytes) =
        encoded_chunk_accounting(&sequence_chunks)?;
    let (quality_chunk_metadata_bytes, quality_payload_bytes) =
        encoded_chunk_accounting(&quality_chunks)?;

    let mut output = Cursor::new(Vec::new());
    output.write_all(GROUP_MAGIC)?;
    write_u32(&mut output, record_count)?;
    write_u64(&mut output, ids.len() as u64)?;
    write_u64(&mut output, headers.len() as u64)?;
    write_u64(&mut output, sequences.len() as u64)?;
    write_u64(&mut output, qualities.len() as u64)?;
    write_u64(&mut output, metadata.len() as u64)?;
    write_u64(&mut output, sequence_metadata.len() as u64)?;
    write_u32(&mut output, sequence_chunk_count)?;
    write_u32(&mut output, quality_chunks.len() as u32)?;
    let ids_compressed = write_compressed_lane(&mut output, &codecs.ids, &ids)?;
    let headers_compressed =
        write_compressed_lane(&mut output, &codecs.headers, &headers)?;
    let record_metadata_compressed =
        write_compressed_lane(&mut output, &codecs.metadata, &metadata)?;
    let sequence_metadata_lane_offset = output.stream_position()?;
    let sequence_metadata_compressed_len =
        if fixed_sequence_len == VARIABLE_SEQUENCE_LEN {
            write_compressed_lane(
                &mut output,
                &codecs.metadata,
                &sequence_metadata,
            )?
        } else {
            write_u64(&mut output, 0)?;
            0
        };
    let sequence_metadata_offset = sequence_metadata_lane_offset
        .checked_add(COMPRESSED_LANE_PREFIX_BYTES)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group sequence metadata offset overflow",
            )
        })?;
    write_chunked_lane(&mut output, sequence_chunks)?;
    write_chunked_lane(&mut output, quality_chunks)?;

    let mut accounting = RecordGroupSizeAccounting {
        group_header_bytes: GROUP_HEADER_BYTES,
        ids_bytes: COMPRESSED_LANE_PREFIX_BYTES
            .checked_add(ids_compressed as u64)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "ID lane size overflow",
                )
            })?,
        headers_bytes: COMPRESSED_LANE_PREFIX_BYTES
            .checked_add(headers_compressed as u64)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "header lane size overflow",
                )
            })?,
        record_metadata_bytes: COMPRESSED_LANE_PREFIX_BYTES
            .checked_add(record_metadata_compressed as u64)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "record metadata lane size overflow",
                )
            })?,
        sequence_metadata_bytes: COMPRESSED_LANE_PREFIX_BYTES
            .checked_add(sequence_metadata_compressed_len as u64)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "sequence metadata lane size overflow",
                )
            })?,
        sequence_chunk_metadata_bytes,
        sequence_payload_bytes,
        quality_chunk_metadata_bytes,
        quality_payload_bytes,
        ..RecordGroupSizeAccounting::default()
    };
    accounting.accounted_bytes = accounting.group_payload_bytes()?;
    let encoded_payload_len =
        u64::try_from(output.get_ref().len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "record-group payload length exceeds u64",
            )
        })?;
    if accounting.accounted_bytes != encoded_payload_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "encoded record-group accounting does not reconcile",
        ));
    }

    Ok(EncodedRecordGroup {
        group_index,
        first_ordinal,
        record_count,
        payload: output.into_inner(),
        sequences_len: sequences.len() as u32,
        sequence_metadata_len: sequence_metadata.len() as u32,
        sequence_metadata_offset,
        sequence_metadata_compressed_len: u32::try_from(
            sequence_metadata_compressed_len,
        )
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "compressed sequence metadata exceeds the 32-bit size limit",
            )
        })?,
        sequence_chunk_count,
        fixed_sequence_len,
        ordinal_lengths,
        accounting,
    })
}

fn compress_sequence_chunks(
    codecs: &RecordGroupCodecs,
    profile: &RecordGroupCompressionProfile,
    records: &[RecordMeta],
    sequences: &[u8],
    parallel: bool,
) -> io::Result<Vec<EncodedChunk>>
{
    match profile.random_access_layout {
        RecordGroupRandomAccessLayout::WholeGroup => compress_lane_chunks(
            &codecs.sequences,
            sequences,
            usize::MAX,
            parallel,
        ),
        RecordGroupRandomAccessLayout::ByteChunks => {
            let chunk_target = choose_sequence_chunk_target(records, profile);
            compress_record_aligned_chunks(
                &codecs.sequences,
                records,
                sequences,
                chunk_target,
                |record| (record.sequence_start, record.sequence_len),
                parallel,
            )
        }
        RecordGroupRandomAccessLayout::AdaptiveByteChunks => {
            let chunk_target = choose_sequence_chunk_target(records, profile);
            compress_adaptive_record_aligned_chunks(
                &codecs.sequences,
                records,
                sequences,
                chunk_target,
                |record| (record.sequence_start, record.sequence_len),
                parallel,
            )
        }
        RecordGroupRandomAccessLayout::RecordSlabs => {
            let chunk_target = normalized_chunk_target(
                profile.sequence_chunk_bytes,
                LANE_CHUNK_TARGET_BYTES,
            );
            compress_record_slabs(
                &codecs.sequences,
                records,
                sequences,
                profile.record_slab_records,
                chunk_target,
                |record| (record.sequence_start, record.sequence_len),
                parallel,
            )
        }
    }
}

fn compress_quality_chunks(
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
    let chunk_target =
        normalized_chunk_target(profile.quality_chunk_bytes, usize::MAX);
    match profile.random_access_layout {
        RecordGroupRandomAccessLayout::WholeGroup => compress_lane_chunks(
            &codecs.qualities.config,
            qualities,
            usize::MAX,
            parallel,
        ),
        RecordGroupRandomAccessLayout::ByteChunks => {
            compress_record_aligned_chunks(
                &codecs.qualities.config,
                records,
                qualities,
                chunk_target,
                |record| (record.quality_start, record.quality_len),
                parallel,
            )
        }
        RecordGroupRandomAccessLayout::AdaptiveByteChunks => {
            compress_adaptive_record_aligned_chunks(
                &codecs.qualities.config,
                records,
                qualities,
                chunk_target,
                |record| (record.quality_start, record.quality_len),
                parallel,
            )
        }
        RecordGroupRandomAccessLayout::RecordSlabs => compress_record_slabs(
            &codecs.qualities.config,
            records,
            qualities,
            profile.record_slab_records,
            chunk_target,
            |record| (record.quality_start, record.quality_len),
            parallel,
        ),
    }
}

#[derive(Debug)]
struct EncodedChunk
{
    uncompressed_start: u32,
    uncompressed_len: u32,
    compressed: Vec<u8>,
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

fn compress_record_aligned_chunks(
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

fn compress_adaptive_record_aligned_chunks(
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

fn choose_sequence_chunk_target(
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

fn read_id_sequence_core<R: Read + Seek>(
    input: &mut R,
    origin: u64,
    group_index: usize,
    meta: &GroupMeta,
    codecs: &RecordGroupCodecs,
) -> io::Result<IdSequenceGroupCore>
{
    expect_magic(input, GROUP_MAGIC)?;
    let record_count = read_u32(input)? as usize;
    validate_len(record_count, meta.record_count as usize)?;
    let ids_len = read_usize(input, "ID lane length")?;
    let headers_len = read_usize(input, "header lane length")?;
    let sequences_len = read_usize(input, "sequence lane length")?;
    let qualities_len = read_usize(input, "quality lane length")?;
    let metadata_len = read_usize(input, "metadata lane length")?;
    let _sequence_metadata_len =
        read_usize(input, "sequence metadata lane length")?;
    let sequence_chunk_count = read_u32(input)? as usize;
    let _quality_chunk_count = read_u32(input)? as usize;
    let ids = read_compressed_lane(input, &codecs.ids, ids_len)?;
    skip_compressed_lane(input)?;
    let metadata = read_compressed_lane(input, &codecs.metadata, metadata_len)?;
    skip_compressed_lane(input)?;
    let records = decode_record_metadata(&metadata, record_count)?;
    validate_record_metadata_lanes(
        &records,
        ids_len,
        headers_len,
        sequences_len,
        qualities_len,
    )?;
    validate_len(sequence_chunk_count, meta.sequence_chunk_count as usize)?;
    let table_offset = meta.sequence_metadata_offset
        + u64::from(meta.sequence_metadata_compressed_len);
    if input.stream_position()? != table_offset - origin {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record-group sequence table offset differs from directory",
        ));
    }
    let payload_start = meta.sequence_payload_offset();
    let sequence_chunks =
        read_chunk_rows(input, sequence_chunk_count, payload_start)?;
    validate_chunk_layout(
        &sequence_chunks,
        sequences_len,
        payload_start,
        meta.payload_offset + meta.payload_len,
    )?;
    Ok(IdSequenceGroupCore {
        group_index,
        ids,
        records,
        sequence_chunks,
    })
}

fn read_chunk_table<R>(
    input: &mut R,
    count: usize,
) -> io::Result<Vec<ChunkMeta>>
where
    R: Read + Seek,
{
    let table_bytes = (count as u64).checked_mul(8).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "record-group chunk table size overflow",
        )
    })?;
    let payload_offset = input
        .stream_position()?
        .checked_add(table_bytes)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group chunk payload offset overflow",
            )
        })?;
    read_chunk_rows(input, count, payload_offset)
}

fn read_chunk_rows<R: Read>(
    input: &mut R,
    count: usize,
    mut payload_offset: u64,
) -> io::Result<Vec<ChunkMeta>>
{
    let mut uncompressed_start = 0u64;
    let mut chunks = Vec::with_capacity(count);
    // Buffer the length pairs together, including when the caller is a
    // positional reader. The first payload starts directly after the
    // table.
    let mut rows = [[0u8; 8]; 256];
    while chunks.len() < count {
        let n = (count - chunks.len()).min(rows.len());
        let block = &mut rows[..n];
        input.read_exact(block.as_flattened_mut())?;
        for row in block {
            let uncompressed_len =
                u32::from_le_bytes(row[..4].try_into().unwrap());
            let compressed_len =
                u32::from_le_bytes(row[4..].try_into().unwrap());
            chunks.push(ChunkMeta {
                uncompressed_start: u32::try_from(uncompressed_start).map_err(
                    |_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "record-group chunk coordinate exceeds u32",
                        )
                    },
                )?,
                uncompressed_len,
                payload_offset,
                compressed_len,
            });
            uncompressed_start = uncompressed_start
                .checked_add(u64::from(uncompressed_len))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group chunk coordinate overflow",
                    )
                })?;
            payload_offset = payload_offset
                .checked_add(u64::from(compressed_len))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "record-group chunk payload offset overflow",
                    )
                })?;
        }
    }
    Ok(chunks)
}

fn validate_chunk_layout(
    chunks: &[ChunkMeta],
    expected_uncompressed_len: usize,
    payload_start: u64,
    payload_limit: u64,
) -> io::Result<u64>
{
    let mut expected_uncompressed_start = 0u64;
    let mut expected_payload_offset = payload_start;
    for chunk in chunks {
        if u64::from(chunk.uncompressed_start) != expected_uncompressed_start {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group chunks are not contiguous",
            ));
        }
        if chunk.payload_offset != expected_payload_offset {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group chunk payloads are not contiguous",
            ));
        }
        expected_uncompressed_start = expected_uncompressed_start
            .checked_add(u64::from(chunk.uncompressed_len))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group chunk length overflow",
                )
            })?;
        expected_payload_offset = expected_payload_offset
            .checked_add(u64::from(chunk.compressed_len))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group chunk payload overflow",
                )
            })?;
        if expected_payload_offset > payload_limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group chunk payload exceeds its group",
            ));
        }
    }
    if expected_uncompressed_start
        != u64::try_from(expected_uncompressed_len).unwrap_or(u64::MAX)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record-group chunks do not cover their lane",
        ));
    }
    Ok(expected_payload_offset)
}

trait ChunkDecoder
{
    fn config(&self) -> &CompressionConfig;

    fn validate_chunk_size(&self, chunk: &ChunkMeta) -> io::Result<()>
    {
        if self.config().compression_type == CompressionType::RansOrder2
            && (chunk.uncompressed_len == 0
                || chunk.uncompressed_len as usize > order2::CHUNK_BYTES
                || chunk.compressed_len == 0
                || chunk.compressed_len
                    > chunk.uncompressed_len.saturating_add(1))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid previous-two quality chunk size",
            ));
        }
        Ok(())
    }

    fn decode_chunk(
        &self,
        bytes: &[u8],
        len: usize,
        out: &mut Vec<u8>,
    ) -> io::Result<()>
    {
        decompress_known_len_into(self.config(), bytes, len, out)
    }
}

impl ChunkDecoder for CompressionConfig
{
    fn config(&self) -> &CompressionConfig
    {
        self
    }
}

impl ChunkDecoder for QualityCodec
{
    fn config(&self) -> &CompressionConfig
    {
        &self.config
    }

    fn decode_chunk(
        &self,
        bytes: &[u8],
        len: usize,
        out: &mut Vec<u8>,
    ) -> io::Result<()>
    {
        if let Some(model) = &self.model {
            model.decode(bytes, len, out)
        } else {
            self.config.decode_chunk(bytes, len, out)
        }
    }
}

impl<T: ChunkDecoder> ChunkDecoder for Arc<T>
{
    fn config(&self) -> &CompressionConfig
    {
        self.as_ref().config()
    }

    fn decode_chunk(
        &self,
        bytes: &[u8],
        len: usize,
        out: &mut Vec<u8>,
    ) -> io::Result<()>
    {
        self.as_ref().decode_chunk(bytes, len, out)
    }
}

fn read_chunk_payload<R>(
    input: &mut R,
    decoder: &impl ChunkDecoder,
    chunk: &ChunkMeta,
    compressed: &mut Vec<u8>,
) -> io::Result<Vec<u8>>
where
    R: Read + Seek,
{
    decoder.validate_chunk_size(chunk)?;
    input.seek(SeekFrom::Start(chunk.payload_offset))?;
    compressed.resize(chunk.compressed_len as usize, 0);
    input.read_exact(compressed)?;
    let mut decoded = Vec::new();
    decoder.decode_chunk(
        compressed,
        chunk.uncompressed_len as usize,
        &mut decoded,
    )?;
    if compressed.capacity() > COMPRESSED_SCRATCH_MAX_RETAINED_BYTES {
        *compressed = Vec::new();
    }
    Ok(decoded)
}

fn read_lane_range_cached<R>(
    input: &mut R,
    decoder: &impl ChunkDecoder,
    chunks: &[ChunkMeta],
    start: u32,
    len: u32,
    cache: &mut DecodedLaneCache,
    compressed_scratch: &mut Vec<u8>,
) -> io::Result<Vec<u8>>
where
    R: Read + Seek,
{
    let codec = decoder.config();
    if len == 0 {
        return Ok(Vec::new());
    }
    let Some((group_index, chunk_count)) = cache.active_group else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "decoded lane cache was not prepared",
        ));
    };
    if chunk_count != chunks.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "decoded lane cache does not match its chunk table",
        ));
    }
    let end = start.saturating_add(len);
    let mut out = Vec::with_capacity(len as usize);
    let first_chunk = chunks.partition_point(|chunk| {
        chunk
            .uncompressed_start
            .saturating_add(chunk.uncompressed_len)
            <= start
    });
    for (chunk_idx, chunk) in chunks.iter().enumerate().skip(first_chunk) {
        let chunk_start = chunk.uncompressed_start;
        let chunk_end = chunk_start.saturating_add(chunk.uncompressed_len);
        if chunk_start >= end {
            break;
        }
        let key = (group_index, chunk_idx);
        if !cache.contains_or_promote_masked_chunk(
            key, codec, chunk.uncompressed_len as usize,
        )? {
            let take_start = start.saturating_sub(chunk_start) as usize;
            let take_end =
                end.min(chunk_end).saturating_sub(chunk_start) as usize;
            let take_len = take_end.saturating_sub(take_start);
            let chunk_len = chunk.uncompressed_len as usize;
            if codec.compression_type == CompressionType::NONE
                && codec.pre_compression_transform == CompressionTransform::None
            {
                validate_len(chunk.compressed_len as usize, chunk_len)?;
                let payload_offset = chunk
                    .payload_offset
                    .checked_add(take_start as u64)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "raw sequence range offset overflow",
                        )
                    })?;
                input.seek(SeekFrom::Start(payload_offset))?;
                let output_start = out.len();
                let output_end =
                    output_start.checked_add(take_len).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "raw sequence output range overflow",
                        )
                    })?;
                out.resize(output_end, 0);
                input.read_exact(&mut out[output_start..])?;
                continue;
            }
            if codec.pre_compression_transform != CompressionTransform::None
                && cache.transformed_key == Some(key)
            {
                codec.reverse_range_into(
                    &cache.transformed_scratch,
                    chunk_len,
                    take_start,
                    take_len,
                    &mut cache.range_scratch,
                )?;
                validate_len(cache.range_scratch.len(), take_len)?;
                out.extend_from_slice(&cache.range_scratch);
                continue;
            }
            let small_transformed_range = codec.pre_compression_transform
                != CompressionTransform::None
                && take_len
                    .saturating_mul(PARTIAL_TRANSFORM_MAX_FRACTION_DENOMINATOR)
                    <= chunk_len;
            let use_partial_transform = small_transformed_range
                && (chunk_len > cache.max_bytes
                    || !cache.partially_decoded.contains(&key));
            if use_partial_transform {
                input.seek(SeekFrom::Start(chunk.payload_offset))?;
                compressed_scratch.resize(chunk.compressed_len as usize, 0);
                input.read_exact(compressed_scratch)?;
                cache.transformed_key = None;
                if codec.compression_type == CompressionType::NONE {
                    std::mem::swap(
                        compressed_scratch,
                        &mut cache.transformed_scratch,
                    );
                } else {
                    codec.decompress_pre_transform_into(
                        compressed_scratch,
                        chunk_len,
                        &mut cache.transformed_scratch,
                    )?;
                }
                codec.reverse_range_into(
                    &cache.transformed_scratch,
                    chunk_len,
                    take_start,
                    take_len,
                    &mut cache.range_scratch,
                )?;
                validate_len(cache.range_scratch.len(), take_len)?;
                out.extend_from_slice(&cache.range_scratch);
                if chunk_len <= cache.max_bytes {
                    cache.record_partial_decode(chunk_idx);
                }
                if compressed_scratch.capacity()
                    > COMPRESSED_SCRATCH_MAX_RETAINED_BYTES
                {
                    *compressed_scratch = Vec::new();
                }
                cache.retain_transformed_chunk(key);
                if cache.range_scratch.capacity()
                    > COMPRESSED_SCRATCH_MAX_RETAINED_BYTES
                {
                    cache.range_scratch = Vec::new();
                }
                continue;
            }
            let decoded =
                read_chunk_payload(input, decoder, chunk, compressed_scratch)?;
            if decoded.len() > cache.max_bytes {
                out.extend_from_slice(&decoded[take_start..take_end]);
                continue;
            }
            let inserted = cache.insert(chunk_idx, decoded);
            debug_assert!(inserted);
        } else {
            cache.touch(key);
        }
        let decoded = cache.chunks.get(&key).unwrap();
        let take_start = start.saturating_sub(chunk_start) as usize;
        let take_end = end.min(chunk_end).saturating_sub(chunk_start) as usize;
        out.extend_from_slice(&decoded[take_start..take_end]);
    }
    validate_len(out.len(), len as usize)?;
    Ok(out)
}

fn write_uninit_bytes(out: &mut [MaybeUninit<u8>], bytes: &[u8])
{
    assert_eq!(out.len(), bytes.len());
    // SAFETY: callers provide decoded-cache/range-scratch sources and a
    // distinct fixed-batch output allocation, so the regions cannot
    // overlap. Both pointers cover at least `bytes.len()` elements,
    // and every `u8` bit pattern is valid in `MaybeUninit<u8>`.
    unsafe {
        ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            out.as_mut_ptr().cast::<u8>(),
            bytes.len(),
        );
    }
}

fn increment_lane_chunk_uses(
    chunks: &[ChunkMeta],
    start: u32,
    len: u32,
    uses: &mut [u32],
    mut on_first_touch: impl FnMut(usize, &ChunkMeta),
) -> io::Result<()>
{
    if len == 0 {
        return Ok(());
    }
    if uses.len() != chunks.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "chunk-use counters do not match the chunk table",
        ));
    }
    let end = start.checked_add(len).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "sequence range overflow")
    })?;
    let first_chunk = chunks.partition_point(|chunk| {
        chunk
            .uncompressed_start
            .saturating_add(chunk.uncompressed_len)
            <= start
    });
    let mut covered = 0u32;
    for (chunk_idx, chunk) in chunks.iter().enumerate().skip(first_chunk) {
        let chunk_start = chunk.uncompressed_start;
        let chunk_end = chunk_start.saturating_add(chunk.uncompressed_len);
        if chunk_start >= end {
            break;
        }
        let overlap_start = start.max(chunk_start);
        let overlap_end = end.min(chunk_end);
        covered =
            covered.saturating_add(overlap_end.saturating_sub(overlap_start));
        if uses[chunk_idx] == 0 {
            on_first_touch(chunk_idx, chunk);
        }
        uses[chunk_idx] = uses[chunk_idx].saturating_add(1);
    }
    validate_len(covered as usize, len as usize)
}

fn read_lane_range_cached_into<R>(
    input: &mut R,
    codec: &CompressionConfig,
    chunks: &[ChunkMeta],
    start: u32,
    out: &mut [MaybeUninit<u8>],
    cache: &mut DecodedLaneCache,
    compressed_scratch: &mut Vec<u8>,
    partial_chunk_uses: Option<&[u32]>,
    range_scratch: &mut Vec<u8>,
) -> io::Result<()>
where
    R: Read + Seek,
{
    if out.is_empty() {
        return Ok(());
    }
    let len = u32::try_from(out.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "sequence window length exceeds u32",
        )
    })?;
    let end = start.checked_add(len).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "sequence window range overflow",
        )
    })?;
    let Some((group_index, chunk_count)) = cache.active_group else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "decoded lane cache was not prepared",
        ));
    };
    if chunk_count != chunks.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "decoded lane cache does not match its chunk table",
        ));
    }

    let first_chunk = chunks.partition_point(|chunk| {
        chunk
            .uncompressed_start
            .saturating_add(chunk.uncompressed_len)
            <= start
    });
    let mut written = 0usize;
    for (chunk_idx, chunk) in chunks.iter().enumerate().skip(first_chunk) {
        let chunk_start = chunk.uncompressed_start;
        let chunk_end = chunk_start.saturating_add(chunk.uncompressed_len);
        if chunk_start >= end {
            break;
        }
        let take_start = start.saturating_sub(chunk_start) as usize;
        let take_end = end.min(chunk_end).saturating_sub(chunk_start) as usize;
        let take_len = take_end.saturating_sub(take_start);
        let output_end = written.checked_add(take_len).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "sequence window output overflow",
            )
        })?;
        if output_end > out.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sequence window exceeds output row",
            ));
        }

        let key = (group_index, chunk_idx);
        if !cache.contains_or_promote_masked_chunk(
            key, codec, chunk.uncompressed_len as usize,
        )? {
            let chunk_len = chunk.uncompressed_len as usize;
            if codec.compression_type == CompressionType::NONE
                && codec.pre_compression_transform == CompressionTransform::None
            {
                validate_len(
                    chunk.compressed_len as usize,
                    chunk.uncompressed_len as usize,
                )?;
                let payload_offset = chunk
                    .payload_offset
                    .checked_add(take_start as u64)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "raw sequence range offset overflow",
                        )
                    })?;
                input.seek(SeekFrom::Start(payload_offset))?;
                range_scratch.resize(take_len, 0);
                input.read_exact(range_scratch)?;
                write_uninit_bytes(
                    &mut out[written..output_end],
                    range_scratch,
                );
                written = output_end;
                continue;
            }
            if codec.pre_compression_transform != CompressionTransform::None
                && cache.transformed_key == Some(key)
            {
                codec.reverse_range_into(
                    &cache.transformed_scratch,
                    chunk_len,
                    take_start,
                    take_len,
                    range_scratch,
                )?;
                validate_len(range_scratch.len(), take_len)?;
                write_uninit_bytes(
                    &mut out[written..output_end],
                    range_scratch,
                );
                written = output_end;
                continue;
            }
            let planned_range_is_small = match partial_chunk_uses {
                Some(uses) => {
                    uses.get(chunk_idx)
                        .copied()
                        .unwrap_or(0)
                        .saturating_mul(out.len() as u32)
                        .saturating_mul(
                            PARTIAL_TRANSFORM_MAX_FRACTION_DENOMINATOR as u32,
                        )
                        <= chunk.uncompressed_len
                }
                None => {
                    take_len.saturating_mul(
                        PARTIAL_TRANSFORM_MAX_FRACTION_DENOMINATOR,
                    ) <= chunk_len
                }
            };
            let use_partial_transform = codec.pre_compression_transform
                != CompressionTransform::None
                && planned_range_is_small
                && (chunk_len > cache.max_bytes
                    || !cache.partially_decoded.contains(&key));
            if use_partial_transform {
                input.seek(SeekFrom::Start(chunk.payload_offset))?;
                compressed_scratch.resize(chunk.compressed_len as usize, 0);
                input.read_exact(compressed_scratch)?;
                cache.transformed_key = None;
                if codec.compression_type == CompressionType::NONE {
                    std::mem::swap(
                        compressed_scratch,
                        &mut cache.transformed_scratch,
                    );
                } else {
                    codec.decompress_pre_transform_into(
                        compressed_scratch,
                        chunk_len,
                        &mut cache.transformed_scratch,
                    )?;
                }
                codec.reverse_range_into(
                    &cache.transformed_scratch,
                    chunk_len,
                    take_start,
                    take_len,
                    range_scratch,
                )?;
                validate_len(range_scratch.len(), take_len)?;
                if chunk_len <= cache.max_bytes {
                    cache.record_partial_decode(chunk_idx);
                }
                write_uninit_bytes(
                    &mut out[written..output_end],
                    range_scratch,
                );
                if compressed_scratch.capacity()
                    > COMPRESSED_SCRATCH_MAX_RETAINED_BYTES
                {
                    *compressed_scratch = Vec::new();
                }
                cache.retain_transformed_chunk(key);
                written = output_end;
                continue;
            }
            let decoded =
                read_chunk_payload(input, codec, chunk, compressed_scratch)?;
            if decoded.len() > cache.max_bytes {
                write_uninit_bytes(
                    &mut out[written..output_end],
                    &decoded[take_start..take_end],
                );
                written = output_end;
                continue;
            }
            let inserted = cache.insert(chunk_idx, decoded);
            debug_assert!(inserted);
        } else {
            cache.touch(key);
        }
        let decoded = cache.chunks.get(&key).unwrap();
        write_uninit_bytes(
            &mut out[written..output_end],
            &decoded[take_start..take_end],
        );
        written = output_end;
    }
    validate_len(written, out.len())
}

#[allow(clippy::too_many_arguments)]
fn decode_full_group_record<R>(
    input: &mut R,
    sequence_codec: &CompressionConfig,
    quality_codec: &QualityCodec,
    group_index: usize,
    group: &GroupCore,
    meta: RecordMeta,
    sequence_cache: &mut DecodedLaneCache,
    quality_cache: &mut DecodedLaneCache,
    compressed_scratch: &mut Vec<u8>,
) -> io::Result<Sequence>
where
    R: Read + Seek,
{
    sequence_cache.prepare(group_index, group.sequence_chunks.len());
    let sequence = read_lane_range_cached(
        input,
        sequence_codec,
        &group.sequence_chunks,
        meta.sequence_start,
        meta.sequence_len,
        sequence_cache,
        compressed_scratch,
    )?;
    let scores = if meta.quality_len == 0 {
        None
    } else {
        quality_cache.prepare(group_index, group.quality_chunks.len());
        Some(read_lane_range_cached(
            input,
            quality_codec,
            &group.quality_chunks,
            meta.quality_start,
            meta.quality_len,
            quality_cache,
            compressed_scratch,
        )?)
    };
    Ok(Sequence {
        id: Some(slice(&group.ids, meta.id_start, meta.id_len).to_vec()),
        header: (meta.header_len != 0).then(|| {
            slice(&group.headers, meta.header_start, meta.header_len).to_vec()
        }),
        sequence: Some(sequence),
        scores,
        offset: 0,
    })
}

struct StreamingSequenceChunks<'a, R>
{
    input: &'a mut R,
    codec: &'a CompressionConfig,
    chunks: &'a [ChunkMeta],
    current_chunk: Option<usize>,
    compressed: Vec<u8>,
    decoded: Vec<u8>,
}

impl<'a, R> StreamingSequenceChunks<'a, R>
where
    R: Read + Seek,
{
    fn new(
        input: &'a mut R,
        codec: &'a CompressionConfig,
        chunks: &'a [ChunkMeta],
    ) -> Self
    {
        Self {
            input,
            codec,
            chunks,
            current_chunk: None,
            compressed: Vec::new(),
            decoded: Vec::new(),
        }
    }

    fn load_chunk(&mut self, chunk_index: usize) -> io::Result<&[u8]>
    {
        if self.current_chunk == Some(chunk_index) {
            return Ok(&self.decoded);
        }
        let chunk = self.chunks.get(chunk_index).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "sequence range refers to a missing chunk",
            )
        })?;
        let follows_current = self
            .current_chunk
            .and_then(|current| current.checked_add(1))
            == Some(chunk_index);
        if !follows_current {
            self.input.seek(SeekFrom::Start(chunk.payload_offset))?;
        }

        let uncompressed_len = chunk.uncompressed_len as usize;
        if self.codec.compression_type == CompressionType::NONE
            && self.codec.pre_compression_transform
                == CompressionTransform::None
        {
            validate_len(chunk.compressed_len as usize, uncompressed_len)?;
            self.decoded.resize(uncompressed_len, 0);
            self.input.read_exact(&mut self.decoded)?;
        } else {
            self.compressed.resize(chunk.compressed_len as usize, 0);
            self.input.read_exact(&mut self.compressed)?;
            decompress_known_len_into(
                self.codec,
                &self.compressed,
                uncompressed_len,
                &mut self.decoded,
            )?;
            if self.compressed.capacity()
                > COMPRESSED_SCRATCH_MAX_RETAINED_BYTES
            {
                self.compressed = Vec::new();
            }
        }
        validate_len(self.decoded.len(), uncompressed_len)?;
        self.current_chunk = Some(chunk_index);
        Ok(&self.decoded)
    }

    fn write_range<W: Write>(
        &mut self,
        writer: &mut W,
        output: &mut Vec<u8>,
        record: RecordMeta,
        bases: std::ops::Range<u32>,
        line_length: usize,
    ) -> io::Result<()>
    {
        // Record metadata validation checked sequence_start + sequence_len.
        let start = record.sequence_start + bases.start;
        let end = record.sequence_start + bases.end;
        let len = end - start;
        if record.sequence_len == 0 {
            return append_stream_byte(writer, output, b'\n');
        }
        let first_chunk = self.chunks.partition_point(|chunk| {
            chunk
                .uncompressed_start
                .saturating_add(chunk.uncompressed_len)
                <= start
        });
        let mut covered = 0u32;
        let mut column = bases.start as usize % line_length;
        for chunk_index in first_chunk..self.chunks.len() {
            let chunk = &self.chunks[chunk_index];
            let chunk_start = chunk.uncompressed_start;
            let chunk_end = chunk_start.saturating_add(chunk.uncompressed_len);
            if chunk_start >= end {
                break;
            }
            let take_start = start.saturating_sub(chunk_start) as usize;
            let take_end =
                end.min(chunk_end).saturating_sub(chunk_start) as usize;
            let take_len = take_end.saturating_sub(take_start);
            let decoded = self.load_chunk(chunk_index)?;
            append_fasta_sequence_fragment(
                writer,
                output,
                &decoded[take_start..take_end],
                line_length,
                &mut column,
            )?;
            covered = covered.saturating_add(take_len as u32);
        }
        validate_len(covered as usize, len as usize)?;
        if bases.end == record.sequence_len
            && (line_length == usize::MAX || column != 0)
        {
            append_stream_byte(writer, output, b'\n')?;
        }
        Ok(())
    }
}

fn flush_stream_output<W>(
    writer: &mut W,
    output: &mut Vec<u8>,
) -> io::Result<()>
where
    W: Write,
{
    if !output.is_empty() {
        writer.write_all(output)?;
        output.clear();
    }
    Ok(())
}

fn append_stream_bytes<W>(
    writer: &mut W,
    output: &mut Vec<u8>,
    bytes: &[u8],
) -> io::Result<()>
where
    W: Write,
{
    if bytes.is_empty() {
        return Ok(());
    }
    if bytes.len() >= STREAM_OUTPUT_BUFFER_BYTES {
        flush_stream_output(writer, output)?;
        return writer.write_all(bytes);
    }
    if output.len().saturating_add(bytes.len()) > STREAM_OUTPUT_BUFFER_BYTES {
        flush_stream_output(writer, output)?;
    }
    output.extend_from_slice(bytes);
    Ok(())
}

fn append_stream_byte<W>(
    writer: &mut W,
    output: &mut Vec<u8>,
    byte: u8,
) -> io::Result<()>
where
    W: Write,
{
    if output.len() == STREAM_OUTPUT_BUFFER_BYTES {
        flush_stream_output(writer, output)?;
    }
    output.push(byte);
    Ok(())
}

fn append_fasta_header<W: Write>(
    writer: &mut W,
    out: &mut Vec<u8>,
    group: &GroupCore,
    record: RecordMeta,
) -> io::Result<()>
{
    append_stream_byte(writer, out, b'>')?;
    append_stream_bytes(
        writer,
        out,
        slice(&group.ids, record.id_start, record.id_len),
    )?;
    if record.header_len > 0 {
        append_stream_byte(writer, out, b' ')?;
        append_stream_bytes(
            writer,
            out,
            slice(&group.headers, record.header_start, record.header_len),
        )?;
    }
    append_stream_byte(writer, out, b'\n')?;
    Ok(())
}

fn append_fasta_sequence_fragment<W>(
    writer: &mut W,
    output: &mut Vec<u8>,
    mut bytes: &[u8],
    line_length: usize,
    column: &mut usize,
) -> io::Result<()>
where
    W: Write,
{
    if line_length == usize::MAX {
        return append_stream_bytes(writer, output, bytes);
    }
    if line_length == 80 && bytes.len() >= 80 {
        // Complete a line split by a frame boundary before copying whole
        // 80-column lines in blocks that fit the stream buffer.
        if *column != 0 {
            let take = 80 - *column;
            append_stream_bytes(writer, output, &bytes[..take])?;
            append_stream_byte(writer, output, b'\n')?;
            bytes = &bytes[take..];
        }
        let (mut lines, tail) = bytes.as_chunks::<80>();
        while !lines.is_empty() {
            let available = (STREAM_OUTPUT_BUFFER_BYTES - output.len()) / 81;
            if available == 0 {
                flush_stream_output(writer, output)?;
                continue;
            }
            let (block, rest) = lines.split_at(available.min(lines.len()));
            for line in block {
                output.extend_from_slice(line);
                output.push(b'\n');
            }
            lines = rest;
        }
        *column = tail.len();
        return append_stream_bytes(writer, output, tail);
    }
    while !bytes.is_empty() {
        let take = bytes.len().min(line_length - *column);
        append_stream_bytes(writer, output, &bytes[..take])?;
        *column += take;
        bytes = &bytes[take..];
        if *column == line_length {
            append_stream_byte(writer, output, b'\n')?;
            *column = 0;
        }
    }
    Ok(())
}

fn read_full_lane_from_current_chunks<R>(
    input: &mut R,
    decoder: &impl ChunkDecoder,
    expected_len: usize,
    chunks: &[ChunkMeta],
) -> io::Result<Vec<u8>>
where
    R: Read,
{
    let mut out = Vec::with_capacity(expected_len);
    let mut compressed = Vec::new();
    let mut decoded = Vec::new();
    for chunk in chunks {
        decoder.validate_chunk_size(chunk)?;
        compressed.resize(chunk.compressed_len as usize, 0);
        input.read_exact(&mut compressed)?;
        decoder.decode_chunk(
            &compressed,
            chunk.uncompressed_len as usize,
            &mut decoded,
        )?;
        out.extend_from_slice(&decoded);
    }
    validate_len(out.len(), expected_len)?;
    Ok(out)
}

fn slice(bytes: &[u8], start: u32, len: u32) -> &[u8]
{
    &bytes[start as usize..(start + len) as usize]
}

fn write_compressed_lane<W>(
    output: &mut W,
    codec: &CompressionConfig,
    bytes: &[u8],
) -> io::Result<usize>
where
    W: Write,
{
    let compressed = codec.compress(bytes)?;
    write_u64(output, compressed.len() as u64)?;
    output.write_all(&compressed)?;
    Ok(compressed.len())
}

fn read_compressed_lane<R>(
    input: &mut R,
    codec: &CompressionConfig,
    expected_len: usize,
) -> io::Result<Vec<u8>>
where
    R: Read,
{
    let len = read_usize(input, "compressed lane length")?;
    let mut compressed = vec![0; len];
    input.read_exact(&mut compressed)?;
    let mut decoded = Vec::new();
    decompress_known_len_into(codec, &compressed, expected_len, &mut decoded)?;
    Ok(decoded)
}

fn read_compressed_lane_payload<R>(
    input: &mut R,
    codec: &CompressionConfig,
    expected_len: usize,
    compressed_len: usize,
) -> io::Result<Vec<u8>>
where
    R: Read,
{
    let mut compressed = vec![0; compressed_len];
    input.read_exact(&mut compressed)?;
    let mut decoded = Vec::new();
    decompress_known_len_into(codec, &compressed, expected_len, &mut decoded)?;
    Ok(decoded)
}

fn decompress_known_len_into(
    codec: &CompressionConfig,
    compressed: &[u8],
    expected_len: usize,
    decoded: &mut Vec<u8>,
) -> io::Result<()>
{
    codec.decompress_known_len_into(compressed, expected_len, decoded)
}

fn skip_compressed_lane<R>(input: &mut R) -> io::Result<()>
where
    R: Read + Seek,
{
    let len = read_u64(input)?;
    let next = input.stream_position()?.checked_add(len).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "lane length overflow")
    })?;
    input.seek(SeekFrom::Start(next))?;
    Ok(())
}

fn encode_record_metadata(records: &[RecordMeta]) -> Vec<u8>
{
    let mut out = Vec::with_capacity(records.len() * 8);
    for record in records {
        write_varint_u32(&mut out, record.id_len);
        write_varint_u32(&mut out, record.header_len);
        write_varint_u32(&mut out, record.sequence_len);
        write_varint_u32(&mut out, record.quality_len);
    }
    out
}

fn encode_sequence_metadata(records: &[RecordMeta]) -> Vec<u8>
{
    let mut out = Vec::with_capacity(records.len() * 2);
    for record in records {
        write_varint_u32(&mut out, record.sequence_len);
    }
    out
}

fn decode_record_metadata(
    bytes: &[u8],
    count: usize,
) -> io::Result<Vec<RecordMeta>>
{
    let mut input = bytes;
    let mut out = Vec::with_capacity(count);
    let mut id_start = 0u32;
    let mut header_start = 0u32;
    let mut sequence_start = 0u32;
    let mut quality_start = 0u32;

    for _ in 0..count {
        let id_len = read_varint_u32(&mut input)?;
        let header_len = read_varint_u32(&mut input)?;
        let sequence_len = read_varint_u32(&mut input)?;
        let quality_len = read_varint_u32(&mut input)?;
        out.push(RecordMeta {
            id_start,
            id_len,
            header_start,
            header_len,
            sequence_start,
            sequence_len,
            quality_start,
            quality_len,
        });
        id_start = id_start
            .checked_add(id_len)
            .ok_or_else(|| metadata_overflow_error("id"))?;
        header_start = header_start
            .checked_add(header_len)
            .ok_or_else(|| metadata_overflow_error("header"))?;
        sequence_start = sequence_start
            .checked_add(sequence_len)
            .ok_or_else(|| metadata_overflow_error("sequence"))?;
        quality_start = quality_start
            .checked_add(quality_len)
            .ok_or_else(|| metadata_overflow_error("quality"))?;
    }

    if !input.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing bytes in record metadata",
        ));
    }
    Ok(out)
}

fn decode_sequence_metadata(
    bytes: &[u8],
    count: usize,
    sequences_len: usize,
) -> io::Result<Vec<SequenceRecordMeta>>
{
    let mut input = bytes;
    let mut out = Vec::with_capacity(count);
    let mut sequence_start = 0u32;

    for _ in 0..count {
        let sequence_len = read_varint_u32(&mut input)?;
        out.push(SequenceRecordMeta {
            sequence_start,
            sequence_len,
        });
        sequence_start = sequence_start
            .checked_add(sequence_len)
            .ok_or_else(|| metadata_overflow_error("sequence"))?;
    }

    if !input.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing bytes in sequence metadata",
        ));
    }
    validate_len(sequence_start as usize, sequences_len)?;
    Ok(out)
}

fn validate_record_metadata_lanes(
    records: &[RecordMeta],
    ids_len: usize,
    headers_len: usize,
    sequences_len: usize,
    qualities_len: usize,
) -> io::Result<()>
{
    let actual = records.last().map_or([0u64; 4], |record| {
        [
            u64::from(record.id_start) + u64::from(record.id_len),
            u64::from(record.header_start) + u64::from(record.header_len),
            u64::from(record.sequence_start) + u64::from(record.sequence_len),
            u64::from(record.quality_start) + u64::from(record.quality_len),
        ]
    });
    validate_record_metadata_lane_totals(
        actual,
        ids_len,
        headers_len,
        sequences_len,
        qualities_len,
    )
}

fn validate_record_metadata_lane_totals(
    actual: [u64; 4],
    ids_len: usize,
    headers_len: usize,
    sequences_len: usize,
    qualities_len: usize,
) -> io::Result<()>
{
    let expected = [ids_len, headers_len, sequences_len, qualities_len]
        .map(|len| u64::try_from(len).unwrap_or(u64::MAX));
    if actual != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record-group metadata does not match its lane lengths",
        ));
    }
    Ok(())
}

fn write_varint_u32(out: &mut Vec<u8>, mut value: u32)
{
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

#[inline]
fn read_varint_u32(input: &mut &[u8]) -> io::Result<u32>
{
    match *input {
        [value @ 0..=127, rest @ ..] => {
            *input = rest;
            Ok(u32::from(*value))
        }
        [low, high @ 0..=127, rest @ ..] => {
            *input = rest;
            Ok(u32::from(*low & 127) | (u32::from(*high) << 7))
        }
        _ => read_long_varint_u32(input),
    }
}

fn read_long_varint_u32(input: &mut &[u8]) -> io::Result<u32>
{
    let mut value = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        let Some((&byte, rest)) = input.split_first() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated record metadata varint",
            ));
        };
        *input = rest;
        value |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "record metadata varint is too long",
    ))
}

fn metadata_overflow_error(lane: &str) -> io::Error
{
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{lane} metadata offset overflow"),
    )
}

fn validate_len(actual: usize, expected: usize) -> io::Result<()>
{
    if actual == expected {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "decompressed lane length mismatch",
        ))
    }
}

fn expect_magic<R: Read>(input: &mut R, magic: &[u8; 4]) -> io::Result<()>
{
    let mut actual = [0; 4];
    input.read_exact(&mut actual)?;
    if &actual == magic {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record-group magic mismatch",
        ))
    }
}

fn write_u8<W: Write>(output: &mut W, value: u8) -> io::Result<()>
{
    output.write_all(&[value])
}

fn write_u32<W: Write>(output: &mut W, value: u32) -> io::Result<()>
{
    output.write_all(&value.to_le_bytes())
}

fn write_u64<W: Write>(output: &mut W, value: u64) -> io::Result<()>
{
    output.write_all(&value.to_le_bytes())
}

fn read_u8<R: Read>(input: &mut R) -> io::Result<u8>
{
    let mut value = [0; 1];
    input.read_exact(&mut value)?;
    Ok(value[0])
}

fn read_u32<R: Read>(input: &mut R) -> io::Result<u32>
{
    let mut value = [0; 4];
    input.read_exact(&mut value)?;
    Ok(u32::from_le_bytes(value))
}

fn read_u64<R: Read>(input: &mut R) -> io::Result<u64>
{
    let mut value = [0; 8];
    input.read_exact(&mut value)?;
    Ok(u64::from_le_bytes(value))
}

fn read_usize<R: Read>(input: &mut R, description: &str) -> io::Result<usize>
{
    usize::try_from(read_u64(input)?).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("record-group {description} exceeds platform limits"),
        )
    })
}

#[cfg(test)]
mod tests
{
    use super::*;
    use std::{
        collections::BTreeMap,
        io::{Cursor, Read, Seek, SeekFrom},
    };

    struct CountingCursor
    {
        inner: Cursor<Vec<u8>>,
        read_calls: usize,
        bytes_read: usize,
        seek_calls: usize,
        fail_next_read: bool,
    }

    impl CountingCursor
    {
        fn new(bytes: Vec<u8>) -> Self
        {
            Self {
                inner: Cursor::new(bytes),
                read_calls: 0,
                bytes_read: 0,
                seek_calls: 0,
                fail_next_read: false,
            }
        }

        fn reset_counts(&mut self)
        {
            self.read_calls = 0;
            self.bytes_read = 0;
            self.seek_calls = 0;
        }

        fn fail_next_read(&mut self)
        {
            self.fail_next_read = true;
        }
    }

    impl Read for CountingCursor
    {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize>
        {
            if std::mem::take(&mut self.fail_next_read) {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    "injected read failure",
                ));
            }
            let read = self.inner.read(output)?;
            self.read_calls = self.read_calls.saturating_add(1);
            self.bytes_read = self.bytes_read.saturating_add(read);
            Ok(read)
        }
    }

    impl Seek for CountingCursor
    {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64>
        {
            self.seek_calls = self.seek_calls.saturating_add(1);
            self.inner.seek(position)
        }
    }

    fn sequence_record(len: u32) -> RecordMeta
    {
        RecordMeta {
            id_start: 0,
            id_len: 0,
            header_start: 0,
            header_len: 0,
            sequence_start: 0,
            sequence_len: len,
            quality_start: 0,
            quality_len: 0,
        }
    }

    /// Expand a current fixture's compact hash rows into the legacy
    /// v4 fp32/ordinal layout and remove its accounting summary plus
    /// the trailing SFLI/accounting pointers.
    fn convert_v5_fixture_to_v4(
        encoded: Vec<u8>,
        section_offset: u64,
        ids_by_ordinal: &[Vec<u8>],
    ) -> (Vec<u8>, u64)
    {
        let mut parsed = Cursor::new(encoded.clone());
        let store = RecordGroupStore::from_reader(&mut parsed, section_offset)
            .expect("parse v5 fixture before legacy conversion");
        assert!(store.hash_index_present);
        assert_eq!(store.hash_entry_row_bytes, HASH_ENTRY_ROW_BYTES);
        assert!(!store.has_ordinal_length_index());
        assert_eq!(store.hash_entry_count, ids_by_ordinal.len());

        let hash_start = store.hash_index_offset as usize;
        let entries_start = store.hash_entries_offset as usize;
        let entries_end = entries_start
            + ids_by_ordinal.len() * HASH_ENTRY_ROW_BYTES as usize;
        let compact_entries = &encoded[entries_start..entries_end];
        assert_eq!(
            compact_entries.len(),
            ids_by_ordinal.len() * HASH_ENTRY_ROW_BYTES as usize,
        );

        let mut legacy_hash = Vec::with_capacity(
            entries_start - hash_start + ids_by_ordinal.len() * 8,
        );
        legacy_hash.extend_from_slice(&encoded[hash_start..entries_start]);
        for row in compact_entries.chunks_exact(HASH_ENTRY_ROW_BYTES as usize) {
            let ordinal = u32::from_le_bytes(row[2..6].try_into().unwrap());
            let id = &ids_by_ordinal[ordinal as usize];
            let hash = xxh3_64(id);
            legacy_hash.extend_from_slice(&((hash >> 32) as u32).to_le_bytes());
            legacy_hash.extend_from_slice(&ordinal.to_le_bytes());
        }

        let mut footer = encoded[section_offset as usize..].to_vec();
        footer[4..8].copy_from_slice(&LEGACY_VERSION.to_le_bytes());
        footer.truncate(footer.len() - 2 * size_of::<u64>());
        let legacy_section_offset = hash_start + legacy_hash.len();
        let mut legacy = Vec::with_capacity(
            encoded.len() + ids_by_ordinal.len() * 2
                - RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES
                - 2 * size_of::<u64>(),
        );
        legacy.extend_from_slice(&encoded[..hash_start]);
        legacy.extend_from_slice(&legacy_hash);
        legacy.extend_from_slice(&footer);
        (legacy, legacy_section_offset as u64)
    }

    fn packed_fixed_window_fixture(
        chunk_len: usize,
        chunk_count: usize,
    ) -> (CountingCursor, RecordGroupStore, Vec<u8>)
    {
        let mut profile = RecordGroupCompressionProfile::fast_random();
        packed_fixed_window_fixture_with_profile(
            chunk_len,
            chunk_count,
            &mut profile,
        )
    }

    fn packed_fixed_window_fixture_with_profile(
        chunk_len: usize,
        chunk_count: usize,
        profile: &mut RecordGroupCompressionProfile,
    ) -> (CountingCursor, RecordGroupStore, Vec<u8>)
    {
        profile.group_target_bytes = usize::MAX;
        profile.sequence_chunk_bytes = chunk_len;
        let mut writer = RecordGroupWriter::with_profile(
            profile.clone(),
            CompressionTransform::Pack2BitMasked,
        )
        .with_hash_index(false);
        let alphabet = b"ACGT";
        let sequence = (0..chunk_len * chunk_count)
            .map(|index| alphabet[index % alphabet.len()])
            .collect::<Vec<_>>();
        let mut output = Cursor::new(Vec::new());
        writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id: b"sequence".to_vec(),
                    sequence: sequence.clone(),
                    ..RecordGroupRecord::default()
                },
            )
            .expect("write packed fixed-window fixture");
        let section_offset =
            writer.finish(&mut output).expect("finish fixture");
        let mut input = CountingCursor::new(output.into_inner());
        let store = RecordGroupStore::from_reader(&mut input, section_offset)
            .expect("open packed fixed-window fixture");
        (input, store, sequence)
    }

    #[test]
    fn text_index_and_window_touch_only_required_sequence_chunks() {
        let chunk_len = 32 * 1024;
        let (mut input, mut store, sequence) =
            packed_fixed_window_fixture(chunk_len, 128);
        let mut label = Vec::new();
        assert_eq!(
            store
                .text_record_metadata(&mut input, 0, &mut label)
                .unwrap(),
            (sequence.len() as u32, 0),
        );
        assert_eq!(label, b"sequence");
        assert!(store.decoded_sequence_chunks.chunks.is_empty());

        let chunks = &store
            .load_group_sequence_core(&mut input, 0)
            .unwrap()
            .sequence_chunks;
        assert_eq!(chunks.len(), 128);
        let index = 100;
        let chunk = chunks[index].clone();
        let start = chunk.uncompressed_start + 7;
        let end = start + 51;
        input.reset_counts();
        assert_eq!(
            store
                .sequence_window_by_ordinal(&mut input, 0, start, end)
                .unwrap(),
            Some(sequence[start as usize..end as usize].to_vec()),
        );
        assert_eq!(input.bytes_read as u64, u64::from(chunk.compressed_len));
    }

    #[test]
    fn fresh_worker_shares_static_metadata_without_sharing_caches()
    {
        let (mut input, mut coordinator, sequence) =
            packed_fixed_window_fixture(64, 4);
        coordinator.set_decoded_lane_cache_max_bytes(12_345);
        input.reset_counts();

        let mut worker = coordinator.fresh_worker();

        assert!(coordinator.shares_static_metadata_with(&worker));
        assert_eq!(input.read_calls, 0);
        assert_eq!(input.bytes_read, 0);
        assert_eq!(input.seek_calls, 0);
        assert_eq!(worker.decoded_sequence_chunks.max_bytes, 12_345);
        assert_eq!(worker.decoded_quality_chunks.max_bytes, 12_345);
        assert!(worker.buckets.is_none());
        assert!(worker.bucket_rows.is_empty());
        assert!(worker.bucket_entries.is_empty());
        assert!(worker.full_hash_entries.is_none());
        assert!(worker.cache.is_empty());
        assert!(worker.sequence_cache.is_empty());
        assert!(worker.id_sequence_cache.is_empty());
        assert!(worker.decoded_sequence_chunks.chunks.is_empty());
        assert!(worker.decoded_quality_chunks.chunks.is_empty());
        assert!(worker.compressed_scratch.is_empty());

        let worker_window = worker
            .sequence_window_by_ordinal(&mut input, 0, 17, 81)
            .expect("worker window")
            .expect("worker sequence");
        assert_eq!(worker_window, sequence[17..81]);
        assert!(!worker.sequence_cache.is_empty());

        // Populating the worker leaves every coordinator-local cache empty.
        assert!(coordinator.cache.is_empty());
        assert!(coordinator.sequence_cache.is_empty());
        assert!(coordinator.id_sequence_cache.is_empty());
        assert!(coordinator.decoded_sequence_chunks.chunks.is_empty());
        assert!(coordinator.compressed_scratch.is_empty());

        let coordinator_window = coordinator
            .sequence_window_by_ordinal(&mut input, 0, 17, 81)
            .expect("coordinator window")
            .expect("coordinator sequence");
        assert_eq!(coordinator_window, worker_window);
    }

    fn indexed_variable_length_fixture(
        build_hash_index: bool,
    ) -> (Vec<u8>, u64, Vec<u32>)
    {
        let uncompressed = CompressionConfig::new().with_compression_type(
            crate::libcompression::CompressionType::NONE,
        );
        let mut profile = RecordGroupCompressionProfile::balanced()
            .with_all_codecs(uncompressed);
        profile.group_target_bytes = usize::MAX;
        let mut writer = RecordGroupWriter::with_profile(
            profile,
            CompressionTransform::None,
        )
        .with_hash_index(build_hash_index)
        .with_ordinal_length_index_min_records(0);
        let lengths = (0..1500u32)
            .map(|ordinal| 3 + (ordinal.wrapping_mul(37) % 97))
            .collect::<Vec<_>>();
        let mut output = Cursor::new(Vec::new());
        for (ordinal, &len) in lengths.iter().enumerate() {
            writer
                .push(
                    &mut output,
                    RecordGroupRecord {
                        id: format!("length-{ordinal}").into_bytes(),
                        sequence: vec![b'A'; len as usize],
                        ..RecordGroupRecord::default()
                    },
                )
                .expect("write variable-length fixture");
        }
        let section_offset = writer
            .finish(&mut output)
            .expect("finish variable-length fixture");
        (output.into_inner(), section_offset, lengths)
    }

    #[test]
    fn v5_ordinal_length_index_serves_points_batches_ranks_and_accounting()
    {
        let (encoded, section_offset, lengths) =
            indexed_variable_length_fixture(false);
        let mut input = Cursor::new(encoded.clone());
        let mut store =
            RecordGroupStore::from_reader(&mut input, section_offset)
                .expect("open indexed variable-length fixture");

        assert!(store.has_ordinal_length_index());
        assert_eq!(store.hash_entry_count(), 0);
        assert_eq!(store.hash_bucket_count(), 0);
        assert!(!store.hash_index_present);
        store.set_ordinal_length_cache_max_bytes(12_345);
        let worker = store.fresh_worker();
        assert_eq!(store.ordinal_length_cache_max_bytes(), Some(12_345));
        assert_eq!(worker.ordinal_length_cache_max_bytes(), Some(12_345));
        assert_eq!(
            store
                .sequence_len_by_ordinal(&mut input, 1024)
                .expect("point length"),
            Some(lengths[1024] as usize)
        );
        let ordinals = [1499, 0, 1023, 1024, 1500];
        assert_eq!(
            store
                .sequence_lens_by_ordinals(&mut input, &ordinals)
                .expect("batch lengths"),
            vec![
                Some(lengths[1499] as usize),
                Some(lengths[0] as usize),
                Some(lengths[1023] as usize),
                Some(lengths[1024] as usize),
                None,
            ]
        );

        let required_len = 73;
        let expected = lengths
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, len)| *len >= required_len)
            .map(|(ordinal, len)| (ordinal as u32, len))
            .collect::<Vec<_>>();
        let ranks = store
            .eligible_ordinal_length_ranks(&mut input, required_len)
            .expect("plan eligible ranks")
            .expect("fixture has SFLI");
        assert_eq!(ranks.len(), expected.len());
        for (rank, &expected) in expected.iter().enumerate() {
            assert_eq!(
                store
                    .ordinal_length_at_eligible_rank(&mut input, &ranks, rank,)
                    .expect("resolve eligible rank"),
                Some(expected)
            );
        }
        assert_eq!(
            store
                .ordinal_length_at_eligible_rank(
                    &mut input,
                    &ranks,
                    expected.len(),
                )
                .expect("out-of-range eligible rank"),
            None
        );
        store
            .validate_ordinal_length_index(&mut input)
            .expect("validate SFLI payloads");

        let accounting = store
            .size_accounting(&mut input)
            .expect("account indexed fixture");
        assert!(accounting.length_index_payload_bytes > 0);
        assert_eq!(accounting.length_index_directory_bytes, 2 * 36);
        assert_eq!(accounting.length_index_footer_bytes, 64);
        assert_eq!(
            accounting.length_index_logical_bytes,
            lengths.len() as u64 * 4
        );
        assert_eq!(accounting.length_index_fixed_pages, 0);
        assert_eq!(accounting.length_index_packed_pages, 2);
        assert_eq!(accounting.accounted_bytes, store.total_bytes());
        assert_eq!(accounting.residual_bytes, 0);
        assert_eq!(store.total_bytes(), encoded.len() as u64);

        let worker = store.fresh_worker();
        assert!(store.shares_static_metadata_with(&worker));
        assert!(
            store
                .ordinal_lengths
                .as_ref()
                .unwrap()
                .shares_page_metadata_with(
                    worker.ordinal_lengths.as_ref().unwrap()
                )
        );
        assert!(
            store
                .shared
                .ordinal_lengths
                .as_ref()
                .unwrap()
                .shares_page_metadata_with(
                    worker.ordinal_lengths.as_ref().unwrap()
                )
        );
    }

    #[test]
    fn order2_quality_chunks_are_skipped_by_base_only_reads()
    {
        let records = [
            RecordGroupRecord {
                id: b"empty".to_vec(),
                qualities: Some(Vec::new()),
                ..RecordGroupRecord::default()
            },
            RecordGroupRecord {
                id: b"read".to_vec(),
                header: None,
                sequence: b"ACGT".repeat(3000),
                qualities: Some(b"IIIA".repeat(3000)),
            },
        ];
        let mut writer = RecordGroupWriter::new(CompressionTransform::None)
            .with_experimental_order2_qualities(&records)
            .unwrap();
        let mut bytes = Cursor::new(Vec::new());
        for record in records {
            writer.push(&mut bytes, record).unwrap();
        }
        let section_offset = writer.finish(&mut bytes).unwrap();
        let mut reader =
            RecordGroupStore::from_reader(&mut bytes, section_offset).unwrap();
        assert_eq!(
            reader.sequences_by_ordinals(&mut bytes, &[0]).unwrap()[0]
                .as_ref()
                .unwrap()
                .scores,
            None
        );
        let group = reader.load_group_core(&mut bytes, 0).unwrap();
        assert_eq!(group.quality_chunks.len(), 2);
        let first_quality_byte =
            group.quality_chunks[0].payload_offset as usize;
        bytes.get_mut()[first_quality_byte] = 255;
        let mut reader =
            RecordGroupStore::from_reader(&mut bytes, section_offset).unwrap();
        assert_eq!(
            reader
                .sequence_windows_by_ordinals(&mut bytes, &[(1, 1, 4)])
                .unwrap(),
            vec![Some(b"CGT".to_vec())],
        );
        assert!(reader.sequences_by_ordinals(&mut bytes, &[1]).is_err());
    }

    #[test]
    fn ordinal_length_auto_policy_omits_small_and_all_fixed_archives()
    {
        assert!(!should_write_ordinal_length_index(65_536, 65_536, false));
        assert!(should_write_ordinal_length_index(65_537, 65_536, false));
        assert!(!should_write_ordinal_length_index(65_537, 65_536, true));

        let mut small_writer =
            RecordGroupWriter::new(CompressionTransform::None);
        let mut small = Cursor::new(Vec::new());
        for len in [3usize, 7] {
            small_writer
                .push(
                    &mut small,
                    RecordGroupRecord {
                        sequence: vec![b'A'; len],
                        ..RecordGroupRecord::default()
                    },
                )
                .expect("write small variable record");
        }
        let small_offset = small_writer.finish(&mut small).unwrap();
        let small_store =
            RecordGroupStore::from_reader(&mut small, small_offset).unwrap();
        assert!(!small_store.has_ordinal_length_index());

        let mut fixed_writer =
            RecordGroupWriter::new(CompressionTransform::None)
                .with_ordinal_length_index_min_records(0);
        let mut fixed = Cursor::new(Vec::new());
        for ordinal in 0..8 {
            fixed_writer
                .push(
                    &mut fixed,
                    RecordGroupRecord {
                        id: format!("fixed-{ordinal}").into_bytes(),
                        sequence: vec![b'C'; 31],
                        ..RecordGroupRecord::default()
                    },
                )
                .expect("write fixed-length record");
        }
        let fixed_offset = fixed_writer.finish(&mut fixed).unwrap();
        let fixed_store =
            RecordGroupStore::from_reader(&mut fixed, fixed_offset).unwrap();
        assert!(!fixed_store.has_ordinal_length_index());
    }

    #[test]
    fn legacy_v4_footer_remains_readable_without_sfli()
    {
        let mut writer = RecordGroupWriter::new(CompressionTransform::None);
        let mut output = Cursor::new(Vec::new());
        let mut ids = Vec::new();
        for len in [4usize, 9, 6] {
            let id = format!("legacy-{len}").into_bytes();
            ids.push(id.clone());
            writer
                .push(
                    &mut output,
                    RecordGroupRecord {
                        id,
                        sequence: vec![b'G'; len],
                        ..RecordGroupRecord::default()
                    },
                )
                .unwrap();
        }
        let section_offset = writer.finish(&mut output).unwrap();
        let (encoded, section_offset) =
            convert_v5_fixture_to_v4(output.into_inner(), section_offset, &ids);

        let mut input = Cursor::new(encoded.clone());
        let mut store =
            RecordGroupStore::from_reader(&mut input, section_offset)
                .expect("open legacy v4 footer");
        assert_eq!(
            store.hash_fingerprint_policy,
            HashFingerprintPolicy::LegacyFp32,
        );
        assert_eq!(store.hash_entry_row_bytes, LEGACY_HASH_ENTRY_ROW_BYTES);
        assert!(!store.has_ordinal_length_index());
        assert_eq!(
            store.lookup_ordinal(&mut input, "legacy-9").unwrap(),
            Some(1),
        );
        assert_eq!(
            store.sequence_len_by_ordinal(&mut input, 1).unwrap(),
            Some(9)
        );
        let accounting = store.size_accounting(&mut input).unwrap();
        assert_eq!(accounting.section_header_bytes, 72);
        assert_eq!(accounting.length_index_payload_bytes, 0);
        assert_eq!(accounting.length_index_directory_bytes, 0);
        assert_eq!(accounting.length_index_footer_bytes, 0);
        assert_eq!(accounting.hash_header_bytes, HASH_HEADER_BYTES);
        assert_eq!(accounting.hash_bucket_bytes, HASH_BUCKET_ROW_BYTES);
        assert_eq!(
            accounting.hash_entry_bytes,
            ids.len() as u64 * LEGACY_HASH_ENTRY_ROW_BYTES,
        );
        assert_eq!(accounting.accounted_bytes, encoded.len() as u64);
        assert_eq!(accounting.residual_bytes, 0);
    }

    #[test]
    fn legacy_v4_empty_hash_index_at_zero_remains_readable()
    {
        let mut output = Cursor::new(Vec::new());
        let section_offset = RecordGroupWriter::new(CompressionTransform::None)
            .finish(&mut output)
            .expect("finish empty v5 fixture");
        let (encoded, section_offset) =
            convert_v5_fixture_to_v4(output.into_inner(), section_offset, &[]);

        let mut input = Cursor::new(encoded.clone());
        let mut store =
            RecordGroupStore::from_reader(&mut input, section_offset)
                .expect("open empty legacy v4 hash index at offset zero");
        assert!(store.hash_index_present);
        assert_eq!(store.hash_index_offset, 0);
        assert_eq!(store.hash_bucket_count(), 1);
        assert_eq!(store.hash_entry_count(), 0);
        assert_eq!(store.lookup_ordinal(&mut input, "absent").unwrap(), None);

        let accounting = store.size_accounting(&mut input).unwrap();
        assert_eq!(accounting.hash_header_bytes, HASH_HEADER_BYTES);
        assert_eq!(accounting.hash_bucket_bytes, HASH_BUCKET_ROW_BYTES);
        assert_eq!(accounting.hash_entry_bytes, 0);
        assert_eq!(accounting.accounted_bytes, encoded.len() as u64);
        assert_eq!(accounting.residual_bytes, 0);
    }

    #[test]
    fn v5_sfli_payload_and_pointer_corruption_are_rejected()
    {
        let (encoded, section_offset, _) =
            indexed_variable_length_fixture(true);
        let mut initial = Cursor::new(encoded.clone());
        let store = RecordGroupStore::from_reader(&mut initial, section_offset)
            .expect("open intact SFLI fixture");
        let payload_offset =
            store.ordinal_lengths.as_ref().unwrap().payload_offset() as usize;

        let mut payload_corrupt = encoded.clone();
        payload_corrupt[payload_offset] ^= 1;
        let mut input = Cursor::new(payload_corrupt);
        let mut corrupt_store =
            RecordGroupStore::from_reader(&mut input, section_offset)
                .expect("payload checksum is validated lazily");
        assert!(
            corrupt_store
                .validate_ordinal_length_index(&mut input)
                .is_err()
        );

        let mut pointer_corrupt = encoded;
        let pointer_offset = pointer_corrupt.len() - size_of::<u64>();
        pointer_corrupt[pointer_offset..].copy_from_slice(&1u64.to_le_bytes());
        assert!(
            RecordGroupStore::from_reader(
                &mut Cursor::new(pointer_corrupt),
                section_offset,
            )
            .is_err()
        );
    }

    #[test]
    fn size_accounting_reconciles_multigroup_chunked_lanes_and_dictionary()
    {
        let dictionary = (0..512)
            .map(|index| b"ACGTN"[index % 5])
            .collect::<Vec<_>>();
        let mut profile = RecordGroupCompressionProfile::balanced();
        profile.group_target_bytes = 96;
        profile.sequence_chunk_bytes = 8;
        profile.quality_chunk_bytes = 7;
        profile.random_access_layout =
            RecordGroupRandomAccessLayout::ByteChunks;
        let mut writer = RecordGroupWriter::with_profile(
            profile,
            CompressionTransform::None,
        )
        .with_sequence_dictionary(Some(dictionary.clone()));
        let lengths = [19usize, 23, 17, 29, 21, 27];
        let alphabet = b"ACGTN";
        let mut output = Cursor::new(Vec::new());
        for (index, len) in lengths.into_iter().enumerate() {
            let sequence = (0..len)
                .map(|position| alphabet[(index + position) % alphabet.len()])
                .collect::<Vec<_>>();
            writer
                .push(
                    &mut output,
                    RecordGroupRecord {
                        id: format!("read-{index}").into_bytes(),
                        header: Some(
                            format!("sample={}", index % 2).into_bytes(),
                        ),
                        qualities: Some(vec![b'I' - index as u8; len]),
                        sequence,
                    },
                )
                .expect("write synthetic record group");
        }
        let section_offset = writer.finish(&mut output).expect("finish writer");
        let encoded = output.into_inner();
        let mut input = Cursor::new(encoded.clone());
        let store = RecordGroupStore::from_reader(&mut input, section_offset)
            .expect("open synthetic record groups");
        let accounting = store
            .size_accounting(&mut input)
            .expect("account synthetic record groups");

        assert!(store.group_count() > 1);
        assert_eq!(store.total_bytes(), encoded.len() as u64);
        assert_eq!(accounting.dictionary_bytes, dictionary.len() as u64);
        assert_eq!(
            accounting.group_header_bytes,
            store.group_count() as u64 * GROUP_HEADER_BYTES
        );
        assert_eq!(
            accounting.group_table_bytes,
            store.group_count() as u64 * GROUP_TABLE_ROW_BYTES
        );
        assert_eq!(
            accounting.hash_bucket_bytes,
            store.hash_bucket_count() as u64 * HASH_BUCKET_ROW_BYTES
        );
        assert_eq!(
            accounting.hash_entry_bytes,
            store.hash_entry_count() as u64 * HASH_ENTRY_ROW_BYTES
        );
        assert!(accounting.ids_bytes > 0);
        assert!(accounting.headers_bytes > 0);
        assert!(accounting.record_metadata_bytes > 0);
        assert!(accounting.sequence_metadata_bytes > 0);
        assert!(accounting.sequence_chunk_metadata_bytes > 0);
        assert!(accounting.sequence_payload_bytes > 0);
        assert!(accounting.quality_chunk_metadata_bytes > 0);
        assert!(accounting.quality_payload_bytes > 0);
        assert_eq!(accounting.accounted_bytes, store.total_bytes());
        assert_eq!(accounting.residual_bytes, 0);
        assert_eq!(
            accounting
                .component_bytes()
                .expect("sum record-group components"),
            store.total_bytes()
        );
    }

    #[test]
    fn size_accounting_reconciles_empty_section()
    {
        let mut output = Cursor::new(Vec::new());
        let section_offset = RecordGroupWriter::new(CompressionTransform::None)
            .finish(&mut output)
            .expect("finish empty record-group section");
        let encoded = output.into_inner();
        let mut input = Cursor::new(encoded.clone());
        let store = RecordGroupStore::from_reader(&mut input, section_offset)
            .expect("open empty record-group section");
        let accounting = store
            .size_accounting(&mut input)
            .expect("account empty record-group section");

        assert_eq!(store.len(), 0);
        assert_eq!(store.group_count(), 0);
        assert_eq!(
            section_offset,
            HASH_HEADER_BYTES
                + HASH_BUCKET_ROW_BYTES
                + RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64
        );
        assert_eq!(accounting.section_header_bytes, 88);
        assert_eq!(accounting.dictionary_bytes, 0);
        assert_eq!(accounting.group_payload_bytes().unwrap(), 0);
        assert_eq!(accounting.group_table_bytes, 0);
        assert_eq!(accounting.hash_header_bytes, HASH_HEADER_BYTES);
        assert_eq!(accounting.hash_bucket_bytes, HASH_BUCKET_ROW_BYTES);
        assert_eq!(accounting.hash_entry_bytes, 0);
        assert_eq!(
            accounting.accounting_footer_bytes,
            RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64
        );
        assert_eq!(accounting.accounted_bytes, encoded.len() as u64);
        assert_eq!(accounting.residual_bytes, 0);

        let mut noindex_output = Cursor::new(Vec::new());
        let noindex_offset = RecordGroupWriter::new(CompressionTransform::None)
            .with_hash_index(false)
            .finish(&mut noindex_output)
            .expect("finish empty unindexed record-group section");
        assert_eq!(
            noindex_offset,
            RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES as u64
        );
        assert_eq!(
            encoded.len() - noindex_output.get_ref().len(),
            HASH_HEADER_BYTES as usize + HASH_BUCKET_ROW_BYTES as usize,
        );
        let noindex_store =
            RecordGroupStore::from_reader(&mut noindex_output, noindex_offset)
                .expect("open empty unindexed record-group section");
        assert!(!noindex_store.hash_index_present);
        assert_eq!(noindex_store.hash_bucket_count(), 0);
        assert_eq!(noindex_store.hash_entry_count(), 0);
        let noindex_accounting = noindex_store
            .size_accounting(&mut noindex_output)
            .expect("account empty unindexed section");
        assert_eq!(noindex_accounting.hash_header_bytes, 0);
        assert_eq!(noindex_accounting.hash_bucket_bytes, 0);
        assert_eq!(noindex_accounting.hash_entry_bytes, 0);
        assert_eq!(
            noindex_accounting.accounted_bytes,
            noindex_output.get_ref().len() as u64,
        );
        assert_eq!(noindex_accounting.residual_bytes, 0);
    }

    #[test]
    fn current_accounting_summary_corruption_is_rejected_at_open()
    {
        let mut output = Cursor::new(Vec::new());
        let mut writer = RecordGroupWriter::new(CompressionTransform::None);
        writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id: b"id".to_vec(),
                    sequence: b"ACGTACGT".to_vec(),
                    ..RecordGroupRecord::default()
                },
            )
            .unwrap();
        let section_offset = writer.finish(&mut output).unwrap();
        let summary_offset =
            section_offset as usize - RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES;
        output.get_mut()[summary_offset + 24] ^= 1;
        assert_eq!(
            RecordGroupStore::from_reader(&mut output, section_offset)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn sequence_metadata_projection_retains_only_sequence_coordinates()
    {
        assert_eq!(size_of::<SequenceRecordMeta>(), 8);
        assert_eq!(size_of::<RecordMeta>(), 32);

        let records = [
            RecordMeta {
                id_len: 3,
                header_len: 5,
                sequence_len: 7,
                quality_len: 7,
                ..sequence_record(0)
            },
            RecordMeta {
                id_len: 2,
                sequence_len: 11,
                quality_len: 11,
                ..sequence_record(0)
            },
        ];
        let encoded = encode_sequence_metadata(&records);
        let projected = decode_sequence_metadata(&encoded, records.len(), 18)
            .expect("decode sequence-only metadata");

        assert_eq!(
            projected,
            vec![
                SequenceRecordMeta {
                    sequence_start: 0,
                    sequence_len: 7,
                },
                SequenceRecordMeta {
                    sequence_start: 7,
                    sequence_len: 11,
                },
            ]
        );

        let mismatch = decode_sequence_metadata(&encoded, records.len(), 19)
            .expect_err("aggregate sequence lane mismatch must be rejected");
        assert_eq!(mismatch.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn sequence_metadata_projection_validates_sequence_offset_overflow()
    {
        let records = [
            RecordMeta {
                sequence_len: u32::MAX,
                ..sequence_record(0)
            },
            RecordMeta {
                sequence_len: 1,
                ..sequence_record(0)
            },
        ];
        let encoded = encode_sequence_metadata(&records);
        let error = decode_sequence_metadata(&encoded, records.len(), 0)
            .expect_err("sequence metadata overflow must be rejected");

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "sequence metadata offset overflow");
    }

    #[test]
    fn compact_eligible_lengths_keep_fixed_groups_as_runs()
    {
        let uncompressed = CompressionConfig::new().with_compression_type(
            crate::libcompression::CompressionType::NONE,
        );
        let profile = RecordGroupCompressionProfile::balanced()
            .with_all_codecs(uncompressed);
        let mut writer = RecordGroupWriter::with_profile(
            profile,
            CompressionTransform::None,
        );
        let mut output = Cursor::new(Vec::new());

        for ordinal in 0..2 {
            writer
                .push(
                    &mut output,
                    RecordGroupRecord {
                        id: format!("fixed-a-{ordinal}").into_bytes(),
                        sequence: vec![b'A'; 8],
                        ..RecordGroupRecord::default()
                    },
                )
                .expect("write first fixed group");
        }
        writer
            .flush_group(&mut output)
            .expect("flush first fixed group");
        writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id: b"fixed-a-2".to_vec(),
                    sequence: vec![b'A'; 8],
                    ..RecordGroupRecord::default()
                },
            )
            .expect("write adjacent fixed group");
        writer
            .flush_group(&mut output)
            .expect("flush adjacent fixed group");

        for (ordinal, len) in [3usize, 7, 5].into_iter().enumerate() {
            writer
                .push(
                    &mut output,
                    RecordGroupRecord {
                        id: format!("variable-{ordinal}").into_bytes(),
                        sequence: vec![b'C'; len],
                        ..RecordGroupRecord::default()
                    },
                )
                .expect("write variable group");
        }
        writer
            .flush_group(&mut output)
            .expect("flush variable group");

        for ordinal in 0..2 {
            writer
                .push(
                    &mut output,
                    RecordGroupRecord {
                        id: format!("fixed-b-{ordinal}").into_bytes(),
                        sequence: vec![b'G'; 10],
                        ..RecordGroupRecord::default()
                    },
                )
                .expect("write second fixed group");
        }
        let section_offset = writer.finish(&mut output).expect("finish store");
        output.set_position(0);
        let mut store =
            RecordGroupStore::from_reader(&mut output, section_offset)
                .expect("open record-group store");

        let compact = store
            .compact_ordinal_lengths_at_least(&mut output, 5)
            .expect("build compact eligible pool");
        assert_eq!(
            compact.segments,
            vec![
                CompactOrdinalLengthSegment::Fixed {
                    eligible_start: 0,
                    first_ordinal: 0,
                    count: 3,
                    len: 8,
                },
                CompactOrdinalLengthSegment::Explicit {
                    eligible_start: 3,
                    records: vec![(4, 7), (5, 5)],
                },
                CompactOrdinalLengthSegment::Fixed {
                    eligible_start: 5,
                    first_ordinal: 6,
                    count: 2,
                    len: 10,
                },
            ]
        );
        assert_eq!(compact.len(), 7);
        assert_eq!(
            (0..compact.len())
                .map(|index| compact.get(index).expect("eligible record"))
                .collect::<Vec<_>>(),
            vec![(0, 8), (1, 8), (2, 8), (4, 7), (5, 5), (6, 10), (7, 10)]
        );
        assert_eq!(compact.get(compact.len()), None);
        assert_eq!(
            compact.clone().into_expanded().expect("expand pool"),
            vec![(0, 8), (1, 8), (2, 8), (4, 7), (5, 5), (6, 10), (7, 10)]
        );

        // Fixed groups are accepted directly from the group directory. Only
        // the variable group needs its sequence metadata and chunk table.
        assert_eq!(store.sequence_cache.len(), 1);
        assert_eq!(store.sequence_cache[0].group_index, 2);
    }

    #[test]
    fn sequence_only_reads_do_not_depend_on_full_record_metadata()
    {
        let uncompressed = CompressionConfig::new().with_compression_type(
            crate::libcompression::CompressionType::NONE,
        );
        let profile = RecordGroupCompressionProfile::balanced()
            .with_all_codecs(uncompressed);
        let mut writer = RecordGroupWriter::with_profile(
            profile,
            CompressionTransform::None,
        );
        let mut output = Cursor::new(Vec::new());
        writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id: b"record-0".to_vec(),
                    header: Some(b"unrelated header".to_vec()),
                    sequence: b"AACCGGTTAACC".to_vec(),
                    qualities: None,
                },
            )
            .expect("write record");
        let section_offset = writer.finish(&mut output).expect("finish store");

        let mut bytes = output.into_inner();
        let metadata_payload = {
            let mut layout = Cursor::new(bytes.as_slice());
            expect_magic(&mut layout, GROUP_MAGIC).expect("group magic");
            let _record_count = read_u32(&mut layout).expect("record count");
            for _ in 0..6 {
                let _ = read_u64(&mut layout).expect("group lane length");
            }
            let _sequence_chunks =
                read_u32(&mut layout).expect("sequence chunk count");
            let _quality_chunks =
                read_u32(&mut layout).expect("quality chunk count");
            skip_compressed_lane(&mut layout).expect("skip IDs");
            skip_compressed_lane(&mut layout).expect("skip headers");
            let metadata_bytes = read_u64(&mut layout)
                .expect("metadata payload length")
                as usize;
            (layout.position() as usize, metadata_bytes)
        };
        bytes[metadata_payload.0..metadata_payload.0 + metadata_payload.1]
            .fill(0x80);
        bytes[..GROUP_MAGIC.len()].copy_from_slice(b"BAD!");

        let mut input = Cursor::new(bytes);
        let mut store =
            RecordGroupStore::from_reader(&mut input, section_offset)
                .expect("open record-group store");
        let window = store
            .sequence_window_by_ordinal(&mut input, 0, 2, 8)
            .expect("sequence-only projection ignores full metadata")
            .expect("sequence exists");
        assert_eq!(window, b"CCGGTT");

        let full = store
            .sequence_by_ordinal(&mut input, 0)
            .expect_err("full record header/metadata corruption must fail");
        assert_eq!(full.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn record_slabs_byte_split_a_single_long_record()
    {
        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.sequence_chunk_bytes = 1024;
        let writer = RecordGroupWriter::with_profile(
            profile,
            CompressionTransform::None,
        );
        let sequence = (0..10_123usize)
            .map(|offset| b"ACGTN"[offset % 5])
            .collect::<Vec<_>>();
        let chunks = compress_sequence_chunks(
            &writer.codecs,
            &writer.profile,
            &[sequence_record(sequence.len() as u32)],
            &sequence,
            false,
        )
        .expect("compress long record slab");

        assert_eq!(chunks.len(), sequence.len().div_ceil(1024));
        assert!(chunks.iter().all(|chunk| chunk.uncompressed_len <= 1024));

        let mut decoded = Vec::with_capacity(sequence.len());
        for chunk in &chunks {
            assert_eq!(chunk.uncompressed_start as usize, decoded.len());
            decoded.extend(
                writer
                    .codecs
                    .sequences
                    .decompress(&chunk.compressed)
                    .expect("decompress record slab chunk"),
            );
        }
        assert_eq!(decoded, sequence);
    }

    #[test]
    fn lane_window_decodes_only_overlapping_chunks_and_reuses_them()
    {
        const CHUNK_LEN: usize = 1024;
        const CHUNK_COUNT: usize = 96;

        let codec = CompressionConfig::new();
        let mut payload = Vec::new();
        let mut chunks = Vec::new();
        for chunk_idx in 0..CHUNK_COUNT {
            let decoded = vec![chunk_idx as u8; CHUNK_LEN];
            let compressed = codec.compress(&decoded).expect("compress chunk");
            chunks.push(ChunkMeta {
                uncompressed_start: (chunk_idx * CHUNK_LEN) as u32,
                uncompressed_len: CHUNK_LEN as u32,
                payload_offset: payload.len() as u64,
                compressed_len: compressed.len() as u32,
            });
            payload.extend_from_slice(&compressed);
        }

        let mut input = Cursor::new(payload);
        let mut cache = DecodedLaneCache::default();
        cache.prepare(0, chunks.len());
        let mut compressed_scratch = Vec::new();

        let within = read_lane_range_cached(
            &mut input,
            &codec,
            &chunks,
            (50 * CHUNK_LEN + 11) as u32,
            100,
            &mut cache,
            &mut compressed_scratch,
        )
        .expect("read within one chunk");
        assert_eq!(within, vec![50; 100]);
        assert_eq!(cache.chunks.len(), 1);

        let crossing = read_lane_range_cached(
            &mut input,
            &codec,
            &chunks,
            (50 * CHUNK_LEN + 900) as u32,
            300,
            &mut cache,
            &mut compressed_scratch,
        )
        .expect("read across two chunks");
        assert_eq!(&crossing[..124], &[50; 124]);
        assert_eq!(&crossing[124..], &[51; 176]);
        assert_eq!(cache.chunks.len(), 2);

        cache.set_max_bytes(0);
        let uncached = read_lane_range_cached(
            &mut input,
            &codec,
            &chunks,
            (70 * CHUNK_LEN + 5) as u32,
            50,
            &mut cache,
            &mut compressed_scratch,
        )
        .expect("read with decoded cache disabled");
        assert_eq!(uncached, vec![70; 50]);
        assert!(cache.chunks.is_empty());
    }

    #[test]
    fn uncompressed_lane_reads_only_the_requested_payload_bytes()
    {
        const PREFIX_LEN: usize = 17;
        const CHUNK_LEN: usize = 1024;
        const START: usize = 321;
        const LEN: usize = 73;

        let codec = CompressionConfig::new()
            .with_compression_type(CompressionType::NONE);
        let decoded = (0..CHUNK_LEN)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        let mut payload = vec![0; PREFIX_LEN];
        payload.extend_from_slice(&decoded);
        let chunks = [ChunkMeta {
            uncompressed_start: 0,
            uncompressed_len: CHUNK_LEN as u32,
            payload_offset: PREFIX_LEN as u64,
            compressed_len: CHUNK_LEN as u32,
        }];
        let mut input = Cursor::new(payload);
        let mut cache = DecodedLaneCache::default();
        cache.prepare(0, chunks.len());
        let mut compressed_scratch = Vec::new();

        let window = read_lane_range_cached(
            &mut input,
            &codec,
            &chunks,
            START as u32,
            LEN as u32,
            &mut cache,
            &mut compressed_scratch,
        )
        .expect("read raw scalar range");
        assert_eq!(window, decoded[START..START + LEN]);
        assert_eq!(input.position(), (PREFIX_LEN + START + LEN) as u64);
        assert!(cache.chunks.is_empty());
        assert!(compressed_scratch.is_empty());

        let mut output = FixedWindowBatchBuilder::new(1, LEN as u32, b'N')
            .expect("raw fixed output");
        let mut range_scratch = Vec::new();
        // SAFETY: `read_lane_range_cached_into` succeeds only after writing
        // the complete row.
        unsafe {
            output.initialize_row(0, |row| {
                read_lane_range_cached_into(
                    &mut input,
                    &codec,
                    &chunks,
                    START as u32,
                    row,
                    &mut cache,
                    &mut compressed_scratch,
                    None,
                    &mut range_scratch,
                )
            })
        }
        .expect("read raw fixed range");
        assert_eq!(output.finish().bytes, window);
        assert_eq!(input.position(), (PREFIX_LEN + START + LEN) as u64);
        assert!(compressed_scratch.is_empty());
    }

    #[test]
    fn one_hit_packed_chunk_expands_only_the_requested_range()
    {
        const CHUNK_LEN: usize = 32 * 1024;
        const WINDOW_START: usize = 12_345;
        const WINDOW_LEN: usize = 1_000;

        let alphabet = b"ACGTUNacgtnR";
        let decoded = (0..CHUNK_LEN)
            .map(|index| alphabet[index % alphabet.len()])
            .collect::<Vec<_>>();
        let codec = CompressionConfig::new()
            .with_compression_level(1)
            .with_pre_compression_transform(
                CompressionTransform::Pack2BitMasked,
            );
        let compressed = codec.compress(&decoded).expect("compress chunk");
        let chunks = [ChunkMeta {
            uncompressed_start: 0,
            uncompressed_len: CHUNK_LEN as u32,
            payload_offset: 0,
            compressed_len: compressed.len() as u32,
        }];

        let mut input = Cursor::new(compressed);
        let mut cache = DecodedLaneCache::default();
        cache.prepare(7, chunks.len());
        let mut compressed_scratch = Vec::new();
        let mut range_scratch = Vec::new();

        let mut partial =
            FixedWindowBatchBuilder::new(1, WINDOW_LEN as u32, b'N')
                .expect("partial output");
        // SAFETY: `read_lane_range_cached_into` succeeds only after writing
        // the complete row.
        unsafe {
            partial.initialize_row(0, |row| {
                read_lane_range_cached_into(
                    &mut input,
                    &codec,
                    &chunks,
                    WINDOW_START as u32,
                    row,
                    &mut cache,
                    &mut compressed_scratch,
                    Some(&[1]),
                    &mut range_scratch,
                )
            })
        }
        .expect("decode requested packed range");
        assert_eq!(
            partial.finish().bytes,
            decoded[WINDOW_START..WINDOW_START + WINDOW_LEN],
        );
        assert!(
            cache.chunks.is_empty(),
            "a one-hit partial expansion must not materialize/cache the frame",
        );
        assert!(cache.partially_decoded.contains(&(7, 0)));
        assert_eq!(cache.transformed_key, Some((7, 0)));
        let after_first_partial = input.position();

        let mut repeated =
            FixedWindowBatchBuilder::new(1, WINDOW_LEN as u32, b'N')
                .expect("repeated output");
        // SAFETY: `read_lane_range_cached_into` succeeds only after writing
        // the complete row.
        unsafe {
            repeated.initialize_row(0, |row| {
                read_lane_range_cached_into(
                    &mut input,
                    &codec,
                    &chunks,
                    WINDOW_START as u32,
                    row,
                    &mut cache,
                    &mut compressed_scratch,
                    Some(&[2]),
                    &mut range_scratch,
                )
            })
        }
        .expect("reuse hot packed frame");
        assert_eq!(
            repeated.finish().bytes,
            decoded[WINDOW_START..WINDOW_START + WINDOW_LEN],
        );
        assert_eq!(input.position(), after_first_partial);
        assert!(cache.chunks.is_empty());
        assert_eq!(cache.transformed_key, Some((7, 0)));

        cache.transformed_key = None;
        cache.transformed_scratch.clear();
        let mut promoted =
            FixedWindowBatchBuilder::new(1, WINDOW_LEN as u32, b'N')
                .expect("promoted output");
        // SAFETY: `read_lane_range_cached_into` succeeds only after writing
        // the complete row.
        unsafe {
            promoted.initialize_row(0, |row| {
                read_lane_range_cached_into(
                    &mut input,
                    &codec,
                    &chunks,
                    WINDOW_START as u32,
                    row,
                    &mut cache,
                    &mut compressed_scratch,
                    Some(&[2]),
                    &mut range_scratch,
                )
            })
        }
        .expect("promote a revisited packed frame");
        assert_eq!(
            promoted.finish().bytes,
            decoded[WINDOW_START..WINDOW_START + WINDOW_LEN],
        );
        assert!(
            cache.chunks.contains_key(&(7, 0)),
            "a revisited frame should promote to the decoded-frame cache",
        );
        assert!(!cache.partially_decoded.contains(&(7, 0)));

        let mut scalar_cache = DecodedLaneCache::default();
        scalar_cache.prepare(8, chunks.len());
        let first_scalar = read_lane_range_cached(
            &mut input,
            &codec,
            &chunks,
            WINDOW_START as u32,
            WINDOW_LEN as u32,
            &mut scalar_cache,
            &mut compressed_scratch,
        )
        .expect("decode one ordinary scalar window");
        assert_eq!(
            first_scalar,
            decoded[WINDOW_START..WINDOW_START + WINDOW_LEN],
        );
        assert!(scalar_cache.chunks.is_empty());
        assert!(scalar_cache.partially_decoded.contains(&(8, 0)));
        let after_first_scalar = input.position();

        let repeated_scalar = read_lane_range_cached(
            &mut input,
            &codec,
            &chunks,
            WINDOW_START as u32,
            WINDOW_LEN as u32,
            &mut scalar_cache,
            &mut compressed_scratch,
        )
        .expect("reuse a repeated ordinary scalar window");
        assert_eq!(repeated_scalar, first_scalar);
        assert_eq!(input.position(), after_first_scalar);
        assert!(scalar_cache.chunks.is_empty());
        assert_eq!(scalar_cache.transformed_key, Some((8, 0)));

        let cached_scalar = read_lane_range_cached(
            &mut input,
            &codec,
            &chunks,
            WINDOW_START as u32,
            WINDOW_LEN as u32,
            &mut scalar_cache,
            &mut compressed_scratch,
        )
        .expect("promote repeatedly scanned escapes without rereading");
        assert_eq!(cached_scalar, first_scalar);
        assert_eq!(input.position(), after_first_scalar);
        assert!(scalar_cache.chunks.contains_key(&(8, 0)));
        assert_eq!(scalar_cache.transformed_key, None);

        let mut small_batch_cache = DecodedLaneCache::default();
        small_batch_cache.prepare(9, chunks.len());
        let mut small_batch =
            FixedWindowBatchBuilder::new(1, WINDOW_LEN as u32, b'N')
                .expect("small fixed batch");
        // SAFETY: `read_lane_range_cached_into` succeeds only after writing
        // the complete row.
        unsafe {
            small_batch.initialize_row(0, |row| {
                read_lane_range_cached_into(
                    &mut input,
                    &codec,
                    &chunks,
                    WINDOW_START as u32,
                    row,
                    &mut small_batch_cache,
                    &mut compressed_scratch,
                    None,
                    &mut range_scratch,
                )
            })
        }
        .expect("partially decode a small unplanned batch");
        assert_eq!(
            small_batch.finish().bytes,
            decoded[WINDOW_START..WINDOW_START + WINDOW_LEN],
        );
        assert!(small_batch_cache.chunks.is_empty());
        assert!(small_batch_cache.partially_decoded.contains(&(9, 0)));
        assert_eq!(small_batch_cache.transformed_key, Some((9, 0)));
    }

    #[test]
    fn oversized_fixed_batch_reuses_one_frame_within_the_call()
    {
        const CHUNK_LEN: usize = 4 * 1024;
        const WINDOW_START: usize = 777;
        const WINDOW_LEN: usize = 256;

        let (mut input, mut store, sequence) =
            packed_fixed_window_fixture(CHUNK_LEN, 4);
        let compressed_len = {
            let core = store
                .load_group_sequence_core(&mut input, 0)
                .expect("preload sequence core");
            core.sequence_chunks[0].compressed_len as usize
        };
        // One expanded frame exceeds this persistent budget, forcing batch
        // scope. Dense use makes the planner fully expand it, while the
        // batch-local one-frame budget keeps that expansion reusable.
        store.set_decoded_lane_cache_max_bytes(CHUNK_LEN / 2);
        input.reset_counts();

        let requests = vec![(0, WINDOW_START as u32); 64];
        let batch = store
            .fixed_sequence_windows_by_ordinals(
                &mut input,
                &requests,
                WINDOW_LEN as u32,
                b'N',
            )
            .expect("decode duplicate batch-local windows");
        let expected = &sequence[WINDOW_START..WINDOW_START + WINDOW_LEN];
        for row in batch.bytes.chunks_exact(WINDOW_LEN) {
            assert_eq!(row, expected);
        }
        assert_eq!(batch.valid, vec![true; requests.len()]);
        assert_eq!(input.read_calls, 1);
        assert_eq!(input.bytes_read, compressed_len);
        assert!(store.decoded_sequence_chunks.chunks.is_empty());
        assert!(store.decoded_sequence_chunks.partially_decoded.is_empty());
        assert_eq!(store.decoded_sequence_chunks.transformed_key, None);
        assert_eq!(store.decoded_sequence_chunks.decoded_bytes, 0);
    }

    #[test]
    fn oversized_fixed_batch_reuses_oversized_transformed_frame()
    {
        const CHUNK_LEN: usize = 4 * 1024 * 1024;
        const WINDOW_LEN: usize = 1_000;
        const REQUEST_COUNT: usize = 64;

        let sequence_codec = CompressionConfig::new()
            .with_compression_type(CompressionType::ZSTD)
            .with_compression_level(1)
            .with_pre_compression_transform(
                CompressionTransform::Pack2BitMasked,
            );
        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.sequences = sequence_codec.clone();
        let (mut input, mut store, sequence) =
            packed_fixed_window_fixture_with_profile(
                CHUNK_LEN,
                1,
                &mut profile,
            );
        let chunk = {
            let core = store
                .load_group_sequence_core(&mut input, 0)
                .expect("preload sequence core");
            assert_eq!(core.sequence_chunks.len(), 1);
            core.sequence_chunks[0].clone()
        };

        // Zstd reserves the transform's validated worst-case bound. For a
        // masked 4 MiB frame that capacity exceeds the ordinary 8 MiB
        // retention cap even though this A/C/G/T payload packs much smaller.
        let payload_start = chunk.payload_offset as usize;
        let payload_end = payload_start + chunk.compressed_len as usize;
        let mut transformed = Vec::new();
        sequence_codec
            .decompress_pre_transform_into(
                &input.inner.get_ref()[payload_start..payload_end],
                CHUNK_LEN,
                &mut transformed,
            )
            .expect("inspect transformed-frame allocation");
        assert!(transformed.capacity() > COMPRESSED_SCRATCH_MAX_RETAINED_BYTES);
        drop(transformed);

        store.set_decoded_lane_cache_max_bytes(CHUNK_LEN / 2);
        let requests = (0..REQUEST_COUNT)
            .map(|index| (0, (index * 4096) as u32))
            .collect::<Vec<_>>();
        input.reset_counts();
        let batch = store
            .fixed_sequence_windows_by_ordinals(
                &mut input,
                &requests,
                WINDOW_LEN as u32,
                b'N',
            )
            .expect("reuse one oversized transformed frame");
        for (row, &(_, start)) in requests.iter().enumerate() {
            let start = start as usize;
            assert_eq!(
                &batch.bytes[row * WINDOW_LEN..(row + 1) * WINDOW_LEN],
                &sequence[start..start + WINDOW_LEN],
            );
        }
        assert_eq!(batch.valid, vec![true; requests.len()]);
        assert_eq!(input.read_calls, 1);
        assert_eq!(input.bytes_read, chunk.compressed_len as usize);
        assert!(store.decoded_sequence_chunks.chunks.is_empty());
        assert_eq!(store.decoded_sequence_chunks.transformed_key, None);
        assert!(
            !store
                .decoded_sequence_chunks
                .retain_oversized_transformed_scratch
        );
    }

    #[test]
    fn changing_oversized_fixed_batches_do_not_retain_decode_history()
    {
        const CHUNK_LEN: usize = 4 * 1024;
        const WINDOW_LEN: usize = 256;

        let (mut input, mut store, sequence) =
            packed_fixed_window_fixture(CHUNK_LEN, 5);
        store
            .load_group_sequence_core(&mut input, 0)
            .expect("preload sequence core");
        store.set_decoded_lane_cache_max_bytes(2 * CHUNK_LEN);

        for chunk_indices in [[0usize, 1, 2], [1usize, 2, 3]] {
            let requests = chunk_indices
                .map(|chunk_idx| (0, (chunk_idx * CHUNK_LEN + 31) as u32));
            input.reset_counts();
            let batch = store
                .fixed_sequence_windows_by_ordinals(
                    &mut input,
                    &requests,
                    WINDOW_LEN as u32,
                    b'N',
                )
                .expect("decode changing oversized batch");
            for (row, chunk_idx) in chunk_indices.into_iter().enumerate() {
                let start = chunk_idx * CHUNK_LEN + 31;
                assert_eq!(
                    &batch.bytes[row * WINDOW_LEN..(row + 1) * WINDOW_LEN],
                    &sequence[start..start + WINDOW_LEN],
                );
            }
            assert_eq!(batch.valid, vec![true; requests.len()]);
            assert_eq!(input.read_calls, requests.len());
            assert!(store.decoded_sequence_chunks.chunks.is_empty());
            assert!(store.decoded_sequence_chunks.lru.is_empty());
            assert!(store.decoded_sequence_chunks.partially_decoded.is_empty());
            assert!(store.decoded_sequence_chunks.partial_lru.is_empty());
            assert_eq!(store.decoded_sequence_chunks.transformed_key, None);
            assert_eq!(store.decoded_sequence_chunks.decoded_bytes, 0);
            assert_eq!(store.decoded_sequence_chunks.max_bytes, 2 * CHUNK_LEN,);
        }
    }

    #[test]
    fn oversized_fixed_batch_restores_the_prior_hot_frame()
    {
        const CHUNK_LEN: usize = 4 * 1024;
        const WINDOW_LEN: usize = 256;
        const HOT_START: usize = 73;

        let (mut input, mut store, sequence) =
            packed_fixed_window_fixture(CHUNK_LEN, 5);
        store
            .load_group_sequence_core(&mut input, 0)
            .expect("preload sequence core");
        store.set_decoded_lane_cache_max_bytes(2 * CHUNK_LEN);

        let hot = store
            .fixed_sequence_windows_by_ordinals(
                &mut input,
                &[(0, HOT_START as u32)],
                WINDOW_LEN as u32,
                b'N',
            )
            .expect("warm frame A");
        assert_eq!(hot.bytes, sequence[HOT_START..HOT_START + WINDOW_LEN],);
        assert_eq!(store.decoded_sequence_chunks.transformed_key, Some((0, 0)),);

        // B and C fit exactly in the 2-frame budget by themselves. Their
        // union with hot A does not, so the call must use a temporary epoch
        // rather than evicting A from the persistent cache.
        let oversized = [1usize, 2]
            .map(|chunk_idx| (0, (chunk_idx * CHUNK_LEN + 19) as u32));
        store
            .fixed_sequence_windows_by_ordinals(
                &mut input,
                &oversized,
                WINDOW_LEN as u32,
                b'N',
            )
            .expect("decode batch-local B through N");

        input.reset_counts();
        let repeated = store
            .fixed_sequence_windows_by_ordinals(
                &mut input,
                &[(0, HOT_START as u32)],
                WINDOW_LEN as u32,
                b'N',
            )
            .expect("reuse restored frame A");
        assert_eq!(repeated.bytes, hot.bytes);
        assert_eq!(input.read_calls, 0);
        assert_eq!(input.bytes_read, 0);
    }

    #[test]
    fn oversized_fixed_batch_restores_cache_after_decode_error()
    {
        const CHUNK_LEN: usize = 4 * 1024;
        const WINDOW_LEN: usize = 256;

        let (mut input, mut store, _) =
            packed_fixed_window_fixture(CHUNK_LEN, 5);
        store
            .load_group_sequence_core(&mut input, 0)
            .expect("preload sequence core");
        store.set_decoded_lane_cache_max_bytes(2 * CHUNK_LEN);
        store
            .fixed_sequence_windows_by_ordinals(
                &mut input,
                &[(0, 41)],
                WINDOW_LEN as u32,
                b'N',
            )
            .expect("warm persistent frame");
        let before = store.decoded_sequence_chunks.clone();

        let oversized = [1usize, 2, 3]
            .map(|chunk_idx| (0, (chunk_idx * CHUNK_LEN + 19) as u32));
        input.fail_next_read();
        let error = store
            .fixed_sequence_windows_by_ordinals(
                &mut input,
                &oversized,
                WINDOW_LEN as u32,
                b'N',
            )
            .expect_err("injected batch-local decode must fail");
        assert_eq!(error.kind(), io::ErrorKind::Other);

        let after = &store.decoded_sequence_chunks;
        assert_eq!(after.active_group, before.active_group);
        assert_eq!(after.chunks, before.chunks);
        assert_eq!(after.lru, before.lru);
        assert_eq!(after.partially_decoded, before.partially_decoded);
        assert_eq!(after.partial_lru, before.partial_lru);
        assert_eq!(after.transformed_key, before.transformed_key);
        assert_eq!(after.transformed_scratch, before.transformed_scratch);
        assert_eq!(
            after.retain_oversized_transformed_scratch,
            before.retain_oversized_transformed_scratch,
        );
        assert_eq!(after.range_scratch, before.range_scratch);
        assert_eq!(after.decoded_bytes, before.decoded_bytes);
        assert_eq!(after.max_bytes, before.max_bytes);
    }

    #[test]
    fn fixed_short_records_share_one_persistent_physical_frame()
    {
        const RECORD_COUNT: usize = 64;
        const SEQUENCE_LEN: usize = 150;
        const WINDOW_LEN: usize = 100;

        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.group_target_bytes = usize::MAX;
        profile.record_slab_records = RECORD_COUNT;
        profile.sequence_chunk_bytes = 32 * 1024;
        let mut writer = RecordGroupWriter::with_profile(
            profile,
            CompressionTransform::Pack2BitMasked,
        )
        .with_hash_index(false);
        let alphabet = b"ACGT";
        let mut sequences = Vec::with_capacity(RECORD_COUNT);
        let mut output = Cursor::new(Vec::new());
        for ordinal in 0..RECORD_COUNT {
            let sequence = (0..SEQUENCE_LEN)
                .map(|index| alphabet[(index + ordinal) % alphabet.len()])
                .collect::<Vec<_>>();
            sequences.push(sequence.clone());
            writer
                .push(
                    &mut output,
                    RecordGroupRecord {
                        id: format!("read-{ordinal}").into_bytes(),
                        sequence,
                        ..RecordGroupRecord::default()
                    },
                )
                .expect("write short fixed record");
        }
        let section_offset = writer.finish(&mut output).expect("finish reads");
        let mut input = CountingCursor::new(output.into_inner());
        let mut store =
            RecordGroupStore::from_reader(&mut input, section_offset)
                .expect("open short-record store");
        let physical_chunk_len = {
            let core = store
                .load_group_sequence_core(&mut input, 0)
                .expect("preload short-record core");
            assert_eq!(core.sequence_chunks.len(), 1);
            core.sequence_chunks[0].uncompressed_len as usize
        };
        assert_eq!(physical_chunk_len, RECORD_COUNT * SEQUENCE_LEN);
        store.set_decoded_lane_cache_max_bytes(2 * physical_chunk_len);

        let requests = (0..RECORD_COUNT)
            .map(|ordinal| (ordinal as u32, 0))
            .collect::<Vec<_>>();
        input.reset_counts();
        let first = store
            .fixed_sequence_windows_by_ordinals(
                &mut input,
                &requests,
                WINDOW_LEN as u32,
                b'N',
            )
            .expect("decode records sharing one physical frame");
        for (row, sequence) in sequences.iter().enumerate() {
            assert_eq!(
                &first.bytes[row * WINDOW_LEN..(row + 1) * WINDOW_LEN],
                &sequence[..WINDOW_LEN],
            );
        }
        assert_eq!(input.read_calls, 1);
        assert_eq!(store.decoded_sequence_chunks.chunks.len(), 1);

        input.reset_counts();
        let shifted_requests = (0..RECORD_COUNT)
            .map(|ordinal| (ordinal as u32, 10))
            .collect::<Vec<_>>();
        let shifted = store
            .fixed_sequence_windows_by_ordinals(
                &mut input,
                &shifted_requests,
                WINDOW_LEN as u32,
                b'N',
            )
            .expect("reuse shared physical frame");
        for (row, sequence) in sequences.iter().enumerate() {
            assert_eq!(
                &shifted.bytes[row * WINDOW_LEN..(row + 1) * WINDOW_LEN],
                &sequence[10..10 + WINDOW_LEN],
            );
        }
        assert_eq!(input.read_calls, 0);
        assert_eq!(input.bytes_read, 0);
    }

    #[test]
    fn decoded_lane_cache_has_a_hard_byte_bound()
    {
        let mut cache = DecodedLaneCache::default();
        cache.prepare(0, 80);
        for chunk_idx in 0..80 {
            assert!(cache.insert(chunk_idx, vec![0; 128 * 1024]));
            assert!(cache.decoded_bytes <= DECODED_LANE_CACHE_MAX_BYTES);
        }
        assert!(!cache.chunks.contains_key(&(0, 0)));
        assert!(cache.chunks.contains_key(&(0, 79)));

        let local = DecodedLaneCache::empty_batch_epoch();
        assert_eq!(local.max_bytes, 0);
        assert_eq!(local.decoded_bytes, 0);
        assert!(local.chunks.is_empty());
        assert!(local.lru.is_empty());
        assert!(local.partially_decoded.is_empty());
        assert!(local.partial_lru.is_empty());
        assert_eq!(local.transformed_key, None);
        assert!(local.retain_oversized_transformed_scratch);
    }

    #[test]
    fn decoded_lane_cache_reuses_groups_and_bounds_tiny_chunks()
    {
        let mut cache = DecodedLaneCache::default();
        cache.prepare(0, DECODED_LANE_CACHE_MAX_ENTRIES + 2);
        for chunk_idx in 0..=DECODED_LANE_CACHE_MAX_ENTRIES {
            assert!(cache.insert(chunk_idx, vec![chunk_idx as u8]));
        }
        assert_eq!(cache.chunks.len(), DECODED_LANE_CACHE_MAX_ENTRIES);
        assert_eq!(cache.lru.len(), DECODED_LANE_CACHE_MAX_ENTRIES);
        assert!(!cache.chunks.contains_key(&(0, 0)));

        cache.prepare(1, 1);
        assert!(cache.insert(0, vec![7]));
        cache.prepare(0, DECODED_LANE_CACHE_MAX_ENTRIES + 2);
        assert!(
            cache
                .chunks
                .contains_key(&(0, DECODED_LANE_CACHE_MAX_ENTRIES))
        );
        assert!(cache.chunks.contains_key(&(1, 0)));
        assert!(cache.decoded_bytes <= DECODED_LANE_CACHE_MAX_BYTES);
        assert!(cache.chunks.len() <= DECODED_LANE_CACHE_MAX_ENTRIES);
    }

    #[test]
    fn fixed_window_builder_initializes_valid_invalid_and_zero_width_rows()
    {
        let mut builder =
            FixedWindowBatchBuilder::new(4, 3, b'N').expect("builder");
        unsafe {
            builder.initialize_row(2, |row| {
                write_uninit_bytes(row, b"ACG");
                Ok(())
            })
        }
        .expect("row 2");
        unsafe {
            builder.initialize_row(0, |row| {
                write_uninit_bytes(row, b"TTA");
                Ok(())
            })
        }
        .expect("row 0");
        let batch = builder.finish();
        assert_eq!(batch.bytes, b"TTANNNACGNNN");
        assert_eq!(batch.valid, vec![true, false, true, false]);

        let mut zero =
            FixedWindowBatchBuilder::new(3, 0, b'?').expect("zero builder");
        unsafe {
            zero.initialize_row(1, |row| {
                assert!(row.is_empty());
                Ok(())
            })
        }
        .expect("zero-width row");
        let zero = zero.finish();
        assert!(zero.bytes.is_empty());
        assert_eq!(zero.valid, vec![false, true, false]);
    }

    #[test]
    fn fixed_window_builder_pads_partial_error_rows_and_rejects_overflow()
    {
        let mut builder =
            FixedWindowBatchBuilder::new(2, 4, b'?').expect("builder");
        let error = unsafe {
            builder.initialize_row(0, |row| {
                write_uninit_bytes(&mut row[..2], b"AC");
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "injected short decode",
                ))
            })
        }
        .expect_err("partial decoder must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        unsafe {
            builder.initialize_row(1, |row| {
                write_uninit_bytes(row, b"TGCA");
                Ok(())
            })
        }
        .expect("complete row");
        let batch = builder.finish();
        assert_eq!(batch.bytes, b"????TGCA");
        assert_eq!(batch.valid, vec![false, true]);

        let overflow = FixedWindowBatchBuilder::new(usize::MAX, 2, b'N')
            .expect_err("row byte count must not overflow");
        assert_eq!(overflow.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn record_aligned_chunks_do_not_split_short_records()
    {
        let codec = CompressionConfig::new();
        let records = [
            RecordMeta {
                sequence_start: 0,
                sequence_len: 6,
                ..sequence_record(0)
            },
            RecordMeta {
                sequence_start: 6,
                sequence_len: 6,
                ..sequence_record(0)
            },
            RecordMeta {
                sequence_start: 12,
                sequence_len: 6,
                ..sequence_record(0)
            },
        ];
        let chunks = compress_record_aligned_chunks(
            &codec,
            &records,
            b"AAAAAABBBBBBCCCCCC",
            10,
            |record| (record.sequence_start, record.sequence_len),
            false,
        )
        .expect("compress record-aligned chunks");

        assert_eq!(
            chunks
                .iter()
                .map(|chunk| (chunk.uncompressed_start, chunk.uncompressed_len))
                .collect::<Vec<_>>(),
            vec![(0, 6), (6, 6), (12, 6)]
        );
    }

    #[test]
    fn fast_random_quality_chunks_follow_record_slabs()
    {
        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.record_slab_records = 2;
        let writer = RecordGroupWriter::with_profile(
            profile,
            CompressionTransform::None,
        );
        let records = [
            RecordMeta {
                quality_start: 0,
                quality_len: 4,
                ..sequence_record(0)
            },
            RecordMeta {
                quality_start: 4,
                quality_len: 0,
                ..sequence_record(0)
            },
            RecordMeta {
                quality_start: 4,
                quality_len: 4,
                ..sequence_record(0)
            },
            RecordMeta {
                quality_start: 8,
                quality_len: 4,
                ..sequence_record(0)
            },
        ];
        let chunks = compress_quality_chunks(
            &writer.codecs,
            &writer.profile,
            &records,
            b"AAAABBBBCCCC",
            false,
        )
        .expect("compress quality slabs");

        assert_eq!(
            chunks
                .iter()
                .map(|chunk| (chunk.uncompressed_start, chunk.uncompressed_len))
                .collect::<Vec<_>>(),
            vec![(0, 4), (4, 8)]
        );
    }

    #[test]
    fn packed_short_dna_uses_the_random_access_chunk_target()
    {
        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.sequences.pre_compression_transform =
            CompressionTransform::Pack2BitMasked;
        let records = [RecordMeta {
            sequence_start: 0,
            sequence_len: PROTEIN_LIKE_MAX_RECORD_LEN,
            ..sequence_record(0)
        }];
        assert_eq!(choose_sequence_chunk_target(&records, &profile), 32 * 1024,);

        profile.sequences.pre_compression_transform =
            CompressionTransform::None;
        assert_eq!(
            choose_sequence_chunk_target(&records, &profile),
            usize::MAX,
        );
    }

    #[test]
    fn adaptive_geometry_splits_long_records_and_coalesces_short_runs()
    {
        let kib = 1024u32;
        let records = [
            RecordMeta {
                sequence_start: 0,
                sequence_len: 20 * kib,
                ..sequence_record(0)
            },
            RecordMeta {
                sequence_start: 20 * kib,
                sequence_len: 20 * kib,
                ..sequence_record(0)
            },
            RecordMeta {
                sequence_start: 40 * kib,
                sequence_len: 70 * kib,
                ..sequence_record(0)
            },
            RecordMeta {
                sequence_start: 110 * kib,
                sequence_len: 20 * kib,
                ..sequence_record(0)
            },
            RecordMeta {
                sequence_start: 130 * kib,
                sequence_len: 20 * kib,
                ..sequence_record(0)
            },
        ];
        let chunks = compress_adaptive_record_aligned_chunks(
            &CompressionConfig::new(),
            &records,
            &vec![b'A'; 150 * kib as usize],
            48 * 1024,
            |record| (record.sequence_start, record.sequence_len),
            false,
        )
        .expect("compress adaptive chunks");
        assert_eq!(
            chunks
                .iter()
                .map(|chunk| (chunk.uncompressed_start, chunk.uncompressed_len))
                .collect::<Vec<_>>(),
            vec![
                (0, 40 * kib),
                (40 * kib, 48 * kib),
                (88 * kib, 22 * kib),
                (110 * kib, 40 * kib),
            ]
        );

        let quality_records = records.map(|mut record| {
            record.quality_start = record.sequence_start;
            record.quality_len = record.sequence_len;
            record
        });
        let adaptive_profile = RecordGroupCompressionProfile::adaptive();
        let adaptive_codecs = RecordGroupCodecs::from(&adaptive_profile);
        let quality_chunks = compress_quality_chunks(
            &adaptive_codecs,
            &adaptive_profile,
            &quality_records,
            &vec![b'I'; 150 * kib as usize],
            false,
        )
        .expect("compress adaptive quality chunks");
        assert_eq!(
            quality_chunks
                .iter()
                .map(|chunk| (chunk.uncompressed_start, chunk.uncompressed_len))
                .collect::<Vec<_>>(),
            vec![
                (0, 40 * kib),
                (40 * kib, 48 * kib),
                (88 * kib, 22 * kib),
                (110 * kib, 40 * kib),
            ]
        );
    }

    #[test]
    fn disabled_hash_index_preserves_ordinal_access()
    {
        let profile = RecordGroupCompressionProfile::fast_random();
        let record = RecordGroupRecord {
            id: b"chr1".to_vec(),
            sequence: b"AACCGGTTAACC".to_vec(),
            ..RecordGroupRecord::default()
        };
        let mut writer = RecordGroupWriter::with_profile(
            profile.clone(),
            CompressionTransform::Pack2BitMasked,
        )
        .with_hash_index(false);
        let mut output = Cursor::new(Vec::new());
        writer
            .push(&mut output, record.clone())
            .expect("write unindexed record");
        let section_offset = writer.finish(&mut output).expect("finish store");
        let unindexed_bytes = output.get_ref().len();
        output.set_position(0);
        let mut store =
            RecordGroupStore::from_reader(&mut output, section_offset)
                .expect("open unindexed store");
        assert_eq!(store.hash_entry_count, 0);
        assert!(!store.hash_index_present);
        assert_eq!(store.hash_index_offset, 0);
        let accounting = store
            .size_accounting(&mut output)
            .expect("account unindexed store");
        assert_eq!(accounting.hash_header_bytes, 0);
        assert_eq!(accounting.hash_bucket_bytes, 0);
        assert_eq!(accounting.hash_entry_bytes, 0);
        assert_eq!(accounting.accounted_bytes, store.total_bytes());
        assert_eq!(accounting.residual_bytes, 0);
        assert_eq!(
            store
                .sequence_window_by_ordinal(&mut output, 0, 2, 8)
                .expect("ordinal read")
                .as_deref(),
            Some(&b"CCGGTT"[..]),
        );
        assert_eq!(
            store
                .sequence_bytes_by_ids(&mut output, &["chr1"])
                .expect("unindexed ID lookup"),
            vec![None],
        );

        let mut indexed_writer = RecordGroupWriter::with_profile(
            profile,
            CompressionTransform::Pack2BitMasked,
        );
        let mut indexed = Cursor::new(Vec::new());
        indexed_writer.push(&mut indexed, record).unwrap();
        indexed_writer.finish(&mut indexed).unwrap();
        assert_eq!(
            indexed.get_ref().len() - unindexed_bytes,
            HASH_HEADER_BYTES as usize
                + HASH_BUCKET_ROW_BYTES as usize
                + HASH_ENTRY_ROW_BYTES as usize,
        );
    }

    #[test]
    fn deferred_encoding_and_ordered_commit_match_serial_writer_bytes()
    {
        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.group_target_bytes = 220;
        profile.sequence_chunk_bytes = 31;
        profile.quality_chunk_bytes = 29;
        let records = (0..24usize)
            .map(|ordinal| {
                let sequence = (0..73 + ordinal % 19)
                    .map(|offset| b"ACGTN"[(ordinal + offset * 3) % 5])
                    .collect::<Vec<_>>();
                RecordGroupRecord {
                    id: format!("read-{ordinal:03}").into_bytes(),
                    header: Some(format!("lane {ordinal}").into_bytes()),
                    qualities: Some(vec![
                        b'!' + (ordinal % 40) as u8;
                        sequence.len()
                    ]),
                    sequence,
                }
            })
            .collect::<Vec<_>>();

        let mut serial_writer = RecordGroupWriter::with_profile(
            profile.clone(),
            CompressionTransform::Pack2BitMasked,
        )
        .with_ordinal_length_index_min_records(0);
        let mut serial = Cursor::new(Vec::new());
        for record in records.iter().cloned() {
            serial_writer
                .push(&mut serial, record)
                .expect("serial record group");
        }
        let serial_footer = serial_writer
            .finish(&mut serial)
            .expect("finish serial record groups");

        let mut deferred_writer = RecordGroupWriter::with_profile(
            profile,
            CompressionTransform::Pack2BitMasked,
        )
        .with_ordinal_length_index_min_records(0);
        let encoder = deferred_writer.encoder();
        let mut prepared = Vec::new();
        for record in records {
            if let Some(group) = deferred_writer
                .push_deferred(record)
                .expect("prepare deferred record group")
            {
                prepared.push(group);
            }
        }
        if let Some(group) = deferred_writer
            .take_pending_group()
            .expect("take final deferred record group")
        {
            prepared.push(group);
        }
        let mut encoded = prepared
            .into_iter()
            .rev()
            .map(|group| {
                let index = group.group_index();
                (index, encoder.encode(group, false).expect("encode group"))
            })
            .collect::<BTreeMap<_, _>>();
        let mut deferred = Cursor::new(Vec::new());
        for group_index in 0..encoded.len() as u32 {
            deferred_writer
                .commit_encoded_group(
                    &mut deferred,
                    encoded.remove(&group_index).expect("ordered group"),
                )
                .expect("commit deferred record group");
        }
        let deferred_footer = deferred_writer
            .finish(&mut deferred)
            .expect("finish deferred record groups");

        assert_eq!(deferred_footer, serial_footer);
        assert_eq!(deferred.into_inner(), serial.into_inner());
    }

    #[test]
    fn parallel_chunk_encoding_is_byte_identical_for_one_large_record()
    {
        fn prepared_group(
            profile: &RecordGroupCompressionProfile,
            sequence: &[u8],
        ) -> (RecordGroupEncoder, PreparedRecordGroup)
        {
            let mut writer = RecordGroupWriter::with_profile(
                profile.clone(),
                CompressionTransform::Pack2BitMasked,
            )
            .with_hash_index(false);
            let encoder = writer.encoder();
            let group = writer
                .push_deferred(RecordGroupRecord {
                    id: b"chromosome".to_vec(),
                    sequence: sequence.to_vec(),
                    ..RecordGroupRecord::default()
                })
                .expect("prepare large record")
                .expect("large record exceeds group target");
            (encoder, group)
        }

        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.sequence_chunk_bytes = 32 * 1024;
        let sequence = (0..2 * 1024 * 1024usize)
            .map(|offset| b"ACGTNacgt"[(offset * 7 + offset / 31) % 9])
            .collect::<Vec<_>>();
        let (serial_encoder, serial_group) =
            prepared_group(&profile, &sequence);
        let (parallel_encoder, parallel_group) =
            prepared_group(&profile, &sequence);
        let serial = serial_encoder
            .encode(serial_group, false)
            .expect("serial chunk encoding");
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("parallel chunk pool");
        let parallel = pool
            .install(|| parallel_encoder.encode(parallel_group, true))
            .expect("parallel chunk encoding");
        assert_eq!(parallel, serial);
    }

    #[test]
    fn hash_scatter_preserves_order_and_packs_ordinal_gaps()
    {
        fn expected_hash_index(hashes: &[u64]) -> Vec<u8>
        {
            let bucket_count = (hashes.len() as u64)
                .div_ceil(HASH_BUCKET_TARGET)
                .next_power_of_two()
                .max(1) as usize;
            let mut by_bucket: Vec<Vec<HashEntry>> =
                vec![Vec::new(); bucket_count];
            for (ordinal, hash) in hashes.iter().copied().enumerate() {
                let bucket = (hash % bucket_count as u64) as usize;
                by_bucket[bucket].push(HashEntry {
                    fingerprint: u32::from((hash >> 48) as u16),
                    ordinal: ordinal as u32,
                });
            }
            let mut buckets = Vec::with_capacity(bucket_count);
            let mut entries = Vec::new();
            for bucket_entries in by_bucket {
                buckets.push(HashBucket {
                    start: entries.len() as u32,
                    count: bucket_entries.len() as u32,
                });
                entries.extend(bucket_entries);
            }
            let mut output = Vec::new();
            let (magic, width) = match hashes.len() {
                0 | 64 => (b"SFHI", 4),
                513 => (b"SFH1", 1),
                601 => (b"SFH2", 2),
                65_537 => (b"SFH3", 3),
                _ => unreachable!(),
            };
            output.extend_from_slice(magic);
            output.extend_from_slice(&(buckets.len() as u32).to_le_bytes());
            output.extend_from_slice(&(entries.len() as u64).to_le_bytes());
            for bucket in &buckets {
                output.extend_from_slice(&bucket.start.to_le_bytes());
                output.extend_from_slice(&bucket.count.to_le_bytes());
            }
            for bucket in buckets {
                let mut previous = 0;
                let start = bucket.start as usize;
                for entry in &entries[start..start + bucket.count as usize] {
                    output.extend_from_slice(
                        &(entry.fingerprint as u16).to_le_bytes(),
                    );
                    let value = if width == 4 {
                        entry.ordinal
                    } else {
                        entry.ordinal - previous
                    };
                    output.extend_from_slice(&value.to_le_bytes()[..width]);
                    previous = entry.ordinal;
                }
            }
            output
        }

        assert_eq!(size_of::<HashBuildRecord>(), 6);
        assert_eq!(size_of::<HashEntryV5Row>(), 6);

        let cases = [
            Vec::new(),
            (0..64u32)
                .map(|ordinal| xxh3_64(format!("same-{ordinal}").as_bytes()))
                .collect(),
            (0..513u32)
                .map(|ordinal| xxh3_64(format!("multi-{ordinal}").as_bytes()))
                .collect(),
            // The final record starts a new bucket with a large first gap.
            (0..601).map(|i| u64::from(i == 600)).collect(),
            (0..65_537).map(|i| u64::from(i == 65_536)).collect(),
        ];
        for hashes in cases {
            let expected = expected_hash_index(&hashes);
            let mut writer = RecordGroupWriter::new(CompressionTransform::None);
            writer.hash_records = hashes
                .iter()
                .copied()
                .map(encode_hash_build_record)
                .collect();
            assert_eq!(
                writer.hash_records.len() * size_of::<HashBuildRecord>(),
                hashes.len() * 6,
            );
            let mut actual = Vec::new();
            writer
                .write_hash_index(&mut actual)
                .expect("stable hash scatter");
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn buffered_id_metadata_keeps_absolute_chunk_offsets()
    {
        let mut profile = RecordGroupCompressionProfile::balanced();
        profile.sequence_chunk_bytes = 128;
        profile.random_access_layout =
            RecordGroupRandomAccessLayout::ByteChunks;
        let mut writer = RecordGroupWriter::with_profile(
            profile,
            CompressionTransform::None,
        );
        let mut output = Cursor::new(vec![0; 321]);
        output.seek(SeekFrom::End(0)).unwrap();
        let mut state = 5331u32;
        let header = (0..32_768)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                b'!' + (state % 90) as u8
            })
            .collect();
        let sequence: Vec<_> =
            (0..512 * 1024).map(|i| b"ACGTN"[i % 5]).collect();
        writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id: b"check".to_vec(),
                    header: Some(header),
                    sequence: sequence.clone(),
                    qualities: None,
                },
            )
            .unwrap();
        let section = writer.finish(&mut output).unwrap();
        let mut input = CountingCursor::new(output.into_inner());
        let mut store =
            RecordGroupStore::from_reader(&mut input, section).unwrap();
        let g = &store.groups[0];
        let prefix = g.sequence_payload_offset() - g.payload_offset;
        assert!((8193..=65536).contains(&prefix));
        assert!(g.sequence_chunk_count > 1);
        input.fail_next_read();
        assert!(store.id_by_ordinal(&mut input, 0).is_err());
        assert!(store.id_sequence_cache.is_empty());
        input.reset_counts();
        assert_eq!(store.id_by_ordinal(&mut input, 0).unwrap(), "check");
        assert_eq!((input.read_calls, input.bytes_read), (1, prefix as usize));
        let boundary = store.id_sequence_cache.back().unwrap().sequence_chunks
            [1]
        .uncompressed_start;
        let (start, end) = (boundary - 10, boundary + 10);
        assert_eq!(
            store
                .sequence_windows_by_ids(&mut input, &[("check", start, end)])
                .unwrap(),
            vec![Some(sequence[start as usize..end as usize].to_vec())]
        );
    }

    #[test]
    fn v5_fp16_collision_is_resolved_by_exact_id_verification()
    {
        let mut seen = HashMap::<u16, Vec<u8>>::new();
        let (first, second) = (0u32..100_000)
            .find_map(|value| {
                let id = format!("fp16-collision-{value}").into_bytes();
                let fingerprint = (xxh3_64(&id) >> 48) as u16;
                if let Some(previous) = seen.get(&fingerprint) {
                    if previous != &id {
                        return Some((previous.clone(), id));
                    }
                }
                seen.insert(fingerprint, id);
                None
            })
            .expect("find deterministic 16-bit fingerprint collision");
        assert_eq!(xxh3_64(&first) >> 48, xxh3_64(&second) >> 48);

        let ids = [first, second];
        let mut writer = RecordGroupWriter::new(CompressionTransform::None);
        let mut encoded = Cursor::new(Vec::new());
        for id in &ids {
            writer
                .push(
                    &mut encoded,
                    RecordGroupRecord {
                        id: id.clone(),
                        sequence: b"ACGT".to_vec(),
                        ..RecordGroupRecord::default()
                    },
                )
                .unwrap();
        }
        let section_offset = writer.finish(&mut encoded).unwrap();
        let mut store =
            RecordGroupStore::from_reader(&mut encoded, section_offset)
                .unwrap();
        assert_eq!(store.hash_fingerprint_policy, HashFingerprintPolicy::Fp16);
        assert_eq!(store.hash_entry_row_bytes, HASH_ENTRY_ROW_BYTES);
        assert_eq!(store.hash_bucket_count, 1);

        for (ordinal, id) in ids.iter().enumerate() {
            let id = std::str::from_utf8(id).unwrap();
            let candidates = store
                .lookup_candidate_ordinals(&mut encoded, &[id])
                .unwrap();
            assert_eq!(candidates[0], vec![0, 1]);
            assert_eq!(
                store.lookup_ordinal(&mut encoded, id).unwrap(),
                Some(ordinal as u32),
            );
        }
    }

    #[test]
    fn compact_index_keeps_first_duplicate_in_sparse_and_dense_lookups()
    {
        let mut writer = RecordGroupWriter::new(CompressionTransform::None);
        let mut output = Cursor::new(Vec::new());
        let names = (0..1024)
            .map(|i| {
                if i == 0 || i == 999 {
                    "duplicate".to_owned()
                } else {
                    format!("read-{i}")
                }
            })
            .collect::<Vec<_>>();
        for name in &names {
            writer
                .push(
                    &mut output,
                    RecordGroupRecord {
                        id: name.as_bytes().to_vec(),
                        sequence: vec![b'C'],
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let offset = writer.finish(&mut output).unwrap();
        let mut store =
            RecordGroupStore::from_reader(&mut output, offset).unwrap();
        assert!(store.hash_entry_row_bytes < HASH_ENTRY_ROW_BYTES);
        assert_eq!(
            store.lookup_ordinal(&mut output, "duplicate").unwrap(),
            Some(0)
        );
        let mut queries = names.iter().map(String::as_str).collect::<Vec<_>>();
        queries.push("absent");
        let found = store.lookup_ordinals(&mut output, &queries).unwrap();
        assert!(store.full_hash_entries.is_some());
        assert_eq!(found[0], Some(0));
        assert_eq!(found[998], Some(998));
        assert_eq!(found[999], Some(0));
        assert_eq!(found[1024], None);
    }

    #[test]
    fn individual_hash_bucket_rows_are_loaded_lazily()
    {
        const BUCKET_COUNT: usize = 2048;
        const BUCKET_INDEX: usize = 123;
        let mut encoded = vec![0u8; BUCKET_COUNT * 8];
        let row = &mut encoded[BUCKET_INDEX * 8..BUCKET_INDEX * 8 + 8];
        row[..4].copy_from_slice(&3u32.to_le_bytes());
        row[4..].copy_from_slice(&4u32.to_le_bytes());
        let mut input = Cursor::new(encoded);
        let mut store = RecordGroupStore {
            shared: Arc::new(RecordGroupStatic {
                offset: 0,
                total_bytes: 0,
                section_header_bytes: 0,
                dictionary_bytes: 0,
                record_count: 10,
                has_qualities: false,
                codecs: RecordGroupCodecs::default(),
                groups: Vec::new(),
                hash_index_offset: 0,
                hash_buckets_offset: 0,
                hash_entries_offset: (BUCKET_COUNT * 8) as u64,
                hash_bucket_count: BUCKET_COUNT,
                hash_entry_count: 10,
                hash_entry_row_bytes: HASH_ENTRY_ROW_BYTES,
                hash_fingerprint_policy: HashFingerprintPolicy::Fp16,
                hash_index_present: true,
                ordinal_lengths: None,
                persisted_accounting: None,
            }),
            read_ahead: None,
            buckets: None,
            bucket_rows: HashMap::new(),
            bucket_entries: HashMap::new(),
            full_hash_entries: None,
            cache: VecDeque::new(),
            sequence_cache: VecDeque::new(),
            id_sequence_cache: VecDeque::new(),
            decoded_sequence_chunks: DecodedLaneCache::default(),
            decoded_quality_chunks: DecodedLaneCache::default(),
            compressed_scratch: Vec::new(),
            ordinal_lengths: None,
        };

        let bucket = store
            .load_hash_bucket(&mut input, BUCKET_INDEX)
            .expect("load sparse bucket row");
        assert_eq!(bucket.start, 3);
        assert_eq!(bucket.count, 4);
        assert!(store.buckets.is_none());
        assert_eq!(store.bucket_rows.len(), 1);

        input.set_position(0);
        let cached = store
            .load_hash_bucket(&mut input, BUCKET_INDEX)
            .expect("reuse sparse bucket row");
        assert_eq!(cached.start, bucket.start);
        assert_eq!(input.position(), 0);
    }

    #[test]
    fn writer_rejects_ordinal_overflow_before_writing_a_group()
    {
        let mut writer = RecordGroupWriter::new(CompressionTransform::None);
        writer.next_ordinal = u32::MAX;
        writer.pending.push(RecordGroupRecord {
            id: b"overflow".to_vec(),
            header: None,
            sequence: b"ACGT".to_vec(),
            qualities: None,
        });
        let mut output = Cursor::new(Vec::new());
        let error = writer
            .flush_group(&mut output)
            .expect_err("ordinal overflow should be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(output.into_inner().is_empty());
    }

    #[test]
    fn writer_rejects_invalid_or_mixed_quality_records()
    {
        let mut output = Cursor::new(Vec::new());
        let mut writer = RecordGroupWriter::new(CompressionTransform::None);
        let mismatch = writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id: b"mismatch".to_vec(),
                    header: None,
                    sequence: b"ACGT".to_vec(),
                    qualities: Some(vec![30; 3]),
                },
            )
            .expect_err("mismatched quality length should fail");
        assert_eq!(mismatch.kind(), io::ErrorKind::InvalidInput);

        writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id: b"fasta".to_vec(),
                    header: None,
                    sequence: b"ACGT".to_vec(),
                    qualities: None,
                },
            )
            .expect("first FASTA record");
        let mixed = writer
            .push(
                &mut output,
                RecordGroupRecord {
                    id: b"fastq".to_vec(),
                    header: None,
                    sequence: b"ACGT".to_vec(),
                    qualities: Some(vec![30; 4]),
                },
            )
            .expect_err("mixed FASTA/FASTQ records should fail");
        assert_eq!(mixed.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn fasta_output_streams_sequence_chunks_with_continuous_wrapping()
    {
        const CHUNK_LEN: usize = 7;
        const LINE_LEN: usize = 8;

        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.group_target_bytes = usize::MAX;
        profile.record_slab_records = usize::MAX;
        profile.sequence_chunk_bytes = CHUNK_LEN;
        let mut writer = RecordGroupWriter::with_profile(
            profile,
            CompressionTransform::Pack2BitMasked,
        )
        .with_hash_index(false);
        let alphabet = b"ACGTNRY-acgtu";
        let long_sequence = (0..53)
            .map(|index| alphabet[index % alphabet.len()])
            .collect::<Vec<_>>();
        let records = [
            RecordGroupRecord {
                id: b"skip".to_vec(),
                sequence: b"AACGT".to_vec(),
                ..RecordGroupRecord::default()
            },
            RecordGroupRecord {
                id: b"long".to_vec(),
                header: Some(b"details".to_vec()),
                sequence: long_sequence.clone(),
                ..RecordGroupRecord::default()
            },
            RecordGroupRecord {
                id: b"empty".to_vec(),
                ..RecordGroupRecord::default()
            },
            RecordGroupRecord {
                id: b"exact".to_vec(),
                sequence: b"AACCGGTT".to_vec(),
                ..RecordGroupRecord::default()
            },
        ];
        let mut encoded = Cursor::new(Vec::new());
        for record in records {
            writer
                .push(&mut encoded, record)
                .expect("write FASTA record");
        }
        let section_offset = writer.finish(&mut encoded).expect("finish store");
        let mut input = CountingCursor::new(encoded.into_inner());
        let mut store =
            RecordGroupStore::from_reader(&mut input, section_offset)
                .expect("open FASTA streaming store");
        let touched_chunks = {
            let core = store
                .load_group_core(&mut input, 0)
                .expect("preload FASTA group core");
            assert!(core.sequence_chunks.len() > 2);
            let start = core.records[1].sequence_start;
            let end = core.records[3]
                .sequence_start
                .saturating_add(core.records[3].sequence_len);
            core.sequence_chunks
                .iter()
                .filter(|chunk| {
                    chunk.uncompressed_start < end
                        && chunk
                            .uncompressed_start
                            .saturating_add(chunk.uncompressed_len)
                            > start
                })
                .count()
        };

        input.reset_counts();
        let mut wrapped = Vec::new();
        store
            .write_fasta_range(&mut input, &mut wrapped, 1, 4, LINE_LEN)
            .expect("stream wrapped FASTA range");
        let mut expected = b">long details\n".to_vec();
        for line in long_sequence.chunks(LINE_LEN) {
            expected.extend_from_slice(line);
            expected.push(b'\n');
        }
        expected.extend_from_slice(b">empty\n\n>exact\nAACCGGTT\n");
        assert_eq!(wrapped, expected);
        assert_eq!(input.read_calls, touched_chunks);
        assert_eq!(input.seek_calls, 1);

        input.reset_counts();
        let mut unwrapped = Vec::new();
        store
            .write_fasta_range(&mut input, &mut unwrapped, 1, 4, usize::MAX)
            .expect("stream unwrapped FASTA range");
        let mut expected = b">long details\n".to_vec();
        expected.extend_from_slice(&long_sequence);
        expected.extend_from_slice(b"\n>empty\n\n>exact\nAACCGGTT\n");
        assert_eq!(unwrapped, expected);
        assert_eq!(input.read_calls, touched_chunks);
        assert_eq!(input.seek_calls, 1);
    }

    #[test]
    fn fasta_fragments_preserve_global_line_breaks_and_header()
    {
        let mut profile = RecordGroupCompressionProfile::fast_random();
        profile.group_target_bytes = usize::MAX;
        profile.sequence_chunk_bytes = 257;
        let mut writer = RecordGroupWriter::with_profile(
            profile,
            CompressionTransform::Pack2BitMasked,
        );
        let mut input = Cursor::new(Vec::new());
        let sequence = b"NacgT".repeat(192);
        for (id, bases) in [
            (b"skip".as_slice(), b"A".as_slice()),
            (b"fragment", sequence.as_slice()),
            (b"empty", b""),
        ] {
            writer
                .push(
                    &mut input,
                    RecordGroupRecord {
                        id: id.to_vec(),
                        header: Some(b"description".to_vec()),
                        sequence: bases.to_vec(),
                        ..RecordGroupRecord::default()
                    },
                )
                .unwrap();
        }
        let section = writer.finish(&mut input).unwrap();
        let mut store =
            RecordGroupStore::from_reader(&mut input, section).unwrap();
        for width in [1, 37, 80, usize::MAX] {
            let mut expected = b">fragment description\n".to_vec();
            for line in sequence.chunks(width) {
                expected.extend_from_slice(line);
                expected.push(b'\n');
            }
            expected.extend_from_slice(b">empty description\n\n");
            let mut output = Vec::new();
            let boundaries = [0, 1, 80, 80, 255, 259, 800, 959, 960];
            for pair in boundaries.windows(2) {
                store
                    .write_fasta_record_fragment(
                        &mut input,
                        &mut output,
                        1,
                        pair[0]..pair[1],
                        width,
                    )
                    .unwrap();
            }
            store
                .write_fasta_record_fragment(
                    &mut input,
                    &mut output,
                    2,
                    0..0,
                    width,
                )
                .unwrap();
            assert_eq!(output, expected);
        }
        for (ordinal, bases, width) in
            [(1, 0..961, 80), (3, 0..1, 80), (1, 0..1, 0)]
        {
            let mut output = Vec::new();
            let error = store
                .write_fasta_record_fragment(
                    &mut input,
                    &mut output,
                    ordinal,
                    bases,
                    width,
                )
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(output.is_empty());
        }
    }

    #[test]
    fn chunk_table_offsets_span_multiple_reads()
    {
        let count = 513;
        let mut bytes = vec![0; 13];
        for _ in 0..count {
            bytes.extend_from_slice(&17u32.to_le_bytes());
            bytes.extend_from_slice(&5u32.to_le_bytes());
        }
        let mut short = Cursor::new(&bytes[..bytes.len() - 1]);
        short.set_position(13);
        assert_eq!(
            read_chunk_table(&mut short, count).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        let mut input = CountingCursor::new(bytes);
        input.inner.set_position(13);
        let table = read_chunk_table(&mut input, count).unwrap();
        let payload_start = 13 + (count * 8) as u64;
        assert_eq!(input.inner.position(), payload_start);
        assert!(input.read_calls < count);
        for (i, chunk) in table.iter().enumerate() {
            assert_eq!(chunk.uncompressed_start, i as u32 * 17);
            assert_eq!(chunk.payload_offset, payload_start + i as u64 * 5);
        }
    }

    #[test]
    fn fasta_stream_rejects_zero_line_length_before_writing()
    {
        let mut writer = RecordGroupWriter::new(CompressionTransform::None)
            .with_hash_index(false);
        let mut encoded = Cursor::new(Vec::new());
        writer
            .push(
                &mut encoded,
                RecordGroupRecord {
                    id: b"record".to_vec(),
                    sequence: b"ACGT".to_vec(),
                    ..RecordGroupRecord::default()
                },
            )
            .expect("write FASTA record");
        let section_offset = writer.finish(&mut encoded).expect("finish store");
        encoded.set_position(0);
        let mut store =
            RecordGroupStore::from_reader(&mut encoded, section_offset)
                .expect("open FASTA store");
        let mut output = Vec::new();
        let error = store
            .write_fasta_range(&mut encoded, &mut output, 0, 1, 0)
            .expect_err("zero line length must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(output.is_empty());
    }

    #[test]
    fn fasta_stream_supports_raw_and_zstd_sequence_frames()
    {
        let cases = [
            (
                CompressionConfig::new()
                    .with_compression_type(CompressionType::NONE),
                CompressionTransform::None,
            ),
            (
                CompressionConfig::new()
                    .with_compression_type(CompressionType::ZSTD)
                    .with_compression_level(1),
                CompressionTransform::Pack2BitMasked,
            ),
        ];
        let sequence = b"ACGTUNRY-acgtACGTUNRY-acgtACG";
        for (sequence_codec, transform) in cases {
            let mut profile = RecordGroupCompressionProfile::fast_random();
            profile.group_target_bytes = usize::MAX;
            profile.sequence_chunk_bytes = 7;
            profile.sequences = sequence_codec;
            let mut writer =
                RecordGroupWriter::with_profile(profile, transform)
                    .with_hash_index(false);
            let mut encoded = Cursor::new(Vec::new());
            writer
                .push(
                    &mut encoded,
                    RecordGroupRecord {
                        id: b"codec".to_vec(),
                        sequence: sequence.to_vec(),
                        ..RecordGroupRecord::default()
                    },
                )
                .expect("write codec fixture");
            let section_offset =
                writer.finish(&mut encoded).expect("finish codec fixture");
            encoded.set_position(0);
            let mut store =
                RecordGroupStore::from_reader(&mut encoded, section_offset)
                    .expect("open codec fixture");
            let mut fasta = Vec::new();
            store
                .write_fasta_range(&mut encoded, &mut fasta, 0, 1, usize::MAX)
                .expect("stream codec fixture");
            let mut expected = b">codec\n".to_vec();
            expected.extend_from_slice(sequence);
            expected.push(b'\n');
            assert_eq!(fasta, expected);
        }
    }
}

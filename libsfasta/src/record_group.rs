use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    mem::{ManuallyDrop, MaybeUninit, size_of},
    ops::Deref,
    sync::Arc,
};

use xxhash_rust::xxh3::xxh3_64;

use crate::{
    datatypes::{
        Sequence,
        compression_profile::RecordGroupCompressionProfile,
    },
    libcompression::{
        CompressionConfig, CompressionTransform, CompressionType,
        read_compression_config,
    },
};

mod accounting_summary;
mod hash_deltas;
mod fixed_windows;
mod lane;
pub(crate) mod order2;
mod ordinal_lengths;
mod projection;
mod section_reader;
mod writer;

use projection::decode_full_group_record;
pub use writer::RecordGroupWriter;
#[cfg(test)]
use crate::datatypes::RecordGroupRandomAccessLayout;
#[cfg(test)]
use writer::{
    choose_sequence_chunk_target, compress_adaptive_record_aligned_chunks,
    compress_quality_chunks, compress_record_aligned_chunks, compress_sequence_chunks,
};
pub(crate) use writer::{EncodedRecordGroup, PreparedRecordGroup, RecordGroupEncoder};

use accounting_summary::RECORD_GROUP_ACCOUNTING_SUMMARY_BYTES;
#[cfg(test)]
use lane::{read_lane_range_cached_into, write_uninit_bytes};
use lane::{ChunkDecoder, read_lane_range_cached};
pub(crate) use order2::MAX_MODEL_BYTES as MAX_ORDER2_MODEL_BYTES;
pub(crate) use ordinal_lengths::EligibleOrdinalLengthRanks;
use ordinal_lengths::{
    ORDINAL_LENGTH_FOOTER_BYTES, OrdinalLengthDirectory, OrdinalLengthIndex,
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
const SMALL_TABLE_READ_BUFFER_BYTES: usize = 128;
const TABLE_READ_BUFFER_BYTES: usize = 8 * 1024;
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

    fn row_bytes(self) -> u64
    {
        match self {
            Self::LegacyFp32 => LEGACY_HASH_ENTRY_ROW_BYTES,
            Self::Fp16 => HASH_ENTRY_ROW_BYTES,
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

fn hash_build_bucket(record: &HashBuildRecord, bucket_mask: usize) -> usize
{
    let low32 = u32::from_le_bytes(record[..4].try_into().unwrap());
    low32 as usize & bucket_mask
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

impl HashBucket
{
    fn decode(row: &[u8]) -> Self
    {
        Self {
            start: u32::from_le_bytes(row[..4].try_into().unwrap()),
            count: u32::from_le_bytes(row[4..8].try_into().unwrap()),
        }
    }
}

#[derive(Debug, Clone)]
struct HashEntry
{
    fingerprint: u32,
    ordinal: u32,
}

impl HashEntry
{
    fn decode(row: &[u8], policy: HashFingerprintPolicy) -> Self
    {
        let ordinal_offset = row.len() - 4;
        let fingerprint = match policy {
            HashFingerprintPolicy::LegacyFp32 => {
                u32::from_le_bytes(row[..4].try_into().unwrap())
            }
            HashFingerprintPolicy::Fp16 => {
                u32::from(u16::from_le_bytes(row[..2].try_into().unwrap()))
            }
        };
        let ordinal = u32::from_le_bytes(
            row[ordinal_offset..].try_into().unwrap(),
        );
        Self { fingerprint, ordinal }
    }
}

fn read_table_rows<T>(
    input: &mut impl Read,
    count: usize,
    width: usize,
    mut decode: impl FnMut(&[u8]) -> io::Result<T>,
) -> io::Result<Vec<T>>
{
    let mut rows = Vec::new();
    rows.try_reserve_exact(count).map_err(io::Error::other)?;
    if count == 0 {
        return Ok(rows);
    }

    let mut small_scratch;
    let mut large_scratch;
    let scratch = if count <= SMALL_TABLE_READ_BUFFER_BYTES / width {
        small_scratch = [0; SMALL_TABLE_READ_BUFFER_BYTES];
        &mut small_scratch[..]
    } else {
        large_scratch = [0; TABLE_READ_BUFFER_BYTES];
        &mut large_scratch[..]
    };
    while rows.len() < count {
        let batch = (count - rows.len()).min(scratch.len() / width);
        let bytes = &mut scratch[..batch * width];
        input.read_exact(bytes)?;
        for row in bytes.chunks_exact(width) {
            rows.push(decode(row)?);
        }
    }
    Ok(rows)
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
    ordinal_lengths: Option<Arc<OrdinalLengthDirectory>>,
    persisted_accounting: Option<RecordGroupSizeAccounting>,
}

fn invalid_accounting(message: &str) -> io::Error
{
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl RecordGroupStatic
{
    fn validate_persisted_accounting(&self) -> io::Result<()>
    {
        let Some(stored) = self.persisted_accounting else {
            return Ok(());
        };
        let expected = self.directory_accounting()?;
        validate_directory_accounting(&stored, &expected)?;
        self.validate_group_accounting(&stored)?;
        expect_bytes("total", stored.accounted_bytes, self.total_bytes)?;
        expect_bytes("residual", stored.residual_bytes, 0)
    }

    fn validate_group_accounting(
        &self,
        stored: &RecordGroupSizeAccounting,
    ) -> io::Result<()>
    {
        let group_header_bytes = (self.groups.len() as u64)
            .checked_mul(GROUP_HEADER_BYTES)
            .ok_or_else(|| {
                invalid_accounting("record-group header accounting overflow")
            })?;
        let mut payload_bytes = 0u64;
        let mut chunk_count = 0u64;
        for group in &self.groups {
            payload_bytes =
                payload_bytes.checked_add(group.payload_len).ok_or_else(
                    || invalid_accounting("record-group payload accounting overflow"),
                )?;
            chunk_count = chunk_count
                .checked_add(u64::from(group.sequence_chunk_count))
                .ok_or_else(|| {
                    invalid_accounting("sequence chunk-table accounting overflow")
                })?;
        }
        let chunk_bytes =
            chunk_count.checked_mul(CHUNK_TABLE_ROW_BYTES).ok_or_else(
                || invalid_accounting("sequence chunk-table accounting overflow"),
            )?;

        expect_bytes(
            "group headers",
            stored.group_header_bytes,
            group_header_bytes,
        )?;
        expect_bytes(
            "group payload",
            stored.group_payload_bytes()?,
            payload_bytes,
        )?;
        expect_bytes(
            "sequence chunk tables",
            stored.sequence_chunk_metadata_bytes,
            chunk_bytes,
        )
    }

    fn directory_accounting(
        &self,
    ) -> io::Result<RecordGroupSizeAccounting>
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
        if let Some(index) = &self.ordinal_lengths {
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

        Ok(accounting)
    }
}

fn expect_bytes(description: &str, stored: u64, expected: u64)
-> io::Result<()>
{
    if stored != expected {
        return Err(invalid_accounting(&format!(
            "record-group accounting {description} mismatch: stored {stored}, expected {expected}"
        )));
    }
    Ok(())
}

fn validate_directory_accounting(
    stored: &RecordGroupSizeAccounting,
    expected: &RecordGroupSizeAccounting,
) -> io::Result<()>
{
    for (description, stored, expected) in [
        (
            "section header",
            stored.section_header_bytes,
            expected.section_header_bytes,
        ),
        (
            "dictionary",
            stored.dictionary_bytes,
            expected.dictionary_bytes,
        ),
        (
            "group table",
            stored.group_table_bytes,
            expected.group_table_bytes,
        ),
        (
            "hash header",
            stored.hash_header_bytes,
            expected.hash_header_bytes,
        ),
        (
            "hash buckets",
            stored.hash_bucket_bytes,
            expected.hash_bucket_bytes,
        ),
        (
            "hash entries",
            stored.hash_entry_bytes,
            expected.hash_entry_bytes,
        ),
        (
            "summary footer",
            stored.accounting_footer_bytes,
            expected.accounting_footer_bytes,
        ),
    ] {
        expect_bytes(description, stored, expected)?;
    }
    validate_length_accounting(stored, expected)
}

fn validate_length_accounting(
    stored: &RecordGroupSizeAccounting,
    expected: &RecordGroupSizeAccounting,
) -> io::Result<()>
{
    for (description, stored, expected) in [
        (
            "ordinal-length payload",
            stored.length_index_payload_bytes,
            expected.length_index_payload_bytes,
        ),
        (
            "ordinal-length directory",
            stored.length_index_directory_bytes,
            expected.length_index_directory_bytes,
        ),
        (
            "ordinal-length footer",
            stored.length_index_footer_bytes,
            expected.length_index_footer_bytes,
        ),
        (
            "ordinal-length logical bytes",
            stored.length_index_logical_bytes,
            expected.length_index_logical_bytes,
        ),
        (
            "ordinal-length fixed pages",
            stored.length_index_fixed_pages,
            expected.length_index_fixed_pages,
        ),
        (
            "ordinal-length packed pages",
            stored.length_index_packed_pages,
            expected.length_index_packed_pages,
        ),
    ] {
        expect_bytes(description, stored, expected)?;
    }
    Ok(())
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

struct GroupPayloadHeader {
    payload_end: u64,
    ids_len: u64,
    headers_len: u64,
    sequences_len: u64,
    qualities_len: u64,
    metadata_len: u64,
    sequence_chunk_count: usize,
    quality_chunk_count: usize,
}

impl GroupPayloadHeader {
    fn read(
        input: &mut (impl Read + Seek),
        group: &GroupMeta,
    ) -> io::Result<Self> {
        input.seek(SeekFrom::Start(group.payload_offset))?;
        Self::read_at_current(input, group)
    }

    fn read_at_current(input: &mut impl Read, group: &GroupMeta) -> io::Result<Self> {
        let payload_end = group
            .payload_offset
            .checked_add(group.payload_len)
            .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group payload range overflow",
            )
        })?;
        if group.payload_len < GROUP_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group header exceeds its payload",
            ));
        }


        let mut bytes = [0; GROUP_HEADER_BYTES as usize];
        input.read_exact(&mut bytes)?;
        if &bytes[..4] != GROUP_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid record-group payload magic",
            ));
        }
        let word = |start| {
            u32::from_le_bytes(bytes[start..start + 4].try_into().unwrap())
        };
        let length = |start| {
            u64::from_le_bytes(bytes[start..start + 8].try_into().unwrap())
        };
        let record_count = word(4);
        let ids_len = length(8);
        let headers_len = length(16);
        let sequences_len = length(24);
        let qualities_len = length(32);
        let metadata_len = length(40);
        let sequence_metadata_len = length(48);
        let sequence_chunk_count = word(56);
        let quality_chunk_count = word(60);
        if record_count != group.record_count
            || sequences_len != u64::from(group.sequences_len)
            || sequence_metadata_len != u64::from(group.sequence_metadata_len)
            || sequence_chunk_count != group.sequence_chunk_count
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record-group header does not match its table row",
            ));
        }
        Ok(Self {
            payload_end,
            ids_len,
            headers_len,
            sequences_len,
            qualities_len,
            metadata_len,
            sequence_chunk_count: sequence_chunk_count as usize,
            quality_chunk_count: quality_chunk_count as usize,
        })
    }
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

fn account_group_payload(
    input: &mut (impl Read + Seek),
    group: &GroupMeta,
) -> io::Result<RecordGroupSizeAccounting> {
    let header = GroupPayloadHeader::read(input, group)?;
    let end = header.payload_end;
    let ids = account_compressed_lane(input, end, "ID")?;
    let headers = account_compressed_lane(input, end, "header")?;
    let metadata = account_compressed_lane(input, end, "metadata")?;
    let sequence_metadata =
        account_compressed_lane(input, end, "sequence metadata")?;
    if sequence_metadata.payload_offset != group.sequence_metadata_offset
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
        header.sequence_chunk_count,
        end,
        "sequence",
    )?;
    if sequences.uncompressed_bytes != header.sequences_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record-group sequence chunks do not cover their lane",
        ));
    }
    let qualities = account_chunked_lane(
        input,
        header.quality_chunk_count,
        end,
        "quality",
    )?;
    if qualities.uncompressed_bytes != header.qualities_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record-group quality chunks do not cover their lane",
        ));
    }
    if input.stream_position()? != end {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record-group payload length does not match its lanes",
        ));
    }
    let accounting = RecordGroupSizeAccounting {
        group_header_bytes: GROUP_HEADER_BYTES,
        ids_bytes: ids.total_bytes,
        headers_bytes: headers.total_bytes,
        record_metadata_bytes: metadata.total_bytes,
        sequence_metadata_bytes: sequence_metadata.total_bytes,
        sequence_chunk_metadata_bytes: sequences.metadata_bytes,
        sequence_payload_bytes: sequences.payload_bytes,
        quality_chunk_metadata_bytes: qualities.metadata_bytes,
        quality_payload_bytes: qualities.payload_bytes,
        ..RecordGroupSizeAccounting::default()
    };
    if accounting.group_payload_bytes()? != group.payload_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record-group payload accounting does not reconcile",
        ));
    }
    Ok(accounting)
}

#[derive(Debug, Clone, Copy)]
pub struct RecordGroupQueryHit
{
    pub query_index: usize,
    pub group_index: usize,
    pub ordinal: u32,
}

pub(crate) struct IdWindowHit<'a>
{
    pub(crate) group_index: usize,
    pub(crate) ordinal: u32,
    pub(crate) output_index: usize,
    pub(crate) id: &'a str,
    pub(crate) start: u32,
    pub(crate) end: u32,
}

impl IdSequenceGroupCore
{
    fn read_id_window(
        &self,
        input: &mut (impl Read + Seek),
        codec: &CompressionConfig,
        first_ordinal: u32,
        hit: &IdWindowHit<'_>,
        cache: &mut DecodedLaneCache,
        scratch: &mut Vec<u8>,
    ) -> io::Result<Option<Vec<u8>>>
    {
        let local = (hit.ordinal - first_ordinal) as usize;
        let meta = self.records[local];
        if slice(&self.ids, meta.id_start, meta.id_len) != hit.id.as_bytes() {
            return Ok(None);
        }
        let start = hit.start.min(meta.sequence_len);
        let end = hit.end.min(meta.sequence_len).max(start);
        read_lane_range_cached(
            input, codec, &self.sequence_chunks,
            meta.sequence_start.saturating_add(start),
            end - start, cache, scratch,
        ).map(Some)
    }
}

impl RecordGroupStore
{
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
        let mut accounting = self.shared.directory_accounting()?;
        for group in &self.groups {
            accounting.add_group(&account_group_payload(input, group)?)?;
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
        let mut row = [0; HASH_BUCKET_ROW_BYTES as usize];
        input.read_exact(&mut row)?;
        let bucket = HashBucket::decode(&row);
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
                let entry = HashEntry::decode(bytes, self.hash_fingerprint_policy);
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
        projection::read(
            self,
            input,
            ordinal,
            projection::Fields {
                id: include_id,
                header: include_header,
                sequence: include_sequence,
                scores: include_scores,
            },
        )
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
        fixed_windows::read(self, input, requests, window_len, padding)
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
        for (output_index, ordinals) in candidates.into_iter().enumerate() {
            let (id, start, end) = requests[output_index];
            for ordinal in ordinals {
                hits.push(IdWindowHit {
                    group_index: self.group_index_for_ordinal(ordinal)?,
                    ordinal,
                    output_index,
                    id,
                    start,
                    end,
                });
            }
        }
        self.read_id_window_hits(input, hits, requests.len(), true)
    }

    pub(crate) fn read_id_window_hits(
        &mut self,
        input: &mut (impl Read + Seek),
        mut hits: Vec<IdWindowHit<'_>>,
        output_len: usize,
        reuse_cache: bool,
    ) -> io::Result<Vec<Option<Vec<u8>>>>
    {
        hits.sort_unstable_by_key(|hit| {
            (hit.group_index, hit.ordinal, hit.start, hit.end, hit.output_index)
        });
        self.advise_id_groups(hits.iter().map(|hit| hit.group_index), true);
        let codec = self.codecs.sequences.clone();
        let mut cache = std::mem::take(&mut self.decoded_sequence_chunks);
        let mut scratch = std::mem::take(&mut self.compressed_scratch);
        let result = (|| {
            let mut output = vec![None; output_len];
            for hits in hits.chunk_by(|left, right| left.group_index == right.group_index) {
                let group_index = hits[0].group_index;
                let first_ordinal = self.groups[group_index].first_ordinal;
                let core = self.load_group_id_sequence_core(input, group_index)?;
                cache.prepare(group_index, core.sequence_chunks.len());
                for hit in hits {
                    if output[hit.output_index].is_none() {
                        output[hit.output_index] = core.read_id_window(
                            input, &codec, first_ordinal, hit, &mut cache, &mut scratch,
                        )?;
                    }
                }
                if !reuse_cache {
                    cache = DecodedLaneCache::default();
                }
            }
            Ok(output)
        })();
        self.decoded_sequence_chunks = cache;
        self.compressed_scratch = scratch;
        result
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
        for group_idx in self.export_group_indices(start, end) {
            let group = &self.groups[group_idx];
            let first = group.first_ordinal as usize;
            let group_end = first + group.record_count as usize;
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
        for group_idx in self.export_group_indices(start, end) {
            let group = &self.groups[group_idx];
            let first = group.first_ordinal as usize;
            let group_end = first + group.record_count as usize;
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

    fn export_group_indices(
        &self,
        start: usize,
        end: usize,
    ) -> std::ops::Range<usize>
    {
        if start >= end {
            return 0..0;
        }
        let first = self.groups.partition_point(|group| {
            group.first_ordinal as usize + group.record_count as usize
                <= start
        });
        let count = self.groups[first..]
            .partition_point(|group| (group.first_ordinal as usize) < end);
        first..first + count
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
        let header = GroupPayloadHeader::read(input, meta)?;
        let record_count = meta.record_count as usize;
        let ids_len = lane_len(header.ids_len, "ID lane length")?;
        let headers_len = lane_len(header.headers_len, "header lane length")?;
        let sequences_len =
            lane_len(header.sequences_len, "sequence lane length")?;
        let qualities_len =
            lane_len(header.qualities_len, "quality lane length")?;
        let metadata_len =
            lane_len(header.metadata_len, "metadata lane length")?;
        let ids = read_compressed_lane(input, &self.codecs.ids, ids_len)?;
        let headers =
            read_compressed_lane(input, &self.codecs.headers, headers_len)?;
        let metadata =
            read_compressed_lane(input, &self.codecs.metadata, metadata_len)?;
        skip_compressed_lane(input)?;
        let sequence_chunks = read_chunk_table(input, header.sequence_chunk_count, header.payload_end)?;
        let payload_end = header.payload_end;
        let sequence_payload_start = input.stream_position()?;
        let sequence_payload_end = validate_chunk_layout(
            &sequence_chunks,
            sequences_len,
            sequence_payload_start,
            payload_end,
        )?;
        input.seek(SeekFrom::Start(sequence_payload_end))?;
        let quality_chunks = read_chunk_table(input, header.quality_chunk_count, header.payload_end)?;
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
        let payload_end = meta
            .payload_offset
            .checked_add(meta.payload_len)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record-group payload range overflow",
                )
            })?;
        let sequence_chunks =
            read_chunk_table(input, meta.sequence_chunk_count as usize, payload_end)?;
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
        let header = GroupPayloadHeader::read(input, meta)?;
        let record_count = meta.record_count as usize;
        let ids_len = lane_len(header.ids_len, "ID lane length")?;
        let headers_len = lane_len(header.headers_len, "header lane length")?;
        let sequences_len =
            lane_len(header.sequences_len, "sequence lane length")?;
        let qualities_len =
            lane_len(header.qualities_len, "quality lane length")?;
        let metadata_len =
            lane_len(header.metadata_len, "metadata lane length")?;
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

        let sequence_chunks = read_chunk_table(input, header.sequence_chunk_count, header.payload_end)?;
        let payload_end = header.payload_end;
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

        let quality_chunks = read_chunk_table(input, header.quality_chunk_count, header.payload_end)?;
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

fn read_id_sequence_core<R: Read + Seek>(
    input: &mut R,
    origin: u64,
    group_index: usize,
    meta: &GroupMeta,
    codecs: &RecordGroupCodecs,
) -> io::Result<IdSequenceGroupCore>
{
    let header = GroupPayloadHeader::read_at_current(input, meta)?;
    let record_count = meta.record_count as usize;
    let ids_len = lane_len(header.ids_len, "ID lane length")?;
    let headers_len = lane_len(header.headers_len, "header lane length")?;
    let sequences_len = lane_len(header.sequences_len, "sequence lane length")?;
    let qualities_len = lane_len(header.qualities_len, "quality lane length")?;
    let metadata_len = lane_len(header.metadata_len, "metadata lane length")?;
    let sequence_chunk_count = header.sequence_chunk_count;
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
        read_chunk_rows(input, sequence_chunk_count, payload_start, header.payload_end)?;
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

fn read_chunk_table(
    input: &mut (impl Read + Seek),
    count: usize,
    payload_limit: u64,
) -> io::Result<Vec<ChunkMeta>>
{
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidData, message);
    let table_start = input.stream_position()?;
    let payload_offset = u64::try_from(count)
        .ok()
        .and_then(|count| count.checked_mul(CHUNK_TABLE_ROW_BYTES))
        .and_then(|table_bytes| table_start.checked_add(table_bytes))
        .filter(|&end| end <= payload_limit)
        .ok_or_else(|| invalid("record-group chunk table exceeds its group"))?;
    read_chunk_rows(input, count, payload_offset, payload_limit)
}

fn read_chunk_rows(input: &mut impl Read, count: usize, mut payload_offset: u64, payload_limit: u64) -> io::Result<Vec<ChunkMeta>>
{
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidData, message);
    let mut uncompressed_start = 0u64;
    read_table_rows(input, count, CHUNK_TABLE_ROW_BYTES as usize, |row| {
        let uncompressed_len = u32::from_le_bytes(row[..4].try_into().unwrap());
        let compressed_len = u32::from_le_bytes(row[4..].try_into().unwrap());
        let chunk = ChunkMeta {
            uncompressed_start: u32::try_from(uncompressed_start)
                .map_err(|_| invalid("record-group chunk coordinate exceeds u32"))?,
            uncompressed_len,
            payload_offset,
            compressed_len,
        };
        uncompressed_start += u64::from(uncompressed_len);
        payload_offset = payload_offset
            .checked_add(u64::from(compressed_len))
            .filter(|&end| end <= payload_limit)
            .ok_or_else(|| invalid("record-group chunk payload exceeds its group"))?;
        Ok(chunk)
    })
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

#[allow(clippy::too_many_arguments)]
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
    lane_len(read_u64(input)?, description)
}

fn lane_len(value: u64, description: &str) -> io::Result<usize>
{
    usize::try_from(value).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("record-group {description} exceeds platform limits"),
        )
    })
}

#[cfg(test)]
mod tests;

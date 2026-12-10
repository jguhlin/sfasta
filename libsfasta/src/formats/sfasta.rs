//! Structs to open and work with SFASTA file format
//!
//! This module contains the main methods of reading SFASTA files,
//! including iterators to iterate over contained sequences.

use std::{
    cmp::Reverse,
    collections::HashMap,
    io::{self, BufRead, Read, Seek, SeekFrom, Write},
    sync::{Arc, Mutex, RwLock},
};

use crate::{
    datatypes::CompressionProfile,
    index::paged_array::PagedArray,
    io::{MmapReader, PreadReader},
    libcompression::CompressionConfig,
    record_group::{
        CompactOrdinalLengths, FixedWindowBatch, RecordGroupQueryHit,
        RecordGroupStore,
    },
};
use rand::prelude::*;
use rand_chacha::ChaCha20Rng;

use crate::datatypes::*;

type OrdinalSliceResult =
    Result<Vec<(OrdinalSequenceSliceRequest, Option<Vec<u8>>)>, String>;
type IndexedBytesResult = Result<Vec<(usize, Option<Vec<u8>>)>, String>;
type IndexedSequenceResult = Result<Vec<(usize, Option<Sequence>)>, String>;
type IndexedCandidateBytesResult =
    Result<Vec<(usize, u32, Option<Vec<u8>>)>, String>;
type IndexedCandidateSequenceResult =
    Result<Vec<(usize, u32, Option<Sequence>)>, String>;

#[cfg(unix)]
fn advise_file(
    file: &std::fs::File,
    advice: nix::fcntl::PosixFadviseAdvice,
    filename: &str,
)
{
    if let Err(reason) = nix::fcntl::posix_fadvise(file, 0, 0, advice) {
        // Advice is an optional optimization. Some otherwise usable network
        // and userspace filesystems reject it, so never turn that into a data
        // access failure.
        log::debug!(
            "Unable to apply file-access advice to {filename}; continuing without it: {reason}"
        );
    }
}

#[derive(Debug, Clone)]
struct RecordGroupCandidateQuery
{
    output_index: usize,
    id: String,
    ordinal: u32,
}

#[derive(Debug, Clone)]
struct RecordGroupSliceCandidateQuery
{
    output_index: usize,
    id: String,
    ordinal: u32,
    start: u32,
    end: u32,
}

struct RecordGroupChunkPlan
{
    store: RecordGroupStore,
    chunks: Vec<Vec<RecordGroupCandidateQuery>>,
}

#[derive(Debug, Clone)]
enum IdIndexStorage
{
    Pending(Vec<(Vec<u8>, u32)>),
    OnDisk
    {
        root_page: u64,
        entries: usize,
        pages: Vec<IdIndexPageIndex>,
        page_ids_contiguous: bool,
    },
}

#[derive(Debug, Clone)]
struct IdIndexPageIndex
{
    page_id: u64,
    is_leaf: bool,
    front_coded_leaf: bool,
    tree_compression: Option<CompressionConfig>,
    byte_offset: u64,
    byte_len: usize,
}

/// Byte-range information for a top-level section in an `.sfasta`
/// file.
#[derive(Debug, Clone)]
pub struct SfastaSectionStats
{
    pub name: &'static str,
    pub offset: u64,
    pub len: u64,
}

/// Size/accounting details for a block-backed store.
#[derive(Debug, Clone)]
pub struct BlockStoreStats
{
    pub total_bytes: u64,
    pub header_bytes: u64,
    pub block_data_bytes: u64,
    pub block_index_bytes: u64,
    pub record_index_bytes: u64,
    pub trailing_bytes: u64,
    pub block_count: usize,
    pub block_size: u32,
    pub compression: CompressionConfig,
}

/// Size/accounting details for the `SeqLocsStore`.
#[derive(Debug, Clone)]
pub struct SeqLocStoreStats
{
    pub total_bytes: u64,
    pub length_prefix_bytes: u64,
    pub compression_metadata_bytes: u64,
    pub fixed_layout_table_bytes: u64,
    pub payload_bytes: u64,
    pub index_bytes: u64,
    pub entries: usize,
    pub page_count: usize,
    pub page_target_records: usize,
    pub restart_interval: usize,
    pub compression: CompressionConfig,
    pub fixed_layouts: FixedLayoutStats,
}

/// Size/accounting details for the on-disk ID index.
#[derive(Debug, Clone)]
pub struct IdIndexStats
{
    pub total_bytes: u64,
    pub page_bytes: u64,
    pub metadata_bytes: u64,
    pub page_count: usize,
    pub entries: usize,
}

/// Size/accounting details for the ordinal-addressed ID store.
#[derive(Debug, Clone)]
pub struct OrdinalIdStoreStats
{
    pub total_bytes: u64,
    pub page_count: usize,
    pub entries: usize,
    pub page_target_records: usize,
    pub restart_interval: usize,
}

/// Size/accounting details for the record-group section.
#[derive(Debug, Clone)]
pub struct RecordGroupStoreStats
{
    pub total_bytes: u64,
    pub accounted_bytes: u64,
    pub residual_bytes: u64,
    /// Fixed section-header bytes, excluding embedded codec
    /// dictionaries.
    pub section_header_bytes: u64,
    pub dictionary_bytes: u64,
    /// Aggregate group payload bytes; the lane fields below partition
    /// this.
    pub group_payload_bytes: u64,
    pub group_header_bytes: u64,
    /// Compressed ID lane bytes, including per-group length prefixes.
    pub ids_bytes: u64,
    /// Compressed header lane bytes, including per-group length
    /// prefixes.
    pub headers_bytes: u64,
    /// Compressed full-record metadata, including per-group length
    /// prefixes.
    pub record_metadata_bytes: u64,
    /// Compressed sequence-only metadata, including length prefixes.
    pub sequence_metadata_bytes: u64,
    pub sequence_chunk_metadata_bytes: u64,
    pub sequence_payload_bytes: u64,
    pub quality_chunk_metadata_bytes: u64,
    pub quality_payload_bytes: u64,
    /// Total bytes occupied by the optional ordinal-length sidecar.
    pub ordinal_length_index_bytes: u64,
    pub ordinal_length_payload_bytes: u64,
    pub ordinal_length_directory_bytes: u64,
    pub ordinal_length_footer_bytes: u64,
    /// Uncompressed `u32` bytes represented by the sidecar.
    pub ordinal_length_logical_bytes: u64,
    pub ordinal_length_fixed_pages: u64,
    pub ordinal_length_packed_pages: u64,
    pub group_table_bytes: u64,
    pub hash_header_bytes: u64,
    pub hash_bucket_bytes: u64,
    pub hash_entry_bytes: u64,
    pub accounting_footer_bytes: u64,
    pub entries: usize,
    pub groups: usize,
    pub hash_entries: usize,
    pub hash_buckets: usize,
}

/// A request for a sequence window addressed by sequence ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceSliceRequest<'a>
{
    pub id: &'a str,
    pub start: u32,
    pub end: u32,
}

/// A request for a sequence window addressed by ordinal position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrdinalSequenceSliceRequest
{
    pub ordinal: u32,
    pub start: u32,
    pub end: u32,
}

/// A grouped k-mer/window request for a single ordinal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrdinalKmerGroupRequest
{
    pub ordinal: u32,
    pub starts: Vec<u32>,
    pub k: u32,
}

/// An ordinal paired with its sequence length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrdinalLength
{
    pub ordinal: u32,
    pub len: u32,
}

/// Fixed-width sequence windows stored in sequence-lane physical
/// order.
///
/// Row `physical_row` occupies the corresponding fixed-stride range
/// in `bytes` and `valid`. `physical_to_input[physical_row]` is the
/// row in the caller's original request list, so callers can restore
/// input order with a single scatter operation. Physical order groups
/// nearby ordinals and starts to improve compressed-chunk reuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalFixedWindowBatch
{
    pub bytes: Vec<u8>,
    pub valid: Vec<bool>,
    pub physical_to_input: Vec<usize>,
    pub window_len: u32,
}

impl PhysicalFixedWindowBatch
{
    /// Number of physical output rows in the batch.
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

/// Fixed-width sequence windows encoded as canonical DNA5 tokens.
///
/// Each base occupies one byte: `A/a = 0`, `C/c = 1`, `G/g = 2`,
/// and `T/t = 3`. Every other byte, including `U/u`, `N/n`, IUPAC
/// ambiguity symbols, gaps, and non-letter bytes, maps to the unknown
/// token `4`. Reverse-complemented rows use `0 <-> 3`, `1 <-> 2`,
/// and leave `4` unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dna5WindowBatch
{
    pub tokens: Vec<u8>,
    pub valid: Vec<bool>,
    pub window_len: u32,
}

impl Dna5WindowBatch
{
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

/// Canonical DNA5 windows stored in sequence-lane physical order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalDna5WindowBatch
{
    pub tokens: Vec<u8>,
    pub valid: Vec<bool>,
    pub physical_to_input: Vec<usize>,
    pub window_len: u32,
}

impl PhysicalDna5WindowBatch
{
    /// Number of physical rows in the batch.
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

/// Fixed-width canonical DNA windows with compact semantic packing.
///
/// `packed_bases` stores four bases per byte in row-major, MSB-first
/// order (`A/a = 00`, `C/c = 01`, `G/g = 10`, `T/t = 11`).
/// `ambiguity` stores one MSB-first bit per base. A set bit means the
/// input was not case-insensitive A/C/G/T; this includes U, N, IUPAC
/// symbols, gaps, and other bytes. The corresponding two base bits
/// are zero and must be ignored. Rows never share a byte, and unused
/// tail bits in both buffers are zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedDnaWindowBatch
{
    pub packed_bases: Vec<u8>,
    pub ambiguity: Vec<u8>,
    pub valid: Vec<bool>,
    pub window_len: u32,
    pub packed_stride: u32,
    pub ambiguity_stride: u32,
}

impl PackedDnaWindowBatch
{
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

/// Compact semantic DNA windows stored in sequence-lane physical
/// order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalPackedDnaWindowBatch
{
    pub packed_bases: Vec<u8>,
    pub ambiguity: Vec<u8>,
    pub valid: Vec<bool>,
    pub physical_to_input: Vec<usize>,
    pub window_len: u32,
    pub packed_stride: u32,
    pub ambiguity_stride: u32,
}

impl PhysicalPackedDnaWindowBatch
{
    /// Number of physical rows in the batch.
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

/// Aggregate size/accounting information for an `.sfasta` file.
#[derive(Debug, Clone)]
pub struct SfastaFileStats
{
    pub file_bytes: u64,
    pub version: u64,
    pub compression_profile: CompressionProfileKind,
    pub header_bytes: u64,
    pub sequences: Option<BlockStoreStats>,
    pub ids: Option<OrdinalIdStoreStats>,
    pub headers: Option<BlockStoreStats>,
    pub scores: Option<BlockStoreStats>,
    pub masking: Option<BlockStoreStats>,
    pub seqlocs: Option<SeqLocStoreStats>,
    pub id_index: Option<IdIndexStats>,
    pub record_groups: Option<RecordGroupStoreStats>,
    pub accounted_bytes: u64,
    pub residual_bytes: u64,
}

const BPLUS_MAGIC_U32: u32 = 0x4250_4c43;
const SFASTA_FORMAT_VERSION: u64 = 1;
const SFASTA_METADATA_FORMAT_VERSION: u8 = 1;
const PARALLEL_ID_MIN_BATCH: usize = 64;
const PARALLEL_ID_CANDIDATE_AMPLIFICATION_LIMIT: usize = 8;
const PARALLEL_SLICE_SHARD_MIN_SPAN: u32 = 512 * 1024;

fn excessive_id_candidate_amplification<T>(
    chunks: &[Vec<T>],
    query_count: usize,
) -> bool
{
    chunks.iter().map(Vec::len).sum::<usize>()
        > query_count.saturating_mul(PARALLEL_ID_CANDIDATE_AMPLIFICATION_LIMIT)
}

fn clamp_window_to_sequence_len(
    sequence_len: usize,
    start: u32,
    end: u32,
) -> (u32, u32)
{
    let sequence_len = sequence_len.min(u32::MAX as usize) as u32;
    let start = start.min(sequence_len);
    let end = end.min(sequence_len).max(start);
    (start, end)
}

#[inline]
fn canonical_dna_base(byte: u8) -> Option<u8>
{
    match byte {
        b'A' | b'a' => Some(0),
        b'C' | b'c' => Some(1),
        b'G' | b'g' => Some(2),
        b'T' | b't' => Some(3),
        _ => None,
    }
}

#[inline]
fn dna5_token(byte: u8) -> u8
{
    canonical_dna_base(byte).unwrap_or(4)
}

#[inline]
fn complement_dna5(token: u8) -> u8
{
    if token < 4 { 3 - token } else { 4 }
}

fn validate_reverse_complement_flags(
    rows: usize,
    reverse_complement: Option<&[bool]>,
) -> Result<(), &'static str>
{
    if reverse_complement.is_some_and(|flags| flags.len() != rows) {
        return Err("Reverse-complement flags must match request count");
    }
    Ok(())
}

fn encode_dna5_rows(
    mut bytes: Vec<u8>,
    rows: usize,
    window_len: u32,
    reverse_complement: Option<&[bool]>,
) -> Vec<u8>
{
    let row_len = window_len as usize;
    debug_assert_eq!(bytes.len(), rows.saturating_mul(row_len));
    for row_index in 0..rows {
        let row_start = row_index * row_len;
        let row = &mut bytes[row_start..row_start + row_len];
        if !reverse_complement.is_some_and(|flags| flags[row_index]) {
            for byte in row {
                *byte = dna5_token(*byte);
            }
            continue;
        }
        row.reverse();
        for byte in row {
            *byte = complement_dna5(dna5_token(*byte));
        }
    }
    bytes
}

fn zeroed_batch_buffer(
    rows: usize,
    stride: usize,
) -> Result<Vec<u8>, &'static str>
{
    let len = rows
        .checked_mul(stride)
        .ok_or("Semantic DNA batch size overflow")?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(len)
        .map_err(|_| "Unable to allocate semantic DNA batch")?;
    output.resize(len, 0);
    Ok(output)
}

fn encode_packed_dna_rows(
    bytes: Vec<u8>,
    rows: usize,
    window_len: u32,
    reverse_complement: Option<&[bool]>,
) -> Result<(Vec<u8>, Vec<u8>, u32, u32), &'static str>
{
    let row_len = window_len as usize;
    debug_assert_eq!(bytes.len(), rows.saturating_mul(row_len));
    let tokens = encode_dna5_rows(bytes, rows, window_len, reverse_complement);
    let packed_stride = window_len.div_ceil(4);
    let ambiguity_stride = window_len.div_ceil(8);
    let mut packed_bases = zeroed_batch_buffer(rows, packed_stride as usize)?;
    let mut ambiguity = zeroed_batch_buffer(rows, ambiguity_stride as usize)?;

    for row_index in 0..rows {
        let source_start = row_index * row_len;
        let source = &tokens[source_start..source_start + row_len];
        let packed_start = row_index * packed_stride as usize;
        let ambiguity_start = row_index * ambiguity_stride as usize;
        for (block_index, block) in source.chunks(8).enumerate() {
            let mut ambiguity_byte = 0u8;
            for (lane, &token) in block.iter().enumerate() {
                if token < 4 {
                    packed_bases[packed_start + block_index * 2 + lane / 4] |=
                        token << (6 - (lane % 4) * 2);
                } else {
                    ambiguity_byte |= 1 << (7 - lane);
                }
            }
            ambiguity[ambiguity_start + block_index] = ambiguity_byte;
        }
    }

    Ok((packed_bases, ambiguity, packed_stride, ambiguity_stride))
}

pub(crate) fn write_u8_le<W>(out: &mut W, value: u8) -> io::Result<()>
where
    W: Write,
{
    out.write_all(&[value])
}

pub(crate) fn write_u32_le<W>(out: &mut W, value: u32) -> io::Result<()>
where
    W: Write,
{
    out.write_all(&value.to_le_bytes())
}

pub(crate) fn write_u64_le<W>(out: &mut W, value: u64) -> io::Result<()>
where
    W: Write,
{
    out.write_all(&value.to_le_bytes())
}

fn write_usize_as_u64<W>(out: &mut W, value: usize) -> io::Result<()>
where
    W: Write,
{
    let value = u64::try_from(value).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "value does not fit in fixed u64 field",
        )
    })?;
    write_u64_le(out, value)
}

fn read_u8_le<R>(input: &mut R) -> io::Result<u8>
where
    R: Read,
{
    let mut value = [0u8; 1];
    input.read_exact(&mut value)?;
    Ok(value[0])
}

fn read_u32_le<R>(input: &mut R) -> io::Result<u32>
where
    R: Read,
{
    let mut value = [0u8; 4];
    input.read_exact(&mut value)?;
    Ok(u32::from_le_bytes(value))
}

fn read_u64_le<R>(input: &mut R) -> io::Result<u64>
where
    R: Read,
{
    let mut value = [0u8; 8];
    input.read_exact(&mut value)?;
    Ok(u64::from_le_bytes(value))
}

pub(crate) fn write_profile_id<W>(
    out: &mut W,
    profile: CompressionProfileKind,
) -> io::Result<()>
where
    W: Write,
{
    write_u8_le(out, profile.to_u8())
}

fn write_u16_le<W: Write>(out: &mut W, value: u16) -> io::Result<()>
{
    out.write_all(&value.to_le_bytes())
}

fn read_u16_le<R: Read>(input: &mut R) -> io::Result<u16>
{
    let mut value = [0u8; 2];
    input.read_exact(&mut value)?;
    Ok(u16::from_le_bytes(value))
}

pub(crate) fn write_profile_table<W>(
    out: &mut W,
    profiles: &[CompressionProfile],
) -> io::Result<()>
where
    W: Write,
{
    let count = u16::try_from(profiles.len()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "too many profiles")
    })?;
    write_u16_le(out, count)?;
    for profile in profiles {
        profile.write_to_writer(out)?;
    }
    Ok(())
}

fn read_profile_table<R>(input: &mut R) -> io::Result<Vec<CompressionProfile>>
where
    R: Read,
{
    let count = usize::from(read_u16_le(input)?);
    let mut profiles = Vec::with_capacity(count);
    for _ in 0..count {
        profiles.push(CompressionProfile::read_from_reader(input)?);
    }
    Ok(profiles)
}

pub(crate) fn read_profile_id<R>(
    input: &mut R,
) -> io::Result<CompressionProfileKind>
where
    R: Read,
{
    let value = read_u8_le(input)?;
    CompressionProfileKind::try_from_u8(value).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Unknown SFASTA compression profile ID: {value}"),
        )
    })
}

fn write_optional_string<W>(
    out: &mut W,
    value: &Option<String>,
) -> io::Result<()>
where
    W: Write,
{
    match value {
        Some(value) => {
            write_u8_le(out, 1)?;
            let bytes = value.as_bytes();
            let len = u32::try_from(bytes.len()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "metadata string too long for fixed layout",
                )
            })?;
            write_u32_le(out, len)?;
            out.write_all(bytes)
        }
        None => write_u8_le(out, 0),
    }
}

fn read_optional_string<R>(input: &mut R) -> io::Result<Option<String>>
where
    R: Read,
{
    match read_u8_le(input)? {
        0 => Ok(None),
        1 => {
            let len = u64::from(read_u32_le(input)?);
            let mut value = Vec::new();
            let mut bytes = input.take(len);
            bytes.read_to_end(&mut value)?;
            if bytes.limit() != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated SFASTA metadata string",
                ));
            }
            Ok(Some(String::from_utf8(value).map_err(|x| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid UTF-8 in metadata string: {x}"),
                )
            })?))
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid metadata string option marker: {other}"),
        )),
    }
}

pub(crate) fn write_directory_on_disk<W>(
    out: &mut W,
    dir: &DirectoryOnDisk,
) -> io::Result<()>
where
    W: Write,
{
    write_u64_le(out, dir.index_loc)?;
    write_u64_le(out, dir.ids_loc)?;
    write_u64_le(out, dir.seqlocs_loc)?;
    write_u64_le(out, dir.scores_loc)?;
    write_u64_le(out, dir.masking_loc)?;
    write_u64_le(out, dir.headers_loc)?;
    write_u64_le(out, dir.sequences_loc)?;
    write_u64_le(out, dir.flags_loc)?;
    write_u64_le(out, dir.modifications_loc)?;
    write_u64_le(out, dir.signals_loc)?;
    Ok(())
}

pub(crate) fn read_directory_on_disk<R>(
    input: &mut R,
) -> io::Result<DirectoryOnDisk>
where
    R: Read,
{
    let sanitize = |value: u64| if value == u64::MAX { 0 } else { value };

    Ok(DirectoryOnDisk {
        index_loc: sanitize(read_u64_le(input)?),
        ids_loc: sanitize(read_u64_le(input)?),
        seqlocs_loc: sanitize(read_u64_le(input)?),
        scores_loc: sanitize(read_u64_le(input)?),
        masking_loc: sanitize(read_u64_le(input)?),
        headers_loc: sanitize(read_u64_le(input)?),
        sequences_loc: sanitize(read_u64_le(input)?),
        flags_loc: sanitize(read_u64_le(input)?),
        modifications_loc: sanitize(read_u64_le(input)?),
        signals_loc: sanitize(read_u64_le(input)?),
    })
}

fn parse_header_with_profile<R>(
    input: &mut R,
) -> io::Result<(
    CompressionProfileKind,
    DirectoryOnDisk,
    Parameters,
    Metadata,
    Vec<CompressionProfile>,
)>
where
    R: Read + Seek,
{
    let profile = read_profile_id(input)?;
    let directory = read_directory_on_disk(input)?;
    let parameters = read_parameters(input)?;
    let metadata = read_metadata(input)?;

    let compression_profiles = read_profile_table(input)
        .unwrap_or_else(|_| vec![CompressionProfile::preset_default()]);

    Ok((
        profile,
        directory,
        parameters,
        metadata,
        compression_profiles,
    ))
}

fn inspect_block_store<R>(
    input: &mut R,
    offset: u64,
    stream_compression: &CompressionConfig,
) -> Result<BlockStoreStats, String>
where
    R: Read + Seek + Send + Sync + BufRead,
{
    input
        .seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    let header_start = input.stream_position().map_err(|e| e.to_string())?;
    let profile_id = read_u8_le(input).map_err(|e| e.to_string())?;
    if profile_id == 0xFF {
        let _ = crate::libcompression::read_compression_config(input)
            .map_err(|e| e.to_string())?;
    }
    let _block_locations_pos = read_u64_le(input).map_err(|e| e.to_string())?;
    let _block_size = read_u32_le(input).map_err(|e| e.to_string())?;
    let header_bytes = input
        .stream_position()
        .map_err(|e| e.to_string())?
        .saturating_sub(header_start);

    let store = BytesBlockStore::from_buffer_with_compression_config(
        input,
        offset,
        Some(stream_compression),
    )?;
    let block_count = store.block_locations.len();
    let mut block_data_bytes = 0u64;
    for block_idx in 0..block_count {
        let block_location = store
            .block_locations
            .lookup(block_idx as u64)
            .ok_or_else(|| "Missing block location entry".to_string())?
            .offset();
        input
            .seek(SeekFrom::Start(block_location))
            .map_err(|e| e.to_string())?;
        let compressed_len =
            u64::from(read_u32_le(input).map_err(|e| e.to_string())?);
        block_data_bytes = block_data_bytes
            .saturating_add(4)
            .saturating_add(compressed_len);
    }
    let block_index_bytes = store.block_locations.encoded_total_len();
    let total_bytes = header_bytes
        .saturating_add(block_data_bytes)
        .saturating_add(block_index_bytes);

    Ok(BlockStoreStats {
        total_bytes,
        header_bytes,
        block_data_bytes,
        block_index_bytes,
        record_index_bytes: 0,
        trailing_bytes: 0,
        block_count,
        block_size: store.block_size,
        compression: store.compression_config,
    })
}

fn inspect_string_store<R>(
    input: &mut R,
    offset: u64,
    stream_compression: &CompressionConfig,
) -> Result<BlockStoreStats, String>
where
    R: Read + Seek + Send + Sync + BufRead,
{
    let mut stats = inspect_block_store(input, offset, stream_compression)?;
    let store = StringBlockStore::from_buffer_with_compression_config(
        input,
        offset,
        Some(stream_compression),
    )?;
    let record_index_bytes = if store.record_index_pos() > 0 {
        let record_index =
            PagedArray::<crate::index::fixed_width::OffsetOnly>::from_buffer(
                input,
                store.record_index_pos(),
            )
            .map_err(|e| e.to_string())?;
        record_index.encoded_total_len()
    } else {
        0
    };
    stats.record_index_bytes = record_index_bytes;
    stats.total_bytes = stats.total_bytes.saturating_add(record_index_bytes);
    Ok(stats)
}

fn inspect_ordinal_id_store<R>(
    input: &mut R,
    offset: u64,
) -> Result<OrdinalIdStoreStats, String>
where
    R: Read + Seek + Send + Sync + BufRead,
{
    let store = OrdinalIdStore::from_buffer(offset, input)?;
    Ok(OrdinalIdStoreStats {
        total_bytes: store.encoded_total_len(),
        page_count: store.page_count(),
        entries: store.count(),
        page_target_records: store.page_target_records(),
        restart_interval: store.restart_interval(),
    })
}

/// Read high-level accounting information from an `.sfasta` file.
///
/// This validates the top-level header and directory layout before
/// collecting per-store size information.
pub fn inspect_sfasta_file<P: AsRef<std::path::Path>>(
    path: P,
) -> Result<SfastaFileStats, String>
{
    inspect_sfasta_file_with_mode(path.as_ref(), false)
}

/// Read high-level accounting information and rescan every
/// record-group lane directory, verifying any persisted summary.
pub fn inspect_sfasta_file_exact<P: AsRef<std::path::Path>>(
    path: P,
) -> Result<SfastaFileStats, String>
{
    inspect_sfasta_file_with_mode(path.as_ref(), true)
}

fn inspect_sfasta_file_with_mode(
    path: &std::path::Path,
    exact_record_groups: bool,
) -> Result<SfastaFileStats, String>
{
    let file_bytes = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    let mut input = std::io::BufReader::new(
        std::fs::File::open(path).map_err(|e| e.to_string())?,
    );

    let mut magic = [0u8; 6];
    input.read_exact(&mut magic).map_err(|e| e.to_string())?;
    if &magic != b"sfasta" {
        return Err("Invalid SFASTA magic header".to_string());
    }

    let version = read_u64_le(&mut input).map_err(|e| e.to_string())?;
    if version != SFASTA_FORMAT_VERSION {
        return Err(format!(
            "Unsupported SFASTA version {version}; expected {}",
            SFASTA_FORMAT_VERSION
        ));
    }

    let (
        compression_profile,
        directory,
        parameters,
        _metadata,
        compression_profiles,
    ) = parse_header_with_profile(&mut input).map_err(|e| {
        format!("Unsupported SFASTA header layout for version 1: {e}")
    })?;

    directory.sanity_check(file_bytes)?;
    let header_bytes = input.stream_position().map_err(|e| e.to_string())?;

    let default_profile = CompressionProfile::preset_default();
    let active_profile = compression_profiles
        .get(usize::from(compression_profile.to_u8()))
        .or_else(|| compression_profiles.first())
        .unwrap_or(&default_profile);

    let is_record_group_file =
        directory.seqlocs_loc == 0 && directory.sequences_loc > 0;

    let sequences = if directory.sequences_loc > 0 && !is_record_group_file {
        let offset = directory.sequences_loc;
        Some(inspect_block_store(
            &mut input,
            offset,
            &active_profile.data.sequence,
        )?)
    } else {
        None
    };

    let ids = if directory.ids_loc > 0 {
        let offset = directory.ids_loc;
        Some(inspect_ordinal_id_store(&mut input, offset)?)
    } else {
        None
    };

    let headers = if directory.headers_loc > 0 {
        let offset = directory.headers_loc;
        Some(inspect_string_store(
            &mut input,
            offset,
            &active_profile.data.headers,
        )?)
    } else {
        None
    };

    let scores = if directory.scores_loc > 0 {
        let offset = directory.scores_loc;
        Some(inspect_block_store(
            &mut input,
            offset,
            &active_profile.data.quality,
        )?)
    } else {
        None
    };

    let masking = if directory.masking_loc > 0 {
        let offset = directory.masking_loc;
        Some(inspect_block_store(
            &mut input,
            offset,
            &active_profile.data.masking,
        )?)
    } else {
        None
    };

    let seqlocs = if directory.seqlocs_loc > 0 {
        let offset = directory.seqlocs_loc;
        let mut store = SeqLocsStore::from_existing(offset, &mut input)?;
        Some(SeqLocStoreStats {
            total_bytes: store.encoded_total_len(),
            length_prefix_bytes: 8,
            compression_metadata_bytes: store.compression_metadata_len(),
            fixed_layout_table_bytes: store.fixed_layouts_len(),
            payload_bytes: store.payload_len_bytes(),
            index_bytes: store.encoded_index_len(),
            entries: store.len(&mut input),
            page_count: store.page_count(),
            page_target_records: store.page_target_records(),
            restart_interval: store.restart_interval(),
            compression: store.compression_config().clone(),
            fixed_layouts: store.fixed_layout_stats(parameters.block_size),
        })
    } else {
        None
    };

    let record_groups = if is_record_group_file {
        let offset = directory.sequences_loc;
        let store = RecordGroupStore::from_reader(&mut input, offset)
            .map_err(|e| e.to_string())?;
        let accounting = if exact_record_groups {
            store.size_accounting(&mut input)
        } else {
            store.size_accounting_fast(&mut input)
        }
        .map_err(|e| e.to_string())?;
        Some(RecordGroupStoreStats {
            total_bytes: store.total_bytes(),
            accounted_bytes: accounting.accounted_bytes,
            residual_bytes: accounting.residual_bytes,
            section_header_bytes: accounting.section_header_bytes,
            dictionary_bytes: accounting.dictionary_bytes,
            group_payload_bytes: accounting
                .group_payload_bytes()
                .map_err(|e| e.to_string())?,
            group_header_bytes: accounting.group_header_bytes,
            ids_bytes: accounting.ids_bytes,
            headers_bytes: accounting.headers_bytes,
            record_metadata_bytes: accounting.record_metadata_bytes,
            sequence_metadata_bytes: accounting.sequence_metadata_bytes,
            sequence_chunk_metadata_bytes: accounting
                .sequence_chunk_metadata_bytes,
            sequence_payload_bytes: accounting.sequence_payload_bytes,
            quality_chunk_metadata_bytes: accounting
                .quality_chunk_metadata_bytes,
            quality_payload_bytes: accounting.quality_payload_bytes,
            ordinal_length_index_bytes: accounting
                .length_index_payload_bytes
                .saturating_add(accounting.length_index_directory_bytes)
                .saturating_add(accounting.length_index_footer_bytes),
            ordinal_length_payload_bytes: accounting.length_index_payload_bytes,
            ordinal_length_directory_bytes: accounting
                .length_index_directory_bytes,
            ordinal_length_footer_bytes: accounting.length_index_footer_bytes,
            ordinal_length_logical_bytes: accounting.length_index_logical_bytes,
            ordinal_length_fixed_pages: accounting.length_index_fixed_pages,
            ordinal_length_packed_pages: accounting.length_index_packed_pages,
            group_table_bytes: accounting.group_table_bytes,
            hash_header_bytes: accounting.hash_header_bytes,
            hash_bucket_bytes: accounting.hash_bucket_bytes,
            hash_entry_bytes: accounting.hash_entry_bytes,
            accounting_footer_bytes: accounting.accounting_footer_bytes,
            entries: store.len(),
            groups: store.group_count(),
            hash_entries: store.hash_entry_count(),
            hash_buckets: store.hash_bucket_count(),
        })
    } else {
        None
    };

    let id_index = if directory.index_loc > 0 {
        let offset = directory.index_loc;
        let index = IdIndex::from_buffer(&mut input, offset)
            .map_err(|e| e.to_string())?;
        let (entries, page_count, page_bytes) = match index.storage {
            IdIndexStorage::OnDisk { entries, pages, .. } => (
                entries,
                pages.len(),
                pages
                    .iter()
                    .map(|page| u64::try_from(page.byte_len).unwrap_or(0))
                    .sum::<u64>(),
            ),
            IdIndexStorage::Pending(entries) => (entries.len(), 0, 0),
        };
        input
            .seek(SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;
        let total_bytes = 4u64
            .saturating_add(9 * 8)
            .saturating_add(u64::try_from(page_count).unwrap_or(0) * 44)
            .saturating_add(page_bytes);
        Some(IdIndexStats {
            total_bytes,
            page_bytes,
            metadata_bytes: total_bytes.saturating_sub(page_bytes),
            page_count,
            entries,
        })
    } else {
        None
    };

    let accounted_bytes = header_bytes
        .saturating_add(sequences.as_ref().map_or(0, |s| s.total_bytes))
        .saturating_add(ids.as_ref().map_or(0, |s| s.total_bytes))
        .saturating_add(headers.as_ref().map_or(0, |s| s.total_bytes))
        .saturating_add(scores.as_ref().map_or(0, |s| s.total_bytes))
        .saturating_add(masking.as_ref().map_or(0, |s| s.total_bytes))
        .saturating_add(seqlocs.as_ref().map_or(0, |s| s.total_bytes))
        .saturating_add(id_index.as_ref().map_or(0, |s| s.total_bytes))
        .saturating_add(record_groups.as_ref().map_or(0, |s| s.total_bytes));

    Ok(SfastaFileStats {
        file_bytes,
        version,
        compression_profile,
        header_bytes,
        sequences,
        ids,
        headers,
        scores,
        masking,
        seqlocs,
        id_index,
        record_groups,
        accounted_bytes,
        residual_bytes: file_bytes.saturating_sub(accounted_bytes),
    })
}

pub(crate) fn write_parameters<W>(
    out: &mut W,
    parameters: &Parameters,
) -> io::Result<()>
where
    W: Write,
{
    write_u32_le(out, parameters.block_size)
}

pub(crate) fn read_parameters<R>(input: &mut R) -> io::Result<Parameters>
where
    R: Read,
{
    Ok(Parameters {
        block_size: read_u32_le(input)?,
    })
}

pub(crate) fn write_metadata<W>(
    out: &mut W,
    metadata: &Metadata,
) -> io::Result<()>
where
    W: Write,
{
    write_u8_le(out, SFASTA_METADATA_FORMAT_VERSION)?;
    write_optional_string(out, &metadata.created_by)?;
    write_optional_string(out, &metadata.citation_doi)?;
    write_optional_string(out, &metadata.citation_url)?;
    write_optional_string(out, &metadata.citation_authors)?;
    write_u64_le(out, metadata.date_created)?;
    write_optional_string(out, &metadata.title)?;
    write_optional_string(out, &metadata.description)?;
    write_optional_string(out, &metadata.notes)?;
    write_optional_string(out, &metadata.download_url)?;
    write_optional_string(out, &metadata.homepage_url)?;
    match metadata.version {
        Some(version) => {
            write_u8_le(out, 1)?;
            write_usize_as_u64(out, version)?;
        }
        None => write_u8_le(out, 0)?,
    }
    Ok(())
}

pub(crate) fn read_metadata<R>(input: &mut R) -> io::Result<Metadata>
where
    R: Read + Seek,
{
    let first_byte = read_u8_le(input)?;
    if first_byte != SFASTA_METADATA_FORMAT_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Unsupported metadata format marker: {first_byte}; expected {}",
                SFASTA_METADATA_FORMAT_VERSION
            ),
        ));
    }

    Ok(Metadata {
        created_by: read_optional_string(input)?,
        citation_doi: read_optional_string(input)?,
        citation_url: read_optional_string(input)?,
        citation_authors: read_optional_string(input)?,
        date_created: read_u64_le(input)?,
        title: read_optional_string(input)?,
        description: read_optional_string(input)?,
        notes: read_optional_string(input)?,
        download_url: read_optional_string(input)?,
        homepage_url: read_optional_string(input)?,
        version: match read_u8_le(input)? {
            0 => None,
            1 => Some(usize::try_from(read_u64_le(input)?).map_err(
                |_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Metadata.version value does not fit usize",
                    )
                },
            )?),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid metadata version marker: {other}"),
                ));
            }
        },
    })
}

/// In-memory or on-disk ID index used for sequence lookup.
#[derive(Debug, Clone)]
pub struct IdIndex
{
    storage: IdIndexStorage,
}

impl Default for IdIndex
{
    fn default() -> Self
    {
        Self {
            storage: IdIndexStorage::Pending(Vec::new()),
        }
    }
}

impl IdIndex
{
    /// Build an in-memory index from sorted or unsorted `(id,
    /// ordinal)` pairs.
    pub fn from_records(entries: Vec<(Vec<u8>, u32)>) -> Self
    {
        Self {
            storage: IdIndexStorage::Pending(entries),
        }
    }

    /// Sort pending in-memory records by ID bytes.
    pub fn sort_by_id(&mut self)
    {
        if let IdIndexStorage::Pending(entries) = &mut self.storage {
            entries.sort_by(|a, b| a.0.cmp(&b.0));
        }
    }

    /// Return the number of indexed records.
    pub fn len(&self) -> usize
    {
        match &self.storage {
            IdIndexStorage::Pending(entries) => entries.len(),
            IdIndexStorage::OnDisk { entries, .. } => *entries,
        }
    }

    pub fn is_empty(&self) -> bool
    {
        self.len() == 0
    }

    fn find_bytes(&self, key: &[u8]) -> Option<u32>
    {
        match &self.storage {
            IdIndexStorage::Pending(entries) => entries
                .binary_search_by(|(id, _)| id.as_slice().cmp(key))
                .ok()
                .map(|idx| entries[idx].1),
            IdIndexStorage::OnDisk { .. } => None,
        }
    }

    /// Look up an ID in the in-memory form of the index.
    pub fn find(&self, key: &str) -> Option<u32>
    {
        self.find_bytes(key.as_bytes())
    }

    /// Look up a single ID in the on-disk form of the index.
    pub fn find_in_buffer<R>(&self, input: &mut R, key: &str) -> Option<u32>
    where
        R: Read + Seek,
    {
        self.find_many_in_buffer(input, &[key])
            .first()
            .copied()
            .flatten()
    }

    /// Look up many IDs in the on-disk form of the index.
    ///
    /// Results are returned in the same order as `keys`.
    pub fn find_many_in_buffer<R>(
        &self,
        input: &mut R,
        keys: &[&str],
    ) -> Vec<Option<u32>>
    where
        R: Read + Seek,
    {
        if keys.is_empty() {
            return Vec::new();
        }

        let IdIndexStorage::OnDisk {
            root_page,
            pages,
            page_ids_contiguous,
            ..
        } = &self.storage
        else {
            return keys
                .iter()
                .map(|key| self.find_bytes(key.as_bytes()))
                .collect();
        };

        let mut cached_frames: HashMap<
            u64,
            crate::libcompression::SearchFrame<Vec<u8>, u32>,
        > = HashMap::new();

        let mut results = Vec::with_capacity(keys.len());

        for key in keys {
            let target = key.as_bytes().to_vec();
            let mut cursor =
                crate::libcompression::SearchCursor::<Vec<u8>, u32>::new();
            let mut state = cursor.start_search(target.clone(), *root_page);

            loop {
                match state {
                    crate::libcompression::SearchState::NeedPage(page_id) => {
                        if let Some(frame) = cached_frames.get(&page_id) {
                            state = cursor.resume_ref(frame);
                            continue;
                        }

                        let Some(page_meta) = Self::page_meta_by_id(
                            pages,
                            *page_ids_contiguous,
                            page_id,
                        ) else {
                            state =
                                crate::libcompression::SearchState::NotFound;
                            continue;
                        };

                        let mut bytes = vec![0u8; page_meta.byte_len];
                        if input
                            .seek(SeekFrom::Start(page_meta.byte_offset))
                            .and_then(|_| input.read_exact(&mut bytes))
                            .is_err()
                        {
                            state =
                                crate::libcompression::SearchState::NotFound;
                            continue;
                        }

                        let bytes: Vec<u8> = match &page_meta.tree_compression {
                            Some(compression) => {
                                match compression.decompress(&bytes) {
                                    Ok(decompressed) => decompressed,
                                    Err(_) => {
                                        state =
                                            crate::libcompression::SearchState::NotFound;
                                        continue;
                                    }
                                }
                            }
                            None => bytes,
                        };

                        if page_meta.is_leaf && page_meta.front_coded_leaf {
                            if bytes.first().copied() != Some(0x46) {
                                state = crate::libcompression::SearchState::NotFound;
                                continue;
                            }

                            match crate::libcompression::find_front_coded_string_u32_value(
                                &bytes[1..],
                                &target,
                            ) {
                                Ok(Some(value)) => {
                                    state =
                                        crate::libcompression::SearchState::Found(value);
                                }
                                Ok(None) => {
                                    state = crate::libcompression::SearchState::NotFound;
                                }
                                Err(_) => {
                                    state = crate::libcompression::SearchState::NotFound;
                                }
                            }
                            continue;
                        }

                        let Ok(frame) = Self::decode_id_page(
                            page_id,
                            page_meta.is_leaf,
                            page_meta.front_coded_leaf,
                            &bytes,
                        ) else {
                            state =
                                crate::libcompression::SearchState::NotFound;
                            continue;
                        };
                        cached_frames.insert(page_id, frame);
                        state = cursor.resume_ref(
                            cached_frames
                                .get(&page_id)
                                .expect("cached frame inserted"),
                        );
                    }
                    crate::libcompression::SearchState::Found(_) => {
                        break;
                    }
                    crate::libcompression::SearchState::NotFound => {
                        break;
                    }
                    crate::libcompression::SearchState::Error(_) => {
                        state = crate::libcompression::SearchState::NotFound;
                        break;
                    }
                }
            }

            let found = match state {
                crate::libcompression::SearchState::Found(value) => Some(value),
                _ => None,
            };

            results.push(found);
        }

        results
    }

    pub async fn find_in_buffer_async<F, Fut>(
        &self,
        key: &str,
        fetch_page: &mut F,
    ) -> Option<u32>
    where
        F: FnMut(u64) -> Fut,
        Fut: std::future::Future<Output = io::Result<Vec<u8>>>,
    {
        self.find_many_in_buffer_async(&[key], fetch_page)
            .await
            .first()
            .copied()
            .flatten()
    }

    pub async fn find_many_in_buffer_async<F, Fut>(
        &self,
        keys: &[&str],
        fetch_page: &mut F,
    ) -> Vec<Option<u32>>
    where
        F: FnMut(u64) -> Fut,
        Fut: std::future::Future<Output = io::Result<Vec<u8>>>,
    {
        if keys.is_empty() {
            return Vec::new();
        }

        let IdIndexStorage::OnDisk {
            root_page,
            pages,
            page_ids_contiguous,
            ..
        } = &self.storage
        else {
            return keys
                .iter()
                .map(|key| self.find_bytes(key.as_bytes()))
                .collect();
        };

        let mut cached_frames: HashMap<
            u64,
            crate::libcompression::SearchFrame<Vec<u8>, u32>,
        > = HashMap::new();

        let mut results = Vec::with_capacity(keys.len());

        for key in keys {
            let target = key.as_bytes().to_vec();
            let mut cursor =
                crate::libcompression::SearchCursor::<Vec<u8>, u32>::new();
            let mut state = cursor.start_search(target.clone(), *root_page);

            loop {
                match state {
                    crate::libcompression::SearchState::NeedPage(page_id) => {
                        if let Some(frame) = cached_frames.get(&page_id) {
                            state = cursor.resume_ref(frame);
                            continue;
                        }

                        let Some(page_meta) = Self::page_meta_by_id(
                            pages,
                            *page_ids_contiguous,
                            page_id,
                        ) else {
                            state =
                                crate::libcompression::SearchState::NotFound;
                            continue;
                        };

                        let bytes = match fetch_page(page_id).await {
                            Ok(bytes) => bytes,
                            Err(_) => {
                                state = crate::libcompression::SearchState::NotFound;
                                continue;
                            }
                        };

                        let bytes: Vec<u8> = match &page_meta.tree_compression {
                            Some(compression) => {
                                match compression.decompress(&bytes) {
                                    Ok(decompressed) => decompressed,
                                    Err(_) => {
                                        state = crate::libcompression::SearchState::NotFound;
                                        continue;
                                    }
                                }
                            }
                            None => bytes,
                        };

                        if page_meta.is_leaf && page_meta.front_coded_leaf {
                            if bytes.first().copied() != Some(0x46) {
                                state = crate::libcompression::SearchState::NotFound;
                                continue;
                            }

                            match crate::libcompression::find_front_coded_string_u32_value(
                                &bytes[1..],
                                &target,
                            ) {
                                Ok(Some(value)) => {
                                    state =
                                        crate::libcompression::SearchState::Found(value);
                                }
                                Ok(None) => {
                                    state =
                                        crate::libcompression::SearchState::NotFound;
                                }
                                Err(_) => {
                                    state =
                                        crate::libcompression::SearchState::NotFound;
                                }
                            }
                            continue;
                        }

                        let Ok(frame) = Self::decode_id_page(
                            page_id,
                            page_meta.is_leaf,
                            page_meta.front_coded_leaf,
                            &bytes,
                        ) else {
                            state =
                                crate::libcompression::SearchState::NotFound;
                            continue;
                        };
                        cached_frames.insert(page_id, frame);
                        state = cursor.resume_ref(
                            cached_frames
                                .get(&page_id)
                                .expect("cached frame inserted"),
                        );
                    }
                    crate::libcompression::SearchState::Found(_) => {
                        break;
                    }
                    crate::libcompression::SearchState::NotFound => {
                        break;
                    }
                    crate::libcompression::SearchState::Error(_) => {
                        state = crate::libcompression::SearchState::NotFound;
                        break;
                    }
                }
            }

            let found = match state {
                crate::libcompression::SearchState::Found(value) => Some(value),
                _ => None,
            };

            results.push(found);
        }

        results
    }

    fn decode_id_page(
        page_id: u64,
        is_leaf_hint: bool,
        front_coded_leaf: bool,
        bytes: &[u8],
    ) -> io::Result<crate::libcompression::SearchFrame<Vec<u8>, u32>>
    {
        if is_leaf_hint {
            if front_coded_leaf {
                return crate::libcompression::SearchFrame::from_front_coded_leaf(
                    page_id, bytes,
                );
            }
            return crate::libcompression::SearchFrame::from_leaf_page(
                page_id, bytes,
            );
        }
        crate::libcompression::SearchFrame::from_internal_page(page_id, bytes)
    }

    #[inline]
    fn page_meta_by_id(
        pages: &[IdIndexPageIndex],
        page_ids_contiguous: bool,
        page_id: u64,
    ) -> Option<&IdIndexPageIndex>
    {
        if page_ids_contiguous {
            let idx = usize::try_from(page_id).ok()?;
            let page = pages.get(idx)?;
            if page.page_id == page_id {
                return Some(page);
            }
        }

        pages
            .binary_search_by_key(&page_id, |entry| entry.page_id)
            .ok()
            .and_then(|idx| pages.get(idx))
    }

    fn write_sorted_pairs_bplus<I, W>(
        out: &mut W,
        count: u64,
        records: I,
        profile: &IdIndexCompressionProfile,
    ) -> Result<u64, &'static str>
    where
        I: Iterator<Item = (Vec<u8>, u32)>,
        W: Write + Seek,
    {
        let mut records: Vec<(Vec<u8>, u32)> = records.collect();
        let expected =
            usize::try_from(count).map_err(|_| "id index count too large")?;
        if records.len() != expected {
            return Err("id index count mismatch");
        }

        records.sort_by(|a, b| a.0.cmp(&b.0));

        let mut builder =
            crate::libcompression::BPlusTreeBuilder::<Vec<u8>, u32>::new(
                profile.order,
                profile.branch_factor,
            )
            .with_front_coded_string_u32_leaves_with_restart(
                profile.front_coded_restart,
            )
            .with_tree_compression(profile.compression.clone());
        let mut prev: Option<Vec<u8>> = None;

        for (id, loc) in records {
            if let Some(prev_key) = prev.as_deref()
                && prev_key > id.as_slice()
            {
                return Err("id index keys must be sorted");
            }

            builder
                .append_sorted(id.clone(), loc)
                .map_err(|_| "id index insertion failed")?;
            prev = Some(id);
        }

        builder
            .write_to_buffer(out)
            .map_err(|_| "unable to write id index bplus tree")
    }

    pub fn write_sorted_pairs<I, W>(
        out: &mut W,
        count: u64,
        records: I,
        profile: &IdIndexCompressionProfile,
    ) -> Result<u64, &'static str>
    where
        I: Iterator<Item = (Vec<u8>, u32)>,
        W: Write + Seek,
    {
        Self::write_sorted_pairs_bplus(out, count, records, profile)
    }

    pub fn write_to_buffer<W>(&self, out: &mut W) -> Result<u64, &'static str>
    where
        W: Write + Seek,
    {
        let mut sorted = self.clone();
        sorted.sort_by_id();

        match sorted.storage {
            IdIndexStorage::Pending(entries) => Self::write_sorted_pairs(
                out,
                entries.len() as u64,
                entries.into_iter(),
                &IdIndexCompressionProfile::default(),
            ),
            IdIndexStorage::OnDisk { .. } => {
                Err("Cannot serialize in-memory on-disk index state")
            }
        }
    }

    pub fn from_buffer<R>(mut in_buf: &mut R, pos: u64) -> Result<Self, String>
    where
        R: Read + Seek + BufRead,
    {
        let mut magic = [0u8; 4];
        in_buf
            .seek(SeekFrom::Start(pos))
            .map_err(|x| format!("Unable to seek id index: {x}"))?;
        in_buf
            .read_exact(&mut magic)
            .map_err(|x| format!("Unable to read id index magic: {x}"))?;

        if u32::from_le_bytes(magic) == BPLUS_MAGIC_U32 {
            let (meta, pages) =
                crate::libcompression::BPlusTreeMeta::decode_from_reader(
                    &mut in_buf,
                    pos,
                )
                .map_err(|x| {
                    format!("Unable to read id index tree metadata: {x}")
                })?;

            let mut page_index = pages
                .into_iter()
                .map(|page| {
                    let byte_len = usize::try_from(page.byte_len)
                        .map_err(|_| "id index page too large")?;

                    let tree_compression = match page.tree_compression() {
                        Ok(tree_compression) => tree_compression,
                        Err(err) => {
                            return Err(format!(
                                "invalid id index page compression: {err}"
                            ));
                        }
                    };

                    Ok(IdIndexPageIndex {
                        page_id: page.page_id,
                        is_leaf: page.is_leaf,
                        front_coded_leaf: page.front_coded_leaf,
                        tree_compression,
                        byte_offset: page.byte_offset,
                        byte_len,
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;

            page_index.sort_unstable_by_key(|page| page.page_id);

            return Ok(Self {
                storage: IdIndexStorage::OnDisk {
                    root_page: meta.root_page,
                    entries: meta.entries,
                    pages: page_index,
                    page_ids_contiguous: meta.page_ids_contiguous,
                },
            });
        }

        Err(
            "Unsupported id index format: expected B+ index magic header"
                .into(),
        )
    }
}

/// Opened SFASTA file with access to indexes and block-backed stores.
pub struct Sfasta<'sfa>
{
    pub version: u64, /* I'm going to regret this, but
                       * 18,446,744,073,709,551,615 versions should be
                       * enough for anybody. */
    pub compression_profile: CompressionProfileKind,
    pub directory: Directory,
    pub parameters: Option<Parameters>,
    pub metadata: Option<Metadata>,
    pub index: Option<IdIndex>,
    buf: Option<RwLock<Box<dyn ReadAndSeek + Send + Sync + 'sfa>>>,
    pub sequenceblocks: Option<BytesBlockStore>,
    pub scoresblocks: Option<BytesBlockStore>,
    pub seqlocs: Option<SeqLocsStore>,
    pub headers: Option<StringBlockStore>,
    pub ids: Option<OrdinalIdStore>,
    pub masking: Option<Masking>,
    pub record_groups: Option<RecordGroupStore>,
}

impl<'sfa> Default for Sfasta<'sfa>
{
    fn default() -> Self
    {
        Sfasta {
            version: 1,
            compression_profile: CompressionProfileKind::Default,
            directory: Directory::default(),
            parameters: None,
            metadata: None,
            index: None,
            buf: None,
            sequenceblocks: None,
            scoresblocks: None,
            seqlocs: None,
            headers: None,
            ids: None,
            masking: None,
            record_groups: None,
        }
    }
}

impl<'sfa> Sfasta<'sfa>
{
    /// Prepare an instance for conversion output rather than reading.
    pub fn conversion(mut self) -> Self
    {
        self.parameters = Some(Parameters::default());
        self.metadata = Some(Metadata::default());
        self
    }

    /// Attach a new backing reader, typically after cloning for
    /// parallel work.
    pub fn with_buffer<R>(mut self, buf: R) -> Self
    where
        R: 'sfa + Read + Seek + Send + Sync + BufRead,
    {
        self.buf = Some(RwLock::new(Box::new(buf)));
        self
    }

    /// Set the logical block size in KiB for conversion output.
    pub fn block_size(mut self, block_size: u32) -> Self
    {
        self.parameters.as_mut().unwrap().block_size = block_size;
        self
    }

    /// Return the configured block size in bytes.
    pub fn get_block_size(&self) -> u32
    {
        self.parameters.as_ref().unwrap().block_size * 1024
    }

    /// Return whether this file carries FASTQ quality scores.
    pub fn has_quality_scores(&self) -> bool
    {
        if let Some(record_groups) = &self.record_groups {
            return record_groups.has_qualities();
        }
        self.scoresblocks.is_some()
    }

    /// Set the per-lane decoded record-group cache budget. This is a
    /// no-op for legacy block-layout files.
    pub fn set_decoded_lane_cache_max_bytes(&mut self, max_bytes: usize)
    {
        if let Some(record_groups) = &mut self.record_groups {
            record_groups.set_decoded_lane_cache_max_bytes(max_bytes);
        }
    }

    /// Return the configured per-lane record-group cache budget, when
    /// this file uses the record-group layout.
    pub fn decoded_lane_cache_max_bytes(&self) -> Option<usize>
    {
        self.record_groups
            .as_ref()
            .map(RecordGroupStore::decoded_lane_cache_max_bytes)
    }

    /// Set the decoded ordinal-length page-cache budget. This is a
    /// no-op when the current archive omitted the optional sidecar.
    pub fn set_ordinal_length_cache_max_bytes(&mut self, max_bytes: usize)
    {
        if let Some(record_groups) = &mut self.record_groups {
            record_groups.set_ordinal_length_cache_max_bytes(max_bytes);
        }
    }

    /// Return the ordinal-length page-cache budget when the archive
    /// contains the optional sidecar.
    pub fn ordinal_length_cache_max_bytes(&self) -> Option<usize>
    {
        self.record_groups
            .as_ref()
            .and_then(RecordGroupStore::ordinal_length_cache_max_bytes)
    }

    /// Compute the sequence `Loc` slices for a subsequence range.
    pub fn seq_slice(
        &mut self,
        seqloc: &SeqLoc,
        range: std::ops::Range<u32>,
    ) -> Vec<Loc>
    {
        let block_size = self.get_block_size();

        seqloc.seq_slice(block_size, range)
    }

    #[inline]
    fn sequence_bytes_from_seqloc(
        &mut self,
        seqloc: &SeqLoc,
    ) -> Result<Option<Vec<u8>>, &'static str>
    {
        if !seqloc.has_sequence() {
            return Ok(None);
        }
        if seqloc.has_fixed_sequence() {
            let sequence_locs = seqloc.sequence_locs(self.get_block_size());
            Ok(Some(
                self.get_sequence(&sequence_locs, seqloc.get_masking())
                    .unwrap(),
            ))
        } else {
            Ok(Some(
                self.get_sequence(seqloc.get_sequence(), seqloc.get_masking())
                    .unwrap(),
            ))
        }
    }

    #[inline]
    fn sequence_slice_bytes_from_seqloc(
        &mut self,
        seqloc: &SeqLoc,
        start: u32,
        end: u32,
    ) -> Result<Option<Vec<u8>>, &'static str>
    {
        if !seqloc.has_sequence() {
            return Ok(None);
        }
        let (start, end) =
            clamp_window_to_sequence_len(self.seqloc_len(seqloc), start, end);
        if end <= start {
            return Ok(Some(Vec::new()));
        }
        let mut seq =
            self.copy_sequence_window_from_seqloc(seqloc, start, end)?;
        if seqloc.has_masking()
            && let Some(masking) = self.masking.as_mut()
        {
            let buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            masking.mask_sequence_slice(
                &mut *buf,
                seqloc.get_masking(),
                start,
                &mut seq,
            );
        }
        Ok(Some(seq))
    }

    fn copy_sequence_window_from_seqloc(
        &mut self,
        seqloc: &SeqLoc,
        start: u32,
        end: u32,
    ) -> Result<Vec<u8>, &'static str>
    {
        let want_len = end.saturating_sub(start) as usize;
        let mut out = Vec::with_capacity(want_len);
        let buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        let block_size = self.get_block_size();
        let store = self.sequenceblocks.as_mut().unwrap();

        let mut remaining_start = start;
        let mut remaining_len = end.saturating_sub(start);

        if seqloc.has_fixed_sequence() {
            let mut logical_offset = seqloc.fixed_sequence_base_offset
                + (u64::from(seqloc.fixed_record_index)
                    * u64::from(seqloc.fixed_sequence_len))
                + u64::from(start);
            let block_size_u64 = u64::from(block_size);
            while remaining_len > 0 {
                let block = u32::try_from(logical_offset / block_size_u64)
                    .map_err(|_| "fixed sequence block overflow")?;
                let block_start =
                    u32::try_from(logical_offset % block_size_u64)
                        .map_err(|_| "fixed sequence start overflow")?;
                let available = block_size.saturating_sub(block_start);
                let take = remaining_len.min(available);
                let slice = Loc::new(block, block_start, take);
                store.append_loc(&mut *buf, &slice, &mut out);
                logical_offset = logical_offset.saturating_add(u64::from(take));
                remaining_len = remaining_len.saturating_sub(take);
            }
            return Ok(out);
        }

        let sequence_locs = seqloc.get_sequence();
        if sequence_locs.len() == 1 {
            let loc = &sequence_locs[0];
            let slice = Loc::new(
                loc.block,
                loc.start.saturating_add(start),
                end.saturating_sub(start),
            );
            store.append_loc(&mut *buf, &slice, &mut out);
            return Ok(out);
        }

        if sequence_locs.len() == 2 {
            let first = &sequence_locs[0];
            if remaining_start < first.len {
                let take = remaining_len
                    .min(first.len.saturating_sub(remaining_start));
                let slice = Loc::new(
                    first.block,
                    first.start.saturating_add(remaining_start),
                    take,
                );
                store.append_loc(&mut *buf, &slice, &mut out);
                remaining_len = remaining_len.saturating_sub(take);
                remaining_start = 0;
            } else {
                remaining_start = remaining_start.saturating_sub(first.len);
            }

            if remaining_len > 0 {
                let second = &sequence_locs[1];
                let slice = Loc::new(
                    second.block,
                    second.start.saturating_add(remaining_start),
                    remaining_len,
                );
                store.append_loc(&mut *buf, &slice, &mut out);
            }
            return Ok(out);
        }

        for loc in sequence_locs {
            if remaining_len == 0 {
                break;
            }
            if remaining_start >= loc.len {
                remaining_start = remaining_start.saturating_sub(loc.len);
                continue;
            }

            let take =
                remaining_len.min(loc.len.saturating_sub(remaining_start));
            let slice = Loc::new(
                loc.block,
                loc.start.saturating_add(remaining_start),
                take,
            );
            store.append_loc(&mut *buf, &slice, &mut out);
            remaining_len = remaining_len.saturating_sub(take);
            remaining_start = 0;
        }

        Ok(out)
    }

    #[inline]
    fn sequence_kmers_from_seqloc(
        &mut self,
        seqloc: &SeqLoc,
        starts: &[u32],
        k: u32,
    ) -> Result<Vec<Option<Vec<u8>>>, &'static str>
    {
        if !seqloc.has_sequence() {
            return Ok(vec![None; starts.len()]);
        }
        if k == 0 {
            return Ok(vec![Some(Vec::new()); starts.len()]);
        }

        let seq_len = self.seqloc_len(seqloc).min(u32::MAX as usize) as u32;
        let mut out = vec![None; starts.len()];
        let mut valid = Vec::with_capacity(starts.len());
        for (query_idx, &start) in starts.iter().enumerate() {
            let Some(end) = start.checked_add(k) else {
                continue;
            };
            if end > seq_len {
                continue;
            }
            valid.push((start, end, query_idx));
        }

        // Monotonic windows maximize reuse of the legacy block store's
        // decoded-block cache while retaining the caller's output order.
        valid.sort_unstable_by_key(|&(start, _, _)| start);
        for (start, end, query_idx) in valid {
            out[query_idx] =
                self.sequence_slice_bytes_from_seqloc(seqloc, start, end)?;
        }
        Ok(out)
    }

    /// Retrieve a full `Sequence` by ID.
    ///
    /// This is a convenience API. For high-throughput callers, prefer
    /// the byte- or window-oriented batch methods.
    pub fn get_sequence_by_id(
        &mut self,
        id: &str,
    ) -> Result<Option<Sequence>, &'static str>
    {
        if self.record_groups.is_some() {
            let Some(ordinal) = self.lookup_ordinal(id)? else {
                return Ok(None);
            };
            return self.get_sequence_by_index(ordinal as usize);
        }
        let Some(ordinal) = self.lookup_ordinal(id)? else {
            return Ok(None);
        };
        let matches =
            self.get_seqloc(ordinal as usize)?.ok_or("Missing seqloc")?;
        let id = Some(self.get_id_by_ordinal(ordinal)?.into_bytes());

        let header = if matches.has_headers() {
            Some(self.get_header(matches.get_headers()).unwrap().into())
            // NOTE: header extraction only.
        } else {
            None
        };

        let sequence = if matches.has_sequence() {
            let sequence_locs = matches.sequence_locs(self.get_block_size());
            Some(
                self.get_sequence(&sequence_locs, matches.get_masking())
                    .unwrap(),
            )
        } else {
            None
        };

        // NOTE: score/scalar stream support hooks are planned for future.
        // let scores = if matches.scores.is_some() {
        // Some(self.get_scores(&matches))
        // } else {
        // None
        // };

        Ok(Some(Sequence {
            sequence,
            id,
            header,
            scores: None,
            offset: 0,
        }))
    }

    /// Retrieve full `Sequence` records for many IDs.
    ///
    /// Results are returned in the same order as `ids`.
    pub fn get_sequence_by_ids(
        &mut self,
        ids: &[&str],
    ) -> Result<Vec<Option<Sequence>>, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .sequences_by_ids(&mut buf, ids)
                .map_err(|_| "Unable to decode record-group sequences");
        }
        assert!(self.index.is_some(), "Sfasta index not present");

        let idx = self.index.as_ref().unwrap();
        let positions = {
            let mut in_buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            idx.find_many_in_buffer(&mut in_buf, ids)
        };

        let mut out = Vec::with_capacity(ids.len());
        for maybe_loc in positions {
            match maybe_loc {
                Some(ordinal) => {
                    let seqloc = {
                        let mut in_buf =
                            &mut *self.buf.as_ref().unwrap().write().unwrap();
                        self.seqlocs
                            .as_mut()
                            .unwrap()
                            .get_seqloc(&mut in_buf, ordinal)?
                    }
                    .ok_or("Missing seqloc")?;
                    let id =
                        Some(self.get_id_by_ordinal(ordinal)?.into_bytes());
                    let header = if seqloc.has_headers() {
                        Some(
                            self.get_header(seqloc.get_headers())
                                .unwrap()
                                .into(),
                        )
                    } else {
                        None
                    };
                    let sequence = if seqloc.has_sequence() {
                        let sequence_locs =
                            seqloc.sequence_locs(self.get_block_size());
                        Some(
                            self.get_sequence(
                                &sequence_locs,
                                seqloc.get_masking(),
                            )
                            .unwrap(),
                        )
                    } else {
                        None
                    };

                    out.push(Some(Sequence {
                        sequence,
                        id,
                        header,
                        scores: None,
                        offset: 0,
                    }));
                }
                None => out.push(None),
            };
        }

        Ok(out)
    }

    /// Retrieve only sequence bytes for many IDs.
    pub fn get_sequence_bytes_by_ids(
        &mut self,
        ids: &[&str],
    ) -> Result<Vec<Option<Vec<u8>>>, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .sequence_bytes_by_ids(&mut buf, ids)
                .map_err(|_| "Unable to decode record-group sequences");
        }
        let ordinals = self.lookup_ordinals(ids)?;
        let mut out = Vec::with_capacity(ids.len());
        for maybe_ordinal in ordinals {
            match maybe_ordinal {
                Some(ordinal) => {
                    let seqloc = {
                        let mut in_buf =
                            &mut *self.buf.as_ref().unwrap().write().unwrap();
                        self.seqlocs
                            .as_mut()
                            .unwrap()
                            .get_seqloc(&mut in_buf, ordinal)?
                    }
                    .ok_or("Missing seqloc")?;
                    out.push(self.sequence_bytes_from_seqloc(&seqloc)?);
                }
                None => out.push(None),
            }
        }
        Ok(out)
    }

    /// Retrieve full `Sequence` records for many ordinal-addressed
    /// records. Results preserve the caller's order and include
    /// quality scores when present.
    pub fn get_sequence_by_ordinals(
        &mut self,
        ordinals: &[u32],
    ) -> Result<Vec<Option<Sequence>>, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .sequences_by_ordinals(&mut buf, ordinals)
                .map_err(|_| "Unable to decode record-group sequences");
        }

        let mut planned =
            ordinals.iter().copied().enumerate().collect::<Vec<_>>();
        planned
            .sort_unstable_by_key(|&(query_idx, ordinal)| (ordinal, query_idx));
        let mut out = vec![None; ordinals.len()];
        let record_count = self.len();
        for (query_idx, ordinal) in planned {
            if ordinal as usize >= record_count {
                continue;
            }
            out[query_idx] = self.get_sequence_by_index(ordinal as usize)?;
        }
        Ok(out)
    }

    /// Retrieve only sequence bytes for many ordinal-addressed
    /// records.
    pub fn get_sequence_bytes_by_ordinals(
        &mut self,
        ordinals: &[u32],
    ) -> Result<Vec<Option<Vec<u8>>>, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .sequence_bytes_by_ordinals(&mut buf, ordinals)
                .map_err(|_| "Unable to decode record-group sequences");
        }

        let mut out = Vec::with_capacity(ordinals.len());
        for &ordinal in ordinals {
            let Some(seqloc) = self.get_seqloc(ordinal as usize)? else {
                out.push(None);
                continue;
            };
            out.push(self.sequence_bytes_from_seqloc(&seqloc)?);
        }
        Ok(out)
    }

    /// Retrieve subsequence windows for many ID-addressed requests.
    pub fn get_sequence_slices_by_ids(
        &mut self,
        requests: &[SequenceSliceRequest<'_>],
    ) -> Result<Vec<Option<Vec<u8>>>, &'static str>
    {
        if self.record_groups.is_some() {
            let grouped_requests = requests
                .iter()
                .map(|request| (request.id, request.start, request.end))
                .collect::<Vec<_>>();
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .sequence_windows_by_ids(&mut buf, &grouped_requests)
                .map_err(|_| "Unable to decode record-group windows");
        }

        let ids = requests.iter().map(|req| req.id).collect::<Vec<_>>();
        let ordinals = self.lookup_ordinals(&ids)?;
        let mut planned = requests
            .iter()
            .zip(ordinals)
            .enumerate()
            .filter_map(|(query_idx, (request, ordinal))| {
                ordinal.map(|ordinal| {
                    (ordinal, request.start, request.end, query_idx)
                })
            })
            .collect::<Vec<_>>();
        planned.sort_unstable();

        let mut out = vec![None; requests.len()];
        let mut cached: Option<(u32, SeqLoc)> = None;
        for (ordinal, start, end, query_idx) in planned {
            if cached.as_ref().map(|(value, _)| *value) != Some(ordinal) {
                let seqloc = self
                    .get_seqloc(ordinal as usize)?
                    .ok_or("Missing seqloc")?;
                cached = Some((ordinal, seqloc));
            }
            out[query_idx] = self.sequence_slice_bytes_from_seqloc(
                &cached.as_ref().unwrap().1,
                start,
                end,
            )?;
        }
        Ok(out)
    }

    /// Retrieve subsequence windows for many ordinal-addressed
    /// requests.
    pub fn get_sequence_slices_by_ordinals(
        &mut self,
        requests: &[OrdinalSequenceSliceRequest],
    ) -> Result<Vec<Option<Vec<u8>>>, &'static str>
    {
        if self.record_groups.is_some() {
            let grouped_requests = requests
                .iter()
                .map(|request| (request.ordinal, request.start, request.end))
                .collect::<Vec<_>>();
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .sequence_windows_by_ordinals(&mut buf, &grouped_requests)
                .map_err(|_| "Unable to decode record-group windows");
        }

        let mut planned =
            requests.iter().copied().enumerate().collect::<Vec<_>>();
        planned.sort_unstable_by_key(|(query_idx, request)| {
            (request.ordinal, request.start, request.end, *query_idx)
        });

        let mut out = vec![None; requests.len()];
        let mut cached_ordinal = None;
        let mut cached_seqloc = None;
        for (query_idx, request) in planned {
            if cached_ordinal != Some(request.ordinal) {
                cached_ordinal = Some(request.ordinal);
                cached_seqloc = self.get_seqloc(request.ordinal as usize)?;
            }
            let Some(seqloc) = cached_seqloc.as_ref() else {
                continue;
            };
            out[query_idx] = self.sequence_slice_bytes_from_seqloc(
                seqloc,
                request.start,
                request.end,
            )?;
        }
        Ok(out)
    }

    /// Retrieve exact-width ordinal windows in one contiguous,
    /// fixed-stride allocation.
    ///
    /// Each request is `(ordinal, start)`. Rows extending beyond a
    /// sequence, overflowing coordinates, or referring to a missing
    /// ordinal remain filled with `padding` and are marked invalid.
    /// Record-group files read only sequence metadata and sequence
    /// chunks; IDs, headers, and quality scores are not decoded.
    pub fn get_fixed_sequence_windows_by_ordinals(
        &mut self,
        requests: &[(u32, u32)],
        window_len: u32,
        padding: u8,
    ) -> Result<FixedWindowBatch, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .fixed_sequence_windows_by_ordinals(
                    &mut buf, requests, window_len, padding,
                )
                .map_err(|_| "Unable to decode fixed sequence windows");
        }

        let mut output =
            FixedWindowBatch::padded(requests.len(), window_len, padding)
                .map_err(|_| "Unable to allocate fixed sequence windows")?;
        let row_len = window_len as usize;
        for (query_idx, &(ordinal, start)) in requests.iter().enumerate() {
            let Some(end) = start.checked_add(window_len) else {
                continue;
            };
            let Some(sequence_len) = self.sequence_len_by_ordinal(ordinal)?
            else {
                continue;
            };
            if end as usize > sequence_len {
                continue;
            }
            let Some(sequence) =
                self.get_sequence_window_by_ordinal(ordinal, start, end)?
            else {
                continue;
            };
            if sequence.len() != row_len {
                return Err("Fixed sequence window length mismatch");
            }
            let row_start = query_idx * row_len;
            output.bytes[row_start..row_start + row_len]
                .copy_from_slice(&sequence);
            output.valid[query_idx] = true;
        }
        Ok(output)
    }

    /// Retrieve exact-width ordinal windows in sequence-lane physical
    /// order.
    ///
    /// Unlike [`Self::get_fixed_sequence_windows_by_ordinals`],
    /// output rows are sorted by `(ordinal, start)` to preserve
    /// locality all the way into the caller's row-major buffer.
    /// `physical_to_input` maps every physical output row back to
    /// its original request row, including duplicates and invalid
    /// requests. This makes the result suitable for a zero-copy view
    /// followed by one vectorized scatter when input order is
    /// required.
    pub fn get_fixed_sequence_windows_by_ordinals_physical(
        &mut self,
        requests: &[(u32, u32)],
        window_len: u32,
        padding: u8,
    ) -> Result<PhysicalFixedWindowBatch, &'static str>
    {
        let mut planned =
            requests.iter().copied().enumerate().collect::<Vec<_>>();
        planned.sort_unstable_by_key(|&(input_row, (ordinal, start))| {
            (ordinal, start, input_row)
        });

        let mut physical_requests = Vec::with_capacity(planned.len());
        let mut physical_to_input = Vec::with_capacity(planned.len());
        for (input_row, request) in planned {
            physical_requests.push(request);
            physical_to_input.push(input_row);
        }

        let batch = self.get_fixed_sequence_windows_by_ordinals(
            &physical_requests,
            window_len,
            padding,
        )?;
        Ok(PhysicalFixedWindowBatch {
            bytes: batch.bytes,
            valid: batch.valid,
            physical_to_input,
            window_len: batch.window_len,
        })
    }

    /// Retrieve fixed-width windows as row-major canonical DNA5
    /// tokens.
    ///
    /// A/a, C/c, G/g, and T/t map to 0, 1, 2, and 3. Every other
    /// byte, including U/u and IUPAC ambiguity symbols, maps to 4.
    /// When supplied, `reverse_complement` must contain one flag per
    /// request; true rows are reversed and complemented after
    /// canonicalization. Invalid rows contain only token 4.
    pub fn get_dna5_sequence_windows_by_ordinals(
        &mut self,
        requests: &[(u32, u32)],
        window_len: u32,
        reverse_complement: Option<&[bool]>,
    ) -> Result<Dna5WindowBatch, &'static str>
    {
        validate_reverse_complement_flags(requests.len(), reverse_complement)?;
        let batch = self.get_fixed_sequence_windows_by_ordinals(
            requests, window_len, b'N',
        )?;
        let tokens = encode_dna5_rows(
            batch.bytes,
            batch.valid.len(),
            batch.window_len,
            reverse_complement,
        );
        Ok(Dna5WindowBatch {
            tokens,
            valid: batch.valid,
            window_len: batch.window_len,
        })
    }

    /// Retrieve canonical DNA5 windows in sequence-lane physical
    /// order.
    ///
    /// Reverse-complement flags are indexed in the caller's original
    /// request order. `physical_to_input` maps each output row back
    /// to that order.
    pub fn get_dna5_sequence_windows_by_ordinals_physical(
        &mut self,
        requests: &[(u32, u32)],
        window_len: u32,
        reverse_complement: Option<&[bool]>,
    ) -> Result<PhysicalDna5WindowBatch, &'static str>
    {
        validate_reverse_complement_flags(requests.len(), reverse_complement)?;
        let batch = self.get_fixed_sequence_windows_by_ordinals_physical(
            requests, window_len, b'N',
        )?;
        let physical_reverse = reverse_complement.map(|flags| {
            batch
                .physical_to_input
                .iter()
                .map(|&input_row| flags[input_row])
                .collect::<Vec<_>>()
        });
        let tokens = encode_dna5_rows(
            batch.bytes,
            batch.valid.len(),
            batch.window_len,
            physical_reverse.as_deref(),
        );
        Ok(PhysicalDna5WindowBatch {
            tokens,
            valid: batch.valid,
            physical_to_input: batch.physical_to_input,
            window_len: batch.window_len,
        })
    }

    /// Retrieve fixed-width windows as semantic, compact DNA.
    ///
    /// Four case-insensitive A/C/G/T bases are stored per MSB-first
    /// byte. A separate MSB-first bitmap marks every non-ACGT input,
    /// including U/u and IUPAC symbols; marked base bits are zero and
    /// must be ignored. Rows have independent byte-aligned strides
    /// and zero tail bits. Invalid rows have all ambiguity bits
    /// set for their logical bases and `valid[row] == false`.
    pub fn get_packed_dna_sequence_windows_by_ordinals(
        &mut self,
        requests: &[(u32, u32)],
        window_len: u32,
        reverse_complement: Option<&[bool]>,
    ) -> Result<PackedDnaWindowBatch, &'static str>
    {
        validate_reverse_complement_flags(requests.len(), reverse_complement)?;
        let batch = self.get_fixed_sequence_windows_by_ordinals(
            requests, window_len, b'N',
        )?;
        let (packed_bases, ambiguity, packed_stride, ambiguity_stride) =
            encode_packed_dna_rows(
                batch.bytes,
                batch.valid.len(),
                batch.window_len,
                reverse_complement,
            )?;
        Ok(PackedDnaWindowBatch {
            packed_bases,
            ambiguity,
            valid: batch.valid,
            window_len: batch.window_len,
            packed_stride,
            ambiguity_stride,
        })
    }

    /// Retrieve compact semantic DNA windows in physical order.
    ///
    /// Reverse-complement flags use the caller's original request
    /// order and are reordered together with the windows.
    pub fn get_packed_dna_sequence_windows_by_ordinals_physical(
        &mut self,
        requests: &[(u32, u32)],
        window_len: u32,
        reverse_complement: Option<&[bool]>,
    ) -> Result<PhysicalPackedDnaWindowBatch, &'static str>
    {
        validate_reverse_complement_flags(requests.len(), reverse_complement)?;
        let batch = self.get_fixed_sequence_windows_by_ordinals_physical(
            requests, window_len, b'N',
        )?;
        let physical_reverse = reverse_complement.map(|flags| {
            batch
                .physical_to_input
                .iter()
                .map(|&input_row| flags[input_row])
                .collect::<Vec<_>>()
        });
        let (packed_bases, ambiguity, packed_stride, ambiguity_stride) =
            encode_packed_dna_rows(
                batch.bytes,
                batch.valid.len(),
                batch.window_len,
                physical_reverse.as_deref(),
            )?;
        Ok(PhysicalPackedDnaWindowBatch {
            packed_bases,
            ambiguity,
            valid: batch.valid,
            physical_to_input: batch.physical_to_input,
            window_len: batch.window_len,
            packed_stride,
            ambiguity_stride,
        })
    }

    /// Retrieve grouped k-mer windows for ordinals without repeated
    /// full lookup.
    pub fn get_kmers_by_ordinals_grouped(
        &mut self,
        requests: &[OrdinalKmerGroupRequest],
    ) -> Result<Vec<Vec<Option<Vec<u8>>>>, &'static str>
    {
        if self.record_groups.is_some() {
            let window_count =
                requests.iter().map(|request| request.starts.len()).sum();
            let mut grouped_requests = Vec::with_capacity(window_count);
            let mut mappings = Vec::with_capacity(requests.len());
            for request in requests {
                let mut request_mappings =
                    Vec::with_capacity(request.starts.len());
                for &start in &request.starts {
                    let Some(end) = start.checked_add(request.k) else {
                        request_mappings.push(None);
                        continue;
                    };
                    request_mappings.push(Some(grouped_requests.len()));
                    grouped_requests.push((request.ordinal, start, end));
                }
                mappings.push(request_mappings);
            }

            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            let mut windows = self
                .record_groups
                .as_mut()
                .unwrap()
                .sequence_windows_by_ordinals(&mut buf, &grouped_requests)
                .map_err(|_| "Unable to decode record-group k-mers")?;
            let mut out = Vec::with_capacity(requests.len());
            for (request, request_mappings) in requests.iter().zip(mappings) {
                let mut kmers = Vec::with_capacity(request.starts.len());
                for maybe_window_idx in request_mappings {
                    let Some(window_idx) = maybe_window_idx else {
                        kmers.push(None);
                        continue;
                    };
                    let window = windows[window_idx].take();
                    kmers.push(
                        window
                            .filter(|bytes| bytes.len() == request.k as usize),
                    );
                }
                out.push(kmers);
            }
            return Ok(out);
        }

        let mut planned = requests.iter().enumerate().collect::<Vec<_>>();
        planned.sort_unstable_by_key(|(query_idx, request)| {
            (request.ordinal, *query_idx)
        });
        let mut out = requests
            .iter()
            .map(|request| vec![None; request.starts.len()])
            .collect::<Vec<_>>();
        let mut cached_ordinal = None;
        let mut cached_seqloc = None;
        for (query_idx, request) in planned {
            if cached_ordinal != Some(request.ordinal) {
                cached_ordinal = Some(request.ordinal);
                cached_seqloc = self.get_seqloc(request.ordinal as usize)?;
            }
            let Some(seqloc) = cached_seqloc.as_ref() else {
                continue;
            };
            out[query_idx] = self.sequence_kmers_from_seqloc(
                seqloc,
                &request.starts,
                request.k,
            )?;
        }
        Ok(out)
    }

    /// Retrieve a single subsequence window by ordinal.
    pub fn get_sequence_window_by_ordinal(
        &mut self,
        ordinal: u32,
        start: u32,
        end: u32,
    ) -> Result<Option<Vec<u8>>, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .sequence_window_by_ordinal(&mut buf, ordinal, start, end)
                .map_err(|_| "Unable to decode record-group window");
        }
        let Some(seqloc) = self.get_seqloc(ordinal as usize)? else {
            return Ok(None);
        };
        self.sequence_slice_bytes_from_seqloc(&seqloc, start, end)
    }

    /// Return all ordinals whose sequence length is at least
    /// `min_len`.
    pub fn eligible_ordinals_by_min_len(
        &mut self,
        min_len: u32,
    ) -> Result<Vec<u32>, &'static str>
    {
        Ok(self
            .eligible_ordinal_lengths_by_min_len(min_len)?
            .into_iter()
            .map(|entry| entry.ordinal)
            .collect())
    }

    /// Return all `(ordinal, len)` pairs whose sequence length is at
    /// least `min_len`.
    pub fn eligible_ordinal_lengths_by_min_len(
        &mut self,
        min_len: u32,
    ) -> Result<Vec<OrdinalLength>, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .ordinal_lengths_at_least(&mut buf, min_len)
                .map(|lengths| {
                    lengths
                        .into_iter()
                        .map(|(ordinal, len)| OrdinalLength { ordinal, len })
                        .collect()
                })
                .map_err(|_| "Unable to decode record-group lengths");
        }

        let total = self.len();
        let mut out = Vec::with_capacity(total.min(1024));
        let mut next_ordinal = 0u32;
        while (next_ordinal as usize) < total {
            let (page_ordinal, page_lengths) = {
                let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
                let Some((page_ordinal, records)) = self
                    .seqlocs
                    .as_mut()
                    .ok_or("Missing seqlocs store")?
                    .page_records_from_ordinal(&mut buf, next_ordinal)?
                else {
                    break;
                };
                let lengths = records
                    .iter()
                    .map(|seqloc| {
                        if seqloc.has_fixed_sequence() {
                            seqloc.fixed_sequence_len
                        } else {
                            seqloc
                                .get_sequence()
                                .iter()
                                .fold(0u32, |total, loc| {
                                    total.saturating_add(loc.len)
                                })
                        }
                    })
                    .collect::<Vec<_>>();
                (page_ordinal, lengths)
            };
            if page_lengths.is_empty() {
                break;
            }
            for (local, len) in page_lengths.iter().copied().enumerate() {
                if len < min_len {
                    continue;
                }
                let local =
                    u32::try_from(local).map_err(|_| "ordinal exceeds u32")?;
                out.push(OrdinalLength {
                    ordinal: page_ordinal
                        .checked_add(local)
                        .ok_or("ordinal exceeds u32")?,
                    len,
                });
            }
            next_ordinal = page_ordinal
                .checked_add(
                    page_lengths
                        .len()
                        .try_into()
                        .map_err(|_| "ordinal exceeds u32")?,
                )
                .ok_or("ordinal exceeds u32")?;
        }
        Ok(out)
    }

    /// Sample random fixed-width windows from sequences meeting
    /// `min_len`.
    pub fn sample_windows_by_length(
        &mut self,
        count: usize,
        window_len: u32,
        min_len: u32,
        seed: u64,
    ) -> Result<Vec<OrdinalSequenceSliceRequest>, &'static str>
    {
        let required_len = window_len.max(min_len);
        if count == 0 {
            return Ok(Vec::new());
        }
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            let record_groups = self.record_groups.as_mut().unwrap();
            if let Some(ranks) = record_groups
                .eligible_ordinal_length_ranks(&mut buf, required_len)
                .map_err(|_| "Unable to decode record-group lengths")?
            {
                if ranks.is_empty() {
                    return Ok(Vec::new());
                }
                let mut rng = ChaCha20Rng::seed_from_u64(seed);
                let mut out = Vec::with_capacity(count);
                for _ in 0..count {
                    let eligible_index = rng.random_range(..ranks.len());
                    let (ordinal, len) = record_groups
                        .ordinal_length_at_eligible_rank(
                            &mut buf,
                            &ranks,
                            eligible_index,
                        )
                        .map_err(|_| "Unable to decode record-group lengths")?
                        .ok_or("no eligible ordinals available")?;
                    let max_start = len.saturating_sub(window_len);
                    let start = if max_start == 0 {
                        0
                    } else {
                        rng.random_range(0..=max_start)
                    };
                    out.push(OrdinalSequenceSliceRequest {
                        ordinal,
                        start,
                        end: start.saturating_add(window_len),
                    });
                }
                return Ok(out);
            }
            let eligible = record_groups
                .compact_ordinal_lengths_at_least(&mut buf, required_len)
                .map_err(|_| "Unable to decode record-group lengths")?;
            return sample_windows_from_compact_eligible_lengths(
                &eligible, count, window_len, seed,
            );
        }
        let eligible =
            self.eligible_ordinal_lengths_by_min_len(required_len)?;
        sample_windows_from_eligible_lengths(&eligible, count, window_len, seed)
    }

    /// Retrieve a full `Sequence` by ordinal index.
    pub fn get_sequence_by_index(
        &mut self,
        idx: usize,
    ) -> Result<Option<Sequence>, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .sequence_by_ordinal(&mut buf, idx as u32)
                .map_err(|_| "Unable to decode record-group sequence");
        }
        let seqloc = match self.get_seqloc(idx) {
            Ok(Some(s)) => s,
            Ok(None) => return Ok(None),
            Err(e) => return Err(e),
        }
        .clone();

        assert!(seqloc.has_sequence());

        self.get_sequence_by_seqloc_at(idx as u32, &seqloc)
    }

    /// Build a `Sequence` from a known `SeqLoc`.
    pub fn get_sequence_by_seqloc(
        &mut self,
        seqloc: &SeqLoc,
    ) -> Result<Option<Sequence>, &'static str>
    {
        let header = if seqloc.has_headers() {
            Some(self.get_header(seqloc.get_headers()).unwrap().into())
            // NOTE: header extraction only.
        } else {
            None
        };

        let sequence = if seqloc.has_sequence() {
            let sequence_locs = seqloc.sequence_locs(self.get_block_size());
            Some(
                self.get_sequence(&sequence_locs, seqloc.get_masking())
                    .unwrap(),
            )
        } else {
            None
        };

        // NOTE: score/scalar stream support hooks are planned for future.
        // let scores = if matches.scores.is_some() {
        // Some(self.get_scores(&matches))
        // } else {
        // None
        // };

        Ok(Some(Sequence {
            sequence,
            id: None,
            header,
            scores: None,
            offset: 0,
        }))
    }

    /// Build a `Sequence` from a known `SeqLoc` and ordinal.
    pub fn get_sequence_by_seqloc_at(
        &mut self,
        ordinal: u32,
        seqloc: &SeqLoc,
    ) -> Result<Option<Sequence>, &'static str>
    {
        let id = Some(self.get_id_by_ordinal(ordinal)?.into_bytes());

        let header = if seqloc.has_headers() {
            Some(self.get_header(seqloc.get_headers()).unwrap().into())
        } else {
            None
        };

        let sequence = if seqloc.has_sequence() {
            let sequence_locs = seqloc.sequence_locs(self.get_block_size());
            Some(
                self.get_sequence(&sequence_locs, seqloc.get_masking())
                    .unwrap(),
            )
        } else {
            None
        };

        Ok(Some(Sequence {
            sequence,
            id,
            header,
            scores: None,
            offset: 0,
        }))
    }

    /// Retrieve sequence bytes only from a known `SeqLoc`.
    pub fn get_sequence_only_by_seqloc(
        &mut self,
        seqloc: &SeqLoc,
        cache: bool,
    ) -> Result<Option<Sequence>, &'static str>
    {
        let sequence = if seqloc.has_sequence() {
            if cache {
                let sequence_locs = seqloc.sequence_locs(self.get_block_size());
                Some(
                    self.get_sequence(&sequence_locs, seqloc.get_masking())
                        .unwrap(),
                )
            } else {
                Some(self.get_sequence_nocache(seqloc).unwrap())
            }
        } else {
            None
        };

        Ok(Some(Sequence {
            sequence,
            id: None,
            header: None,
            scores: None,
            offset: 0,
        }))
    }

    /// Stream the file as FASTA to the provided writer using a
    /// reusable sequence buffer.
    pub fn write_fasta<W>(
        &mut self,
        writer: &mut W,
        line_length: usize,
    ) -> Result<(), &'static str>
    where
        W: Write,
    {
        if line_length == 0 {
            return Err("line length must be greater than 0");
        }
        let total = self.sequence_count();
        self.write_fasta_range(writer, 0, total, line_length)
    }

    /// Fill the unwrapped FASTA/FASTQ record label and return the sequence
    /// and quality lengths without decoding either payload.
    pub fn text_record_metadata(
        &mut self,
        ordinal: u32,
        label: &mut Vec<u8>,
    ) -> Result<(u32, u32), &'static str> {
        if let Some(groups) = self.record_groups.as_mut() {
            let mut buf = self.buf.as_ref().unwrap().write().unwrap();
            return groups
                .text_record_metadata(&mut *buf, ordinal, label)
                .map_err(|_| "Unable to decode record metadata");
        }

        let loc = self.get_seqloc(ordinal as usize)?.ok_or("Missing record")?;
        let mut buf = self.buf.as_ref().unwrap().write().unwrap();
        let ids = self.ids.as_mut().ok_or("Missing id store")?;
        let (first, bytes, ranges) =
            ids.page_records_from_ordinal(&mut *buf, ordinal)?;
        let &(start, len) =
            ranges.get((ordinal - first) as usize).ok_or("Missing id")?;
        label.clear();
        label.extend_from_slice(
            &bytes[start as usize..start as usize + len as usize],
        );
        if loc.has_headers() {
            label.push(b' ');
            self.headers.as_mut().ok_or("Missing header store")?.append(
                &mut *buf,
                loc.get_headers(),
                label,
            );
        }
        let scores = if loc.has_fixed_scores() {
            loc.fixed_scores_len
        } else {
            loc.get_scores()
                .iter()
                .try_fold(0u32, |len, loc| len.checked_add(loc.len))
                .ok_or("Quality length overflow")?
        };
        Ok((
            u32::try_from(loc.len()).map_err(|_| "Sequence length overflow")?,
            scores,
        ))
    }

    /// Retrieve a half-open, ordinal-addressed quality-score window.
    pub fn get_quality_window_by_ordinal(
        &mut self,
        ordinal: u32,
        start: u32,
        end: u32,
    ) -> Result<Vec<u8>, &'static str> {
        if let Some(groups) = self.record_groups.as_mut() {
            let mut buf = self.buf.as_ref().unwrap().write().unwrap();
            return groups
                .quality_window(&mut *buf, ordinal, start, end)
                .map_err(|_| "Unable to decode record-group quality window");
        }

        let loc = self.get_seqloc(ordinal as usize)?.ok_or("Missing record")?;
        let locs = loc.score_locs(self.get_block_size());
        let mut buf = self.buf.as_ref().unwrap().write().unwrap();
        let store = self.scoresblocks.as_mut().ok_or("Missing score store")?;
        if start > end {
            return Err("Invalid quality range");
        }
        let mut out = Vec::new();
        let mut offset = 0u32;
        for loc in locs {
            let next = offset
                .checked_add(loc.len)
                .ok_or("Quality length overflow")?;
            let from = start.max(offset);
            let to = end.min(next);
            if from < to {
                store.append_loc(
                    &mut *buf,
                    &loc.slice(from - offset..to - offset),
                    &mut out,
                );
            }
            if end <= next {
                return Ok(out);
            }
            offset = next;
        }
        if end == offset {
            Ok(out)
        } else {
            Err("Invalid quality range")
        }
    }

    /// Stream a contiguous ordinal range as FASTA to the provided
    /// writer.
    pub fn write_fasta_range<W>(
        &mut self,
        writer: &mut W,
        start: usize,
        end: usize,
        line_length: usize,
    ) -> Result<(), &'static str>
    where
        W: Write,
    {
        if line_length == 0 {
            return Err("line length must be greater than 0");
        }
        if self.record_groups.is_some() {
            let mut buf = self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .write_fasta_range(&mut *buf, writer, start, end, line_length)
                .map_err(|_| "Unable to write FASTA output");
        }
        let mut sequence_buf = Vec::new();
        let mut output_buf = Vec::with_capacity(1 << 20);
        let block_size = self.get_block_size();
        let mut buf = self.buf.as_ref().unwrap().write().unwrap();
        let seqlocs = self.seqlocs.as_mut().ok_or("Missing seqloc store")?;
        let ids = self.ids.as_mut().ok_or("Missing id store")?;
        let sequence_store = self
            .sequenceblocks
            .as_mut()
            .ok_or("Missing sequence store")?;
        let mut ordinal = start as u32;
        let end = end as u32;

        while ordinal < end {
            let Some((seqloc_page_start, seqloc_page)) =
                seqlocs.page_records_from_ordinal(&mut *buf, ordinal)?
            else {
                break;
            };
            let (id_page_start, id_page_bytes, id_page_ranges) =
                ids.page_records_from_ordinal(&mut *buf, ordinal)?;
            let seqloc_skip = usize::try_from(ordinal - seqloc_page_start)
                .map_err(|_| "seqloc page skip overflow")?;
            let id_skip = usize::try_from(ordinal - id_page_start)
                .map_err(|_| "id page skip overflow")?;
            let take = (end - ordinal) as usize;
            let take = take.min(seqloc_page.len().saturating_sub(seqloc_skip));
            let take = take.min(id_page_ranges.len().saturating_sub(id_skip));

            for idx in 0..take {
                let seqloc = &seqloc_page[seqloc_skip + idx];
                output_buf.push(b'>');
                let (id_start, id_len) = id_page_ranges[id_skip + idx];
                let id_start = id_start as usize;
                let id_end = id_start + id_len as usize;
                output_buf.extend_from_slice(&id_page_bytes[id_start..id_end]);
                if seqloc.has_headers() {
                    output_buf.push(b' ');
                    self.headers
                        .as_mut()
                        .ok_or("Missing header store")?
                        .append(
                            &mut *buf,
                            seqloc.get_headers(),
                            &mut output_buf,
                        );
                }
                output_buf.push(b'\n');

                sequence_buf.clear();
                append_sequence_from_seqloc_parts(
                    sequence_store,
                    self.masking.as_mut(),
                    &mut *buf,
                    block_size,
                    seqloc,
                    &mut sequence_buf,
                )?;
                if line_length == usize::MAX {
                    output_buf.extend_from_slice(&sequence_buf);
                    output_buf.push(b'\n');
                } else {
                    let chunks = sequence_buf.chunks_exact(line_length);
                    let remainder = chunks.remainder();
                    for chunk in chunks {
                        output_buf.extend_from_slice(chunk);
                        output_buf.push(b'\n');
                    }
                    if !remainder.is_empty() {
                        output_buf.extend_from_slice(remainder);
                        output_buf.push(b'\n');
                    } else if sequence_buf.is_empty() {
                        output_buf.push(b'\n');
                    }
                }

                if output_buf.len() >= 1 << 20 {
                    writer
                        .write_all(&output_buf)
                        .map_err(|_| "Unable to write FASTA output")?;
                    output_buf.clear();
                }
            }

            ordinal = ordinal.saturating_add(take as u32);
        }

        if !output_buf.is_empty() {
            writer
                .write_all(&output_buf)
                .map_err(|_| "Unable to write FASTA output")?;
        }

        Ok(())
    }

    /// Stream the file as FASTQ to the provided writer.
    ///
    /// This requires the file to carry quality scores and writes one
    /// sequence and one quality line per record.
    pub fn write_fastq<W>(&mut self, writer: &mut W) -> Result<(), &'static str>
    where
        W: Write,
    {
        let total = self.sequence_count();
        self.write_fastq_range(writer, 0, total)
    }

    /// Stream a contiguous ordinal range as FASTQ to the provided
    /// writer.
    pub fn write_fastq_range<W>(
        &mut self,
        writer: &mut W,
        start: usize,
        end: usize,
    ) -> Result<(), &'static str>
    where
        W: Write,
    {
        if self.record_groups.is_some() {
            let mut buf = self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .write_fastq_range(&mut *buf, writer, start, end)
                .map_err(|_| "Unable to write FASTQ output");
        }
        if self.scoresblocks.is_none() {
            return Err("FASTQ output requires quality scores");
        }
        let mut output_buf = Vec::with_capacity(1 << 23);
        let block_size = self.get_block_size();
        let mut buf = self.buf.as_ref().unwrap().write().unwrap();
        let seqlocs = self.seqlocs.as_mut().ok_or("Missing seqloc store")?;
        let ids = self.ids.as_mut().ok_or("Missing id store")?;
        let sequence_store = self
            .sequenceblocks
            .as_mut()
            .ok_or("Missing sequence store")?;
        let scores_store =
            self.scoresblocks.as_mut().ok_or("Missing score store")?;
        let mut ordinal = start as u32;
        let end = end as u32;

        while ordinal < end {
            let Some((seqloc_page_start, seqloc_page)) =
                seqlocs.page_records_from_ordinal(&mut *buf, ordinal)?
            else {
                break;
            };
            let (id_page_start, id_page_bytes, id_page_ranges) =
                ids.page_records_from_ordinal(&mut *buf, ordinal)?;
            let seqloc_skip = usize::try_from(ordinal - seqloc_page_start)
                .map_err(|_| "seqloc page skip overflow")?;
            let id_skip = usize::try_from(ordinal - id_page_start)
                .map_err(|_| "id page skip overflow")?;
            let take = (end - ordinal) as usize;
            let take = take.min(seqloc_page.len().saturating_sub(seqloc_skip));
            let take = take.min(id_page_ranges.len().saturating_sub(id_skip));

            for idx in 0..take {
                let seqloc = &seqloc_page[seqloc_skip + idx];
                output_buf.push(b'@');
                let (id_start, id_len) = id_page_ranges[id_skip + idx];
                let id_start = id_start as usize;
                let id_end = id_start + id_len as usize;
                output_buf.extend_from_slice(&id_page_bytes[id_start..id_end]);
                if seqloc.has_headers() {
                    output_buf.push(b' ');
                    self.headers
                        .as_mut()
                        .ok_or("Missing header store")?
                        .append(
                            &mut *buf,
                            seqloc.get_headers(),
                            &mut output_buf,
                        );
                }
                output_buf.push(b'\n');

                if !seqloc.has_scores() {
                    return Err("FASTQ output requires quality scores");
                }
                append_sequence_from_seqloc_parts(
                    sequence_store,
                    self.masking.as_mut(),
                    &mut *buf,
                    block_size,
                    seqloc,
                    &mut output_buf,
                )?;
                output_buf.push(b'\n');
                output_buf.push(b'+');
                output_buf.push(b'\n');
                append_scores_from_seqloc_parts(
                    scores_store,
                    &mut *buf,
                    block_size,
                    seqloc,
                    &mut output_buf,
                )?;
                output_buf.push(b'\n');

                if output_buf.len() >= 1 << 20 {
                    writer
                        .write_all(&output_buf)
                        .map_err(|_| "Unable to write FASTQ output")?;
                    output_buf.clear();
                }
            }

            ordinal = ordinal.saturating_add(take as u32);
        }

        if !output_buf.is_empty() {
            writer
                .write_all(&output_buf)
                .map_err(|_| "Unable to write FASTQ output")?;
        }

        Ok(())
    }

    /// Retrieve sequence bytes only from a set of `Loc` ranges.
    pub fn get_sequence_only_by_locs(
        &mut self,
        locs: &[Loc],
        cache: bool,
    ) -> Result<Option<Sequence>, &'static str>
    {
        let sequence = if cache {
            Some(self.get_sequence_by_locs(locs).unwrap())
        } else {
            Some(self.get_sequence_by_locs_nocache(locs).unwrap())
        };

        Ok(Some(Sequence {
            sequence,
            id: None,
            header: None,
            scores: None,
            offset: 0,
        }))
    }

    // NOTE: currently returning a Result for compat; keep behavior
    // aligned with get_sequence_by_seqloc.
    /// Gets the sequence specified with seqloc, and applies masking
    /// specified with maskingloc.. To have no masking just pass a
    /// blank slice.
    /// Retrieve sequence bytes and apply masking if present.
    pub fn get_sequence(
        &mut self,
        seqloc: &[Loc],
        maskingloc: &[Loc],
    ) -> Result<Vec<u8>, &'static str>
    {
        let total_len = seqloc
            .iter()
            .fold(0usize, |acc, loc| acc + loc.len as usize);
        let mut seq = Vec::with_capacity(total_len);
        self.get_sequence_into(seqloc, maskingloc, &mut seq)?;
        Ok(seq)
    }

    /// Retrieve sequence bytes into a caller-provided buffer and
    /// apply masking if present.
    pub fn get_sequence_into(
        &mut self,
        seqloc: &[Loc],
        maskingloc: &[Loc],
        out: &mut Vec<u8>,
    ) -> Result<(), &'static str>
    {
        out.clear();
        let total_len = seqloc
            .iter()
            .fold(0usize, |acc, loc| acc + loc.len as usize);
        if out.capacity() < total_len {
            out.reserve(total_len - out.capacity());
        }

        let buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        for l in seqloc {
            self.sequenceblocks
                .as_mut()
                .unwrap()
                .append_loc(&mut *buf, l, out);
        }

        if !maskingloc.is_empty()
            && let Some(masking) = self.masking.as_mut()
        {
            masking.mask_sequence(&mut *buf, maskingloc, out);
        }

        Ok(())
    }

    /// Retrieve sequence bytes without using the block cache.
    pub fn get_sequence_nocache(
        &mut self,
        seqloc: &SeqLoc,
    ) -> Result<Vec<u8>, &'static str>
    {
        let locs = seqloc.sequence_locs(self.get_block_size());
        let total_len =
            locs.iter().fold(0usize, |acc, loc| acc + loc.len as usize);
        let mut seq: Vec<u8> = Vec::with_capacity(total_len);

        assert!(seqloc.has_sequence());

        let buf = &mut *self.buf.as_ref().unwrap().write().unwrap();

        let mut buffer = Vec::with_capacity(self.get_block_size() as usize);

        locs.iter().for_each(|l| {
            self.sequenceblocks
                .as_mut()
                .unwrap()
                .get_block_uncached_vec(&mut *buf, l.block, &mut buffer);
            seq.extend_from_slice(
                &buffer[l.start as usize..(l.start + l.len) as usize],
            );
        });

        if seqloc.has_masking()
            && let Some(masking) = self.masking.as_mut()
        {
            let locs = seqloc.get_masking();
            masking.mask_sequence(&mut *buf, locs, &mut seq);
        }

        Ok(seq)
    }

    /// Retrieve sequence bytes for a `SeqLoc` into a caller-provided
    /// buffer.
    pub fn get_sequence_from_seqloc_into(
        &mut self,
        seqloc: &SeqLoc,
        out: &mut Vec<u8>,
    ) -> Result<(), &'static str>
    {
        if !seqloc.has_sequence() {
            out.clear();
            return Ok(());
        }

        let total_len = self.seqloc_len(seqloc);
        out.clear();
        if out.capacity() < total_len {
            out.reserve(total_len - out.capacity());
        }

        let block_size = self.get_block_size();
        let buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        let store = self.sequenceblocks.as_mut().unwrap();

        if seqloc.has_fixed_sequence() {
            let mut logical_offset = seqloc.fixed_sequence_base_offset
                + (u64::from(seqloc.fixed_record_index)
                    * u64::from(seqloc.fixed_sequence_len));
            let block_size_u64 = u64::from(block_size);
            let mut remaining = seqloc.fixed_sequence_len;
            while remaining > 0 {
                let block = u32::try_from(logical_offset / block_size_u64)
                    .map_err(|_| "fixed sequence block overflow")?;
                let block_start =
                    u32::try_from(logical_offset % block_size_u64)
                        .map_err(|_| "fixed sequence start overflow")?;
                let available = block_size.saturating_sub(block_start);
                let take = remaining.min(available);
                store.append_loc(
                    &mut *buf,
                    &Loc::new(block, block_start, take),
                    out,
                );
                logical_offset = logical_offset.saturating_add(u64::from(take));
                remaining = remaining.saturating_sub(take);
            }
        } else {
            for loc in seqloc.get_sequence() {
                store.append_loc(&mut *buf, loc, out);
            }
        }

        if seqloc.has_masking()
            && let Some(masking) = self.masking.as_mut()
        {
            masking.mask_sequence(&mut *buf, seqloc.get_masking(), out);
        }

        Ok(())
    }

    /// Retrieve quality-score bytes for a `SeqLoc` into a
    /// caller-provided buffer.
    pub fn get_scores_from_seqloc_into(
        &mut self,
        seqloc: &SeqLoc,
        out: &mut Vec<u8>,
    ) -> Result<(), &'static str>
    {
        if !seqloc.has_scores() {
            out.clear();
            return Ok(());
        }

        let total_len = if seqloc.has_fixed_scores() {
            seqloc.fixed_scores_len as usize
        } else {
            seqloc
                .get_scores()
                .iter()
                .fold(0usize, |acc, loc| acc + loc.len as usize)
        };
        out.clear();
        if out.capacity() < total_len {
            out.reserve(total_len - out.capacity());
        }

        let block_size = self.get_block_size();
        let buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        let store = self.scoresblocks.as_mut().ok_or("Missing score store")?;

        if seqloc.has_fixed_scores() {
            let mut logical_offset = seqloc.fixed_scores_base_offset
                + (u64::from(seqloc.fixed_record_index)
                    * u64::from(seqloc.fixed_scores_len));
            let block_size_u64 = u64::from(block_size);
            let mut remaining = seqloc.fixed_scores_len;
            while remaining > 0 {
                let block = u32::try_from(logical_offset / block_size_u64)
                    .map_err(|_| "fixed score block overflow")?;
                let block_start =
                    u32::try_from(logical_offset % block_size_u64)
                        .map_err(|_| "fixed score start overflow")?;
                let available = block_size.saturating_sub(block_start);
                let take = remaining.min(available);
                store.append_loc(
                    &mut *buf,
                    &Loc::new(block, block_start, take),
                    out,
                );
                logical_offset = logical_offset.saturating_add(u64::from(take));
                remaining = remaining.saturating_sub(take);
            }
        } else {
            for loc in seqloc.get_scores() {
                store.append_loc(&mut *buf, loc, out);
            }
        }

        Ok(())
    }

    // No masking is possible here...
    /// Retrieve sequence bytes from explicit `Loc` ranges and
    /// optional masking.
    pub fn get_sequence_by_locs(
        &mut self,
        locs: &[Loc],
    ) -> Result<Vec<u8>, &'static str>
    {
        let total_len =
            locs.iter().fold(0usize, |acc, loc| acc + loc.len as usize);
        let mut seq: Vec<u8> = Vec::with_capacity(total_len);

        let buf = &mut *self.buf.as_ref().unwrap().write().unwrap();

        for l in locs {
            self.sequenceblocks
                .as_mut()
                .unwrap()
                .append_loc(&mut *buf, l, &mut seq);
        }

        Ok(seq)
    }

    // No masking is possible here...
    /// Retrieve sequence bytes from explicit `Loc` ranges without the
    /// block cache.
    pub fn get_sequence_by_locs_nocache(
        &mut self,
        locs: &[Loc],
    ) -> Result<Vec<u8>, &'static str>
    {
        let total_len =
            locs.iter().fold(0usize, |acc, loc| acc + loc.len as usize);
        let mut seq: Vec<u8> = Vec::with_capacity(total_len);

        let buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        let mut buffer = Vec::with_capacity(
            self.sequenceblocks.as_ref().unwrap().block_size(),
        );

        locs.iter().for_each(|l| {
            self.sequenceblocks
                .as_mut()
                .unwrap()
                .get_block_uncached_vec(&mut *buf, l.block, &mut buffer);
            seq.extend_from_slice(
                &buffer[l.start as usize..(l.start + l.len) as usize],
            );
        });

        Ok(seq)
    }

    /// Resolve an ID to its `SeqLoc`.
    pub fn find(&mut self, x: &str) -> Result<Option<SeqLoc>, &str>
    {
        assert!(self.index.is_some(), "Sfasta index not present");

        let idx = self.index.as_ref().unwrap();
        let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        let found = idx.find_in_buffer(&mut buf, x);
        let seqlocs = self.seqlocs.as_mut().unwrap();

        if found.is_none() {
            return Ok(None);
        }

        // NOTE: allow returning multiple matches in a future API extension.
        match found {
            Some(location) => {
                log::debug!("Getting seqloc");
                seqlocs.get_seqloc(&mut buf, location)
            }
            None => Ok(None),
        }
    }

    /// Resolve an ID to both its ordinal and `SeqLoc`.
    pub fn find_with_ordinal(
        &mut self,
        x: &str,
    ) -> Result<Option<(u32, SeqLoc)>, &'static str>
    {
        let Some(ordinal) = self.lookup_ordinal(x)? else {
            return Ok(None);
        };
        let seqloc =
            self.get_seqloc(ordinal as usize)?.ok_or("Missing seqloc")?;
        Ok(Some((ordinal, seqloc)))
    }

    /// Resolve an ID to its ordinal.
    pub fn lookup_ordinal(
        &mut self,
        x: &str,
    ) -> Result<Option<u32>, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .lookup_ordinal(&mut buf, x)
                .map_err(|_| "Unable to lookup record-group ordinal");
        }
        assert!(self.index.is_some(), "Sfasta index not present");

        let idx = self.index.as_ref().unwrap();
        let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        Ok(idx.find_in_buffer(&mut buf, x))
    }

    pub async fn find_async<F, Fut>(
        &mut self,
        x: &str,
        fetch_page: &mut F,
    ) -> Result<Option<SeqLoc>, &'static str>
    where
        F: FnMut(u64) -> Fut,
        Fut: std::future::Future<Output = io::Result<Vec<u8>>>,
    {
        // Async callback can source page bytes from anywhere (local buffer,
        // mmap, object store, network fetch, etc.). This keeps the index
        // traversal runtime-agnostic.
        assert!(self.index.is_some(), "Sfasta index not present");

        let idx = self.index.as_ref().unwrap();
        let found = idx.find_in_buffer_async(x, fetch_page).await;

        if found.is_none() {
            return Ok(None);
        }

        // NOTE: allow returning multiple matches in a future API extension.
        let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        let seqlocs = self.seqlocs.as_mut().unwrap();
        match found {
            Some(location) => {
                log::debug!("Getting seqloc");
                seqlocs.get_seqloc(&mut buf, location)
            }
            None => Ok(None),
        }
    }

    /// Resolve many IDs to `SeqLoc` values.
    pub fn find_many(
        &mut self,
        ids: &[&str],
    ) -> Result<Vec<Option<SeqLoc>>, &'static str>
    {
        assert!(self.index.is_some(), "Sfasta index not present");

        let idx = self.index.as_ref().unwrap();
        let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        let positions = idx.find_many_in_buffer(&mut buf, ids);
        let seqlocs = self.seqlocs.as_mut().unwrap();

        positions
            .into_iter()
            .map(|found| match found {
                Some(location) => seqlocs.get_seqloc(&mut buf, location),
                None => Ok(None),
            })
            .collect()
    }

    /// Resolve many IDs to ordinals in input order.
    pub fn lookup_ordinals(
        &mut self,
        ids: &[&str],
    ) -> Result<Vec<Option<u32>>, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .lookup_ordinals(&mut buf, ids)
                .map_err(|_| "Unable to lookup record-group ordinals");
        }
        assert!(self.index.is_some(), "Sfasta index not present");

        let idx = self.index.as_ref().unwrap();
        let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        Ok(idx.find_many_in_buffer(&mut buf, ids))
    }

    pub async fn find_many_async<F, Fut>(
        &mut self,
        ids: &[&str],
        fetch_page: &mut F,
    ) -> Result<Vec<Option<SeqLoc>>, &'static str>
    where
        F: FnMut(u64) -> Fut,
        Fut: std::future::Future<Output = io::Result<Vec<u8>>>,
    {
        assert!(self.index.is_some(), "Sfasta index not present");

        let idx = self.index.as_ref().unwrap();
        let positions = idx.find_many_in_buffer_async(ids, fetch_page).await;
        let seqlocs = self.seqlocs.as_mut().unwrap();

        positions
            .into_iter()
            .map(|found| {
                let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
                match found {
                    Some(location) => seqlocs.get_seqloc(&mut buf, location),
                    None => Ok(None),
                }
            })
            .collect()
    }

    pub async fn lookup_ordinals_async<F, Fut>(
        &mut self,
        ids: &[&str],
        fetch_page: &mut F,
    ) -> Result<Vec<Option<u32>>, &'static str>
    where
        F: FnMut(u64) -> Fut,
        Fut: std::future::Future<Output = io::Result<Vec<u8>>>,
    {
        assert!(self.index.is_some(), "Sfasta index not present");

        let idx = self.index.as_ref().unwrap();
        Ok(idx.find_many_in_buffer_async(ids, fetch_page).await)
    }

    pub async fn get_sequence_by_ids_async<F, Fut>(
        &mut self,
        ids: &[&str],
        fetch_page: &mut F,
    ) -> Result<Vec<Option<Sequence>>, &'static str>
    where
        F: FnMut(u64) -> Fut,
        Fut: std::future::Future<Output = io::Result<Vec<u8>>>,
    {
        assert!(self.index.is_some(), "Sfasta index not present");

        let idx = self.index.as_ref().unwrap();
        let positions = idx.find_many_in_buffer_async(ids, fetch_page).await;

        let mut out = Vec::with_capacity(ids.len());
        for maybe_loc in positions {
            match maybe_loc {
                Some(ordinal) => {
                    let seqloc = {
                        let mut in_buf =
                            &mut *self.buf.as_ref().unwrap().write().unwrap();
                        self.seqlocs
                            .as_mut()
                            .unwrap()
                            .get_seqloc(&mut in_buf, ordinal)?
                    }
                    .ok_or("Missing seqloc")?;
                    let id =
                        Some(self.get_id_by_ordinal(ordinal)?.into_bytes());
                    let header = if seqloc.has_headers() {
                        Some(
                            self.get_header(seqloc.get_headers())
                                .unwrap()
                                .into(),
                        )
                    } else {
                        None
                    };
                    let sequence = if seqloc.has_sequence() {
                        let sequence_locs =
                            seqloc.sequence_locs(self.get_block_size());
                        Some(
                            self.get_sequence(
                                &sequence_locs,
                                seqloc.get_masking(),
                            )
                            .unwrap(),
                        )
                    } else {
                        None
                    };

                    out.push(Some(Sequence {
                        sequence,
                        id,
                        header,
                        scores: None,
                        offset: 0,
                    }));
                }
                None => out.push(None),
            };
        }

        Ok(out)
    }

    pub async fn get_sequence_bytes_by_ids_async<F, Fut>(
        &mut self,
        ids: &[&str],
        fetch_page: &mut F,
    ) -> Result<Vec<Option<Vec<u8>>>, &'static str>
    where
        F: FnMut(u64) -> Fut,
        Fut: std::future::Future<Output = io::Result<Vec<u8>>>,
    {
        let ordinals = self.lookup_ordinals_async(ids, fetch_page).await?;
        let mut out = Vec::with_capacity(ids.len());
        for maybe_ordinal in ordinals {
            match maybe_ordinal {
                Some(ordinal) => {
                    let seqloc = {
                        let mut in_buf =
                            &mut *self.buf.as_ref().unwrap().write().unwrap();
                        self.seqlocs
                            .as_mut()
                            .unwrap()
                            .get_seqloc(&mut in_buf, ordinal)?
                    }
                    .ok_or("Missing seqloc")?;
                    out.push(self.sequence_bytes_from_seqloc(&seqloc)?);
                }
                None => out.push(None),
            }
        }
        Ok(out)
    }

    /// Decode a header string from header `Loc`s.
    pub fn get_header(&mut self, locs: &[Loc]) -> Result<String, &'static str>
    {
        let headers = self.headers.as_mut().unwrap();
        let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();

        Ok(headers.get(&mut buf, locs))
    }

    /// Decode an ID string from ID `Loc`s.
    pub fn get_id(&mut self, locs: &[Loc]) -> Result<String, &'static str>
    {
        let _ = locs;
        Err(
            "Direct id-by-loc access is no longer supported; use get_id_by_ordinal",
        )
    }

    /// Decode an ID by ordinal without using the B+ tree.
    pub fn get_id_by_ordinal(
        &mut self,
        ordinal: u32,
    ) -> Result<String, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .id_by_ordinal(&mut buf, ordinal)
                .map_err(|_| "Unable to decode record-group id");
        }
        let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        let ids = self.ids.as_mut().unwrap();
        ids.get_by_ordinal(&mut buf, ordinal)
    }

    /// Decode many IDs by ordinal without using the B+ tree.
    pub fn get_ids_by_ordinals(
        &mut self,
        ordinals: &[u32],
    ) -> Result<Vec<Option<String>>, &'static str>
    {
        if self.record_groups.is_some() {
            let total = self.len() as u32;
            let mut out = Vec::with_capacity(ordinals.len());
            for &ordinal in ordinals {
                if ordinal >= total {
                    out.push(None);
                } else {
                    out.push(Some(self.get_id_by_ordinal(ordinal)?));
                }
            }
            return Ok(out);
        }
        let mut out = Vec::with_capacity(ordinals.len());
        for &ordinal in ordinals {
            let exists = self.get_seqloc(ordinal as usize)?.is_some();
            if !exists {
                out.push(None);
                continue;
            }
            out.push(Some(self.get_id_by_ordinal(ordinal)?));
        }
        Ok(out)
    }

    /// Decode an ID from already-loaded bytes.
    pub fn get_id_loaded(&self, locs: &[Loc]) -> Result<String, &'static str>
    {
        let _ = locs;
        Err("Direct loaded id-by-loc access is no longer supported")
    }

    /// Return the total number of sequences in the file.
    pub fn sequence_count(&mut self) -> usize
    {
        self.len()
    }

    /// Alias for [`Sfasta::sequence_count`].
    pub fn len(&mut self) -> usize
    {
        if let Some(record_groups) = &self.record_groups {
            return record_groups.len();
        }
        let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        self.seqlocs.as_mut().unwrap().len(&mut buf)
    }

    pub fn is_empty(&mut self) -> bool
    {
        self.len() == 0
    }

    // Get length from SeqLoc (only for sequence)
    /// Return the sequence length for a `SeqLoc`.
    pub fn seqloc_len(&self, seqloc: &SeqLoc) -> usize
    {
        if seqloc.has_fixed_sequence() {
            seqloc.fixed_sequence_len as usize
        } else {
            seqloc
                .get_sequence()
                .iter()
                .map(|loc| loc.len as usize)
                .sum()
        }
    }

    /// Return the sequence length for one ordinal.
    pub fn sequence_len_by_ordinal(
        &mut self,
        ordinal: u32,
    ) -> Result<Option<usize>, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .sequence_len_by_ordinal(&mut buf, ordinal)
                .map_err(|_| "Unable to decode record-group sequence length");
        }
        let Some(seqloc) = self.get_seqloc(ordinal as usize)? else {
            return Ok(None);
        };
        Ok(Some(self.seqloc_len(&seqloc)))
    }

    /// Return the sequence lengths for many ordinals.
    pub fn sequence_lens_by_ordinals(
        &mut self,
        ordinals: &[u32],
    ) -> Result<Vec<Option<usize>>, &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            return self
                .record_groups
                .as_mut()
                .unwrap()
                .sequence_lens_by_ordinals(&mut buf, ordinals)
                .map_err(|_| "Unable to decode record-group sequence lengths");
        }
        let mut out = Vec::with_capacity(ordinals.len());
        for &ordinal in ordinals {
            out.push(self.sequence_len_by_ordinal(ordinal)?);
        }
        Ok(out)
    }

    /// Validate every payload page in the optional ordinal-length
    /// sidecar. Legacy files and archives which omitted it are valid
    /// no-ops.
    pub fn validate_ordinal_length_index(&mut self)
    -> Result<(), &'static str>
    {
        if self.record_groups.is_some() {
            let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
            self.record_groups
                .as_mut()
                .unwrap()
                .validate_ordinal_length_index(&mut buf)
                .map_err(|_| "Unable to validate ordinal-length index")?;
        }
        Ok(())
    }

    // Get length from SeqLoc (only for sequence)
    // Immutable for preloaded datasets
    // NOTE: seqloc length helpers are intentionally explicit.
    // pub fn seqloc_len_loaded(&self, seqloc: &SeqLoc) -> usize {
    // let seqlocs = self.seqlocs.as_ref().unwrap();
    // seqloc.len_loaded(seqlocs, self.parameters.block_size)
    // }
    //
    // pub fn is_empty(&self) -> bool {
    // self.len() == 0
    // }

    /// Get the ith seqloc in the file
    /// Retrieve a single `SeqLoc` by ordinal index.
    pub fn get_seqloc(
        &mut self,
        i: usize,
    ) -> Result<Option<SeqLoc>, &'static str>
    {
        if self.record_groups.is_some() {
            let _ = i;
            return Err(
                "SeqLoc access is not available for record-group files",
            );
        }
        // assert!(i < self.len(), "Index out of bounds");
        assert!(i < u32::MAX as usize, "Index out of bounds");

        let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        self.seqlocs
            .as_mut()
            .unwrap()
            .get_seqloc(&mut buf, i as u32)
    }

    /// Get all seqlocs
    /// Preload all `SeqLoc`s into memory.
    pub fn get_seqlocs(&mut self) -> Result<(), &'static str>
    {
        if self.record_groups.is_some() {
            return Ok(());
        }
        let mut buf = &mut *self.buf.as_ref().unwrap().write().unwrap();
        self.seqlocs.as_mut().unwrap().get_all_seqlocs(&mut buf)
    }

    /// This is more expensive than getting it from the seqlocs
    /// Return the number of entries in the ID index.
    pub fn index_len(&self) -> Result<usize, &'static str>
    {
        if let Some(record_groups) = &self.record_groups {
            return Ok(record_groups.len());
        }
        if self.index.is_none() {
            return Err("Index does not exist");
        }

        Ok(self.index.as_ref().unwrap().len())
    }

    /// Returns page-id-based offsets for on-disk ID index pages.
    /// This supports async page loaders that resolve bytes by page
    /// id.
    /// Return raw on-disk page metadata for the ID index.
    pub fn id_index_pages(&self) -> Option<Vec<(u64, u64, usize)>>
    {
        self.index.as_ref().and_then(|index| match &index.storage {
            IdIndexStorage::OnDisk { pages, .. } => Some(
                pages
                    .iter()
                    .map(|page| (page.page_id, page.byte_offset, page.byte_len))
                    .collect(),
            ),
            IdIndexStorage::Pending(_) => None,
        })
    }

    /// Load the ID index into memory if it is not already present.
    pub fn index_load(&mut self) -> Result<(), &'static str>
    {
        if self.record_groups.is_some() {
            return Ok(());
        }
        if self.index.is_none() {
            return Err("Index does not exist");
        }

        // Placeholder index is already in-memory and requires no explicit
        // load/build step.
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum SfastaSessionReader
{
    Pread(PreadReader),
    Mmap(MmapReader),
}

impl Read for SfastaSessionReader
{
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize>
    {
        match self {
            Self::Pread(reader) => reader.read(output),
            Self::Mmap(reader) => reader.read(output),
        }
    }
}

impl BufRead for SfastaSessionReader
{
    fn fill_buf(&mut self) -> io::Result<&[u8]>
    {
        match self {
            Self::Pread(reader) => reader.fill_buf(),
            Self::Mmap(reader) => reader.fill_buf(),
        }
    }

    fn consume(&mut self, amount: usize)
    {
        match self {
            Self::Pread(reader) => reader.consume(amount),
            Self::Mmap(reader) => reader.consume(amount),
        }
    }
}

impl Seek for SfastaSessionReader
{
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64>
    {
        match self {
            Self::Pread(reader) => reader.seek(position),
            Self::Mmap(reader) => reader.seek(position),
        }
    }
}

/// Persistent parallel reader for current record-group `.sfasta`
/// files.
///
/// The file header and record-group directory are parsed exactly
/// once. Parallel workers share that immutable metadata, create
/// independent decode caches, and clone the same already-open
/// positional reader or memory map. Replacing the pathname after
/// opening therefore cannot redirect later workers to a different
/// file.
pub struct SfastaReadSession
{
    worker_reader: SfastaSessionReader,
    coordinator_reader: SfastaSessionReader,
    coordinator: RecordGroupStore,
}

impl SfastaReadSession
{
    fn try_from_parsed_reader(
        reader: SfastaSessionReader,
        parsed: &Sfasta<'_>,
    ) -> Option<Self>
    {
        let coordinator = parsed.record_groups.as_ref()?.fresh_worker();
        Some(Self {
            worker_reader: reader.clone(),
            coordinator_reader: reader,
            coordinator,
        })
    }

    fn try_from_reader(
        reader: SfastaSessionReader,
    ) -> Result<Option<Self>, String>
    {
        let mut parsed = SfastaParser::open_from_buffer(reader.clone())?;
        let Some(coordinator) = parsed.record_groups.take() else {
            return Ok(None);
        };
        Ok(Some(Self {
            worker_reader: reader.clone(),
            coordinator_reader: reader,
            coordinator,
        }))
    }

    fn require_record_groups(session: Option<Self>) -> Result<Self, String>
    {
        session.ok_or_else(|| {
            "SfastaReadSession requires a current record-group file".to_string()
        })
    }

    /// Build a session from an already-open positional reader when
    /// the file uses the current record-group layout. The
    /// returned session and any other clones of `reader` share
    /// one open file description while keeping independent
    /// cursors.
    pub fn try_from_pread_reader(
        reader: PreadReader,
    ) -> Result<Option<Self>, String>
    {
        Self::try_from_reader(SfastaSessionReader::Pread(reader))
    }

    /// Build a session from an already-open positional reader.
    pub fn from_pread_reader(reader: PreadReader) -> Result<Self, String>
    {
        Self::require_record_groups(Self::try_from_pread_reader(reader)?)
    }

    /// Build a zero-I/O session over metadata already parsed from a
    /// clone of `reader`.
    ///
    /// The caller must ensure that `reader` is another cursor over
    /// the same opened file identity used by `parsed`. Immutable
    /// record-group metadata is shared with `parsed`; mutable
    /// decode caches remain independent.
    pub fn try_from_pread_reader_and_sfasta(
        reader: PreadReader,
        parsed: &Sfasta<'_>,
    ) -> Option<Self>
    {
        Self::try_from_parsed_reader(SfastaSessionReader::Pread(reader), parsed)
    }

    /// Build a session from an already-open memory map when the file
    /// uses the current record-group layout. The returned session
    /// and any other clones of `reader` retain the same mapping.
    pub fn try_from_mmap_reader(
        reader: MmapReader,
    ) -> Result<Option<Self>, String>
    {
        Self::try_from_reader(SfastaSessionReader::Mmap(reader))
    }

    /// Build a session from an already-open memory map.
    pub fn from_mmap_reader(reader: MmapReader) -> Result<Self, String>
    {
        Self::require_record_groups(Self::try_from_mmap_reader(reader)?)
    }

    /// Build a zero-I/O session over metadata already parsed from a
    /// clone of the supplied mapping.
    ///
    /// The caller must ensure that `reader` shares the mapping used
    /// by `parsed`. Immutable record-group metadata is shared,
    /// while mutable decode caches remain independent.
    pub fn try_from_mmap_reader_and_sfasta(
        reader: MmapReader,
        parsed: &Sfasta<'_>,
    ) -> Option<Self>
    {
        Self::try_from_parsed_reader(SfastaSessionReader::Mmap(reader), parsed)
    }

    /// Open a positional session when the file uses the current
    /// record-group layout, or return `None` for a valid
    /// legacy-layout file.
    pub fn try_open_pread<P: AsRef<std::path::Path>>(
        path: P,
    ) -> Result<Option<Self>, String>
    {
        let path = path.as_ref();
        let reader = PreadReader::open(path).map_err(|error| {
            format!("Unable to open file {}: {error}", path.display())
        })?;
        Self::try_from_pread_reader(reader)
    }

    /// Open a persistent session backed by positional reads.
    pub fn open_pread<P: AsRef<std::path::Path>>(
        path: P,
    ) -> Result<Self, String>
    {
        Self::require_record_groups(Self::try_open_pread(path)?)
    }

    /// Open a persistent session backed by one shared read-only
    /// mapping.
    ///
    /// The mapped file must remain immutable and must not be
    /// truncated while the session is alive. Atomic replacement
    /// of its pathname is safe: the session retains the
    /// already-open mapping.
    pub fn open_mmap<P: AsRef<std::path::Path>>(path: P)
    -> Result<Self, String>
    {
        Self::require_record_groups(Self::try_open_mmap(path)?)
    }

    /// Open a shared memory-mapped session when the file uses the
    /// current record-group layout, or return `None` for a valid
    /// legacy-layout file.
    pub fn try_open_mmap<P: AsRef<std::path::Path>>(
        path: P,
    ) -> Result<Option<Self>, String>
    {
        let path = path.as_ref();
        let reader = MmapReader::open(path).map_err(|error| {
            format!("Unable to memory-map file {}: {error}", path.display())
        })?;
        Self::try_from_mmap_reader(reader)
    }

    /// Open a persistent memory-mapped session with random-access
    /// advice.
    ///
    /// On Unix this applies `MADV_RANDOM` to the shared mapping. The
    /// same immutability and truncation requirements as
    /// [`Self::open_mmap`] apply.
    pub fn open_mmap_random<P: AsRef<std::path::Path>>(
        path: P,
    ) -> Result<Self, String>
    {
        Self::require_record_groups(Self::try_open_mmap_random(path)?)
    }

    /// Open a randomly-advised shared memory-mapped session when the
    /// file uses the current record-group layout, or return
    /// `None` for a valid legacy-layout file.
    pub fn try_open_mmap_random<P: AsRef<std::path::Path>>(
        path: P,
    ) -> Result<Option<Self>, String>
    {
        let path = path.as_ref();
        let reader = MmapReader::open_random(path).map_err(|error| {
            format!(
                "Unable to memory-map file {} with random advice: {error}",
                path.display(),
            )
        })?;
        Self::try_from_mmap_reader(reader)
    }

    /// Number of records in the opened file.
    pub fn len(&self) -> usize
    {
        self.coordinator.len()
    }

    /// Whether the opened file contains no records.
    pub fn is_empty(&self) -> bool
    {
        self.len() == 0
    }

    /// Whether the opened file contains FASTQ quality scores.
    pub fn has_quality_scores(&self) -> bool
    {
        self.coordinator.has_qualities()
    }

    /// Set the per-lane decoded cache budget used by the coordinator
    /// and all subsequently forked workers.
    pub fn set_decoded_lane_cache_max_bytes(&mut self, max_bytes: usize)
    {
        self.coordinator.set_decoded_lane_cache_max_bytes(max_bytes);
    }

    /// Return the per-lane decoded cache budget.
    pub fn decoded_lane_cache_max_bytes(&self) -> usize
    {
        self.coordinator.decoded_lane_cache_max_bytes()
    }

    /// Set the decoded ordinal-length page-cache budget used by the
    /// coordinator and subsequently forked workers.
    pub fn set_ordinal_length_cache_max_bytes(&mut self, max_bytes: usize)
    {
        self.coordinator
            .set_ordinal_length_cache_max_bytes(max_bytes);
    }

    /// Return the ordinal-length page-cache budget when present.
    pub fn ordinal_length_cache_max_bytes(&self) -> Option<usize>
    {
        self.coordinator.ordinal_length_cache_max_bytes()
    }

    /// Retrieve full sequence bytes for many IDs in parallel.
    pub fn get_sequence_bytes_by_ids_parallel<I>(
        &mut self,
        ids: &[I],
        threads: usize,
    ) -> Result<Vec<Option<Vec<u8>>>, String>
    where
        I: AsRef<str>,
    {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if let Some((unique, scatter)) = deduplicate_id_inputs(ids) {
            let output =
                self.get_sequence_bytes_by_ids_parallel(&unique, threads)?;
            return Ok(scatter_cloned_results(&output, &scatter));
        }
        let requested_threads =
            if threads == 0 || ids.len() < PARALLEL_ID_MIN_BATCH {
                1
            } else {
                threads.min(ids.len())
            };
        let strings = ids
            .iter()
            .map(|id| id.as_ref().to_string())
            .collect::<Vec<_>>();
        let borrowed = strings.iter().map(String::as_str).collect::<Vec<_>>();
        if requested_threads == 1 {
            return self
                .coordinator
                .sequence_bytes_by_ids(&mut self.coordinator_reader, &borrowed)
                .map_err(|why| why.to_string());
        }

        let queries = strings.iter().cloned().enumerate().collect::<Vec<_>>();
        let chunks = plan_record_group_id_chunks(
            &mut self.coordinator,
            &mut self.coordinator_reader,
            &queries,
            requested_threads,
        )?;
        if excessive_id_candidate_amplification(&chunks, ids.len()) {
            return self
                .coordinator
                .sequence_bytes_by_ids(&mut self.coordinator_reader, &borrowed)
                .map_err(|why| why.to_string());
        }
        let candidates = self.run_id_candidate_workers(
            chunks,
            record_group_byte_candidate_worker,
        )?;
        Ok(merge_candidate_output(candidates, ids.len()))
    }

    /// Retrieve full records for many IDs in parallel.
    pub fn get_sequence_by_ids_parallel<I>(
        &mut self,
        ids: &[I],
        threads: usize,
    ) -> Result<Vec<Option<Sequence>>, String>
    where
        I: AsRef<str>,
    {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if let Some((unique, scatter)) = deduplicate_id_inputs(ids) {
            let output = self.get_sequence_by_ids_parallel(&unique, threads)?;
            return Ok(scatter_cloned_results(&output, &scatter));
        }
        let requested_threads =
            if threads == 0 || ids.len() < PARALLEL_ID_MIN_BATCH {
                1
            } else {
                threads.min(ids.len())
            };
        let strings = ids
            .iter()
            .map(|id| id.as_ref().to_string())
            .collect::<Vec<_>>();
        let borrowed = strings.iter().map(String::as_str).collect::<Vec<_>>();
        if requested_threads == 1 {
            return self
                .coordinator
                .sequences_by_ids(&mut self.coordinator_reader, &borrowed)
                .map_err(|why| why.to_string());
        }

        let queries = strings.iter().cloned().enumerate().collect::<Vec<_>>();
        let chunks = plan_record_group_id_chunks(
            &mut self.coordinator,
            &mut self.coordinator_reader,
            &queries,
            requested_threads,
        )?;
        if excessive_id_candidate_amplification(&chunks, ids.len()) {
            return self
                .coordinator
                .sequences_by_ids(&mut self.coordinator_reader, &borrowed)
                .map_err(|why| why.to_string());
        }
        let candidates = self
            .run_id_candidate_workers(chunks, record_group_candidate_worker)?;
        Ok(merge_candidate_output(candidates, ids.len()))
    }

    /// Retrieve ID-addressed subsequences in parallel.
    pub fn get_sequence_slices_by_ids_parallel(
        &mut self,
        requests: &[SequenceSliceRequest<'_>],
        threads: usize,
    ) -> Result<Vec<Option<Vec<u8>>>, String>
    {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let requested_threads =
            if threads == 0 || requests.len() < PARALLEL_ID_MIN_BATCH {
                1
            } else {
                threads.min(requests.len())
            };
        let owned = requests
            .iter()
            .map(|request| (request.id.to_string(), request.start, request.end))
            .collect::<Vec<_>>();
        if requested_threads == 1 {
            let borrowed = owned
                .iter()
                .map(|(id, start, end)| (id.as_str(), *start, *end))
                .collect::<Vec<_>>();
            return self
                .coordinator
                .sequence_windows_by_ids(
                    &mut self.coordinator_reader,
                    &borrowed,
                )
                .map_err(|why| why.to_string());
        }

        let id_queries = owned
            .iter()
            .enumerate()
            .map(|(index, (id, _, _))| (index, id.clone()))
            .collect::<Vec<_>>();
        let chunks = plan_record_group_id_chunks(
            &mut self.coordinator,
            &mut self.coordinator_reader,
            &id_queries,
            requested_threads,
        )?;
        if excessive_id_candidate_amplification(&chunks, requests.len()) {
            let borrowed = owned
                .iter()
                .map(|(id, start, end)| (id.as_str(), *start, *end))
                .collect::<Vec<_>>();
            return self
                .coordinator
                .sequence_windows_by_ids(
                    &mut self.coordinator_reader,
                    &borrowed,
                )
                .map_err(|why| why.to_string());
        }
        let chunks = chunks
            .into_iter()
            .map(|chunk| {
                chunk
                    .into_iter()
                    .map(|query| {
                        let (_, start, end) = &owned[query.output_index];
                        RecordGroupSliceCandidateQuery {
                            output_index: query.output_index,
                            id: query.id,
                            ordinal: query.ordinal,
                            start: *start,
                            end: *end,
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let chunks =
            rebalance_record_group_slice_chunks(chunks, requested_threads);
        let candidates = self.run_slice_candidate_workers(chunks)?;
        Ok(merge_candidate_output(candidates, requests.len()))
    }

    /// Retrieve ordinal-addressed subsequences in parallel without
    /// touching the ID hash index or ID/header lanes.
    pub fn get_sequence_slices_by_ordinals_parallel(
        &mut self,
        requests: &[OrdinalSequenceSliceRequest],
        threads: usize,
    ) -> Result<Vec<Option<Vec<u8>>>, String>
    {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let requested_threads = if threads == 0 { 1 } else { threads };
        if requested_threads == 1 {
            let grouped = requests
                .iter()
                .map(|request| (request.ordinal, request.start, request.end))
                .collect::<Vec<_>>();
            return self
                .coordinator
                .sequence_windows_by_ordinals(
                    &mut self.coordinator_reader,
                    &grouped,
                )
                .map_err(|why| why.to_string());
        }

        let indexed = requests.iter().copied().enumerate().collect::<Vec<_>>();
        let chunks =
            partition_ordinal_slice_requests(indexed, requested_threads);
        let mut handles = Vec::with_capacity(chunks.len());
        for chunk in chunks.into_iter().filter(|chunk| !chunk.is_empty()) {
            let reader = self.worker_reader.clone();
            let store = self.coordinator.fresh_worker();
            handles.push(std::thread::spawn(move || {
                record_group_ordinal_slice_worker(reader, store, chunk)
            }));
        }
        let mut output = vec![None; requests.len()];
        for handle in handles {
            let batch = handle
                .join()
                .map_err(|_| "ordinal slice worker panicked".to_string())??;
            for (index, sequence) in batch {
                output[index] = sequence;
            }
        }
        Ok(output)
    }

    fn run_id_candidate_workers<T: Send + 'static>(
        &self,
        chunks: Vec<Vec<RecordGroupCandidateQuery>>,
        worker: fn(
            SfastaSessionReader,
            RecordGroupStore,
            Vec<RecordGroupCandidateQuery>,
        ) -> Result<Vec<(usize, u32, Option<T>)>, String>,
    ) -> Result<Vec<(usize, Option<T>)>, String>
    {
        let chunks = chunks
            .into_iter()
            .filter(|chunk| !chunk.is_empty())
            .collect::<Vec<_>>();
        if chunks.is_empty() {
            return Ok(Vec::new());
        }
        if chunks.len() == 1 {
            return worker(
                self.worker_reader.clone(),
                self.coordinator.fresh_worker(),
                chunks.into_iter().next().unwrap(),
            )
            .map(merge_exact_candidate_results);
        }

        let mut handles = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let reader = self.worker_reader.clone();
            let store = self.coordinator.fresh_worker();
            handles
                .push(std::thread::spawn(move || worker(reader, store, chunk)));
        }
        let mut candidates = Vec::new();
        for handle in handles {
            let mut batch = handle
                .join()
                .map_err(|_| "record-group worker panicked".to_string())??;
            candidates.append(&mut batch);
        }
        Ok(merge_exact_candidate_results(candidates))
    }

    fn run_slice_candidate_workers(
        &self,
        chunks: Vec<Vec<RecordGroupSliceCandidateQuery>>,
    ) -> Result<Vec<(usize, Option<Vec<u8>>)>, String>
    {
        let chunks = chunks
            .into_iter()
            .filter(|chunk| !chunk.is_empty())
            .collect::<Vec<_>>();
        if chunks.is_empty() {
            return Ok(Vec::new());
        }
        if chunks.len() == 1 {
            return record_group_slice_candidate_worker(
                self.worker_reader.clone(),
                self.coordinator.fresh_worker(),
                chunks.into_iter().next().unwrap(),
            )
            .map(merge_exact_candidate_results);
        }

        let mut handles = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let reader = self.worker_reader.clone();
            let store = self.coordinator.fresh_worker();
            handles.push(std::thread::spawn(move || {
                record_group_slice_candidate_worker(reader, store, chunk)
            }));
        }
        let mut candidates = Vec::new();
        for handle in handles {
            let mut batch = handle.join().map_err(|_| {
                "record-group slice worker panicked".to_string()
            })??;
            candidates.append(&mut batch);
        }
        Ok(merge_exact_candidate_results(candidates))
    }

    #[cfg(test)]
    fn fresh_worker_shares_metadata(&self) -> bool
    {
        self.coordinator
            .shares_static_metadata_with(&self.coordinator.fresh_worker())
    }
}

fn merge_candidate_output<T>(
    results: Vec<(usize, Option<T>)>,
    output_len: usize,
) -> Vec<Option<T>>
{
    let mut output = (0..output_len).map(|_| None).collect::<Vec<_>>();
    for (index, value) in results {
        if value.is_some() || output[index].is_none() {
            output[index] = value;
        }
    }
    output
}

/// Collapse repeated ID queries before hash lookup and decode. This
/// matters most when an archive itself contains duplicate IDs:
/// without it, a batch can produce `query duplicates * archive
/// duplicates` candidate decodes.
fn deduplicate_id_inputs<I>(ids: &[I]) -> Option<(Vec<String>, Vec<usize>)>
where
    I: AsRef<str>,
{
    let mut positions = HashMap::<&str, usize>::with_capacity(ids.len());
    let mut unique = Vec::with_capacity(ids.len());
    let mut scatter = Vec::with_capacity(ids.len());
    for id in ids {
        let id = id.as_ref();
        let unique_index = match positions.get(id).copied() {
            Some(index) => index,
            None => {
                let index = unique.len();
                positions.insert(id, index);
                unique.push(id.to_string());
                index
            }
        };
        scatter.push(unique_index);
    }
    (unique.len() != ids.len()).then_some((unique, scatter))
}

fn scatter_cloned_results<T: Clone>(
    unique: &[Option<T>],
    scatter: &[usize],
) -> Vec<Option<T>>
{
    scatter
        .iter()
        .map(|&unique_index| unique[unique_index].clone())
        .collect()
}

/// Convenience entry points for opening files and running parallel
/// read helpers.
pub struct SfastaParser<'sfa>
{
    pub sfasta: Sfasta<'sfa>,
}

impl<'sfa> SfastaParser<'sfa>
{
    /// Read only the fixed SFASTA prefix and return its stored
    /// compression profile kind.
    ///
    /// This is intentionally much cheaper than [`Self::open`]:
    /// callers that only need compatibility information do not
    /// load indexes, block-store metadata, or the record-group
    /// directory.
    pub fn inspect_compression_profile<P: AsRef<std::path::Path>>(
        path: P,
    ) -> Result<CompressionProfileKind, String>
    {
        let file = std::fs::File::open(&path).map_err(|error| {
            format!("Unable to open file {}: {error}", path.as_ref().display())
        })?;
        Self::inspect_compression_profile_from_reader(file)
    }

    /// Read the fixed SFASTA prefix from an arbitrary reader.
    pub fn inspect_compression_profile_from_reader<R: Read>(
        mut input: R,
    ) -> Result<CompressionProfileKind, String>
    {
        let mut marker = [0u8; 6];
        input
            .read_exact(&mut marker)
            .map_err(|error| format!("Invalid SFASTA prefix: {error}"))?;
        if marker != *b"sfasta" {
            return Err(
                "Invalid SFASTA Format. File is missing sfasta magic bytes."
                    .to_string(),
            );
        }

        let version = read_u64_le(&mut input).map_err(|error| {
            format!("Error reading SFASTA version: {error}")
        })?;
        if version != SFASTA_FORMAT_VERSION {
            return Err(format!(
                "Invalid SFASTA Format. File is version {version} but this library only supports version {SFASTA_FORMAT_VERSION}",
            ));
        }

        read_profile_id(&mut input)
            .map_err(|error| format!("Error reading SFASTA profile: {error}"))
    }

    /// Convenience function to open a file and parse it.
    ///
    /// ```no_run
    /// # use libsfasta::prelude::*;
    /// let sfasta = SfastaParser::open("myfile.sfasta").unwrap();
    /// ```
    /// Open an `.sfasta` file from disk.
    pub fn open<P: AsRef<std::path::Path>>(
        path: P,
    ) -> Result<Sfasta<'sfa>, String>
    {
        let path = path.as_ref();
        let open_error = |error| {
            format!("Unable to open file {}: {error}", path.display())
        };
        let metadata = std::fs::metadata(path).map_err(open_error)?;
        if !metadata.is_file() {
            return Err(format!("Not an SFASTA file: {}", path.display()));
        }
        let file = std::fs::File::open(path).map_err(open_error)?;
        Self::open_from_buffer(std::io::BufReader::new(file))
    }

    /// Open an `.sfasta` file through one persistent read-only memory
    /// map.
    ///
    /// The resulting [`Sfasta`] owns the mapping for its full
    /// lifetime; no borrowed file handle or self-referential
    /// storage is involved. If the platform or filesystem rejects
    /// mapping, this transparently falls back to
    /// [`Self::open_pread`].
    ///
    /// A successfully mapped file must remain immutable and must not
    /// be truncated while the reader is alive. Concurrent mutation
    /// can make mapped access undefined behavior; truncation may
    /// terminate the process with `SIGBUS` on Unix. Use
    /// [`Self::open_pread`] when replacement or truncation is
    /// possible.
    pub fn open_mmap<P: AsRef<std::path::Path>>(
        path: P,
    ) -> Result<Sfasta<'sfa>, String>
    {
        let path = path.as_ref();
        match crate::io::MmapReader::open(path) {
            Ok(reader) => Self::open_from_buffer(reader),
            Err(error) => {
                log::debug!(
                    "Unable to memory-map {} ({error}); falling back to positional reads",
                    path.display(),
                );
                Self::open_pread(path)
            }
        }
    }

    /// Open an `.sfasta` file through one persistent read-only memory
    /// map with random-access advice.
    ///
    /// On Unix this requests `MADV_RANDOM` for the mapping so the
    /// kernel does not speculate that future page faults will be
    /// sequential. Other platforms retain the operating system's
    /// normal mapping policy. If mapping or applying the advice
    /// fails, this transparently falls back to
    /// [`Self::open_pread`].
    ///
    /// A successfully mapped file must remain immutable and must not
    /// be truncated while the reader is alive. Concurrent mutation
    /// can make mapped access undefined behavior; truncation may
    /// terminate the process with `SIGBUS` on Unix. Use
    /// [`Self::open_pread`] when replacement or truncation is
    /// possible.
    pub fn open_mmap_random<P: AsRef<std::path::Path>>(
        path: P,
    ) -> Result<Sfasta<'sfa>, String>
    {
        let path = path.as_ref();
        match crate::io::MmapReader::open_random(path) {
            Ok(reader) => Self::open_from_buffer(reader),
            Err(error) => {
                log::debug!(
                    "Unable to memory-map {} with random advice ({error}); falling back to positional reads",
                    path.display(),
                );
                Self::open_pread(path)
            }
        }
    }

    /// Open an `.sfasta` file through an owning positional-read
    /// cursor.
    ///
    /// This avoids descriptor `seek` calls on Unix and retains one
    /// file handle for the parser lifetime. Platforms without a
    /// true positional read use a synchronized normal file seek/read
    /// fallback.
    pub fn open_pread<P: AsRef<std::path::Path>>(
        path: P,
    ) -> Result<Sfasta<'sfa>, String>
    {
        let path = path.as_ref();
        let reader = crate::io::PreadReader::open(path).map_err(|error| {
            format!("Unable to open file {}: {error}", path.display())
        })?;
        Self::open_from_buffer(reader)
    }

    // NOTE: parallel load path can be revisited if needed.
    /// Open an `.sfasta` reader from any `Read + Seek` buffer.
    pub fn open_from_buffer<R>(mut in_buf: R) -> Result<Sfasta<'sfa>, String>
    where
        R: 'sfa + Read + Seek + Send + Sync + BufRead,
    {
        // Confirm buffer is a reasonable size. 128 is random but maybe
        // acceptable size...
        let buffer_length = in_buf
            .seek(SeekFrom::End(0))
            .map_err(|error| format!("Unable to determine SFASTA length: {error}"))?;
        if buffer_length < 128 {
            return Result::Err(
                "File is too small to be a valid SFASTA".to_string(),
            );
        }

        in_buf
            .seek(SeekFrom::Start(0))
            .map_err(|error| format!("Unable to rewind SFASTA input: {error}"))?;

        let mut sfasta_marker: [u8; 6] = [0; 6];
        match in_buf.read_exact(&mut sfasta_marker) {
            Ok(_) => (),
            Err(x) => return Result::Err(format!("Invalid file. {x}")),
        };

        log::info!("Sfasta marker present");

        if sfasta_marker != "sfasta".as_bytes() {
            return Result::Err(
                "Invalid SFASTA Format. File is missing sfasta magic bytes."
                    .to_string(),
            );
        }

        let version = match read_u64_le(&mut in_buf) {
            Ok(x) => x,
            Err(y) => {
                return Err(format!("Error reading SFASTA version: {y}"));
            }
        };
        if version != SFASTA_FORMAT_VERSION {
            return Result::Err(format!(
                "Invalid SFASTA Format. File is version {} but this library only supports version 1",
                version
            ));
        }

        let (
            compression_profile,
            directory,
            parameters,
            metadata,
            compression_profiles,
        ) = parse_header_with_profile(&mut in_buf).map_err(|x| {
            format!("Unsupported SFASTA header layout for version 1: {x}")
        })?;
        let default_profile = CompressionProfile::preset_default();
        let active_profile = compression_profiles
            .get(usize::from(compression_profile.to_u8()))
            .or_else(|| compression_profiles.first())
            .unwrap_or(&default_profile);

        // NOTE: with future versioned formats, parsing should be branched
        // here. different things when we inevitabily introduce
        // incompatabilities...

        let mut sfasta = Sfasta {
            version,
            compression_profile,
            parameters: Some(parameters),
            metadata: Some(metadata),
            ..Default::default()
        };

        match directory.sanity_check(buffer_length) {
            Ok(_) => (),
            Err(x) => {
                return Result::Err(format!("Invalid SFASTA directory: {x}"));
            }
        }

        sfasta.directory = directory.into();

        if sfasta.directory.seqlocs_loc.is_none()
            && let Some(record_groups_loc) = sfasta.directory.sequences_loc
        {
            let record_groups = RecordGroupStore::from_reader(
                &mut in_buf,
                record_groups_loc.get(),
            )
            .map_err(|x| format!("Error reading SFASTA record groups: {x}"))?;
            sfasta.record_groups = Some(record_groups);
            sfasta.buf = Some(RwLock::new(Box::new(in_buf)));
            log::info!("Record-group file open complete");
            return Ok(sfasta);
        }

        log::info!("Loading Index");
        if let Some(index_loc) = sfasta.directory.index_loc {
            let index = IdIndex::from_buffer(&mut in_buf, index_loc.get())
                .map_err(|x| format!("Error reading SFASTA id index: {x}"))?;
            sfasta.index = Some(index);
        } else {
            sfasta.index = None;
        }

        let seqlocs_loc = sfasta.directory.seqlocs_loc.ok_or_else(|| {
            "Invalid SFASTA directory: missing SeqLocs section".to_string()
        })?;
        log::info!("SeqLocs");
        let seqlocs =
            match SeqLocsStore::from_existing(seqlocs_loc.get(), &mut in_buf) {
                Ok(x) => x,
                Err(y) => {
                    return Result::Err(format!(
                        "Error reading SFASTA seqlocs: {y}"
                    ));
                }
            };
        sfasta.seqlocs = Some(seqlocs);

        let sequences_loc =
            sfasta.directory.sequences_loc.ok_or_else(|| {
                "Invalid SFASTA directory: missing sequence blocks section"
                    .to_string()
            })?;
        let sequenceblocks =
            BytesBlockStore::from_buffer_with_compression_config(
                &mut in_buf,
                sequences_loc.get(),
                Some(&active_profile.data.sequence),
            );

        if sequenceblocks.is_err() {
            return Result::Err(format!(
                "Error reading SFASTA sequence blocks: {:?}",
                sequenceblocks.err()
            ));
        }

        sfasta.sequenceblocks = Some(sequenceblocks.unwrap());

        if let Some(scores_loc) = sfasta.directory.scores_loc {
            let scoresblocks =
                BytesBlockStore::from_buffer_with_compression_config(
                    &mut in_buf,
                    scores_loc.get(),
                    Some(&active_profile.data.quality),
                );

            if scoresblocks.is_err() {
                return Result::Err(format!(
                    "Error reading SFASTA score blocks: {:?}",
                    scoresblocks.err()
                ));
            }

            sfasta.scoresblocks = Some(scoresblocks.unwrap());
        }

        log::info!("Opening Headers");
        if let Some(headers_loc) = sfasta.directory.headers_loc {
            let headers =
                match StringBlockStore::from_buffer_with_compression_config(
                    &mut in_buf,
                    headers_loc.get(),
                    Some(&active_profile.data.headers),
                ) {
                    Ok(x) => x,
                    Err(y) => {
                        return Result::Err(format!(
                            "Error reading SFASTA headers - StringBlockStore: {y}"
                        ));
                    }
                };

            sfasta.headers = Some(headers);
        }

        log::info!("Opening IDs");
        if let Some(ids_loc) = sfasta.directory.ids_loc {
            let ids =
                match OrdinalIdStore::from_buffer(ids_loc.get(), &mut in_buf) {
                    Ok(x) => x,
                    Err(y) => {
                        return Result::Err(format!(
                            "Error reading SFASTA ids: {y}"
                        ));
                    }
                };
            sfasta.ids = Some(ids);
        }

        log::info!("Opening Masking");
        if let Some(masking_loc) = sfasta.directory.masking_loc {
            sfasta.masking = match Masking::from_buffer_with_compression_config(
                &mut in_buf,
                masking_loc.get(),
                Some(&active_profile.data.masking),
            ) {
                Ok(x) => Some(x),
                Err(y) => {
                    return Result::Err(format!(
                        "Error reading SFASTA masking: {y}"
                    ));
                }
            };
        }

        log::info!("Storing buf");
        sfasta.buf = Some(RwLock::new(Box::new(in_buf)));

        log::info!("File open complete");
        Ok(sfasta)
    }

    /// Open a file and execute many ID lookups in parallel.
    ///
    /// This helper is the main "random indexing" entry point for
    /// workloads that issue many random ID lookups. It opens one
    /// reader handle per worker thread so internal mutable caches
    /// (sequence block cache, seqloc index page cache, etc.) stay
    /// thread-local. Record-group workers share the validated
    /// immutable group directory and create only fresh local
    /// decode caches. Parallel full-sequence byte retrieval by
    /// ID.
    pub fn get_sequence_bytes_by_ids_parallel<P, I>(
        path: P,
        ids: &[I],
        threads: usize,
        async_mode: bool,
    ) -> Result<Vec<Option<Vec<u8>>>, String>
    where
        P: AsRef<std::path::Path>,
        I: AsRef<str>,
    {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if let Some((unique, scatter)) = deduplicate_id_inputs(ids) {
            let output = Self::get_sequence_bytes_by_ids_parallel(
                path, &unique, threads, async_mode,
            )?;
            return Ok(scatter_cloned_results(&output, &scatter));
        }

        let requested_threads =
            if threads == 0 || ids.len() < PARALLEL_ID_MIN_BATCH {
                1
            } else {
                threads.min(ids.len())
            };
        let filename = path.as_ref().to_string_lossy().to_string();
        if let Some(mut session) = SfastaReadSession::try_open_pread(&filename)?
        {
            return session
                .get_sequence_bytes_by_ids_parallel(ids, requested_threads);
        }

        let queries = ids
            .iter()
            .enumerate()
            .map(|(index, id)| (index, id.as_ref().to_string()))
            .collect::<Vec<_>>();

        let all_results = if requested_threads == 1 {
            sfasta_id_worker_lookup_bytes(filename, queries, async_mode)?
        } else if let Some(plan) =
            record_group_id_chunks(&filename, &queries, requested_threads)?
        {
            let RecordGroupChunkPlan { store, chunks } = plan;
            let chunks = chunks
                .into_iter()
                .filter(|chunk| !chunk.is_empty())
                .collect::<Vec<_>>();
            let candidate_results = if chunks.is_empty() {
                Vec::new()
            } else if chunks.len() == 1 {
                sfasta_record_group_byte_candidate_worker(
                    filename,
                    store.fresh_worker(),
                    chunks.into_iter().next().unwrap(),
                )?
            } else {
                let mut handles = Vec::with_capacity(chunks.len());
                for chunk in chunks {
                    let filename = filename.clone();
                    let worker_store = store.fresh_worker();
                    handles.push(std::thread::spawn(move || {
                        sfasta_record_group_byte_candidate_worker(
                            filename,
                            worker_store,
                            chunk,
                        )
                    }));
                }

                let mut ordered = Vec::new();
                for handle in handles {
                    let mut batch = handle
                        .join()
                        .map_err(|_| "sequence worker panicked".to_string())?
                        .map_err(|why| why.to_string())?;
                    ordered.append(&mut batch);
                }
                ordered
            };
            merge_exact_candidate_results(candidate_results)
        } else {
            let legacy_ids = queries
                .iter()
                .map(|(_, id)| id.as_str())
                .collect::<Vec<_>>();
            let ordinals =
                resolve_legacy_ordinals(&filename, &legacy_ids, async_mode)?;
            let mut ordinal_requests = Vec::new();
            let mut output_indices = Vec::new();
            for ((output_index, _), ordinal) in
                queries.into_iter().zip(ordinals)
            {
                let Some(ordinal) = ordinal else {
                    continue;
                };
                output_indices.push(output_index);
                ordinal_requests.push(OrdinalSequenceSliceRequest {
                    ordinal,
                    start: 0,
                    end: u32::MAX,
                });
            }
            let sequences = Self::get_sequence_slices_by_ordinals_parallel(
                &filename,
                &ordinal_requests,
                requested_threads,
            )?;
            output_indices.into_iter().zip(sequences).collect()
        };

        let mut output = vec![None; ids.len()];
        for (idx, seq) in all_results {
            if seq.is_some() || output[idx].is_none() {
                output[idx] = seq;
            }
        }

        Ok(output)
    }

    /// Sample and fetch random windows in parallel from a file on
    /// disk.
    pub fn sample_sequence_windows_by_length_parallel<P>(
        path: P,
        count: usize,
        window_len: u32,
        min_len: u32,
        seed: u64,
        threads: usize,
    ) -> OrdinalSliceResult
    where
        P: AsRef<std::path::Path>,
    {
        let filename = path.as_ref().to_string_lossy().to_string();
        let file = std::fs::File::open(&filename)
            .map_err(|why| format!("Unable to open file {filename}: {why}"))?;

        #[cfg(unix)]
        advise_file(
            &file,
            nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
            &filename,
        );

        let in_buf = std::io::BufReader::new(file);
        let mut sfasta = SfastaParser::open_from_buffer(in_buf)?;
        let requests = sfasta
            .sample_windows_by_length(count, window_len, min_len, seed)
            .map_err(|why| why.to_string())?;
        let sequences = SfastaParser::get_sequence_slices_by_ordinals_parallel(
            &filename, &requests, threads,
        )?;
        Ok(requests.into_iter().zip(sequences).collect())
    }

    /// Sample and fetch random windows in parallel from a precomputed
    /// eligible pool.
    pub fn sample_sequence_windows_from_eligible_lengths_parallel<P>(
        path: P,
        eligible: &[OrdinalLength],
        count: usize,
        window_len: u32,
        seed: u64,
        threads: usize,
    ) -> OrdinalSliceResult
    where
        P: AsRef<std::path::Path>,
    {
        let filename = path.as_ref().to_string_lossy().to_string();
        let requests = sample_windows_from_eligible_lengths(
            eligible, count, window_len, seed,
        )
        .map_err(|why| why.to_string())?;
        let sequences = SfastaParser::get_sequence_slices_by_ordinals_parallel(
            &filename, &requests, threads,
        )?;
        Ok(requests.into_iter().zip(sequences).collect())
    }

    /// Parallel ordinal-addressed window retrieval from a file on
    /// disk.
    pub fn get_sequence_slices_by_ordinals_parallel<P>(
        path: P,
        requests: &[OrdinalSequenceSliceRequest],
        threads: usize,
    ) -> Result<Vec<Option<Vec<u8>>>, String>
    where
        P: AsRef<std::path::Path>,
    {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let requested_threads = if threads == 0 { 1 } else { threads };
        let filename = path.as_ref().to_string_lossy().to_string();
        if let Some(mut session) = SfastaReadSession::try_open_pread(&filename)?
        {
            return session.get_sequence_slices_by_ordinals_parallel(
                requests,
                requested_threads,
            );
        }
        let indexed = requests.iter().copied().enumerate().collect::<Vec<_>>();

        let all_results = if requested_threads == 1 {
            sfasta_ordinal_slice_worker(filename, indexed)?
        } else {
            let chunks =
                partition_ordinal_slice_requests(indexed, requested_threads);

            let mut handles = Vec::with_capacity(chunks.len());
            for chunk in chunks.into_iter().filter(|chunk| !chunk.is_empty()) {
                let filename = filename.clone();
                handles.push(std::thread::spawn(move || {
                    sfasta_ordinal_slice_worker(filename, chunk)
                }));
            }

            let mut ordered = Vec::new();
            for handle in handles {
                let mut batch = handle
                    .join()
                    .map_err(|_| "slice worker panicked".to_string())?
                    .map_err(|why| why.to_string())?;
                ordered.append(&mut batch);
            }

            ordered
        };

        let mut output = vec![None; requests.len()];
        for (idx, seq) in all_results {
            output[idx] = seq;
        }

        Ok(output)
    }

    /// Parallel ID-addressed window retrieval from a file on disk.
    pub fn get_sequence_slices_by_ids_parallel<P>(
        path: P,
        requests: &[SequenceSliceRequest<'_>],
        threads: usize,
        async_mode: bool,
    ) -> Result<Vec<Option<Vec<u8>>>, String>
    where
        P: AsRef<std::path::Path>,
    {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let requested_threads =
            if threads == 0 || requests.len() < PARALLEL_ID_MIN_BATCH {
                1
            } else {
                threads.min(requests.len())
            };
        let filename = path.as_ref().to_string_lossy().to_string();
        if let Some(mut session) = SfastaReadSession::try_open_pread(&filename)?
        {
            return session.get_sequence_slices_by_ids_parallel(
                requests,
                requested_threads,
            );
        }
        let indexed = requests
            .iter()
            .map(|req| (req.id.to_string(), req.start, req.end))
            .enumerate()
            .collect::<Vec<_>>();

        let id_queries = indexed
            .iter()
            .map(|(idx, (id, _, _))| (*idx, id.clone()))
            .collect::<Vec<_>>();
        let all_results = if requested_threads == 1 {
            sfasta_id_slice_worker(filename, indexed, async_mode)?
        } else if let Some(plan) =
            record_group_id_chunks(&filename, &id_queries, requested_threads)?
        {
            let RecordGroupChunkPlan { store, chunks } = plan;
            let chunks = chunks
                .into_iter()
                .map(|chunk| {
                    chunk
                        .into_iter()
                        .map(|query| {
                            let request = requests[query.output_index];
                            RecordGroupSliceCandidateQuery {
                                output_index: query.output_index,
                                id: query.id,
                                ordinal: query.ordinal,
                                start: request.start,
                                end: request.end,
                            }
                        })
                        .collect::<Vec<_>>()
                })
                .filter(|chunk| !chunk.is_empty())
                .collect::<Vec<_>>();
            let chunks =
                rebalance_record_group_slice_chunks(chunks, requested_threads);
            let candidate_results = if chunks.is_empty() {
                Vec::new()
            } else if chunks.len() == 1 {
                sfasta_record_group_slice_candidate_worker(
                    filename,
                    store.fresh_worker(),
                    chunks.into_iter().next().unwrap(),
                )?
            } else {
                let mut handles = Vec::with_capacity(chunks.len());
                for chunk in chunks {
                    let filename = filename.clone();
                    let worker_store = store.fresh_worker();
                    handles.push(std::thread::spawn(move || {
                        sfasta_record_group_slice_candidate_worker(
                            filename,
                            worker_store,
                            chunk,
                        )
                    }));
                }

                let mut ordered = Vec::new();
                for handle in handles {
                    let mut batch = handle
                        .join()
                        .map_err(|_| "slice worker panicked".to_string())?
                        .map_err(|why| why.to_string())?;
                    ordered.append(&mut batch);
                }
                ordered
            };
            merge_exact_candidate_results(candidate_results)
        } else {
            let legacy_ids = indexed
                .iter()
                .map(|(_, (id, _, _))| id.as_str())
                .collect::<Vec<_>>();
            let ordinals =
                resolve_legacy_ordinals(&filename, &legacy_ids, async_mode)?;
            let mut ordinal_requests = Vec::new();
            let mut output_indices = Vec::new();
            for ((output_index, (_, start, end)), ordinal) in
                indexed.into_iter().zip(ordinals)
            {
                let Some(ordinal) = ordinal else {
                    continue;
                };
                output_indices.push(output_index);
                ordinal_requests.push(OrdinalSequenceSliceRequest {
                    ordinal,
                    start,
                    end,
                });
            }
            let windows = Self::get_sequence_slices_by_ordinals_parallel(
                &filename,
                &ordinal_requests,
                requested_threads,
            )?;
            output_indices.into_iter().zip(windows).collect()
        };

        let mut output = vec![None; requests.len()];
        for (idx, seq) in all_results {
            if seq.is_some() || output[idx].is_none() {
                output[idx] = seq;
            }
        }

        Ok(output)
    }

    /// Parallel grouped k-mer retrieval from a file on disk.
    pub fn get_kmers_by_ordinals_grouped_parallel<P>(
        path: P,
        requests: &[OrdinalKmerGroupRequest],
        threads: usize,
    ) -> Result<Vec<Vec<Option<Vec<u8>>>>, String>
    where
        P: AsRef<std::path::Path>,
    {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let window_count =
            requests.iter().map(|request| request.starts.len()).sum();
        let mut windows = Vec::with_capacity(window_count);
        let mut mappings = Vec::with_capacity(requests.len());
        for request in requests {
            let mut request_mappings = Vec::with_capacity(request.starts.len());
            for &start in &request.starts {
                let Some(end) = start.checked_add(request.k) else {
                    request_mappings.push(None);
                    continue;
                };
                request_mappings.push(Some(windows.len()));
                windows.push(OrdinalSequenceSliceRequest {
                    ordinal: request.ordinal,
                    start,
                    end,
                });
            }
            mappings.push(request_mappings);
        }

        let mut decoded = Self::get_sequence_slices_by_ordinals_parallel(
            path, &windows, threads,
        )?;
        let mut output = Vec::with_capacity(requests.len());
        for (request, request_mappings) in requests.iter().zip(mappings) {
            let mut kmers = Vec::with_capacity(request.starts.len());
            for maybe_window_idx in request_mappings {
                let Some(window_idx) = maybe_window_idx else {
                    kmers.push(None);
                    continue;
                };
                kmers.push(
                    decoded[window_idx]
                        .take()
                        .filter(|bytes| bytes.len() == request.k as usize),
                );
            }
            output.push(kmers);
        }
        Ok(output)
    }

    /// Parallel full `Sequence` retrieval by ID from a file on disk.
    pub fn get_sequence_by_ids_parallel<P, I>(
        path: P,
        ids: &[I],
        threads: usize,
        async_mode: bool,
    ) -> Result<Vec<Option<Sequence>>, String>
    where
        P: AsRef<std::path::Path>,
        I: AsRef<str>,
    {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if let Some((unique, scatter)) = deduplicate_id_inputs(ids) {
            let output = Self::get_sequence_by_ids_parallel(
                path, &unique, threads, async_mode,
            )?;
            return Ok(scatter_cloned_results(&output, &scatter));
        }

        let requested_threads =
            if threads == 0 || ids.len() < PARALLEL_ID_MIN_BATCH {
                1
            } else {
                threads.min(ids.len())
            };
        let filename = path.as_ref().to_string_lossy().to_string();
        if let Some(mut session) = SfastaReadSession::try_open_pread(&filename)?
        {
            return session
                .get_sequence_by_ids_parallel(ids, requested_threads);
        }

        let queries = ids
            .iter()
            .enumerate()
            .map(|(index, id)| (index, id.as_ref().to_string()))
            .collect::<Vec<_>>();

        let all_results = if requested_threads == 1 {
            sfasta_id_worker_lookup(filename, queries, async_mode)?
        } else {
            if let Some(plan) =
                record_group_id_chunks(&filename, &queries, requested_threads)?
            {
                let RecordGroupChunkPlan { store, chunks } = plan;
                let chunks = chunks
                    .into_iter()
                    .filter(|chunk| !chunk.is_empty())
                    .collect::<Vec<_>>();
                let candidate_results = if chunks.is_empty() {
                    Vec::new()
                } else if chunks.len() == 1 {
                    sfasta_record_group_candidate_worker(
                        filename,
                        store.fresh_worker(),
                        chunks.into_iter().next().unwrap(),
                    )?
                } else {
                    let mut handles = Vec::with_capacity(chunks.len());
                    for chunk in chunks {
                        let filename = filename.clone();
                        let worker_store = store.fresh_worker();
                        handles.push(std::thread::spawn(move || {
                            sfasta_record_group_candidate_worker(
                                filename,
                                worker_store,
                                chunk,
                            )
                        }));
                    }

                    let mut ordered = Vec::new();
                    for handle in handles {
                        let mut batch = handle
                            .join()
                            .map_err(|_| "faidx worker panicked".to_string())?
                            .map_err(|why| why.to_string())?;
                        ordered.append(&mut batch);
                    }
                    ordered
                };
                merge_exact_candidate_results(candidate_results)
            } else {
                let chunk_len = queries.len().div_ceil(requested_threads);
                let chunks = queries
                    .chunks(chunk_len.max(1))
                    .map(|chunk| chunk.to_vec())
                    .collect::<Vec<_>>();
                let mut handles = Vec::with_capacity(chunks.len());
                for chunk in chunks {
                    let filename = filename.clone();
                    handles.push(std::thread::spawn(move || {
                        sfasta_id_worker_lookup(filename, chunk, async_mode)
                    }));
                }

                let mut ordered = Vec::new();
                for handle in handles {
                    let mut batch = handle
                        .join()
                        .map_err(|_| "faidx worker panicked".to_string())?
                        .map_err(|why| why.to_string())?;
                    ordered.append(&mut batch);
                }

                ordered
            }
        };

        let mut output = vec![None; ids.len()];
        for (idx, seq) in all_results {
            if seq.is_some() || output[idx].is_none() {
                output[idx] = seq;
            }
        }

        Ok(output)
    }
}

fn sfasta_id_worker_lookup(
    filename: String,
    ids: Vec<(usize, String)>,
    async_mode: bool,
) -> IndexedSequenceResult
{
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let file = std::fs::File::open(&filename)
        .map_err(|why| format!("Unable to open file {filename}: {why}"))?;

    #[cfg(unix)]
    advise_file(
        &file,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
        &filename,
    );

    let in_buf = std::io::BufReader::new(file.try_clone().map_err(|why| {
        format!("Unable to duplicate file descriptor for {filename}: {why}")
    })?);
    let mut sfasta = SfastaParser::open_from_buffer(in_buf)?;

    let strings = ids.iter().map(|(_, id)| id.clone()).collect::<Vec<_>>();
    let borrowed = strings.iter().map(String::as_str).collect::<Vec<_>>();

    let sequences = if async_mode && sfasta.record_groups.is_none() {
        let page_map = sfasta.id_index_pages().ok_or_else(|| {
            "ID index pages unavailable for async mode".to_string()
        })?;
        let mut index_pages = HashMap::with_capacity(page_map.len());
        page_map.into_iter().for_each(|(page_id, offset, len)| {
            index_pages.insert(page_id, (offset, len));
        });

        let mut fetch_page = {
            let file = file.try_clone().map_err(|why| {
                format!("Unable to duplicate file descriptor for async lookup: {why}")
            })?;
            let file = Arc::new(Mutex::new(file));
            let index_pages = index_pages;

            move |page_id| {
                let file = Arc::clone(&file);
                let page = index_pages.get(&page_id).copied();
                async move {
                    let Some((byte_offset, byte_len)) = page else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "Unknown index page",
                        ));
                    };

                    let mut file = file
                        .lock()
                        .map_err(|_| io::Error::other("file lock poisoned"))?;
                    let mut buffer = vec![0u8; byte_len];
                    file.seek(SeekFrom::Start(byte_offset))?;
                    file.read_exact(&mut buffer)?;
                    Ok(buffer)
                }
            }
        };

        futures::executor::block_on(
            sfasta.get_sequence_by_ids_async(&borrowed, &mut fetch_page),
        )
        .map_err(|why: &'static str| why.to_string())?
    } else {
        sfasta
            .get_sequence_by_ids(&borrowed)
            .map_err(|why| why.to_string())?
    };

    Ok(ids
        .into_iter()
        .zip(sequences)
        .map(|((idx, _), sequence)| (idx, sequence))
        .collect())
}

fn merge_exact_candidate_results<T>(
    mut candidates: Vec<(usize, u32, Option<T>)>,
) -> Vec<(usize, Option<T>)>
{
    candidates.sort_unstable_by_key(|(output_index, ordinal, _)| {
        (*output_index, *ordinal)
    });
    let mut out = Vec::new();
    let mut last_resolved = None;
    for (output_index, _, value) in candidates {
        if value.is_some() && last_resolved != Some(output_index) {
            out.push((output_index, value));
            last_resolved = Some(output_index);
        }
    }
    out
}

fn record_group_candidate_worker<R>(
    mut input: R,
    mut store: RecordGroupStore,
    queries: Vec<RecordGroupCandidateQuery>,
) -> IndexedCandidateSequenceResult
where
    R: Read + Seek,
{
    let requests = queries
        .iter()
        .map(|query| (query.id.as_str(), query.ordinal))
        .collect::<Vec<_>>();
    let sequences = store
        .sequences_by_id_candidates(&mut input, &requests)
        .map_err(|why| why.to_string())?;
    drop(requests);
    Ok(queries
        .into_iter()
        .zip(sequences)
        .map(|(query, sequence)| (query.output_index, query.ordinal, sequence))
        .collect())
}

fn record_group_byte_candidate_worker<R>(
    mut input: R,
    mut store: RecordGroupStore,
    queries: Vec<RecordGroupCandidateQuery>,
) -> IndexedCandidateBytesResult
where
    R: Read + Seek,
{
    let requests = queries
        .iter()
        .map(|query| (query.id.as_str(), query.ordinal))
        .collect::<Vec<_>>();
    let sequences = store
        .sequence_bytes_by_id_candidates(&mut input, &requests)
        .map_err(|why| why.to_string())?;
    drop(requests);
    Ok(queries
        .into_iter()
        .zip(sequences)
        .map(|(query, sequence)| (query.output_index, query.ordinal, sequence))
        .collect())
}

fn record_group_slice_candidate_worker<R>(
    mut input: R,
    mut store: RecordGroupStore,
    queries: Vec<RecordGroupSliceCandidateQuery>,
) -> IndexedCandidateBytesResult
where
    R: Read + Seek,
{
    let requests = queries
        .iter()
        .map(|query| (query.id.as_str(), query.ordinal, query.start, query.end))
        .collect::<Vec<_>>();
    let sequences = store
        .sequence_windows_by_id_candidates(&mut input, &requests)
        .map_err(|why| why.to_string())?;
    drop(requests);
    Ok(queries
        .into_iter()
        .zip(sequences)
        .map(|(query, sequence)| (query.output_index, query.ordinal, sequence))
        .collect())
}

fn record_group_ordinal_slice_worker<R>(
    mut input: R,
    mut store: RecordGroupStore,
    mut requests: Vec<(usize, OrdinalSequenceSliceRequest)>,
) -> IndexedBytesResult
where
    R: Read + Seek,
{
    requests.sort_by_key(|(idx, request)| {
        (request.ordinal, request.start, request.end, *idx)
    });
    let request_values = requests
        .iter()
        .map(|(_, request)| (request.ordinal, request.start, request.end))
        .collect::<Vec<_>>();
    let sequences = store
        .sequence_windows_by_ordinals(&mut input, &request_values)
        .map_err(|why| why.to_string())?;
    Ok(requests
        .into_iter()
        .zip(sequences)
        .map(|((idx, _), sequence)| (idx, sequence))
        .collect())
}

fn sfasta_record_group_candidate_worker(
    filename: String,
    store: RecordGroupStore,
    queries: Vec<RecordGroupCandidateQuery>,
) -> IndexedCandidateSequenceResult
{
    if queries.is_empty() {
        return Ok(Vec::new());
    }

    let file = std::fs::File::open(&filename)
        .map_err(|why| format!("Unable to open file {filename}: {why}"))?;

    #[cfg(unix)]
    advise_file(
        &file,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
        &filename,
    );

    record_group_candidate_worker(std::io::BufReader::new(file), store, queries)
}

fn sfasta_record_group_byte_candidate_worker(
    filename: String,
    store: RecordGroupStore,
    queries: Vec<RecordGroupCandidateQuery>,
) -> IndexedCandidateBytesResult
{
    if queries.is_empty() {
        return Ok(Vec::new());
    }

    let file = std::fs::File::open(&filename)
        .map_err(|why| format!("Unable to open file {filename}: {why}"))?;

    #[cfg(unix)]
    advise_file(
        &file,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
        &filename,
    );

    record_group_byte_candidate_worker(
        std::io::BufReader::new(file),
        store,
        queries,
    )
}

fn sfasta_record_group_slice_candidate_worker(
    filename: String,
    store: RecordGroupStore,
    queries: Vec<RecordGroupSliceCandidateQuery>,
) -> IndexedCandidateBytesResult
{
    if queries.is_empty() {
        return Ok(Vec::new());
    }

    let file = std::fs::File::open(&filename)
        .map_err(|why| format!("Unable to open file {filename}: {why}"))?;

    #[cfg(unix)]
    advise_file(
        &file,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
        &filename,
    );

    record_group_slice_candidate_worker(
        std::io::BufReader::new(file),
        store,
        queries,
    )
}

fn record_group_id_chunks(
    filename: &str,
    queries: &[(usize, String)],
    threads: usize,
) -> Result<Option<RecordGroupChunkPlan>, String>
{
    let file = std::fs::File::open(filename)
        .map_err(|why| format!("Unable to open file {filename}: {why}"))?;
    let mut sfasta =
        SfastaParser::open_from_buffer(std::io::BufReader::new(file))?;
    let Some(mut store) = sfasta.record_groups.take() else {
        return Ok(None);
    };
    let chunks = {
        let mut buf = sfasta.buf.as_ref().unwrap().write().unwrap();
        plan_record_group_id_chunks(&mut store, &mut *buf, queries, threads)?
    };

    Ok(Some(RecordGroupChunkPlan { store, chunks }))
}

fn plan_record_group_id_chunks<R>(
    store: &mut RecordGroupStore,
    input: &mut R,
    queries: &[(usize, String)],
    threads: usize,
) -> Result<Vec<Vec<RecordGroupCandidateQuery>>, String>
where
    R: Read + Seek,
{
    let strings = queries
        .iter()
        .map(|(_, id)| id.as_str())
        .collect::<Vec<_>>();
    let hits = store
        .lookup_query_hits_by_group(input, &strings)
        .map_err(|why| why.to_string())?;

    let mut by_group: HashMap<usize, Vec<RecordGroupCandidateQuery>> =
        HashMap::new();
    for RecordGroupQueryHit {
        query_index,
        group_index,
        ordinal,
    } in hits
    {
        let (original_index, id) = &queries[query_index];
        by_group.entry(group_index).or_default().push(
            RecordGroupCandidateQuery {
                output_index: *original_index,
                id: id.clone(),
                ordinal,
            },
        );
    }

    let mut groups = by_group.into_values().collect::<Vec<_>>();
    groups.sort_by_key(|group| Reverse(group.len()));

    let mut chunks = vec![Vec::new(); threads.max(1)];
    let mut loads = vec![0usize; chunks.len()];
    for mut group in groups {
        let target = loads
            .iter()
            .enumerate()
            .min_by_key(|(_, load)| **load)
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        loads[target] += group.len();
        chunks[target].append(&mut group);
    }

    Ok(chunks)
}

fn sfasta_id_worker_lookup_bytes(
    filename: String,
    ids: Vec<(usize, String)>,
    async_mode: bool,
) -> IndexedBytesResult
{
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let file = std::fs::File::open(&filename)
        .map_err(|why| format!("Unable to open file {filename}: {why}"))?;

    #[cfg(unix)]
    advise_file(
        &file,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
        &filename,
    );

    let in_buf = std::io::BufReader::new(file.try_clone().map_err(|why| {
        format!("Unable to duplicate file descriptor for {filename}: {why}")
    })?);
    let mut sfasta = SfastaParser::open_from_buffer(in_buf)?;

    let strings = ids.iter().map(|(_, id)| id.clone()).collect::<Vec<_>>();
    let borrowed = strings.iter().map(String::as_str).collect::<Vec<_>>();

    let sequences = if async_mode && sfasta.record_groups.is_none() {
        let page_map = sfasta.id_index_pages().ok_or_else(|| {
            "ID index pages unavailable for async mode".to_string()
        })?;
        let mut index_pages = HashMap::with_capacity(page_map.len());
        page_map.into_iter().for_each(|(page_id, offset, len)| {
            index_pages.insert(page_id, (offset, len));
        });

        let mut fetch_page = {
            let file = file.try_clone().map_err(|why| {
                format!("Unable to duplicate file descriptor for async lookup: {why}")
            })?;
            let file = Arc::new(Mutex::new(file));
            let index_pages = index_pages;

            move |page_id| {
                let file = Arc::clone(&file);
                let page = index_pages.get(&page_id).copied();
                async move {
                    let Some((byte_offset, byte_len)) = page else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "Unknown index page",
                        ));
                    };

                    let mut file = file
                        .lock()
                        .map_err(|_| io::Error::other("file lock poisoned"))?;
                    let mut buffer = vec![0u8; byte_len];
                    file.seek(SeekFrom::Start(byte_offset))?;
                    file.read_exact(&mut buffer)?;
                    Ok(buffer)
                }
            }
        };

        futures::executor::block_on(
            sfasta.get_sequence_bytes_by_ids_async(&borrowed, &mut fetch_page),
        )
        .map_err(|why: &'static str| why.to_string())?
    } else {
        sfasta
            .get_sequence_bytes_by_ids(&borrowed)
            .map_err(|why| why.to_string())?
    };

    Ok(ids
        .into_iter()
        .zip(sequences)
        .map(|((idx, _), sequence)| (idx, sequence))
        .collect())
}

fn sfasta_ordinal_slice_worker(
    filename: String,
    mut requests: Vec<(usize, OrdinalSequenceSliceRequest)>,
) -> IndexedBytesResult
{
    if requests.is_empty() {
        return Ok(Vec::new());
    }

    let file = std::fs::File::open(&filename)
        .map_err(|why| format!("Unable to open file {filename}: {why}"))?;

    #[cfg(unix)]
    advise_file(
        &file,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
        &filename,
    );

    let in_buf = std::io::BufReader::new(file);
    let mut sfasta = SfastaParser::open_from_buffer(in_buf)?;
    requests.sort_by_key(|(idx, request)| {
        (request.ordinal, request.start, request.end, *idx)
    });

    if sfasta.record_groups.is_some() {
        let request_values = requests
            .iter()
            .map(|(_, request)| *request)
            .collect::<Vec<_>>();
        let sequences = sfasta
            .get_sequence_slices_by_ordinals(&request_values)
            .map_err(|why| why.to_string())?;
        return Ok(requests
            .into_iter()
            .zip(sequences)
            .map(|((idx, _), sequence)| (idx, sequence))
            .collect());
    }

    let mut cached_ordinal = None;
    let mut cached_seqloc = None;
    let mut out = Vec::with_capacity(requests.len());

    for (idx, request) in requests {
        if cached_ordinal != Some(request.ordinal) {
            cached_ordinal = Some(request.ordinal);
            cached_seqloc = sfasta
                .get_seqloc(request.ordinal as usize)
                .map_err(|why| why.to_string())?;
        }

        let sequence = match cached_seqloc.as_ref() {
            Some(seqloc) => sfasta
                .sequence_slice_bytes_from_seqloc(
                    seqloc,
                    request.start,
                    request.end,
                )
                .map_err(|why| why.to_string())?,
            None => None,
        };
        out.push((idx, sequence));
    }

    Ok(out)
}

fn sample_windows_from_eligible_lengths(
    eligible: &[OrdinalLength],
    count: usize,
    window_len: u32,
    seed: u64,
) -> Result<Vec<OrdinalSequenceSliceRequest>, &'static str>
{
    sample_windows_from_eligible_count(
        eligible.len(),
        |index| eligible.get(index).map(|entry| (entry.ordinal, entry.len)),
        count,
        window_len,
        seed,
    )
}

fn sample_windows_from_compact_eligible_lengths(
    eligible: &CompactOrdinalLengths,
    count: usize,
    window_len: u32,
    seed: u64,
) -> Result<Vec<OrdinalSequenceSliceRequest>, &'static str>
{
    sample_windows_from_eligible_count(
        eligible.len(),
        |index| eligible.get(index),
        count,
        window_len,
        seed,
    )
}

fn sample_windows_from_eligible_count(
    eligible_len: usize,
    mut get: impl FnMut(usize) -> Option<(u32, u32)>,
    count: usize,
    window_len: u32,
    seed: u64,
) -> Result<Vec<OrdinalSequenceSliceRequest>, &'static str>
{
    if eligible_len == 0 || count == 0 {
        return Ok(Vec::new());
    }

    let mut rng = ChaCha20Rng::seed_from_u64(seed);
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let eligible_index = rng.random_range(..eligible_len);
        let (ordinal, len) =
            get(eligible_index).ok_or("no eligible ordinals available")?;
        let max_start = len.saturating_sub(window_len);
        let start = if max_start == 0 {
            0
        } else {
            rng.random_range(0..=max_start)
        };
        out.push(OrdinalSequenceSliceRequest {
            ordinal,
            start,
            end: start.saturating_add(window_len),
        });
    }
    Ok(out)
}

fn partition_ordinal_slice_requests(
    mut requests: Vec<(usize, OrdinalSequenceSliceRequest)>,
    threads: usize,
) -> Vec<Vec<(usize, OrdinalSequenceSliceRequest)>>
{
    if requests.is_empty() {
        return vec![Vec::new(); threads.max(1)];
    }

    requests.sort_unstable_by_key(|(idx, request)| {
        (request.ordinal, request.start, request.end, *idx)
    });
    let thread_count = threads.max(1).min(requests.len());
    let target_len = requests.len().div_ceil(thread_count);
    let mut units = Vec::new();
    let mut cursor = 0usize;
    while cursor < requests.len() {
        let ordinal = requests[cursor].1.ordinal;
        let group_end = requests[cursor..]
            .partition_point(|(_, request)| request.ordinal == ordinal)
            + cursor;
        let group_len = group_end - cursor;
        let min_start = requests[cursor].1.start;
        let max_end = requests[cursor..group_end]
            .iter()
            .map(|(_, request)| request.end)
            .max()
            .unwrap_or(min_start);
        let split_group = group_len > target_len
            && max_end.saturating_sub(min_start)
                >= PARALLEL_SLICE_SHARD_MIN_SPAN;

        if split_group {
            for shard in requests[cursor..group_end].chunks(target_len) {
                units.push(shard.to_vec());
            }
        } else {
            units.push(requests[cursor..group_end].to_vec());
        }
        cursor = group_end;
    }

    let mut chunks = vec![Vec::new(); thread_count];
    let mut target = 0usize;
    for mut unit in units {
        if target + 1 < thread_count
            && !chunks[target].is_empty()
            && chunks[target].len().saturating_add(unit.len()) > target_len
        {
            target += 1;
        }
        chunks[target].append(&mut unit);
    }
    chunks
}

fn rebalance_record_group_slice_chunks(
    chunks: Vec<Vec<RecordGroupSliceCandidateQuery>>,
    threads: usize,
) -> Vec<Vec<RecordGroupSliceCandidateQuery>>
{
    let total = chunks.iter().map(Vec::len).sum::<usize>();
    if total == 0 {
        return Vec::new();
    }
    let thread_count = threads.max(1).min(total);
    let target_len = total.div_ceil(thread_count);
    let mut output = vec![Vec::new(); thread_count];
    let mut split_units = Vec::new();

    for (source_idx, chunk) in chunks.into_iter().enumerate() {
        let mut by_ordinal: HashMap<u32, Vec<RecordGroupSliceCandidateQuery>> =
            HashMap::new();
        for query in chunk {
            by_ordinal.entry(query.ordinal).or_default().push(query);
        }

        for mut group in by_ordinal.into_values() {
            group.sort_unstable_by_key(|query| {
                (query.start, query.end, query.output_index)
            });
            let min_start = group.first().map(|query| query.start).unwrap_or(0);
            let max_end = group
                .iter()
                .map(|query| query.end.max(query.start))
                .max()
                .unwrap_or(min_start);
            let split_group = group.len() > target_len
                && max_end.saturating_sub(min_start)
                    >= PARALLEL_SLICE_SHARD_MIN_SPAN;
            if split_group {
                while group.len() > target_len {
                    let tail = group.split_off(target_len);
                    split_units.push(group);
                    group = tail;
                }
                if !group.is_empty() {
                    split_units.push(group);
                }
            } else {
                output[source_idx % thread_count].append(&mut group);
            }
        }
    }

    split_units.sort_unstable_by_key(|unit| Reverse(unit.len()));
    let mut loads = output.iter().map(Vec::len).collect::<Vec<_>>();
    for mut unit in split_units {
        let target = loads
            .iter()
            .enumerate()
            .min_by_key(|(_, load)| **load)
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        loads[target] = loads[target].saturating_add(unit.len());
        output[target].append(&mut unit);
    }

    output.retain(|chunk| !chunk.is_empty());
    output
}

fn resolve_legacy_ordinals(
    filename: &str,
    ids: &[&str],
    async_mode: bool,
) -> Result<Vec<Option<u32>>, String>
{
    let mut unique_ids = Vec::<&str>::new();
    let mut unique_by_id = HashMap::<&str, usize>::new();
    let mut request_mappings = Vec::with_capacity(ids.len());
    for &id in ids {
        let unique_index = if let Some(&unique_index) = unique_by_id.get(id) {
            unique_index
        } else {
            let unique_index = unique_ids.len();
            unique_ids.push(id);
            unique_by_id.insert(id, unique_index);
            unique_index
        };
        request_mappings.push(unique_index);
    }

    let file = std::fs::File::open(filename)
        .map_err(|why| format!("Unable to open file {filename}: {why}"))?;

    #[cfg(unix)]
    advise_file(
        &file,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
        filename,
    );

    let in_buf = std::io::BufReader::new(file.try_clone().map_err(|why| {
        format!("Unable to duplicate file descriptor for {filename}: {why}")
    })?);
    let mut sfasta = SfastaParser::open_from_buffer(in_buf)?;
    if sfasta.record_groups.is_some() {
        return Err(
            "legacy ID coordinator opened a record-group file".to_string()
        );
    }
    let unique_ordinals = if async_mode {
        let page_map = sfasta.id_index_pages().ok_or_else(|| {
            "ID index pages unavailable for async mode".to_string()
        })?;
        let mut index_pages = HashMap::with_capacity(page_map.len());
        page_map.into_iter().for_each(|(page_id, offset, len)| {
            index_pages.insert(page_id, (offset, len));
        });

        let mut fetch_page = {
            let file = file.try_clone().map_err(|why| {
                format!(
                    "Unable to duplicate file descriptor for async lookup: {why}"
                )
            })?;
            let file = Arc::new(Mutex::new(file));

            move |page_id| {
                let file = Arc::clone(&file);
                let page = index_pages.get(&page_id).copied();
                async move {
                    let Some((byte_offset, byte_len)) = page else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "Unknown index page",
                        ));
                    };
                    let mut file = file
                        .lock()
                        .map_err(|_| io::Error::other("file lock poisoned"))?;
                    let mut buffer = vec![0u8; byte_len];
                    file.seek(SeekFrom::Start(byte_offset))?;
                    file.read_exact(&mut buffer)?;
                    Ok(buffer)
                }
            }
        };
        futures::executor::block_on(
            sfasta.lookup_ordinals_async(&unique_ids, &mut fetch_page),
        )
        .map_err(|why| why.to_string())?
    } else {
        sfasta
            .lookup_ordinals(&unique_ids)
            .map_err(|why| why.to_string())?
    };

    Ok(request_mappings
        .into_iter()
        .map(|unique_index| unique_ordinals[unique_index])
        .collect())
}

fn sfasta_id_slice_worker(
    filename: String,
    requests: Vec<(usize, (String, u32, u32))>,
    async_mode: bool,
) -> IndexedBytesResult
{
    if requests.is_empty() {
        return Ok(Vec::new());
    }

    let file = std::fs::File::open(&filename)
        .map_err(|why| format!("Unable to open file {filename}: {why}"))?;

    #[cfg(unix)]
    advise_file(
        &file,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
        &filename,
    );

    let in_buf = std::io::BufReader::new(file.try_clone().map_err(|why| {
        format!("Unable to duplicate file descriptor for {filename}: {why}")
    })?);
    let mut sfasta = SfastaParser::open_from_buffer(in_buf)?;

    if sfasta.record_groups.is_some() {
        let slice_requests = requests
            .iter()
            .map(|(_, (id, start, end))| SequenceSliceRequest {
                id: id.as_str(),
                start: *start,
                end: *end,
            })
            .collect::<Vec<_>>();
        let sequences = sfasta
            .get_sequence_slices_by_ids(&slice_requests)
            .map_err(|why| why.to_string())?;
        return Ok(requests
            .into_iter()
            .zip(sequences)
            .map(|((idx, _), sequence)| (idx, sequence))
            .collect());
    }

    let ids = requests
        .iter()
        .map(|(_, (id, _, _))| id.clone())
        .collect::<Vec<_>>();
    let borrowed = ids.iter().map(String::as_str).collect::<Vec<_>>();

    let ordinals = if async_mode {
        let page_map = sfasta.id_index_pages().ok_or_else(|| {
            "ID index pages unavailable for async mode".to_string()
        })?;
        let mut index_pages = HashMap::with_capacity(page_map.len());
        page_map.into_iter().for_each(|(page_id, offset, len)| {
            index_pages.insert(page_id, (offset, len));
        });

        let mut fetch_page = {
            let file = file.try_clone().map_err(|why| {
                format!("Unable to duplicate file descriptor for async lookup: {why}")
            })?;
            let file = Arc::new(Mutex::new(file));
            let index_pages = index_pages;

            move |page_id| {
                let file = Arc::clone(&file);
                let page = index_pages.get(&page_id).copied();
                async move {
                    let Some((byte_offset, byte_len)) = page else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "Unknown index page",
                        ));
                    };

                    let mut file = file
                        .lock()
                        .map_err(|_| io::Error::other("file lock poisoned"))?;
                    let mut buffer = vec![0u8; byte_len];
                    file.seek(SeekFrom::Start(byte_offset))?;
                    file.read_exact(&mut buffer)?;
                    Ok(buffer)
                }
            }
        };

        futures::executor::block_on(
            sfasta.lookup_ordinals_async(&borrowed, &mut fetch_page),
        )
        .map_err(|why| why.to_string())?
    } else {
        sfasta
            .lookup_ordinals(&borrowed)
            .map_err(|why| why.to_string())?
    };

    let mut slice_requests = Vec::new();
    let mut mappings = Vec::new();
    for (query_idx, ((_, (_, start, end)), maybe_ordinal)) in
        requests.iter().zip(ordinals).enumerate()
    {
        let Some(ordinal) = maybe_ordinal else {
            continue;
        };
        mappings.push(query_idx);
        slice_requests.push(OrdinalSequenceSliceRequest {
            ordinal,
            start: *start,
            end: *end,
        });
    }
    let windows = sfasta
        .get_sequence_slices_by_ordinals(&slice_requests)
        .map_err(|why| why.to_string())?;
    let mut sequences = vec![None; requests.len()];
    for (query_idx, window) in mappings.into_iter().zip(windows) {
        sequences[query_idx] = window;
    }

    Ok(requests
        .into_iter()
        .zip(sequences)
        .map(|((idx, _), sequence)| (idx, sequence))
        .collect())
}

/// Iteration mode for [`Sequences`].
#[derive(PartialEq, Eq, Clone, Copy, Debug, Default)]
pub enum SeqMode
{
    #[default]
    Linear,
    Random,
}

/// Iterator-style wrapper around an open [`Sfasta`] reader.
pub struct Sequences<'sfa>
{
    sfasta: Sfasta<'sfa>,
    cur_idx: usize,
    mode: SeqMode,
    remaining_index: Option<Vec<usize>>,
    with_header: bool,
    with_scores: bool,
    with_ids: bool,
    with_sequences: bool,
    seed: Option<u64>,
}

#[allow(dead_code)]
impl<'sfa> Sequences<'sfa>
{
    /// Construct a sequence iterator from an opened [`Sfasta`]
    /// reader.
    pub fn new(sfasta: Sfasta) -> Sequences
    {
        Sequences {
            sfasta,
            cur_idx: 0,
            mode: SeqMode::default(),
            remaining_index: None,
            with_header: false,
            with_scores: false,
            with_ids: true,
            with_sequences: true,
            seed: None,
        }
    }

    /// Reset the iterator and switch iteration mode.
    pub fn set_mode(&mut self, mode: SeqMode)
    {
        self.mode = mode;
        self.remaining_index = None;
        self.cur_idx = 0;
    }

    /// Open a file and construct a [`Sequences`] iterator.
    pub fn from_file(path: String) -> Sequences<'sfa>
    {
        Sequences::new(SfastaParser::open(path).expect("Unable to open file"))
    }

    /// Include FASTA/FASTQ headers in yielded [`Sequence`] values.
    pub fn with_header(mut self) -> Sequences<'sfa>
    {
        self.with_header = true;
        self
    }

    /// Exclude FASTA/FASTQ headers from yielded [`Sequence`] values.
    pub fn without_header(mut self) -> Sequences<'sfa>
    {
        self.with_header = false;
        self
    }

    /// Include quality scores in yielded [`Sequence`] values when
    /// available.
    pub fn with_scores(mut self) -> Sequences<'sfa>
    {
        self.with_scores = true;
        self
    }

    /// Exclude quality scores from yielded [`Sequence`] values.
    pub fn without_scores(mut self) -> Sequences<'sfa>
    {
        self.with_scores = false;
        self
    }

    /// Set the RNG seed used by random iteration mode.
    pub fn with_seed(mut self, seed: u64) -> Sequences<'sfa>
    {
        self.seed = Some(seed);
        self
    }

    /// Include IDs in yielded [`Sequence`] values.
    pub fn with_ids(mut self) -> Sequences<'sfa>
    {
        self.with_ids = true;
        self
    }

    /// Exclude IDs from yielded [`Sequence`] values.
    pub fn without_ids(mut self) -> Sequences<'sfa>
    {
        self.with_ids = false;
        self
    }

    /// Include sequence bytes in yielded [`Sequence`] values.
    pub fn with_sequences(mut self) -> Sequences<'sfa>
    {
        self.with_sequences = true;
        self
    }

    pub fn without_sequences(mut self) -> Sequences<'sfa>
    {
        self.with_sequences = false;
        self
    }
}

impl<'sfa> Iterator for Sequences<'sfa>
{
    type Item = Sequence;

    fn next(&mut self) -> Option<Self::Item>
    {
        if (self.sfasta.index.is_none() && self.sfasta.record_groups.is_none())
            || self.cur_idx >= self.sfasta.len()
        {
            return None;
        }

        if self.mode == SeqMode::Random {
            if self.remaining_index.is_none() {
                let mut rng = if let Some(seed) = self.seed {
                    ChaCha20Rng::seed_from_u64(seed)
                } else {
                    ChaCha20Rng::from_rng(&mut rand::rng())
                };

                let mut remaining_index: Vec<usize> =
                    (0..self.sfasta.len()).collect();
                remaining_index.shuffle(&mut rng);
                self.remaining_index = Some(remaining_index);
            }

            let idx = self.remaining_index.as_mut().unwrap().pop()?;

            self.cur_idx = idx;
        }

        if self.sfasta.record_groups.is_some() {
            let idx = self.cur_idx;
            if self.mode == SeqMode::Linear {
                self.cur_idx += 1;
            }

            let mut buf =
                &mut *self.sfasta.buf.as_ref().unwrap().write().unwrap();
            return self
                .sfasta
                .record_groups
                .as_mut()
                .unwrap()
                .sequence_by_ordinal_projected(
                    &mut buf,
                    idx as u32,
                    self.with_ids,
                    self.with_header,
                    self.with_sequences,
                    self.with_scores,
                )
                .expect("Unable to fetch record-group sequence");
        }

        // NOTE: currently advancing by index for linear/ordered modes.
        let seqloc = self
            .sfasta
            .get_seqloc(self.cur_idx)
            .expect("Unable to get sequence location")
            .expect(".")
            .clone();

        let id = if self.with_ids {
            Some(
                self.sfasta
                    .get_id_by_ordinal(self.cur_idx as u32)
                    .unwrap()
                    .into_bytes(),
            )
        } else {
            None
        };

        let header = seqloc.get_headers();

        let header = if self.with_header && !header.is_empty() {
            Some(
                self.sfasta
                    .get_header(header)
                    .expect("Unable to fetch header")
                    .into_bytes(),
            ) // NOTE: returned as raw bytes
        } else {
            None
        };

        let sequences = seqloc.sequence_locs(self.sfasta.get_block_size());
        let maskingloc = seqloc.get_masking();

        let sequence = if self.with_sequences && !sequences.is_empty() {
            Some(
                self.sfasta
                    .get_sequence(&sequences, maskingloc)
                    .expect("Unable to fetch sequence"),
            )
        } else {
            None
        };

        // NOTE: Scores support remains unimplemented on iterator path.

        // NOTE: Signal support remains unimplemented on iterator path.

        if self.mode == SeqMode::Linear {
            self.cur_idx += 1;
        }

        // NOTE: shortcircuiting Sequence when reading files so leaving id and
        // header as bytes but here we want to return it as a str
        Some(Sequence {
            id,
            sequence,
            header,
            scores: None,
            offset: 0,
        })
    }
}

fn append_fixed_span<R>(
    store: &mut BytesBlockStore,
    input: &mut R,
    block_size: u32,
    mut logical_offset: u64,
    mut remaining: u32,
    out: &mut Vec<u8>,
) -> Result<(), &'static str>
where
    R: Read + Seek + Send + Sync,
{
    let block_size_u64 = u64::from(block_size);
    while remaining > 0 {
        let block = u32::try_from(logical_offset / block_size_u64)
            .map_err(|_| "fixed block overflow")?;
        let block_start = u32::try_from(logical_offset % block_size_u64)
            .map_err(|_| "fixed block start overflow")?;
        let available = block_size.saturating_sub(block_start);
        let take = remaining.min(available);
        store.append_loc(input, &Loc::new(block, block_start, take), out);
        logical_offset = logical_offset.saturating_add(u64::from(take));
        remaining = remaining.saturating_sub(take);
    }
    Ok(())
}

fn append_sequence_from_seqloc_parts<R>(
    store: &mut BytesBlockStore,
    masking: Option<&mut Masking>,
    input: &mut R,
    block_size: u32,
    seqloc: &SeqLoc,
    out: &mut Vec<u8>,
) -> Result<(), &'static str>
where
    R: Read + Seek + Send + Sync,
{
    if !seqloc.has_sequence() {
        return Ok(());
    }

    if seqloc.has_fixed_sequence() {
        let logical_offset = seqloc.fixed_sequence_base_offset
            + (u64::from(seqloc.fixed_record_index)
                * u64::from(seqloc.fixed_sequence_len));
        append_fixed_span(
            store,
            input,
            block_size,
            logical_offset,
            seqloc.fixed_sequence_len,
            out,
        )?;
    } else {
        for loc in seqloc.get_sequence() {
            store.append_loc(input, loc, out);
        }
    }

    if seqloc.has_masking()
        && let Some(masking) = masking
    {
        masking.mask_sequence(input, seqloc.get_masking(), out);
    }
    Ok(())
}

fn append_scores_from_seqloc_parts<R>(
    store: &mut BytesBlockStore,
    input: &mut R,
    block_size: u32,
    seqloc: &SeqLoc,
    out: &mut Vec<u8>,
) -> Result<(), &'static str>
where
    R: Read + Seek + Send + Sync,
{
    if !seqloc.has_scores() {
        return Ok(());
    }

    if seqloc.has_fixed_scores() {
        let logical_offset = seqloc.fixed_scores_base_offset
            + (u64::from(seqloc.fixed_record_index)
                * u64::from(seqloc.fixed_scores_len));
        append_fixed_span(
            store,
            input,
            block_size,
            logical_offset,
            seqloc.fixed_scores_len,
            out,
        )?;
    } else {
        for loc in seqloc.get_scores() {
            store.append_loc(input, loc, out);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests
{
    use super::*;
    use crate::{
        conversion::Converter,
        index::compression::CompressionTransform,
        record_group::{RecordGroupRecord, RecordGroupWriter},
    };
    use futures::executor::block_on;
    use std::{
        env, fs,
        fs::File,
        io::{BufReader, Cursor},
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn persist_temp_sfasta(bytes: &[u8], prefix: &str) -> PathBuf
    {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = env::temp_dir()
            .join(format!("{prefix}-{now}-{}.sfasta", std::process::id()));
        fs::write(&path, bytes).expect("Unable to persist temporary sfasta");
        path
    }

    #[test]
    fn metadata_string_boundary_and_truncation()
    {
        let mut encoded = Vec::new();
        write_optional_string(&mut encoded, &Some("metadata".into())).unwrap();
        write_optional_string(&mut encoded, &None).unwrap();
        let mut input = Cursor::new(encoded);
        assert_eq!(
            read_optional_string(&mut input).unwrap().as_deref(),
            Some("metadata"),
        );
        assert_eq!(read_optional_string(&mut input).unwrap(), None);

        let mut input = Cursor::new([1, 255, 255, 255, 255, b'a']);
        let error = read_optional_string(&mut input).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn buffered_open_reports_missing_files()
    {
        let path = persist_temp_sfasta(b"", "sfasta-missing");
        fs::remove_file(&path).unwrap();
        let Err(error) = SfastaParser::open(&path) else {
            panic!("opened a missing file");
        };
        assert!(error.contains(&path.display().to_string()));
    }

    #[test]
    fn parser_reports_failed_seeks()
    {
        struct FailingSeek(SeekFrom);

        impl Read for FailingSeek
        {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize>
            {
                panic!("parser should stop after a failed seek")
            }
        }

        impl Seek for FailingSeek
        {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64>
            {
                if position == self.0 {
                    Err(io::Error::other("fixture seek failed"))
                } else {
                    Ok(128)
                }
            }
        }

        for seek in [SeekFrom::End(0), SeekFrom::Start(0)] {
            let input = BufReader::new(FailingSeek(seek));
            let Err(error) = SfastaParser::open_from_buffer(input) else {
                panic!("opened a file after a failed seek");
            };
            assert!(error.contains("fixture seek failed"));
        }
    }

    fn build_session_fastq_fixture(
        id_prefix: &str,
        count: usize,
        seed: usize,
    ) -> (Vec<u8>, Vec<String>)
    {
        let alphabet = b"ACGTNRY";
        let mut source = Vec::new();
        let mut ids = Vec::with_capacity(count);
        for ordinal in 0..count {
            let id = format!("{id_prefix}-{ordinal:03}");
            let sequence_len = 80 + (ordinal * 7 + seed) % 41;
            let sequence = (0..sequence_len)
                .map(|position| {
                    alphabet[(position * 3 + ordinal + seed) % alphabet.len()]
                })
                .collect::<Vec<_>>();
            let quality = (0..sequence_len)
                .map(|position| b'!' + ((position + ordinal + seed) % 40) as u8)
                .collect::<Vec<_>>();
            source.push(b'@');
            source.extend_from_slice(id.as_bytes());
            source.extend_from_slice(b" synthetic fixture\n");
            source.extend_from_slice(&sequence);
            source.extend_from_slice(b"\n+\n");
            source.extend_from_slice(&quality);
            source.push(b'\n');
            ids.push(id);
        }

        let mut profile = CompressionProfile::preset_default();
        profile.record_groups.group_target_bytes = 512;
        profile.record_groups.sequence_chunk_bytes = 31;
        profile.record_groups.quality_chunk_bytes = 29;
        profile.record_groups.random_access_layout =
            RecordGroupRandomAccessLayout::ByteChunks;
        let mut converter = Converter::default();
        converter
            .with_threads(1)
            .with_index()
            .with_compression_profile(profile);
        let encoded = converter
            .convert(
                &mut BufReader::new(Cursor::new(source)),
                Box::new(Cursor::new(Vec::new())),
            )
            .into_inner();
        (encoded, ids)
    }

    #[test]
    fn read_session_backends_match_repeated_random_access_batches()
    {
        let (encoded, ids) = build_session_fastq_fixture("session", 96, 11);
        let path = persist_temp_sfasta(&encoded, "sfasta-read-session-parity");

        // A coprime stride produces a deliberately non-physical request
        // order.
        let mut queries = (0..ids.len())
            .map(|index| ids[(index * 37) % ids.len()].clone())
            .collect::<Vec<_>>();
        queries.insert(7, "missing-session-record".to_string());
        queries.insert(29, ids[17].clone());
        queries.push(ids[17].clone());
        queries.push("missing-session-record".to_string());
        assert!(queries.len() >= PARALLEL_ID_MIN_BATCH);
        let borrowed_ids =
            queries.iter().map(String::as_str).collect::<Vec<_>>();
        let id_slices = queries
            .iter()
            .enumerate()
            .map(|(index, id)| SequenceSliceRequest {
                id,
                start: (index % 23) as u32,
                end: (index % 23 + 43) as u32,
            })
            .collect::<Vec<_>>();
        let mut ordinal_slices = (0..96u32)
            .rev()
            .map(|ordinal| OrdinalSequenceSliceRequest {
                ordinal,
                start: ordinal % 19,
                end: ordinal % 19 + 47,
            })
            .collect::<Vec<_>>();
        ordinal_slices.push(OrdinalSequenceSliceRequest {
            ordinal: 17,
            start: 9,
            end: 42,
        });
        ordinal_slices.push(OrdinalSequenceSliceRequest {
            ordinal: u32::MAX,
            start: 0,
            end: 12,
        });

        let mut baseline =
            SfastaParser::open_from_buffer(Cursor::new(encoded.clone()))
                .expect("open session baseline");
        let expected_bytes = baseline
            .get_sequence_bytes_by_ids(&borrowed_ids)
            .expect("baseline ID bytes");
        let expected_sequences = baseline
            .get_sequence_by_ids(&borrowed_ids)
            .expect("baseline full records");
        let expected_id_slices = baseline
            .get_sequence_slices_by_ids(&id_slices)
            .expect("baseline ID windows");
        let expected_ordinal_slices = baseline
            .get_sequence_slices_by_ordinals(&ordinal_slices)
            .expect("baseline ordinal windows");

        let shared_pread = PreadReader::open(&path).expect("shared pread");
        assert!(
            SfastaReadSession::try_from_pread_reader(shared_pread.clone())
                .expect("detect record groups through pread")
                .is_some()
        );
        let parsed_pread = SfastaParser::open_from_buffer(shared_pread.clone())
            .expect("parse shared pread once");
        let shared_pread_session =
            SfastaReadSession::try_from_pread_reader_and_sfasta(
                shared_pread.clone(),
                &parsed_pread,
            )
            .expect("build zero-I/O pread session");
        assert!(
            parsed_pread
                .record_groups
                .as_ref()
                .unwrap()
                .shares_static_metadata_with(
                    &shared_pread_session.coordinator,
                )
        );
        let shared_mmap = MmapReader::open(&path).expect("shared mmap");
        assert!(
            SfastaReadSession::try_from_mmap_reader(shared_mmap.clone())
                .expect("detect record groups through mmap")
                .is_some()
        );
        let parsed_mmap = SfastaParser::open_from_buffer(shared_mmap.clone())
            .expect("parse shared mmap once");
        let shared_mmap_session =
            SfastaReadSession::try_from_mmap_reader_and_sfasta(
                shared_mmap.clone(),
                &parsed_mmap,
            )
            .expect("build zero-I/O mmap session");
        assert!(
            parsed_mmap
                .record_groups
                .as_ref()
                .unwrap()
                .shares_static_metadata_with(&shared_mmap_session.coordinator,)
        );

        let mut sessions = vec![
            ("pread-shared-metadata", shared_pread_session),
            ("mmap-shared-metadata", shared_mmap_session),
            (
                "pread",
                SfastaReadSession::open_pread(&path).expect("pread session"),
            ),
            (
                "mmap",
                SfastaReadSession::open_mmap(&path).expect("mmap session"),
            ),
            (
                "mmap-random",
                SfastaReadSession::open_mmap_random(&path)
                    .expect("random mmap session"),
            ),
        ];
        for (backend, session) in &mut sessions {
            assert_eq!(session.len(), ids.len(), "{backend} length");
            assert!(!session.is_empty(), "{backend} unexpectedly empty");
            assert!(session.has_quality_scores(), "{backend} qualities");
            assert!(
                session.fresh_worker_shares_metadata(),
                "{backend} worker metadata Arc"
            );
            session.set_decoded_lane_cache_max_bytes(12_345);
            assert_eq!(
                session.decoded_lane_cache_max_bytes(),
                12_345,
                "{backend} cache limit"
            );

            for pass in 0..2 {
                assert_eq!(
                    session
                        .get_sequence_bytes_by_ids_parallel(&queries, 4)
                        .unwrap_or_else(|why| panic!(
                            "{backend} ID bytes pass {pass}: {why}"
                        )),
                    expected_bytes,
                );
                assert_eq!(
                    session
                        .get_sequence_by_ids_parallel(&queries, 4)
                        .unwrap_or_else(|why| panic!(
                            "{backend} records pass {pass}: {why}"
                        )),
                    expected_sequences,
                );
                assert_eq!(
                    session
                        .get_sequence_slices_by_ids_parallel(&id_slices, 4)
                        .unwrap_or_else(|why| panic!(
                            "{backend} ID windows pass {pass}: {why}"
                        )),
                    expected_id_slices,
                );
                assert_eq!(
                    session
                        .get_sequence_slices_by_ordinals_parallel(
                            &ordinal_slices,
                            4,
                        )
                        .unwrap_or_else(|why| panic!(
                            "{backend} ordinal windows pass {pass}: {why}"
                        )),
                    expected_ordinal_slices,
                );
            }
        }

        drop(sessions);
        drop(shared_mmap);
        drop(shared_pread);
        fs::remove_file(path).expect("remove session parity fixture");
    }

    #[test]
    fn read_session_bounds_duplicate_archive_id_candidate_amplification()
    {
        const UNIQUE_IDS: usize = PARALLEL_ID_MIN_BATCH;
        const COPIES_PER_ID: usize =
            PARALLEL_ID_CANDIDATE_AMPLIFICATION_LIMIT + 2;
        let mut source = Vec::new();
        let ids = (0..UNIQUE_IDS)
            .map(|index| format!("duplicate-{index:03}"))
            .collect::<Vec<_>>();
        for copy in 0..COPIES_PER_ID {
            for (index, id) in ids.iter().enumerate() {
                let sequence = (0..96)
                    .map(|position| b"ACGT"[(position + index + copy) % 4])
                    .collect::<Vec<_>>();
                source.push(b'>');
                source.extend_from_slice(id.as_bytes());
                source.extend_from_slice(b" duplicate archive ID\n");
                source.extend_from_slice(&sequence);
                source.push(b'\n');
            }
        }

        let mut profile = CompressionProfile::preset_default();
        profile.record_groups.group_target_bytes = 512;
        profile.record_groups.sequence_chunk_bytes = 64;
        let mut converter = Converter::default();
        converter
            .with_threads(1)
            .with_index()
            .with_compression_profile(profile);
        let encoded = converter
            .convert(
                &mut BufReader::new(Cursor::new(source)),
                Box::new(Cursor::new(Vec::new())),
            )
            .into_inner();
        let path = persist_temp_sfasta(
            &encoded,
            "sfasta-session-duplicate-archive-ids",
        );
        let borrowed = ids.iter().map(String::as_str).collect::<Vec<_>>();
        let mut baseline = SfastaParser::open_from_buffer(Cursor::new(encoded))
            .expect("open duplicate-ID baseline");
        let expected = baseline
            .get_sequence_by_ids(&borrowed)
            .expect("read duplicate-ID baseline");
        let slice_requests = ids
            .iter()
            .enumerate()
            .map(|(index, id)| SequenceSliceRequest {
                id,
                start: (index % 11) as u32,
                end: (index % 11 + 37) as u32,
            })
            .collect::<Vec<_>>();
        let expected_slices = baseline
            .get_sequence_slices_by_ids(&slice_requests)
            .expect("read duplicate-ID baseline slices");

        let mut session =
            SfastaReadSession::open_pread(&path).expect("open ID session");
        assert_eq!(
            session
                .get_sequence_by_ids_parallel(&ids, 4)
                .expect("parallel duplicate-ID records"),
            expected,
        );
        assert_eq!(
            session
                .get_sequence_slices_by_ids_parallel(&slice_requests, 4)
                .expect("parallel duplicate-ID slices"),
            expected_slices,
        );

        fs::remove_file(path).expect("remove duplicate-ID fixture");
    }

    #[cfg(unix)]
    #[test]
    fn read_session_workers_keep_the_open_file_across_path_replacement()
    {
        let (old_encoded, old_ids) =
            build_session_fastq_fixture("old-session", 96, 3);
        let (new_encoded, new_ids) =
            build_session_fastq_fixture("new-session", 96, 29);
        let path = persist_temp_sfasta(
            &old_encoded,
            "sfasta-read-session-atomic-replacement",
        );
        let replacement = persist_temp_sfasta(
            &new_encoded,
            "sfasta-read-session-atomic-replacement-new",
        );

        let queries = old_ids[..48]
            .iter()
            .chain(new_ids[..48].iter())
            .cloned()
            .collect::<Vec<_>>();
        assert!(queries.len() >= PARALLEL_ID_MIN_BATCH);
        let borrowed = queries.iter().map(String::as_str).collect::<Vec<_>>();
        let mut old_baseline =
            SfastaParser::open_from_buffer(Cursor::new(old_encoded))
                .expect("old replacement baseline");
        let expected_old = old_baseline
            .get_sequence_bytes_by_ids(&borrowed)
            .expect("old replacement results");
        let mut new_baseline =
            SfastaParser::open_from_buffer(Cursor::new(new_encoded))
                .expect("new replacement baseline");
        let expected_new = new_baseline
            .get_sequence_bytes_by_ids(&borrowed)
            .expect("new replacement results");
        assert_ne!(expected_old, expected_new);

        let mut old_sessions = vec![
            (
                "pread",
                SfastaReadSession::open_pread(&path).expect("old pread"),
            ),
            (
                "mmap",
                SfastaReadSession::open_mmap(&path).expect("old mmap"),
            ),
            (
                "mmap-random",
                SfastaReadSession::open_mmap_random(&path)
                    .expect("old random mmap"),
            ),
        ];

        fs::rename(&replacement, &path)
            .expect("atomically replace session pathname");

        for (backend, session) in &mut old_sessions {
            assert_eq!(
                session
                    .get_sequence_bytes_by_ids_parallel(&queries, 4)
                    .unwrap_or_else(|why| panic!(
                        "old {backend} session after rename: {why}"
                    )),
                expected_old,
            );
        }
        let mut new_session =
            SfastaReadSession::open_pread(&path).expect("replacement pread");
        assert_eq!(
            new_session
                .get_sequence_bytes_by_ids_parallel(&queries, 4)
                .expect("replacement results"),
            expected_new,
        );

        drop(new_session);
        drop(old_sessions);
        fs::remove_file(path).expect("remove replacement fixture");
    }

    #[test]
    fn inspect_record_group_lane_accounting_reconciles_with_file_size()
    {
        let source = b"@read-0 sample=a\nACGTACGTACGT\n+\nIIIIIIIIIIII\n\
@read-1 sample=b\nAACCGGTTAACCGGT\n+\nJJJJJJJJJJJJJJJ\n\
@read-2 sample=a\nTGCATGCATG\n+\nHHHHHHHHHH\n\
@read-3 sample=b\nGATTACAGATTACAGAT\n+\nFFFFFFFFFFFFFFFFF\n";
        let mut input = BufReader::new(Cursor::new(source));
        let mut profile = CompressionProfile::preset_default();
        profile.record_groups.group_target_bytes = 55;
        profile.record_groups.sequence_chunk_bytes = 4;
        profile.record_groups.quality_chunk_bytes = 4;
        profile.record_groups.random_access_layout =
            RecordGroupRandomAccessLayout::ByteChunks;
        let mut converter = Converter::default();
        converter
            .with_threads(1)
            .with_index()
            .with_compression_profile(profile);
        let encoded = converter
            .convert(&mut input, Box::new(Cursor::new(Vec::new())))
            .into_inner();
        let path = persist_temp_sfasta(
            &encoded,
            "sfasta-record-group-size-accounting",
        );
        let stats = inspect_sfasta_file(&path).expect("inspect synthetic file");
        let exact_stats = inspect_sfasta_file_exact(&path)
            .expect("exactly inspect synthetic file");
        let _ = fs::remove_file(&path);
        let store = stats
            .record_groups
            .as_ref()
            .expect("record-group accounting");
        let exact_store = exact_stats
            .record_groups
            .as_ref()
            .expect("exact record-group accounting");
        assert_eq!(store.accounted_bytes, exact_store.accounted_bytes);
        assert_eq!(store.group_payload_bytes, exact_store.group_payload_bytes);
        assert_eq!(
            store.sequence_payload_bytes,
            exact_store.sequence_payload_bytes
        );
        assert_eq!(store.hash_entry_bytes, exact_store.hash_entry_bytes);

        let payload_components = [
            store.group_header_bytes,
            store.ids_bytes,
            store.headers_bytes,
            store.record_metadata_bytes,
            store.sequence_metadata_bytes,
            store.sequence_chunk_metadata_bytes,
            store.sequence_payload_bytes,
            store.quality_chunk_metadata_bytes,
            store.quality_payload_bytes,
        ]
        .into_iter()
        .sum::<u64>();
        let section_components = [
            store.section_header_bytes,
            store.dictionary_bytes,
            store.group_payload_bytes,
            store.group_table_bytes,
            store.hash_header_bytes,
            store.hash_bucket_bytes,
            store.hash_entry_bytes,
            store.accounting_footer_bytes,
        ]
        .into_iter()
        .sum::<u64>();

        assert!(store.groups > 1);
        assert!(store.sequence_chunk_metadata_bytes > 0);
        assert!(store.sequence_payload_bytes > 0);
        assert!(store.quality_chunk_metadata_bytes > 0);
        assert!(store.quality_payload_bytes > 0);
        assert!(store.hash_entry_bytes > 0);
        assert_eq!(payload_components, store.group_payload_bytes);
        assert_eq!(section_components, store.accounted_bytes);
        assert_eq!(store.accounted_bytes, store.total_bytes);
        assert_eq!(store.residual_bytes, 0);
        assert_eq!(stats.accounted_bytes, stats.file_bytes);
        assert_eq!(stats.residual_bytes, 0);
        assert_eq!(stats.file_bytes, encoded.len() as u64);
    }

    #[test]
    fn profile_inspection_reads_only_the_fixed_prefix()
    {
        let mut prefix = Vec::new();
        prefix.extend_from_slice(b"sfasta");
        prefix.extend_from_slice(&SFASTA_FORMAT_VERSION.to_le_bytes());
        prefix.push(CompressionProfileKind::ArchiveDna.to_u8());
        // A full parser would reject this truncated buffer. Prefix
        // inspection must not need the directory or record-group table.
        assert_eq!(
            SfastaParser::inspect_compression_profile_from_reader(Cursor::new(
                prefix
            ),)
            .unwrap(),
            CompressionProfileKind::ArchiveDna,
        );
    }

    #[test]
    fn profile_inspection_accepts_explicit_custom_and_rejects_unknown_ids()
    {
        let prefix = |profile_id| {
            let mut prefix = Vec::new();
            prefix.extend_from_slice(b"sfasta");
            prefix.extend_from_slice(&SFASTA_FORMAT_VERSION.to_le_bytes());
            prefix.push(profile_id);
            prefix
        };

        assert_eq!(
            SfastaParser::inspect_compression_profile_from_reader(Cursor::new(
                prefix(255)
            ))
            .unwrap(),
            CompressionProfileKind::Custom,
        );

        let error = SfastaParser::inspect_compression_profile_from_reader(
            Cursor::new(prefix(10)),
        )
        .expect_err("unassigned future profile IDs must not decode as custom");
        assert!(
            error.contains("Unknown SFASTA compression profile ID: 10"),
            "unexpected error: {error}"
        );

        let mut full_sized_unknown = vec![0u8; 128];
        full_sized_unknown[..15].copy_from_slice(&prefix(10));
        let error =
            SfastaParser::open_from_buffer(Cursor::new(full_sized_unknown))
                .err()
                .expect("the full parser must reject an unassigned profile ID");
        assert!(
            error.contains("Unknown SFASTA compression profile ID: 10"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn explicit_custom_profile_keeps_legacy_block_layout_parseable()
    {
        const PROFILE_ID_OFFSET: usize = 6 + std::mem::size_of::<u64>();
        let mut encoded =
            include_bytes!("../../test_data/test_sequence_conversion.sfasta")
                .to_vec();
        encoded[PROFILE_ID_OFFSET] = CompressionProfileKind::Custom.to_u8();

        let sfasta =
            SfastaParser::open_from_buffer(Cursor::new(encoded)).unwrap();
        assert_eq!(sfasta.compression_profile, CompressionProfileKind::Custom);
        assert!(sfasta.record_groups.is_none());
        assert!(sfasta.compression_profile.is_supported());
    }

    #[test]
    fn profile_inspection_rejects_bad_magic_and_version()
    {
        let mut bad_magic = Vec::new();
        bad_magic.extend_from_slice(b"sfastx");
        bad_magic.extend_from_slice(&SFASTA_FORMAT_VERSION.to_le_bytes());
        bad_magic.push(CompressionProfileKind::Default.to_u8());
        assert!(
            SfastaParser::inspect_compression_profile_from_reader(Cursor::new(
                bad_magic
            ),)
            .is_err()
        );

        let mut bad_version = Vec::new();
        bad_version.extend_from_slice(b"sfasta");
        bad_version
            .extend_from_slice(&(SFASTA_FORMAT_VERSION + 1).to_le_bytes());
        bad_version.push(CompressionProfileKind::Default.to_u8());
        assert!(
            SfastaParser::inspect_compression_profile_from_reader(Cursor::new(
                bad_version
            ),)
            .is_err()
        );
    }

    #[test]
    fn semantic_packing_covers_all_small_tail_alignments()
    {
        let alphabet = b"AaCcGgTtUNRysX-";
        for window_len in 0..=33u32 {
            let rows = 5usize;
            let bytes = (0..rows * window_len as usize)
                .map(|index| alphabet[index % alphabet.len()])
                .collect::<Vec<_>>();
            let reverse = [false, true, false, true, false];
            let expected = encode_dna5_rows(
                bytes.clone(),
                rows,
                window_len,
                Some(&reverse),
            );
            let (packed, ambiguity, packed_stride, ambiguity_stride) =
                encode_packed_dna_rows(bytes, rows, window_len, Some(&reverse))
                    .expect("pack semantic DNA");
            assert_eq!(packed.len(), rows * packed_stride as usize);
            assert_eq!(ambiguity.len(), rows * ambiguity_stride as usize);

            let row_len = window_len as usize;
            for row in 0..rows {
                for position in 0..row_len {
                    let packed_row = row * packed_stride as usize;
                    let ambiguity_row = row * ambiguity_stride as usize;
                    let ambiguous = ambiguity[ambiguity_row + position / 8]
                        & (1 << (7 - position % 8))
                        != 0;
                    let code = (packed[packed_row + position / 4]
                        >> (6 - (position % 4) * 2))
                        & 3;
                    assert_eq!(
                        if ambiguous { 4 } else { code },
                        expected[row * row_len + position],
                        "width={window_len} row={row} position={position}"
                    );
                }
                if row_len % 4 != 0 {
                    let unused = (4 - row_len % 4) * 2;
                    let last = packed[(row + 1) * packed_stride as usize - 1];
                    assert_eq!(last & ((1 << unused) - 1), 0);
                }
                if row_len % 8 != 0 {
                    let unused = 8 - row_len % 8;
                    let last =
                        ambiguity[(row + 1) * ambiguity_stride as usize - 1];
                    assert_eq!(last & ((1 << unused) - 1), 0);
                }
            }
        }
    }

    #[test]
    fn mmap_and_pread_openers_match_buffered_random_access()
    {
        let source = b">alpha first\nACGTACGTACGT\n>beta second\nTTGGCCAATT\n";
        let mut input = BufReader::new(Cursor::new(source));
        let mut converter = Converter::default();
        converter.with_threads(1).with_index();
        let encoded = converter
            .convert(&mut input, Box::new(Cursor::new(Vec::new())))
            .into_inner();
        let path =
            persist_temp_sfasta(&encoded, "sfasta-reader-backend-parity");

        let requests = [
            OrdinalSequenceSliceRequest {
                ordinal: 0,
                start: 1,
                end: 8,
            },
            OrdinalSequenceSliceRequest {
                ordinal: 1,
                start: 2,
                end: 9,
            },
            OrdinalSequenceSliceRequest {
                ordinal: 99,
                start: 0,
                end: 4,
            },
        ];
        let ids = ["alpha", "missing", "beta"];

        let mut buffered = SfastaParser::open(&path).expect("buffered open");
        let expected_windows = buffered
            .get_sequence_slices_by_ordinals(&requests)
            .expect("buffered windows");
        let expected_sequences = buffered
            .get_sequence_bytes_by_ids(&ids)
            .expect("buffered ID reads");

        let mut mapped = SfastaParser::open_mmap(&path).expect("mmap open");
        assert_eq!(
            mapped
                .get_sequence_slices_by_ordinals(&requests)
                .expect("mmap windows"),
            expected_windows,
        );
        assert_eq!(
            mapped
                .get_sequence_bytes_by_ids(&ids)
                .expect("mmap ID reads"),
            expected_sequences,
        );

        let mut random_mapped =
            SfastaParser::open_mmap_random(&path).expect("random mmap open");
        assert_eq!(
            random_mapped
                .get_sequence_slices_by_ordinals(&requests)
                .expect("random mmap windows"),
            expected_windows,
        );
        assert_eq!(
            random_mapped
                .get_sequence_bytes_by_ids(&ids)
                .expect("random mmap ID reads"),
            expected_sequences,
        );

        let mut pread = SfastaParser::open_pread(&path).expect("pread open");
        assert_eq!(
            pread
                .get_sequence_slices_by_ordinals(&requests)
                .expect("pread windows"),
            expected_windows,
        );
        assert_eq!(
            pread
                .get_sequence_bytes_by_ids(&ids)
                .expect("pread ID reads"),
            expected_sequences,
        );

        #[cfg(any(unix, windows))]
        {
            // Fresh parsers can cheaply share one persistent mapping while
            // their cursors and parser caches remain independent.
            let persistent_mapping =
                crate::io::MmapReader::open(&path).expect("persistent mmap");
            let mut mapped_a =
                SfastaParser::open_from_buffer(persistent_mapping.clone())
                    .expect("first parser from persistent mmap");
            let mut mapped_b =
                SfastaParser::open_from_buffer(persistent_mapping.clone())
                    .expect("second parser from persistent mmap");
            assert_eq!(
                mapped_a
                    .get_sequence_slices_by_ordinals(&requests)
                    .expect("first shared-map windows"),
                expected_windows,
            );
            assert_eq!(
                mapped_b
                    .get_sequence_bytes_by_ids(&ids)
                    .expect("second shared-map ID reads"),
                expected_sequences,
            );
        }

        drop(pread);
        drop(random_mapped);
        drop(mapped);
        drop(buffered);
        fs::remove_file(path).expect("remove reader parity file");
    }

    #[test]
    fn exact_candidate_merge_prefers_lowest_matching_ordinal()
    {
        let merged = merge_exact_candidate_results(vec![
            (0, 9, Some("later")),
            (1, 3, None),
            (0, 2, None),
            (2, 8, Some("only")),
            (0, 5, Some("first")),
            (2, 12, Some("ignored")),
        ]);

        assert_eq!(merged, vec![(0, Some("first")), (2, Some("only"))]);
    }

    #[test]
    fn broad_single_ordinal_windows_are_sharded_across_workers()
    {
        let requests = (0..100usize)
            .map(|query_idx| {
                let start = (query_idx as u32) * 64 * 1024;
                (
                    query_idx,
                    OrdinalSequenceSliceRequest {
                        ordinal: 7,
                        start,
                        end: start + 1000,
                    },
                )
            })
            .collect::<Vec<_>>();
        let chunks = partition_ordinal_slice_requests(requests, 4);

        assert_eq!(chunks.iter().filter(|chunk| !chunk.is_empty()).count(), 4);
        let mut output_indices = chunks
            .into_iter()
            .flatten()
            .map(|(query_idx, _)| query_idx)
            .collect::<Vec<_>>();
        output_indices.sort_unstable();
        assert_eq!(output_indices, (0..100usize).collect::<Vec<_>>());
    }

    #[test]
    fn localized_single_ordinal_windows_stay_on_one_worker()
    {
        let requests = (0..100usize)
            .map(|query_idx| {
                (
                    query_idx,
                    OrdinalSequenceSliceRequest {
                        ordinal: 7,
                        start: query_idx as u32,
                        end: query_idx as u32 + 1000,
                    },
                )
            })
            .collect::<Vec<_>>();
        let chunks = partition_ordinal_slice_requests(requests, 4);

        assert_eq!(chunks.iter().filter(|chunk| !chunk.is_empty()).count(), 1);
    }

    #[test]
    fn ordinal_window_workers_receive_contiguous_ordinal_ranges()
    {
        let requests = (0..100usize)
            .map(|query_idx| {
                (
                    query_idx,
                    OrdinalSequenceSliceRequest {
                        ordinal: query_idx as u32,
                        start: 0,
                        end: 1000,
                    },
                )
            })
            .collect::<Vec<_>>();
        let chunks = partition_ordinal_slice_requests(requests, 4);

        let ranges = chunks
            .iter()
            .filter(|chunk| !chunk.is_empty())
            .map(|chunk| {
                let first = chunk.first().unwrap().1.ordinal;
                let last = chunk.last().unwrap().1.ordinal;
                assert!(
                    chunk
                        .windows(2)
                        .all(|pair| pair[0].1.ordinal <= pair[1].1.ordinal)
                );
                (first, last)
            })
            .collect::<Vec<_>>();
        assert_eq!(ranges.len(), 4);
        assert!(ranges.windows(2).all(|pair| pair[0].1 < pair[1].0));
    }

    #[test]
    fn broad_id_candidate_windows_are_rebalanced_by_coordinate()
    {
        let queries = (0..100usize)
            .map(|query_idx| {
                let start = (query_idx as u32) * 64 * 1024;
                RecordGroupSliceCandidateQuery {
                    output_index: query_idx,
                    id: "chromosome".to_string(),
                    ordinal: 3,
                    start,
                    end: start + 1000,
                }
            })
            .collect::<Vec<_>>();
        let chunks = rebalance_record_group_slice_chunks(vec![queries], 4);

        assert_eq!(chunks.len(), 4);
        let mut output_indices = chunks
            .into_iter()
            .flatten()
            .map(|query| query.output_index)
            .collect::<Vec<_>>();
        output_indices.sort_unstable();
        assert_eq!(output_indices, (0..100usize).collect::<Vec<_>>());
    }

    #[test]
    fn legacy_window_ranges_clamp_before_block_lookup()
    {
        assert_eq!(clamp_window_to_sequence_len(437, 0, u32::MAX), (0, 437));
        assert_eq!(
            clamp_window_to_sequence_len(437, 1000, u32::MAX),
            (437, 437)
        );
        assert_eq!(clamp_window_to_sequence_len(437, 10, 2), (10, 10));
    }

    #[test]
    pub fn test_sfasta_find_and_retrieve_sequence()
    {
        let _ = env_logger::builder().is_test(true).try_init();
        let out_buf = Box::new(Cursor::new(Vec::new()));

        println!("1...");

        let mut in_buf = BufReader::new(
            File::open("test_data/test_convert.fasta")
                .expect("Unable to open testing file"),
        );

        let mut converter = Converter::default();
        converter
            .with_threads(6)
            .with_block_size(8 * 1024)
            .with_index();

        let mut out_buf = converter.convert(&mut in_buf, out_buf);

        println!("2...");

        if let Err(x) = out_buf.seek(SeekFrom::Start(0)) {
            panic!("Unable to seek to start of file, {x:#?}")
        };

        println!("3...");

        let mut sfasta = SfastaParser::open_from_buffer(out_buf).unwrap();
        println!("4...");
        sfasta.index_load().expect("Unable to load index");
        println!("5...");

        assert_eq!(sfasta.index_len(), Ok(3001));

        println!("Got here");

        assert_eq!(sfasta.lookup_ordinal("does-not-exist").unwrap(), None);

        assert!(
            sfasta
                .get_sequence_by_id("needle")
                .expect("Unable to find-0")
                .is_some()
        );

        let sequence = sfasta
            .get_sequence_by_id("needle_last")
            .unwrap()
            .unwrap()
            .sequence
            .unwrap();
        let sequence = std::str::from_utf8(&sequence).unwrap();
        assert!(
            "ACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATAACTGGGGGNAATTATATA"
                == sequence
        );
    }

    #[test]
    pub fn test_sfasta_find_async_matches_find()
    {
        let mut in_buf = BufReader::new(
            File::open("test_data/test_convert.fasta")
                .expect("Unable to open testing file"),
        );

        let mut converter = Converter::default();
        converter
            .with_threads(6)
            .with_block_size(8 * 1024)
            .with_index();

        let out_buf =
            converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
        let bytes = out_buf.into_inner();

        let mut sfasta =
            SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
        sfasta.index_load().expect("Unable to load index");

        let sync_result = sfasta
            .get_sequence_by_id("needle")
            .expect("Unable to find needle sync");

        let path = persist_temp_sfasta(&bytes, "sfasta-find-async-parity");
        let async_result = SfastaParser::get_sequence_by_ids_parallel(
            &path,
            &["needle"],
            2,
            true,
        )
        .expect("parallel async-like lookup failed")
        .into_iter()
        .next()
        .unwrap();
        let _ = fs::remove_file(&path);

        assert_eq!(sync_result, async_result);
    }

    #[test]
    pub fn test_sfasta_find_many_matches_find()
    {
        let mut in_buf = BufReader::new(
            File::open("test_data/test_convert.fasta")
                .expect("Unable to open testing file"),
        );

        let mut converter = Converter::default();
        converter
            .with_threads(6)
            .with_block_size(8 * 1024)
            .with_index();

        let out_buf =
            converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
        let bytes = out_buf.into_inner();

        let mut sfasta =
            SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
        sfasta.index_load().expect("Unable to load index");

        let ids = ["needle", "does-not-exist", "needle_last"];
        let results = sfasta
            .get_sequence_by_ids(&ids)
            .expect("batch lookup failed");

        let sync_needle = sfasta
            .get_sequence_by_id("needle")
            .expect("Unable to find-needle");
        let sync_last = sfasta
            .get_sequence_by_id("needle_last")
            .expect("Unable to find-needle_last");

        assert_eq!(results[0], sync_needle);
        assert!(results[1].is_none());
        assert_eq!(results[2], sync_last);
    }

    #[test]
    pub fn test_sfasta_find_many_async_matches_find()
    {
        let mut in_buf = BufReader::new(
            File::open("test_data/test_convert.fasta")
                .expect("Unable to open testing file"),
        );

        let mut converter = Converter::default();
        converter
            .with_threads(6)
            .with_block_size(8 * 1024)
            .with_index();

        let out_buf =
            converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
        let bytes = out_buf.into_inner();

        let mut sfasta =
            SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
        sfasta.index_load().expect("Unable to load index");

        let ids = ["needle", "does-not-exist", "needle_last"];
        let path = persist_temp_sfasta(&bytes, "sfasta-find-many-async-parity");
        let async_results =
            SfastaParser::get_sequence_by_ids_parallel(&path, &ids, 2, true)
                .expect("parallel async-like lookup failed");
        let _ = fs::remove_file(&path);

        let sync_results = sfasta
            .get_sequence_by_ids(&ids)
            .expect("sync lookup failed");

        assert_eq!(async_results.len(), sync_results.len());
        assert_eq!(async_results[0].as_ref(), sync_results[0].as_ref());
        assert_eq!(async_results[1], sync_results[1]);
        assert_eq!(async_results[2].as_ref(), sync_results[2].as_ref());
    }

    #[test]
    pub fn test_sfasta_get_sequence_by_ids_matches_find()
    {
        let mut in_buf = BufReader::new(
            File::open("test_data/test_convert.fasta")
                .expect("Unable to open testing file"),
        );

        let mut converter = Converter::default();
        converter
            .with_threads(6)
            .with_block_size(8 * 1024)
            .with_index();

        let out_buf =
            converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
        let bytes = out_buf.into_inner();

        let mut sfasta =
            SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
        sfasta.index_load().expect("Unable to load index");

        let ids = ["needle", "does-not-exist", "needle_last"];
        let batch = sfasta.get_sequence_by_ids(&ids).expect("batch failed");

        let expected = ids
            .iter()
            .map(|id| sfasta.get_sequence_by_id(id).expect("lookup failed"))
            .collect::<Vec<_>>();

        assert_eq!(batch, expected);
    }

    #[test]
    pub fn test_sfasta_sequence_batch_and_slice_helpers()
    {
        let mut in_buf = BufReader::new(
            File::open("test_data/test_convert.fasta")
                .expect("Unable to open testing file"),
        );

        let mut converter = Converter::default();
        converter
            .with_threads(4)
            .with_block_size(8 * 1024)
            .with_index();

        let out_buf =
            converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
        let bytes = out_buf.into_inner();

        let mut sfasta =
            SfastaParser::open_from_buffer(Cursor::new(bytes)).unwrap();
        sfasta.index_load().expect("Unable to load index");

        let ids = ["needle", "does-not-exist", "needle_last"];
        let batch = sfasta
            .get_sequence_bytes_by_ids(&ids)
            .expect("sequence-only batch failed");

        let needle = sfasta
            .get_sequence_by_id("needle")
            .expect("needle lookup failed")
            .expect("needle missing")
            .sequence
            .expect("needle missing sequence");
        let last = sfasta
            .get_sequence_by_id("needle_last")
            .expect("needle_last lookup failed")
            .expect("needle_last missing")
            .sequence
            .expect("needle_last missing sequence");

        assert_eq!(batch[0].as_deref(), Some(needle.as_slice()));
        assert!(batch[1].is_none());
        assert_eq!(batch[2].as_deref(), Some(last.as_slice()));

        let slices = sfasta
            .get_sequence_slices_by_ids(&[
                SequenceSliceRequest {
                    id: "needle",
                    start: 1,
                    end: 4,
                },
                SequenceSliceRequest {
                    id: "needle_last",
                    start: 2,
                    end: 5,
                },
                SequenceSliceRequest {
                    id: "does-not-exist",
                    start: 0,
                    end: 3,
                },
            ])
            .expect("slice batch failed");

        assert_eq!(slices[0].as_deref(), Some(&needle[1..4]));
        assert_eq!(slices[1].as_deref(), Some(&last[2..5]));
        assert!(slices[2].is_none());
    }

    #[test]
    pub fn test_sfasta_get_sequence_by_ids_async_matches_get_sequence_by_ids()
    {
        let mut in_buf = BufReader::new(
            File::open("test_data/test_convert.fasta")
                .expect("Unable to open testing file"),
        );

        let mut converter = Converter::default();
        converter
            .with_threads(6)
            .with_block_size(8 * 1024)
            .with_index();

        let out_buf =
            converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
        let bytes = out_buf.into_inner();

        let mut sfasta =
            SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
        sfasta.index_load().expect("Unable to load index");

        let ids = ["needle", "does-not-exist", "needle_last"];
        let path = persist_temp_sfasta(&bytes, "sfasta-sequence-async-parity");
        let batch_async =
            SfastaParser::get_sequence_by_ids_parallel(&path, &ids, 2, true)
                .expect("parallel async-like batch failed");
        let _ = fs::remove_file(&path);
        let batch_sync =
            sfasta.get_sequence_by_ids(&ids).expect("batch sync failed");

        assert_eq!(batch_async, batch_sync);
    }

    #[test]
    pub fn test_sync_async_lookup_and_window_paths_stay_in_parity()
    {
        let mut in_buf = BufReader::new(
            File::open("test_data/test_convert.fasta")
                .expect("Unable to open testing file"),
        );

        let mut converter = Converter::default();
        converter
            .with_threads(4)
            .with_block_size(8 * 1024)
            .with_index();

        let out_buf =
            converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
        let bytes = out_buf.into_inner();

        let mut sfasta =
            SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
        sfasta.index_load().expect("Unable to load index");

        let ids = ["needle", "needle_last", "does-not-exist"];
        let sync_ordinals =
            sfasta.lookup_ordinals(&ids).expect("sync ordinals");
        let path = persist_temp_sfasta(&bytes, "sfasta-lookup-parity");
        let async_records =
            SfastaParser::get_sequence_by_ids_parallel(&path, &ids, 2, true)
                .expect("parallel async-like lookup failed");
        let _ = fs::remove_file(&path);
        let async_ordinals = async_records
            .iter()
            .zip(ids)
            .map(|(record, id)| {
                if record.is_some() {
                    sfasta.lookup_ordinal(id)
                } else {
                    Ok(None)
                }
            })
            .collect::<Result<Vec<_>, _>>()
            .expect("async-like ordinals");
        assert_eq!(sync_ordinals, async_ordinals);

        let sync_bytes =
            sfasta.get_sequence_bytes_by_ids(&ids).expect("sync bytes");
        let async_bytes = async_records
            .into_iter()
            .map(|record| record.and_then(|record| record.sequence))
            .collect::<Vec<_>>();
        assert_eq!(sync_bytes, async_bytes);

        let ordinals: Vec<u32> =
            sync_ordinals.iter().flatten().copied().collect();
        let requests: Vec<OrdinalSequenceSliceRequest> = ordinals
            .iter()
            .map(|ordinal| OrdinalSequenceSliceRequest {
                ordinal: *ordinal,
                start: 2,
                end: 13,
            })
            .collect();
        let sync_windows = sfasta
            .get_sequence_slices_by_ordinals(&requests)
            .expect("sync windows");
        let path = persist_temp_sfasta(&bytes, "sfasta-sync-async-parity");
        let parallel_windows =
            SfastaParser::get_sequence_slices_by_ordinals_parallel(
                &path, &requests, 2,
            )
            .expect("parallel windows");
        let _ = fs::remove_file(&path);
        assert_eq!(sync_windows, parallel_windows);
    }

    #[test]
    pub fn test_sfasta_get_sequence_by_ids_parallel()
    {
        let mut in_buf = BufReader::new(
            File::open("test_data/test_convert.fasta")
                .expect("Unable to open testing file"),
        );

        let mut converter = Converter::default();
        converter
            .with_threads(6)
            .with_block_size(8 * 1024)
            .with_index();

        let out_buf =
            converter.convert(&mut in_buf, Box::new(Cursor::new(Vec::new())));
        let bytes = out_buf.into_inner();
        let ids = ["needle", "does-not-exist", "needle_last", "needle"];

        let mut expected_sfasta =
            SfastaParser::open_from_buffer(Cursor::new(bytes.clone())).unwrap();
        let expected = expected_sfasta
            .get_sequence_by_ids(&ids)
            .expect("Unable to compute expected");

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = env::temp_dir()
            .join(format!("sfasta-parallel-api-{now}-{}", std::process::id()));
        fs::write(&path, bytes).expect("Unable to persist temporary sfasta");

        let parallel =
            SfastaParser::get_sequence_by_ids_parallel(&path, &ids, 3, false)
                .expect("Parallel lookup failed");
        let parallel_async =
            SfastaParser::get_sequence_by_ids_parallel(&path, &ids, 4, true)
                .expect("Parallel async-like lookup failed");

        let _ = fs::remove_file(&path);

        assert_eq!(expected, parallel);
        assert_eq!(expected, parallel_async);
    }

    #[test]
    fn record_group_parallel_workers_share_directory_and_match_sync_bytes()
    {
        let mut source = Vec::new();
        let mut ids = Vec::new();
        for ordinal in 0..96usize {
            let id = format!("record-{ordinal:03}");
            let sequence = (0..96 + ordinal % 23)
                .map(|index| b"ACGTN"[(index + ordinal) % 5])
                .collect::<Vec<_>>();
            source.extend_from_slice(b">");
            source.extend_from_slice(id.as_bytes());
            source.extend_from_slice(b" synthetic\n");
            source.extend_from_slice(&sequence);
            source.push(b'\n');
            ids.push(id);
        }

        let mut profile = CompressionProfile::preset_default();
        profile.record_groups.group_target_bytes = 512;
        profile.record_groups.sequence_chunk_bytes = 64;
        let mut converter = Converter::default();
        converter
            .with_threads(1)
            .with_index()
            .with_compression_profile(profile);
        let encoded = converter
            .convert(
                &mut BufReader::new(Cursor::new(source)),
                Box::new(Cursor::new(Vec::new())),
            )
            .into_inner();
        let path = persist_temp_sfasta(
            &encoded,
            "sfasta-shared-record-group-directory",
        );

        let mut queries = ids.clone();
        queries.push("missing-record".to_string());
        queries.extend(ids[..8].iter().cloned());
        assert!(queries.len() >= PARALLEL_ID_MIN_BATCH);

        let plan = record_group_id_chunks(
            &path.to_string_lossy(),
            &queries.iter().cloned().enumerate().collect::<Vec<_>>(),
            4,
        )
        .expect("plan record-group parallel work")
        .expect("record-group plan");
        let worker = plan.store.fresh_worker();
        assert!(plan.store.shares_static_metadata_with(&worker));

        let mut sync =
            SfastaParser::open_from_buffer(Cursor::new(encoded.clone()))
                .expect("open synchronous fixture");
        let borrowed = queries.iter().map(String::as_str).collect::<Vec<_>>();
        let expected = sync
            .get_sequence_bytes_by_ids(&borrowed)
            .expect("synchronous ID bytes");
        let parallel = SfastaParser::get_sequence_bytes_by_ids_parallel(
            &path, &queries, 4, false,
        )
        .expect("parallel ID bytes");
        assert_eq!(parallel, expected);

        let ordinal_requests = (0..96u32)
            .map(|ordinal| OrdinalSequenceSliceRequest {
                ordinal,
                start: ordinal % 11,
                end: ordinal % 11 + 37,
            })
            .collect::<Vec<_>>();
        let expected_windows = sync
            .get_sequence_slices_by_ordinals(&ordinal_requests)
            .expect("synchronous ordinal windows");
        let parallel_windows =
            SfastaParser::get_sequence_slices_by_ordinals_parallel(
                &path,
                &ordinal_requests,
                4,
            )
            .expect("parallel ordinal windows");
        assert_eq!(parallel_windows, expected_windows);

        let _ = fs::remove_file(&path);
    }

    #[test]
    pub fn test_parse_multiple_blocks()
    {
        let _ = env_logger::builder().is_test(true).try_init();
        let out_buf = Box::new(Cursor::new(Vec::new()));

        let mut in_buf = BufReader::new(
            File::open("test_data/test_sequence_conversion.fasta")
                .expect("Unable to open testing file"),
        );

        let mut converter = Converter::default();
        converter.with_threads(6).with_block_size(512).with_index();

        let mut out_buf = converter.convert(&mut in_buf, out_buf);

        if let Err(x) = out_buf.seek(SeekFrom::Start(0)) {
            panic!("Unable to seek to start of file, {x:#?}")
        };

        // NOTE: benchmark async + sync sequence loading paths with both
        // prefetch settings.
        let mut sfasta = SfastaParser::open_from_buffer(out_buf).unwrap();
        sfasta.index_load().expect("Unable to load index");
        assert!(sfasta.index_len() == Ok(10));

        let sequence = sfasta
            .get_sequence_by_id("test")
            .unwrap()
            .unwrap()
            .sequence
            .unwrap();
        println!("'test' Sequence length: {}", sequence.len());

        let sequence = sfasta
            .get_sequence_by_id("test3")
            .unwrap()
            .unwrap()
            .sequence
            .unwrap();
        let sequence = std::str::from_utf8(&sequence).unwrap();

        let sequence = sequence.trim();

        println!("'test3' Sequence length: {}", sequence.len());
        let last_ten = sequence.len() - 10;
        // println!("{:#?}", &sequence[last_ten..].as_bytes());
        println!("{:#?}", &sequence[last_ten..]);

        println!("{:#?}", &sequence[0..100]);
        assert!(
            &sequence[0..100]
                == "ATGCGATCCGCCCTTTCATGACTCGGGTCATCCAGCTCAATAACACAGACTATTTTATTGTTCTTCTTTGAAACCAGAACATAATCCATTGCCATGCCAT"
        );
        assert!(
            &sequence[48000..48100]
                == "AACCGGCAGGTTGAATACCAGTATGACTGTTGGTTATTACTGTTGAAATTCTCATGCTTACCACCGCGGAATAACACTGGCGGTATCATGACCTGCCGGT"
        );
        // Last 10

        assert!(&sequence[last_ten..] == "ATGTACAGCG");
        assert_eq!(sequence.len(), 48598);
    }

    #[test]
    pub fn test_find_does_not_trigger_infinite_loops()
    {
        let out_buf = Box::new(Cursor::new(Vec::new()));

        let mut in_buf = BufReader::new(
            File::open("test_data/test_sequence_conversion.fasta")
                .expect("Unable to open testing file"),
        );

        let mut converter = Converter::default();
        converter.with_block_size(512).with_threads(1);

        let mut out_buf = converter.convert(&mut in_buf, out_buf);

        if let Err(x) = out_buf.seek(SeekFrom::Start(0)) {
            panic!("Unable to seek to start of file, {x:#?}")
        };

        let mut sfasta = SfastaParser::open_from_buffer(out_buf).unwrap();
        sfasta.index_load().expect("Unable to load index");
        println!("Index len: {:#?}", sfasta.index_len());
        assert!(sfasta.index_len() == Ok(10));

        assert!(sfasta.get_sequence_by_id("test3").unwrap().is_some());

        assert!(sfasta.get_sequence_by_id("test").unwrap().is_some());
        assert!(sfasta.get_sequence_by_id("test2").unwrap().is_some());
        assert!(sfasta.get_sequence_by_id("test3").unwrap().is_some());
        assert!(sfasta.get_sequence_by_id("test4").unwrap().is_some());
        assert!(sfasta.get_sequence_by_id("test5").unwrap().is_some());
    }

    #[test]
    pub fn test_id_index_from_buffer_bplus()
    {
        let mut out = Cursor::new(Vec::new());
        let mut builder =
            crate::libcompression::BPlusTreeBuilder::<Vec<u8>, u32>::new(
                256, 256,
            );
        builder
            .append_sorted(b"bar".to_vec(), 7)
            .expect("Unable to write B+ leaf");
        builder
            .append_sorted(b"foo".to_vec(), 5)
            .expect("Unable to write B+ leaf");
        let index_pos = builder
            .write_to_buffer(&mut out)
            .expect("Unable to write B+ id index");

        let mut input = BufReader::new(Cursor::new(out.into_inner()));
        let index = IdIndex::from_buffer(&mut input, index_pos)
            .expect("Unable to read B+ id index");

        assert_eq!(index.len(), 2);
        assert_eq!(
            index
                .find_in_buffer(&mut input, "bar")
                .expect("missing bar"),
            7
        );
        assert_eq!(
            index
                .find_in_buffer(&mut input, "foo")
                .expect("missing foo"),
            5
        );
        assert!(index.find_in_buffer(&mut input, "baz").is_none());
    }

    #[test]
    pub fn test_id_index_from_buffer_invalid_format()
    {
        let mut input = BufReader::new(Cursor::new(vec![0u8; 4]));
        let err = IdIndex::from_buffer(&mut input, 0).unwrap_err();

        assert!(err.contains("Unsupported id index format"));
    }

    #[test]
    pub fn test_id_index_async_lookup_matches_sync()
    {
        let mut out = Cursor::new(Vec::new());
        let mut builder =
            crate::libcompression::BPlusTreeBuilder::<Vec<u8>, u32>::new(
                256, 256,
            );
        builder
            .append_sorted(b"bar".to_vec(), 7)
            .expect("Unable to write B+ leaf");
        builder
            .append_sorted(b"baz".to_vec(), 8)
            .expect("Unable to write B+ leaf");
        builder
            .append_sorted(b"foo".to_vec(), 5)
            .expect("Unable to write B+ leaf");
        let index_pos = builder
            .write_to_buffer(&mut out)
            .expect("Unable to write B+ id index");

        let data = out.into_inner();
        let mut sync_input = BufReader::new(Cursor::new(data.clone()));
        let index = IdIndex::from_buffer(&mut sync_input, index_pos)
            .expect("Unable to read B+ id index");

        assert_eq!(
            index
                .find_in_buffer(&mut sync_input, "bar")
                .expect("missing bar"),
            7
        );
        assert_eq!(
            index
                .find_in_buffer(&mut sync_input, "foo")
                .expect("missing foo"),
            5
        );
        assert!(index.find_in_buffer(&mut sync_input, "qux").is_none());

        let pages = match &index.storage {
            IdIndexStorage::OnDisk { pages, .. } => pages.clone(),
            _ => panic!("expected on-disk index"),
        };

        let data: std::sync::Arc<Vec<u8>> = std::sync::Arc::new(data);
        let async_pages = pages.clone();
        let mut loader = {
            let data = std::sync::Arc::clone(&data);
            let async_pages = async_pages.clone();
            move |page_id| {
                let data = std::sync::Arc::clone(&data);
                let async_pages = async_pages.clone();
                async move {
                    let Some(page_meta) = async_pages
                        .iter()
                        .find(|entry| entry.page_id == page_id)
                    else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "unknown page id",
                        ));
                    };

                    let start = page_meta.byte_offset as usize;
                    let end = start.saturating_add(page_meta.byte_len);
                    if end > data.len() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "page bytes out of bounds",
                        ));
                    }

                    Ok(data[start..end].to_vec())
                }
            }
        };

        let mut async_batch = block_on(
            index
                .find_many_in_buffer_async(&["bar", "foo", "qux"], &mut loader),
        );

        assert_eq!(async_batch.remove(0), Some(7));
        assert_eq!(async_batch.remove(0), Some(5));
        assert_eq!(async_batch.remove(0), None);
    }

    #[test]
    pub fn test_read_metadata_rejects_legacy_marker()
    {
        let mut input = Cursor::new(vec![0]);
        let err = read_metadata(&mut input).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn compact_length_sampler_matches_expanded_seeded_sampling()
    {
        let mut compact = CompactOrdinalLengths::new();
        compact
            .push_fixed(0, 3, 8)
            .expect("append fixed eligible run");
        compact
            .push_explicit(vec![(3, 5), (5, 11)])
            .expect("append variable eligible records");
        compact
            .push_fixed(7, 2, 9)
            .expect("append second fixed eligible run");
        let expanded = (0..compact.len())
            .map(|index| {
                let (ordinal, len) =
                    compact.get(index).expect("eligible record");
                OrdinalLength { ordinal, len }
            })
            .collect::<Vec<_>>();

        let expanded_sample =
            sample_windows_from_eligible_lengths(&expanded, 512, 4, 91)
                .expect("sample expanded pool");
        let compact_sample =
            sample_windows_from_compact_eligible_lengths(&compact, 512, 4, 91)
                .expect("sample compact pool");

        assert_eq!(compact_sample, expanded_sample);
    }

    #[test]
    fn indexed_length_sampler_matches_expanded_seeded_sampling()
    {
        const RECORDS: u32 = 65_537;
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
        .with_hash_index(false);
        let mut lengths = Vec::with_capacity(RECORDS as usize);
        let mut encoded = Cursor::new(Vec::new());
        for ordinal in 0..RECORDS {
            let len = 3 + ordinal.wrapping_mul(37) % 97;
            lengths.push(len);
            writer
                .push(
                    &mut encoded,
                    RecordGroupRecord {
                        sequence: vec![b'A'; len as usize],
                        ..RecordGroupRecord::default()
                    },
                )
                .expect("write indexed length fixture");
        }
        let section_offset = writer
            .finish(&mut encoded)
            .expect("finish indexed length fixture");
        let encoded = encoded.into_inner();
        let mut metadata_reader = Cursor::new(encoded.clone());
        let store =
            RecordGroupStore::from_reader(&mut metadata_reader, section_offset)
                .expect("open indexed length fixture");
        assert!(store.has_ordinal_length_index());

        let mut sfasta = Sfasta {
            buf: Some(RwLock::new(Box::new(BufReader::new(Cursor::new(
                encoded,
            ))))),
            record_groups: Some(store),
            ..Sfasta::default()
        };
        let requested = [RECORDS - 1, 0, 1024, 1023, RECORDS];
        let expected_lens = requested
            .iter()
            .map(|&ordinal| {
                lengths.get(ordinal as usize).map(|&len| len as usize)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            sfasta
                .sequence_lens_by_ordinals(&requested)
                .expect("batch indexed lengths"),
            expected_lens,
        );

        for required_len in [0, 3, 17, 73, 99, 100] {
            let eligible = lengths
                .iter()
                .copied()
                .enumerate()
                .filter(|(_, len)| *len >= required_len)
                .map(|(ordinal, len)| OrdinalLength {
                    ordinal: ordinal as u32,
                    len,
                })
                .collect::<Vec<_>>();
            for seed in [0, 1, 91, u64::MAX] {
                let expected = sample_windows_from_eligible_lengths(
                    &eligible, 257, 3, seed,
                )
                .expect("sample expanded length pool");
                let actual = sfasta
                    .sample_windows_by_length(257, 3, required_len, seed)
                    .expect("sample indexed length pool");
                assert_eq!(actual, expected);
            }
        }
        assert!(
            sfasta
                .sample_windows_by_length(0, 7, 5, 11)
                .unwrap()
                .is_empty()
        );
        sfasta
            .validate_ordinal_length_index()
            .expect("validate indexed lengths");
    }

    #[test]
    fn test_ordinal_metadata_accessors()
    {
        let source =
            b">test alpha header\nACGTACGTACGT\n>test2 beta header\nGGGTTTAAA\n"
                .to_vec();
        let mut in_buf =
            std::io::BufReader::new(std::io::Cursor::new(source.clone()));
        let mut converter = crate::conversion::Converter::default();
        converter.with_threads(1).with_index();
        let mut out_buf = converter
            .convert(&mut in_buf, Box::new(std::io::Cursor::new(Vec::new())));
        out_buf
            .seek(std::io::SeekFrom::Start(0))
            .expect("Unable to rewind converted buffer");
        let mut sfasta = SfastaParser::open_from_buffer(out_buf)
            .expect("Unable to open converted sfasta");
        sfasta.index_load().expect("Unable to load index");

        assert_eq!(sfasta.sequence_count(), 2);
        assert_eq!(sfasta.sequence_len_by_ordinal(0).unwrap(), Some(12));
        assert_eq!(sfasta.sequence_len_by_ordinal(999).unwrap(), None);

        let lens = sfasta.sequence_lens_by_ordinals(&[0, 1, 999]).unwrap();
        assert_eq!(lens[0], Some(12));
        assert_eq!(lens[1], Some(9));
        assert_eq!(lens[2], None);

        let ids = sfasta.get_ids_by_ordinals(&[0, 1, 999]).unwrap();
        assert_eq!(ids[0].as_deref(), Some("test"));
        assert_eq!(ids[1].as_deref(), Some("test2"));
        assert_eq!(ids[2], None);

        let window = sfasta
            .get_sequence_window_by_ordinal(0, 1, 5)
            .expect("window lookup failed")
            .expect("missing ordinal 0");
        let full = sfasta
            .get_sequence_by_index(0)
            .expect("sequence lookup failed")
            .expect("missing sequence")
            .sequence
            .expect("missing sequence payload");
        assert_eq!(window, full[1..5].to_vec());

        let eligible = sfasta.eligible_ordinals_by_min_len(10).unwrap();
        assert_eq!(eligible, vec![0]);

        let sampled = sfasta.sample_windows_by_length(4, 4, 8, 7).unwrap();
        assert_eq!(sampled.len(), 4);
        for request in sampled {
            let len = sfasta
                .sequence_len_by_ordinal(request.ordinal)
                .unwrap()
                .unwrap() as u32;
            assert_eq!(request.end - request.start, 4);
            assert!(request.end <= len);
        }

        let path =
            std::env::temp_dir().join("sfasta_ml_sampling_roundtrip.sfasta");
        let mut in_buf =
            std::io::BufReader::new(std::io::Cursor::new(source.clone()));
        let mut converter = crate::conversion::Converter::default();
        converter.with_threads(1).with_index();
        let out_buf = converter
            .convert(&mut in_buf, Box::new(std::io::Cursor::new(Vec::new())));
        std::fs::write(&path, out_buf.into_inner())
            .expect("Unable to persist temporary sfasta");
        let sampled_parallel =
            SfastaParser::sample_sequence_windows_by_length_parallel(
                &path, 4, 4, 8, 7, 2,
            )
            .expect("parallel sample+fetch failed");
        assert_eq!(sampled_parallel.len(), 4);
        for (request, sequence) in sampled_parallel {
            let seq = sequence.expect("missing sampled sequence");
            assert_eq!(seq.len(), (request.end - request.start) as usize);
        }
        let _ = std::fs::remove_file(path);
    }
}

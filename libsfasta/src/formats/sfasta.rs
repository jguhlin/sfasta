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
    libcompression::CompressionConfig,
    record_group::{RecordGroupQueryHit, RecordGroupStore},
};
use rand::prelude::*;
use rand_chacha::ChaCha20Rng;

use crate::datatypes::*;

type OrdinalSliceResult =
    Result<Vec<(OrdinalSequenceSliceRequest, Option<Vec<u8>>)>, String>;
type IndexedBytesResult = Result<Vec<(usize, Option<Vec<u8>>)>, String>;
type IndexedSequenceResult = Result<Vec<(usize, Option<Sequence>)>, String>;
type IndexedKmerGroupResult =
    Result<Vec<(usize, Vec<Option<Vec<u8>>>)>, String>;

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
    Ok(CompressionProfileKind::from_u8(read_u8_le(input)?))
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
            let len = read_u32_le(input)? as usize;
            let mut value = vec![0u8; len];
            input.read_exact(&mut value)?;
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
    let path = path.as_ref();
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
        Some(RecordGroupStoreStats {
            total_bytes: store.total_bytes(),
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
    let metadata_start = input.stream_position()?;

    let read_manual_metadata = |input: &mut R| -> io::Result<Metadata> {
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
    };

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

    input.seek(SeekFrom::Start(metadata_start + 1))?;
    read_manual_metadata(input)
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
        let sequence_locs = seqloc.sequence_locs(self.get_block_size());
        Ok(Some(
            self.get_sequence(&sequence_locs, seqloc.get_masking())
                .unwrap(),
        ))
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

        let sequence_locs = seqloc.sequence_locs(block_size);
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

        for loc in &sequence_locs {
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

        let sequence =
            self.sequence_bytes_from_seqloc(seqloc)?.unwrap_or_default();
        let seq_len = sequence.len() as u32;
        let mut out = Vec::with_capacity(starts.len());
        for &start in starts {
            let Some(end) = start.checked_add(k) else {
                out.push(None);
                continue;
            };
            if end > seq_len {
                out.push(None);
                continue;
            }
            out.push(Some(sequence[start as usize..end as usize].to_vec()));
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
            let ordinals = self.lookup_ordinals(ids)?;
            let mut out = Vec::with_capacity(ids.len());
            for (query_idx, maybe_ordinal) in ordinals.into_iter().enumerate() {
                match maybe_ordinal {
                    Some(ordinal) => {
                        let seq = {
                            let mut buf = &mut *self
                                .buf
                                .as_ref()
                                .unwrap()
                                .write()
                                .unwrap();
                            self.record_groups
                                .as_mut()
                                .unwrap()
                                .sequence_bytes_by_ordinal(&mut buf, ordinal)
                                .map_err(|_| {
                                    "Unable to decode record-group sequence"
                                })?
                        };
                        let verified =
                            self.get_id_by_ordinal(ordinal).ok().as_deref()
                                == Some(ids[query_idx]);
                        out.push(if verified { seq } else { None });
                    }
                    None => out.push(None),
                }
            }
            return Ok(out);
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
            let ids = requests.iter().map(|req| req.id).collect::<Vec<_>>();
            let ordinals = self.lookup_ordinals(&ids)?;
            let mut out = Vec::with_capacity(requests.len());
            for (request, maybe_ordinal) in requests.iter().zip(ordinals) {
                match maybe_ordinal {
                    Some(ordinal) => {
                        let verified =
                            self.get_id_by_ordinal(ordinal).ok().as_deref()
                                == Some(request.id);
                        if verified {
                            out.push(self.get_sequence_window_by_ordinal(
                                ordinal,
                                request.start,
                                request.end,
                            )?);
                        } else {
                            out.push(None);
                        }
                    }
                    None => out.push(None),
                }
            }
            return Ok(out);
        }

        let ids = requests.iter().map(|req| req.id).collect::<Vec<_>>();
        let ordinals = self.lookup_ordinals(&ids)?;
        let mut out = Vec::with_capacity(requests.len());
        for (request, maybe_ordinal) in requests.iter().zip(ordinals) {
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
                    out.push(self.sequence_slice_bytes_from_seqloc(
                        &seqloc,
                        request.start,
                        request.end,
                    )?);
                }
                None => out.push(None),
            }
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
            let mut out = Vec::with_capacity(requests.len());
            for request in requests {
                out.push(self.get_sequence_window_by_ordinal(
                    request.ordinal,
                    request.start,
                    request.end,
                )?);
            }
            return Ok(out);
        }

        let mut out = Vec::with_capacity(requests.len());
        for request in requests {
            let Some(seqloc) = self.get_seqloc(request.ordinal as usize)?
            else {
                out.push(None);
                continue;
            };
            out.push(self.sequence_slice_bytes_from_seqloc(
                &seqloc,
                request.start,
                request.end,
            )?);
        }
        Ok(out)
    }

    /// Retrieve grouped k-mer windows for ordinals without repeated
    /// full lookup.
    pub fn get_kmers_by_ordinals_grouped(
        &mut self,
        requests: &[OrdinalKmerGroupRequest],
    ) -> Result<Vec<Vec<Option<Vec<u8>>>>, &'static str>
    {
        let mut out = Vec::with_capacity(requests.len());
        for request in requests {
            let Some(seqloc) = self.get_seqloc(request.ordinal as usize)?
            else {
                out.push(vec![None; request.starts.len()]);
                continue;
            };
            out.push(self.sequence_kmers_from_seqloc(
                &seqloc,
                &request.starts,
                request.k,
            )?);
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
            let total = self.sequence_count();
            let mut out = Vec::with_capacity(total.min(1024));
            for ordinal in 0..total {
                let ordinal_u32 = u32::try_from(ordinal)
                    .map_err(|_| "ordinal exceeds u32")?;
                let Some(len) = self.sequence_len_by_ordinal(ordinal_u32)?
                else {
                    continue;
                };
                if len >= min_len as usize {
                    out.push(OrdinalLength {
                        ordinal: ordinal_u32,
                        len: len
                            .try_into()
                            .map_err(|_| "sequence length exceeds u32")?,
                    });
                }
            }
            return Ok(out);
        }

        self.get_seqlocs()?;

        let preloaded = &self
            .seqlocs
            .as_ref()
            .ok_or("Missing seqlocs store")?
            .preloaded_data;

        let mut out = Vec::with_capacity(preloaded.len().min(1024));
        for (ordinal, seqloc) in preloaded.iter().enumerate() {
            let len = self.seqloc_len(seqloc) as u32;
            if len >= min_len {
                out.push(OrdinalLength {
                    ordinal: ordinal
                        .try_into()
                        .map_err(|_| "ordinal exceeds u32")?,
                    len,
                });
            }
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
        let mut out = Vec::with_capacity(ordinals.len());
        for &ordinal in ordinals {
            out.push(self.sequence_len_by_ordinal(ordinal)?);
        }
        Ok(out)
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

/// Convenience entry points for opening files and running parallel
/// read helpers.
pub struct SfastaParser<'sfa>
{
    pub sfasta: Sfasta<'sfa>,
}

impl<'sfa> SfastaParser<'sfa>
{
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
        // Check file size is reasonable:
        let metadata = std::fs::metadata(&path).unwrap();
        if metadata.len() < 128 {
            // 128 is a guess, but should figure out the header size....
            return Err(
                "File size is too small to be a valid SFASTA".to_string()
            );
        }

        let in_buf = std::fs::File::open(&path).unwrap_or_else(|_| {
            panic!("Unable to open file: {}", path.as_ref().display())
        });
        let in_buf = std::io::BufReader::new(in_buf);
        SfastaParser::open_from_buffer(in_buf)
    }

    // NOTE: parallel load path can be revisited if needed.
    /// Open an `.sfasta` reader from any `Read + Seek` buffer.
    pub fn open_from_buffer<R>(mut in_buf: R) -> Result<Sfasta<'sfa>, String>
    where
        R: 'sfa + Read + Seek + Send + Sync + BufRead,
    {
        // Confirm buffer is a reasonable size. 128 is random but maybe
        // acceptable size...
        let buffer_length = in_buf.seek(SeekFrom::End(0)).unwrap();
        if buffer_length < 128 {
            return Result::Err(
                "File is too small to be a valid SFASTA".to_string(),
            );
        }

        in_buf.seek(SeekFrom::Start(0)).unwrap();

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
        in_buf
            .seek(SeekFrom::Start(seqlocs_loc.get()))
            .expect("Unable to work with seek API");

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
    /// thread-local.
    /// Parallel full-sequence byte retrieval by ID.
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

        let requested_threads = if threads == 0 { 1 } else { threads };
        let filename = path.as_ref().to_string_lossy().to_string();

        let queries = ids
            .iter()
            .enumerate()
            .map(|(index, id)| (index, id.as_ref().to_string()))
            .collect::<Vec<_>>();

        let all_results = if requested_threads == 1 {
            sfasta_id_worker_lookup_bytes(filename, queries, async_mode)?
        } else {
            let mut chunks = vec![Vec::new(); requested_threads];
            for (chunk_idx, item) in queries.into_iter().enumerate() {
                let target = chunk_idx % requested_threads;
                chunks[target].push(item);
            }

            let mut handles = Vec::with_capacity(chunks.len());
            for chunk in chunks.into_iter().filter(|chunk| !chunk.is_empty()) {
                let filename = filename.clone();
                handles.push(std::thread::spawn(move || {
                    sfasta_id_worker_lookup_bytes(filename, chunk, async_mode)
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

        let mut output = vec![None; ids.len()];
        for (idx, seq) in all_results {
            output[idx] = seq;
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
        nix::fcntl::posix_fadvise(
            &file,
            0,
            0,
            nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
        )
        .map_err(|why| format!("Fadvise failed for {filename}: {why}"))?;

        let in_buf = std::io::BufReader::new(file);
        let mut sfasta = SfastaParser::open_from_buffer(in_buf)?;
        let required_len = window_len.max(min_len);
        let eligible =
            sfasta.eligible_ordinal_lengths_by_min_len(required_len)?;
        let requests = sample_windows_from_eligible_lengths(
            &eligible, count, window_len, seed,
        )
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

        let requested_threads = if threads == 0 { 1 } else { threads };
        let filename = path.as_ref().to_string_lossy().to_string();
        let indexed = requests
            .iter()
            .map(|req| (req.id.to_string(), req.start, req.end))
            .enumerate()
            .collect::<Vec<_>>();

        let all_results = if requested_threads == 1 {
            sfasta_id_slice_worker(filename, indexed, async_mode)?
        } else {
            let mut chunks = vec![Vec::new(); requested_threads];
            for (chunk_idx, item) in indexed.into_iter().enumerate() {
                let target = chunk_idx % requested_threads;
                chunks[target].push(item);
            }

            let mut handles = Vec::with_capacity(chunks.len());
            for chunk in chunks.into_iter().filter(|chunk| !chunk.is_empty()) {
                let filename = filename.clone();
                handles.push(std::thread::spawn(move || {
                    sfasta_id_slice_worker(filename, chunk, async_mode)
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

        let requested_threads = if threads == 0 { 1 } else { threads };
        let filename = path.as_ref().to_string_lossy().to_string();
        let indexed = requests.iter().cloned().enumerate().collect::<Vec<_>>();

        let all_results = if requested_threads == 1 {
            sfasta_ordinal_kmer_group_worker(filename, indexed)?
        } else {
            let mut chunks = vec![Vec::new(); requested_threads];
            for (chunk_idx, item) in indexed.into_iter().enumerate() {
                let target = chunk_idx % requested_threads;
                chunks[target].push(item);
            }

            let mut handles = Vec::with_capacity(chunks.len());
            for chunk in chunks.into_iter().filter(|chunk| !chunk.is_empty()) {
                let filename = filename.clone();
                handles.push(std::thread::spawn(move || {
                    sfasta_ordinal_kmer_group_worker(filename, chunk)
                }));
            }

            let mut ordered = Vec::new();
            for handle in handles {
                let mut batch = handle
                    .join()
                    .map_err(|_| "kmer worker panicked".to_string())?
                    .map_err(|why| why.to_string())?;
                ordered.append(&mut batch);
            }

            ordered
        };

        let mut output = vec![Vec::new(); requests.len()];
        for (idx, seqs) in all_results {
            output[idx] = seqs;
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

        let requested_threads = if threads == 0 || ids.len() < 512 {
            1
        } else {
            threads
        };
        let filename = path.as_ref().to_string_lossy().to_string();

        let queries = ids
            .iter()
            .enumerate()
            .map(|(index, id)| (index, id.as_ref().to_string()))
            .collect::<Vec<_>>();

        let all_results = if requested_threads == 1 {
            sfasta_id_worker_lookup(filename, queries, async_mode)?
        } else {
            let chunks = if !async_mode {
                record_group_id_chunks(&filename, &queries, requested_threads)?
                    .unwrap_or_else(|| {
                        let chunk_len =
                            queries.len().div_ceil(requested_threads);
                        queries
                            .chunks(chunk_len.max(1))
                            .map(|chunk| chunk.to_vec())
                            .collect()
                    })
            } else {
                let chunk_len = queries.len().div_ceil(requested_threads);
                queries
                    .chunks(chunk_len.max(1))
                    .map(|chunk| chunk.to_vec())
                    .collect()
            };

            let chunks = chunks
                .into_iter()
                .filter(|chunk| !chunk.is_empty())
                .collect::<Vec<_>>();
            if chunks.len() == 1 {
                sfasta_id_worker_lookup(
                    filename,
                    chunks.into_iter().next().unwrap(),
                    async_mode,
                )?
            } else {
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
            output[idx] = seq;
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
    nix::fcntl::posix_fadvise(
        &file,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
    )
    .map_err(|why| format!("Fadvise failed for {filename}: {why}"))?;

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

fn record_group_id_chunks(
    filename: &str,
    queries: &[(usize, String)],
    threads: usize,
) -> Result<Option<Vec<Vec<(usize, String)>>>, String>
{
    let file = std::fs::File::open(filename)
        .map_err(|why| format!("Unable to open file {filename}: {why}"))?;
    let mut sfasta =
        SfastaParser::open_from_buffer(std::io::BufReader::new(file))?;
    if sfasta.record_groups.is_none() {
        return Ok(None);
    }
    if queries.len() < 512 {
        return Ok(Some(vec![queries.to_vec()]));
    }

    let strings = queries
        .iter()
        .map(|(_, id)| id.as_str())
        .collect::<Vec<_>>();
    let hits = {
        let mut buf = sfasta.buf.as_ref().unwrap().write().unwrap();
        sfasta
            .record_groups
            .as_mut()
            .unwrap()
            .lookup_query_hits_by_group(&mut *buf, &strings)
            .map_err(|why| why.to_string())?
    };

    let mut by_group: HashMap<usize, Vec<(usize, String)>> = HashMap::new();
    for RecordGroupQueryHit {
        query_index,
        group_index,
    } in hits
    {
        let (original_index, id) = &queries[query_index];
        by_group
            .entry(group_index)
            .or_default()
            .push((*original_index, id.clone()));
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

    Ok(Some(chunks))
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
    nix::fcntl::posix_fadvise(
        &file,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
    )
    .map_err(|why| format!("Fadvise failed for {filename}: {why}"))?;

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
    nix::fcntl::posix_fadvise(
        &file,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
    )
    .map_err(|why| format!("Fadvise failed for {filename}: {why}"))?;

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
    if eligible.is_empty() || count == 0 {
        return Ok(Vec::new());
    }

    let mut rng = ChaCha20Rng::seed_from_u64(seed);
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let entry = eligible
            .choose(&mut rng)
            .ok_or("no eligible ordinals available")?;
        let max_start = entry.len.saturating_sub(window_len);
        let start = if max_start == 0 {
            0
        } else {
            rng.random_range(0..=max_start)
        };
        out.push(OrdinalSequenceSliceRequest {
            ordinal: entry.ordinal,
            start,
            end: start.saturating_add(window_len),
        });
    }
    Ok(out)
}

fn partition_ordinal_slice_requests(
    requests: Vec<(usize, OrdinalSequenceSliceRequest)>,
    threads: usize,
) -> Vec<Vec<(usize, OrdinalSequenceSliceRequest)>>
{
    let mut groups: HashMap<u32, Vec<(usize, OrdinalSequenceSliceRequest)>> =
        HashMap::new();
    for (idx, request) in requests {
        groups
            .entry(request.ordinal)
            .or_default()
            .push((idx, request));
    }

    let mut grouped = groups.into_values().collect::<Vec<_>>();
    grouped.sort_by_key(|group| Reverse(group.len()));

    let mut chunks = vec![Vec::new(); threads];
    let mut loads = vec![0usize; threads];
    for mut group in grouped {
        let target = loads
            .iter()
            .enumerate()
            .min_by_key(|(_, load)| **load)
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        loads[target] += group.len();
        chunks[target].append(&mut group);
    }

    chunks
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
    nix::fcntl::posix_fadvise(
        &file,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
    )
    .map_err(|why| format!("Fadvise failed for {filename}: {why}"))?;

    let in_buf = std::io::BufReader::new(file.try_clone().map_err(|why| {
        format!("Unable to duplicate file descriptor for {filename}: {why}")
    })?);
    let mut sfasta = SfastaParser::open_from_buffer(in_buf)?;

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

    let mut sequences = Vec::with_capacity(requests.len());
    for ((_, (_, start, end)), maybe_ordinal) in requests.iter().zip(ordinals) {
        match maybe_ordinal {
            Some(ordinal) => {
                let Some(seqloc) = sfasta
                    .get_seqloc(ordinal as usize)
                    .map_err(|why| why.to_string())?
                else {
                    sequences.push(None);
                    continue;
                };
                sequences.push(
                    sfasta
                        .sequence_slice_bytes_from_seqloc(&seqloc, *start, *end)
                        .map_err(|why| why.to_string())?,
                );
            }
            None => sequences.push(None),
        }
    }

    Ok(requests
        .into_iter()
        .zip(sequences)
        .map(|((idx, _), sequence)| (idx, sequence))
        .collect())
}

fn sfasta_ordinal_kmer_group_worker(
    filename: String,
    requests: Vec<(usize, OrdinalKmerGroupRequest)>,
) -> IndexedKmerGroupResult
{
    if requests.is_empty() {
        return Ok(Vec::new());
    }

    let file = std::fs::File::open(&filename)
        .map_err(|why| format!("Unable to open file {filename}: {why}"))?;

    #[cfg(unix)]
    nix::fcntl::posix_fadvise(
        &file,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
    )
    .map_err(|why| format!("Fadvise failed for {filename}: {why}"))?;

    let in_buf = std::io::BufReader::new(file);
    let mut sfasta = SfastaParser::open_from_buffer(in_buf)?;

    let mut out = Vec::with_capacity(requests.len());
    for (idx, request) in requests {
        let kmers = sfasta
            .get_kmers_by_ordinals_grouped(std::slice::from_ref(&request))
            .map_err(|why| why.to_string())?
            .into_iter()
            .next()
            .unwrap_or_default();
        out.push((idx, kmers));
    }
    Ok(out)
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
        if self.sfasta.index.is_none() || self.cur_idx >= self.sfasta.len() {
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

        let header = if !header.is_empty() {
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

        let sequence = if !sequences.is_empty() {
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
    use crate::conversion::Converter;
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

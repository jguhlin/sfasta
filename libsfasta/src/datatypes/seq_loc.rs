//! SeqLocs handle the location pointers for sequences, masks, IDs,
//! etc... Each SeqLoc will point to a start and a length of Loc
//! objects for a given sequence
//!
//! A Loc is a pointer to a sequence, and the start of it and length,
//! which are all u32's and found in the struct Loc
//!
//! SeqLocsStore is the collection of all seqlocs
//! SeqLocs are the complete data for a specific sequence
//! Locs are the pointers to the sequence data (and strings, etc)
//!
//! SeqLocs are pointed to from the sequence ID index (u32 ordinal ->
//! SeqLoc offset). The index now stores offsets via fixed-width
//! `libsfasta::index::paged_array`.

// Stored as a row, as we will often need to decode everything

// Sequences (ids, masking, scores, header, etc...)
// are stored in blocks, and then the range of the sequence
// SeqLoc stores Locs, which are (u32, u32, u32) (block, start, len)
// as struct Loc

// NOTE: get_seqloc_by_index optimization remains a future
// enhancement.

use crate::libcompression::compression::legacy;
use std::{
    io::{BufRead, Read, Seek, SeekFrom, Write},
    ops::Range,
};

use crate::{index::fixed_width::BlockLocator, libcompression::*};

// So each SeqLoc is:
// Each seq, masking, scores, header, ids, are the number for each
// type Then the Locs are stored in a Vec<Loc>
// So masking Locs are found as locs[sequence..sequence+masking]
// Compressed version is simply Vec<u8> of all the Locs
// NOTE: Base modification fields are reserved for future stream
// types.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
/// Location record describing where one sequence's component streams
/// live.
pub struct SeqLoc
{
    pub sequence: u16,
    pub masking: u16,
    pub scores: u16,
    pub signal: u16, // FUTURE: Add Nanopore signals (and/or others)
    pub headers: u16,
    pub ids: u16,
    pub mods: u16, // FUTURE: Add mods
    /// Bit flags describing fixed-layout optimizations.
    pub flags: u16,
    /// Referenced fixed-layout table entry, when present.
    pub fixed_layout_id: Option<u32>,
    /// Record index within the fixed layout.
    pub fixed_record_index: u32,
    /// Logical byte offset for fixed-layout sequence data.
    pub fixed_sequence_base_offset: u64,
    /// Fixed-layout sequence length.
    pub fixed_sequence_len: u32,
    /// Logical byte offset for fixed-layout quality data.
    pub fixed_scores_base_offset: u64,
    /// Fixed-layout quality length.
    pub fixed_scores_len: u32,
    /// Variable-layout locators for all active streams.
    pub locs: Vec<Loc>,
}

const SEQLOC_FIXED_SEQUENCE: u16 = 1 << 0;
const SEQLOC_FIXED_SCORES: u16 = 1 << 1;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
/// Shared layout description for runs of fixed-length records.
pub struct FixedRecordLayout
{
    /// Sequence length shared by all records in the run.
    pub sequence_len: u32,
    /// Quality length shared by all records in the run.
    pub scores_len: u32,
    /// Logical start offset of the sequence payload run.
    pub sequence_base_offset: u64,
    /// Logical start offset of the quality payload run.
    pub scores_base_offset: u64,
    /// Number of records covered by the run.
    pub record_count: u32,
}

impl SeqLoc
{
    pub const fn new() -> Self
    {
        Self {
            ids: 0,
            sequence: 0,
            masking: 0,
            scores: 0,
            signal: 0,
            headers: 0,
            mods: 0,
            flags: 0,
            fixed_layout_id: None,
            fixed_record_index: 0,
            fixed_sequence_base_offset: 0,
            fixed_sequence_len: 0,
            fixed_scores_base_offset: 0,
            fixed_scores_len: 0,
            locs: Vec::new(),
        }
    }

    pub fn ids_pos(&self) -> Range<usize>
    {
        0..self.ids as usize
    }

    pub fn sequence_pos(&self) -> Range<usize>
    {
        self.ids as usize..(self.sequence + self.ids) as usize
    }

    pub fn masking_pos(&self) -> Range<usize>
    {
        (self.sequence + self.ids) as usize
            ..(self.sequence + self.ids + self.masking) as usize
    }

    pub fn scores_pos(&self) -> Range<usize>
    {
        (self.sequence + self.masking + self.ids) as usize
            ..(self.sequence + self.masking + self.ids + self.scores) as usize
    }

    pub fn signal_pos(&self) -> Range<usize>
    {
        (self.sequence + self.masking + self.scores + self.ids) as usize
            ..(self.sequence
                + self.masking
                + self.scores
                + self.ids
                + self.signal) as usize
    }

    pub fn headers_pos(&self) -> Range<usize>
    {
        (self.sequence + self.masking + self.scores + self.signal + self.ids)
            as usize
            ..(self.sequence
                + self.masking
                + self.scores
                + self.signal
                + self.ids
                + self.headers) as usize
    }

    pub fn mods_pos(&self) -> Range<usize>
    {
        (self.sequence
            + self.masking
            + self.scores
            + self.signal
            + self.headers
            + self.ids) as usize
            ..(self.sequence
                + self.masking
                + self.scores
                + self.signal
                + self.headers
                + self.ids
                + self.mods) as usize
    }

    pub fn get_sequence(&self) -> &[Loc]
    {
        &self.locs[self.sequence_pos()]
    }

    pub fn get_masking(&self) -> &[Loc]
    {
        &self.locs[self.masking_pos()]
    }

    pub fn get_scores(&self) -> &[Loc]
    {
        &self.locs[self.scores_pos()]
    }

    pub fn get_signal(&self) -> &[Loc]
    {
        &self.locs[self.signal_pos()]
    }

    pub fn get_headers(&self) -> &[Loc]
    {
        &self.locs[self.headers_pos()]
    }

    pub fn get_ids(&self) -> &[Loc]
    {
        &self.locs[self.ids_pos()]
    }

    /// Replaces the current locator layout with the provided stream
    /// slices.
    #[allow(clippy::too_many_arguments)]
    pub fn add_locs(
        &mut self,
        ids: &[Loc],
        sequence: &[Loc],
        masking: &[Loc],
        scores: &[Loc],
        headers: &[Loc],
        mods: &[Loc],
        signal: &[Loc],
    )
    {
        self.sequence = sequence.len() as u16;
        self.masking = masking.len() as u16;
        self.scores = scores.len() as u16;
        self.signal = signal.len() as u16;
        self.headers = headers.len() as u16;
        self.ids = ids.len() as u16;
        self.mods = mods.len() as u16;

        self.locs.extend_from_slice(ids);
        self.locs.extend_from_slice(sequence);
        self.locs.extend_from_slice(masking);
        self.locs.extend_from_slice(scores);
        self.locs.extend_from_slice(signal);
        self.locs.extend_from_slice(headers);
        self.locs.extend_from_slice(mods);
    }

    pub fn has_headers(&self) -> bool
    {
        self.headers > 0
    }

    pub fn has_ids(&self) -> bool
    {
        self.ids > 0
    }

    pub fn has_masking(&self) -> bool
    {
        self.masking > 0
    }

    pub fn has_scores(&self) -> bool
    {
        self.scores > 0 || (self.flags & SEQLOC_FIXED_SCORES) != 0
    }

    pub fn has_signal(&self) -> bool
    {
        self.signal > 0
    }

    pub fn has_sequence(&self) -> bool
    {
        self.sequence > 0 || (self.flags & SEQLOC_FIXED_SEQUENCE) != 0
    }

    /// Returns the total logical sequence length for this record.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize
    {
        if self.has_fixed_sequence() {
            self.fixed_sequence_len as usize
        } else {
            self.get_sequence().iter().map(|loc| loc.len as usize).sum()
        }
    }

    pub fn has_fixed_sequence(&self) -> bool
    {
        (self.flags & SEQLOC_FIXED_SEQUENCE) != 0
    }

    pub fn has_fixed_scores(&self) -> bool
    {
        (self.flags & SEQLOC_FIXED_SCORES) != 0
    }

    /// Converts this record to use a fixed-layout sequence/score
    /// representation.
    pub fn set_fixed_layout(
        &mut self,
        layout_id: u32,
        record_index: u32,
        sequence_base_offset: u64,
        sequence_len: u32,
        scores_base_offset: u64,
        scores_len: u32,
    )
    {
        let ids = self.get_ids().to_vec();
        let masking = self.get_masking().to_vec();
        let headers = self.get_headers().to_vec();
        let mods = self.locs[self.mods_pos()].to_vec();
        let signal = self.get_signal().to_vec();

        self.locs.clear();
        self.add_locs(&ids, &[], &masking, &[], &headers, &mods, &signal);

        self.flags |= SEQLOC_FIXED_SEQUENCE;
        if scores_len > 0 {
            self.flags |= SEQLOC_FIXED_SCORES;
        } else {
            self.flags &= !SEQLOC_FIXED_SCORES;
        }
        self.fixed_layout_id = Some(layout_id);
        self.fixed_record_index = record_index;
        self.fixed_sequence_base_offset = sequence_base_offset;
        self.fixed_sequence_len = sequence_len;
        self.fixed_scores_base_offset = scores_base_offset;
        self.fixed_scores_len = scores_len;
    }

    /// Populates the fixed-layout fields from a shared layout entry.
    pub fn resolve_fixed_layout(
        &mut self,
        layout_id: u32,
        record_index: u32,
        layout: &FixedRecordLayout,
    )
    {
        self.fixed_layout_id = Some(layout_id);
        self.fixed_record_index = record_index;
        self.fixed_sequence_base_offset = layout.sequence_base_offset;
        self.fixed_sequence_len = layout.sequence_len;
        self.fixed_scores_base_offset = layout.scores_base_offset;
        self.fixed_scores_len = layout.scores_len;
    }

    fn materialize_fixed_locs(
        logical_offset: u64,
        len: u32,
        block_size: u32,
    ) -> Vec<Loc>
    {
        if len == 0 {
            return Vec::new();
        }

        let mut remaining = len;
        let mut offset = logical_offset;
        let block_size_u64 = u64::from(block_size);
        let mut out = Vec::with_capacity(
            usize::try_from((u64::from(len) / block_size_u64) + 1).unwrap_or(1),
        );

        while remaining > 0 {
            let block = u32::try_from(offset / block_size_u64)
                .expect("fixed layout block overflow");
            let start = u32::try_from(offset % block_size_u64)
                .expect("fixed layout start overflow");
            let available = block_size.saturating_sub(start);
            let take = remaining.min(available);
            out.push(Loc::new(block, start, take));
            remaining -= take;
            offset = offset.saturating_add(u64::from(take));
        }

        out
    }

    pub fn sequence_locs(&self, block_size: u32) -> Vec<Loc>
    {
        if self.has_fixed_sequence() {
            Self::materialize_fixed_locs(
                self.fixed_sequence_base_offset
                    + (u64::from(self.fixed_record_index)
                        * u64::from(self.fixed_sequence_len)),
                self.fixed_sequence_len,
                block_size,
            )
        } else {
            self.get_sequence().to_vec()
        }
    }

    pub fn score_locs(&self, block_size: u32) -> Vec<Loc>
    {
        if self.has_fixed_scores() {
            Self::materialize_fixed_locs(
                self.fixed_scores_base_offset
                    + (u64::from(self.fixed_record_index)
                        * u64::from(self.fixed_scores_len)),
                self.fixed_scores_len,
                block_size,
            )
        } else {
            self.get_scores().to_vec()
        }
    }

    // Convert Vec of Locs to the ranges of the sequence...
    pub fn seq_location_splits(sequence: &[Loc]) -> Vec<std::ops::Range<u32>>
    {
        let mut locations = Vec::with_capacity(sequence.len());

        if sequence.is_empty() {
            return locations;
        }

        let mut start = 0;

        for loc in sequence {
            let len = loc.len;
            locations.push(start..start + len);
            start += len;
        }
        locations
    }

    // Convert range to locs to slice
    // Have to map ranges to the Vec<Locs>
    // NOTE: This routine currently handles sequence locs only.
    // NOTE: staggered Locs are not currently represented in input layout.
    // exist....
    pub fn seq_slice(
        &self,
        block_size: u32,
        range: std::ops::Range<u32>,
    ) -> Vec<Loc>
    {
        let mut new_locs = Vec::new();

        let locs = self.sequence_locs(block_size);

        let splits = SeqLoc::seq_location_splits(&locs);

        let end = range.end - 1;

        for (i, split) in splits.iter().enumerate() {
            if split.contains(&range.start) && split.contains(&end) {
                // This loc contains the entire range
                // So for example, Loc is 1500..2000, and the range we want is
                // 20..50 (translates to 1520..1550)
                let start = range.start.saturating_sub(split.start);
                let end = range.end.saturating_sub(split.start);
                new_locs.push(locs[i].slice(start..end));
                break; // We are done if it contains the entire
            // range...
            } else if split.contains(&range.start) {
                // Loc contains the start of the range...
                // For example, Loc is 1500..2000 (length 500 in this Loc) and
                // the range we want is 450..550 (so 1950..2000
                // from this loc, and another 100 from the next loc)
                let start = range.start.saturating_sub(split.start);
                let end = block_size; // range.end.saturating_sub(split.start);
                new_locs.push(locs[i].slice(start..end));
            } else if split.contains(&end) {
                // Loc contains the end of the range...
                // For example, Loc is 1500..2000 (length 500 in this Loc,
                // starting at 1000) and the range we want is
                // 900..1200 (so 1500..1700 from this loc)
                let start = range.start.saturating_sub(split.start);
                let end = range.end.saturating_sub(split.start);
                new_locs.push(locs[i].slice(start..end));
                break; // We are done if it contains the end of the
            // range...
            } else if split.start > range.start && split.end < range.end {
                // Loc contains the entire range...
                // For example, Loc is 1500..2000 (length 500 in the Loc) and
                // the range we want is 450..550 (so 1500..1550
                // from this loc, and another 100 from the previous loc)
                new_locs.push(locs[i]);
            } else {
                // Loc does not contain the range...
                // For example, Loc is 1500..2000 (length 500 in the
                // Loc) and the range we want is 250..350 (so
                // 1750..1800 from this loc)
            }
        }

        new_locs
    }
}

const LENGTH_PREFIX_BYTES: usize = 8;
const SEQLOC_HEADER_V1_BYTES: usize = 14;
const SEQLOC_HEADER_V2_BYTES: usize = 16;
const LOC_BYTES: usize = 12;
const FIXED_LAYOUT_REF_BYTES: usize = 8;
const SEQLOC_COMPRESSION_MAGIC: u32 = 0x534f_4c43; // "SLOC"
const SEQLOC_COMPRESSION_METADATA_BYTES: usize = 6;
const FIXED_LAYOUTS_MAGIC: u32 = 0x5346_4c59; // "SFLY"
const FIXED_LAYOUT_HEADER_BYTES: usize = 8;
const FIXED_LAYOUT_ENTRY_BYTES: usize = 28;
const SEQLOC_PAGE_DIR_MAGIC: u32 = 0x534c_5047; // "SLPG"
const SEQLOC_PAGE_LEGACY_MAGIC: u32 = 0x534c_5041; // "SLPA"
const SEQLOC_PAGE_MAGIC: u32 = 0x534c_5032; // "SLP2"
const SEQLOC_PAGE_DIR_HEADER_BYTES: usize = 20;
const SEQLOC_PAGE_DIR_ENTRY_BYTES: usize = 20;
const SEQLOC_PAGE_HEADER_BYTES: usize = 16;
const SEQLOC_PAGE_RECORD_LEN_BYTES: usize = 2;
const DEFAULT_SEQLOC_PAGE_TARGET_RECORDS: usize = 256;
const DEFAULT_SEQLOC_PAGE_RESTART_INTERVAL: usize = 16;

#[inline]
fn encode_u16_le(out: &mut Vec<u8>, value: u16)
{
    out.extend_from_slice(&value.to_le_bytes());
}

#[inline]
fn encode_u32_le(out: &mut Vec<u8>, value: u32)
{
    out.extend_from_slice(&value.to_le_bytes());
}

#[inline]
fn decode_u16_le(bytes: &[u8], offset: usize) -> u16
{
    let mut value = [0u8; 2];
    value.copy_from_slice(&bytes[offset..offset + 2]);
    u16::from_le_bytes(value)
}

#[inline]
fn decode_u32_le(bytes: &[u8], offset: usize) -> u32
{
    let mut value = [0u8; 4];
    value.copy_from_slice(&bytes[offset..offset + 4]);
    u32::from_le_bytes(value)
}

#[inline]
fn decode_u16_prefix(bytes: &[u8], offset: usize)
-> Result<usize, &'static str>
{
    let end = offset
        .checked_add(SEQLOC_PAGE_RECORD_LEN_BYTES)
        .ok_or("SeqLoc page length prefix overflow")?;
    if end > bytes.len() {
        return Err("SeqLoc page truncated");
    }

    Ok(usize::from(decode_u16_le(bytes, offset)))
}

#[inline]
fn read_u32_le<R: Read>(input: &mut R) -> std::io::Result<u32>
{
    let mut value = [0u8; 4];
    input.read_exact(&mut value)?;
    Ok(u32::from_le_bytes(value))
}

#[inline]
fn read_u64_le<R: Read>(input: &mut R) -> std::io::Result<u64>
{
    let mut value = [0u8; 8];
    input.read_exact(&mut value)?;
    Ok(u64::from_le_bytes(value))
}

#[inline]
fn compression_type_to_code(compression_type: CompressionType) -> u8
{
    compression_type.code()
}

#[inline]
fn compression_type_from_code(compression_type: u8) -> Option<CompressionType>
{
    CompressionType::from_code(compression_type).ok()
}

fn encode_seqloc_raw(seqloc: SeqLoc) -> Vec<u8>
{
    let mut encoded = Vec::with_capacity(
        SEQLOC_HEADER_V2_BYTES
            + if seqloc.fixed_layout_id.is_some() {
                FIXED_LAYOUT_REF_BYTES
            } else {
                0
            }
            + seqloc.locs.len() * LOC_BYTES,
    );

    encode_u16_le(&mut encoded, seqloc.ids);
    encode_u16_le(&mut encoded, seqloc.sequence);
    encode_u16_le(&mut encoded, seqloc.masking);
    encode_u16_le(&mut encoded, seqloc.scores);
    encode_u16_le(&mut encoded, seqloc.signal);
    encode_u16_le(&mut encoded, seqloc.headers);
    encode_u16_le(&mut encoded, seqloc.mods);
    encode_u16_le(&mut encoded, seqloc.flags);

    if let Some(layout_id) = seqloc.fixed_layout_id {
        encode_u32_le(&mut encoded, layout_id);
        encode_u32_le(&mut encoded, seqloc.fixed_record_index);
    }

    for loc in &seqloc.locs {
        encode_u32_le(&mut encoded, loc.block);
        encode_u32_le(&mut encoded, loc.start);
        encode_u32_le(&mut encoded, loc.len);
    }

    encoded
}

fn decode_seqloc_raw(bytes: &[u8]) -> Result<SeqLoc, &'static str>
{
    if bytes.len() < SEQLOC_HEADER_V1_BYTES {
        return Err("Unable to decode SeqLoc");
    }

    let (
        ids,
        sequence,
        masking,
        scores,
        signal,
        headers,
        mods,
        flags,
        fixed_layout_id,
        fixed_record_index,
        mut offset,
    ) = if bytes.len() >= SEQLOC_HEADER_V2_BYTES {
        let flags = decode_u16_le(bytes, 14);
        let has_fixed_ref =
            (flags & (SEQLOC_FIXED_SEQUENCE | SEQLOC_FIXED_SCORES)) != 0;
        let expected_header = if has_fixed_ref {
            SEQLOC_HEADER_V2_BYTES + FIXED_LAYOUT_REF_BYTES
        } else {
            SEQLOC_HEADER_V2_BYTES
        };

        if bytes.len() >= expected_header
            && (bytes.len() - expected_header).is_multiple_of(LOC_BYTES)
        {
            (
                decode_u16_le(bytes, 0),
                decode_u16_le(bytes, 2),
                decode_u16_le(bytes, 4),
                decode_u16_le(bytes, 6),
                decode_u16_le(bytes, 8),
                decode_u16_le(bytes, 10),
                decode_u16_le(bytes, 12),
                flags,
                if has_fixed_ref {
                    Some(decode_u32_le(bytes, 16))
                } else {
                    None
                },
                if has_fixed_ref {
                    decode_u32_le(bytes, 20)
                } else {
                    0
                },
                expected_header,
            )
        } else {
            return Err("Unable to decode SeqLoc");
        }
    } else if (bytes.len() - SEQLOC_HEADER_V1_BYTES).is_multiple_of(LOC_BYTES) {
        (
            decode_u16_le(bytes, 0),
            decode_u16_le(bytes, 2),
            decode_u16_le(bytes, 4),
            decode_u16_le(bytes, 6),
            decode_u16_le(bytes, 8),
            decode_u16_le(bytes, 10),
            decode_u16_le(bytes, 12),
            0,
            None,
            0,
            SEQLOC_HEADER_V1_BYTES,
        )
    } else {
        return Err("Unable to decode SeqLoc");
    };

    let mut locs =
        Vec::with_capacity((bytes.len().saturating_sub(offset)) / LOC_BYTES);
    while offset < bytes.len() {
        let block = decode_u32_le(bytes, offset);
        offset += 4;
        let start = decode_u32_le(bytes, offset);
        offset += 4;
        let len = decode_u32_le(bytes, offset);
        offset += 4;
        locs.push(Loc::new(block, start, len));
    }

    Ok(SeqLoc {
        ids,
        sequence,
        masking,
        scores,
        signal,
        headers,
        mods,
        flags,
        fixed_layout_id,
        fixed_record_index,
        fixed_sequence_base_offset: 0,
        fixed_sequence_len: 0,
        fixed_scores_base_offset: 0,
        fixed_scores_len: 0,
        locs,
    })
}

#[cfg(test)]
fn encode_seqloc(
    seqloc: SeqLoc,
    compression: &CompressionConfig,
) -> Result<Vec<u8>, &'static str>
{
    compression
        .compress(&encode_seqloc_raw(seqloc))
        .map_err(|_| "Unable to compress SeqLoc")
}

#[cfg(test)]
fn decode_seqloc(
    bytes: &[u8],
    compression: &CompressionConfig,
) -> Result<SeqLoc, &'static str>
{
    let bytes = legacy::decompress(compression, bytes)
        .map_err(|_| "Unable to decompress SeqLoc")?;
    decode_seqloc_raw(&bytes)
}

#[derive(Debug, Clone)]
struct SeqLocPageMeta
{
    first_ordinal: u32,
    record_count: u32,
    page_offset: u64,
    page_len: u32,
}

fn encode_seqloc_page(
    records: &[Vec<u8>],
    compression: &CompressionConfig,
    restart_interval: u32,
) -> Result<Vec<u8>, &'static str>
{
    let mut raw = Vec::new();
    raw.extend_from_slice(&SEQLOC_PAGE_MAGIC.to_le_bytes());
    raw.extend_from_slice(
        &u32::try_from(records.len())
            .map_err(|_| "Too many records in page")?
            .to_le_bytes(),
    );
    raw.extend_from_slice(&restart_interval.to_le_bytes());
    raw.extend_from_slice(
        &u32::try_from(records.len().div_ceil(restart_interval as usize))
            .map_err(|_| "Too many restart points")?
            .to_le_bytes(),
    );

    let restart_step = restart_interval as usize;
    let restart_count = records.len().div_ceil(restart_step);
    let mut restart_offsets = Vec::with_capacity(restart_count);
    let mut cursor = 0u32;
    for (idx, record) in records.iter().enumerate() {
        if idx % restart_step == 0 {
            restart_offsets.push(cursor);
        }
        let record_len = u16::try_from(record.len())
            .map_err(|_| "SeqLoc record too large for restart-coded page")?;
        cursor = cursor
            .checked_add(u32::from(record_len))
            .and_then(|value| {
                value.checked_add(
                    u32::try_from(SEQLOC_PAGE_RECORD_LEN_BYTES).unwrap(),
                )
            })
            .ok_or("SeqLoc page offset overflow")?;
    }

    for offset in &restart_offsets {
        raw.extend_from_slice(&offset.to_le_bytes());
    }
    for record in records {
        raw.extend_from_slice(
            &u16::try_from(record.len())
                .map_err(|_| "SeqLoc record too large for page")?
                .to_le_bytes(),
        );
        raw.extend_from_slice(record);
    }

    let compressed = compression
        .compress(&raw)
        .map_err(|_| "Unable to compress SeqLoc page")?;
    let mut page = Vec::with_capacity(4 + compressed.len());
    page.extend_from_slice(
        &u32::try_from(compressed.len())
            .map_err(|_| "SeqLoc page compressed length overflow")?
            .to_le_bytes(),
    );
    page.extend_from_slice(&compressed);
    Ok(page)
}

fn decode_seqloc_page_all(
    page_bytes: &[u8],
    compression: &CompressionConfig,
    expected_records: u32,
) -> Result<Vec<SeqLoc>, &'static str>
{
    if page_bytes.len() < 4 {
        return Err("SeqLoc page too small");
    }
    let compressed_len = decode_u32_le(page_bytes, 0) as usize;
    if page_bytes.len() != compressed_len + 4 {
        return Err("SeqLoc page length mismatch");
    }

    let raw = legacy::decompress(compression, &page_bytes[4..])
        .map_err(|_| "Unable to decompress SeqLoc page")?;
    if raw.len() < SEQLOC_PAGE_HEADER_BYTES {
        return Err("SeqLoc page header too small");
    }
    match decode_u32_le(&raw, 0) {
        SEQLOC_PAGE_MAGIC => {}
        SEQLOC_PAGE_LEGACY_MAGIC => {
            return Err("Unsupported legacy SeqLoc page format");
        }
        _ => return Err("Invalid SeqLoc page magic"),
    }

    let record_count = decode_u32_le(&raw, 4);
    if record_count != expected_records {
        return Err("SeqLoc page record count does not match its directory");
    }
    let record_count = record_count as usize;
    let restart_count = decode_u32_le(&raw, 12) as usize;
    let record_data_start = restart_count
        .checked_mul(4)
        .and_then(|size| SEQLOC_PAGE_HEADER_BYTES.checked_add(size))
        .ok_or("SeqLoc restart table size overflow")?;
    let available_record_bytes = raw
        .len()
        .checked_sub(record_data_start)
        .ok_or("SeqLoc page truncated")?;
    if record_count
        > available_record_bytes
            / (SEQLOC_PAGE_RECORD_LEN_BYTES + SEQLOC_HEADER_V1_BYTES)
    {
        return Err("SeqLoc page truncated");
    }

    let mut out = Vec::with_capacity(record_count);
    let mut cursor = record_data_start;
    for _ in 0..record_count {
        let record_len = decode_u16_prefix(&raw, cursor)?;
        cursor = cursor
            .checked_add(SEQLOC_PAGE_RECORD_LEN_BYTES)
            .ok_or("SeqLoc page cursor overflow")?;
        let end = cursor
            .checked_add(record_len)
            .ok_or("SeqLoc page record length overflow")?;
        if end > raw.len() {
            return Err("SeqLoc page truncated");
        }
        out.push(decode_seqloc_raw(&raw[cursor..end])?);
        cursor = end;
    }

    Ok(out)
}

// NOTE: SeqLocsStoreBuilder can be extended with targeted tests.
// NOTE: For very large data sets, pre-emptive in-memory compression
// may be added in the future.

/// Builder for the paged `SeqLocsStore` on-disk format.
pub struct SeqLocsStoreBuilder
{
    pub location: u64,
    pages: Vec<SeqLocPageMeta>,
    pub page_data: Vec<u8>,
    pub compression: CompressionConfig,
    pub fixed_layouts: Vec<FixedRecordLayout>,
    current_page_records: Vec<Vec<u8>>,
    page_target_records: usize,
    restart_interval: usize,
    count: usize,
}

impl Default for SeqLocsStoreBuilder
{
    fn default() -> Self
    {
        SeqLocsStoreBuilder {
            location: 0,
            pages: Vec::new(),
            page_data: Vec::new(),
            compression: CompressionConfig {
                compression_type: CompressionType::ZSTD,
                compression_level: 1,
                pre_compression_transform: CompressionTransform::None,
                compression_dict: None,
            },
            fixed_layouts: Vec::new(),
            current_page_records: Vec::new(),
            page_target_records: DEFAULT_SEQLOC_PAGE_TARGET_RECORDS,
            restart_interval: DEFAULT_SEQLOC_PAGE_RESTART_INTERVAL,
            count: 0,
        }
    }
}

impl SeqLocsStoreBuilder
{
    /// Creates an empty `SeqLocsStoreBuilder`.
    pub fn new() -> Self
    {
        SeqLocsStoreBuilder::default()
    }

    /// Sets the page compression config.
    pub fn with_compression(mut self, compression: CompressionConfig) -> Self
    {
        self.compression = compression;
        self
    }

    /// Sets the target record count for each page.
    pub fn with_page_target_records(
        mut self,
        page_target_records: usize,
    ) -> Self
    {
        self.page_target_records = page_target_records.max(1);
        self
    }

    /// Sets the restart spacing used inside each page.
    pub fn with_restart_interval(mut self, restart_interval: usize) -> Self
    {
        self.restart_interval = restart_interval.max(1);
        self
    }

    fn flush_page(&mut self) -> Result<(), &'static str>
    {
        if self.current_page_records.is_empty() {
            return Ok(());
        }

        let page = encode_seqloc_page(
            &self.current_page_records,
            &self.compression,
            self.restart_interval as u32,
        )?;
        let page_offset = u64::try_from(self.page_data.len())
            .map_err(|_| "SeqLoc page data too large")?;
        let page_len =
            u32::try_from(page.len()).map_err(|_| "SeqLoc page too large")?;
        let first_ordinal = u32::try_from(
            self.count.saturating_sub(self.current_page_records.len()),
        )
        .map_err(|_| "Too many SeqLocs")?;
        let record_count = u32::try_from(self.current_page_records.len())
            .map_err(|_| "Too many records in SeqLoc page")?;

        self.page_data.extend_from_slice(&page);
        self.pages.push(SeqLocPageMeta {
            first_ordinal,
            record_count,
            page_offset,
            page_len,
        });
        self.current_page_records.clear();
        Ok(())
    }

    /// Appends a shared fixed-record layout and returns its table
    /// index.
    pub fn add_fixed_layout(&mut self, layout: FixedRecordLayout) -> u32
    {
        self.fixed_layouts.push(layout);
        u32::try_from(self.fixed_layouts.len().saturating_sub(1))
            .expect("Too many fixed layouts")
    }

    /// Appends a `SeqLoc` and returns its ordinal.
    pub fn add_to_index(&mut self, seqloc: SeqLoc) -> u32
    {
        let encoded = encode_seqloc_raw(seqloc);
        self.current_page_records.push(encoded);

        self.count += 1;
        assert!(self.count < u32::MAX as usize, "Too many SeqLocs");
        if self.current_page_records.len() >= self.page_target_records {
            self.flush_page().expect("Unable to flush SeqLoc page");
        }
        self.count.saturating_sub(1) as u32
    }

    /// Overrides the serialized location used when writing the store.
    pub fn with_location(mut self, location: u64) -> Self
    {
        self.location = location;
        self
    }

    /// Serializes the store to a seekable writer and returns the
    /// start offset.
    pub fn write_to_buffer<W>(
        mut self,
        out_buf: &mut W,
    ) -> Result<u64, &'static str>
    where
        W: Write + Seek,
    {
        self.location = out_buf.stream_position().unwrap();
        self.flush_page()?;

        let payload_len = self.page_data.len() as u64;
        let layouts_len = FIXED_LAYOUT_HEADER_BYTES
            + (self.fixed_layouts.len() * FIXED_LAYOUT_ENTRY_BYTES);
        let page_dir_len = SEQLOC_PAGE_DIR_HEADER_BYTES
            + (self.pages.len() * SEQLOC_PAGE_DIR_ENTRY_BYTES);
        let total_payload_len = payload_len
            .checked_add(
                u64::try_from(SEQLOC_COMPRESSION_METADATA_BYTES).unwrap(),
            )
            .expect("compression metadata overflow payload length")
            .checked_add(u64::try_from(layouts_len).unwrap())
            .expect("fixed layouts overflow payload length");
        let total_payload_len = total_payload_len
            .checked_add(u64::try_from(page_dir_len).unwrap())
            .expect("seqloc page directory overflow payload length");
        out_buf
            .write_all(&total_payload_len.to_le_bytes())
            .map_err(|_| "Unable to write payload length")?;
        out_buf
            .write_all(&SEQLOC_COMPRESSION_MAGIC.to_le_bytes())
            .map_err(|_| "Unable to write seqloc compression marker")?;
        out_buf
            .write_all(&[compression_type_to_code(
                self.compression.compression_type,
            )])
            .map_err(|_| "Unable to write seqloc compression type")?;
        out_buf
            .write_all(&[self.compression.compression_level.to_le_bytes()[0]])
            .map_err(|_| "Unable to write seqloc compression level")?;
        out_buf
            .write_all(&FIXED_LAYOUTS_MAGIC.to_le_bytes())
            .map_err(|_| "Unable to write fixed layout marker")?;
        out_buf
            .write_all(
                &u32::try_from(self.fixed_layouts.len())
                    .map_err(|_| "Too many fixed layouts")?
                    .to_le_bytes(),
            )
            .map_err(|_| "Unable to write fixed layout count")?;
        for layout in &self.fixed_layouts {
            out_buf
                .write_all(&layout.sequence_len.to_le_bytes())
                .map_err(|_| "Unable to write fixed sequence len")?;
            out_buf
                .write_all(&layout.scores_len.to_le_bytes())
                .map_err(|_| "Unable to write fixed score len")?;
            out_buf
                .write_all(&layout.sequence_base_offset.to_le_bytes())
                .map_err(|_| "Unable to write fixed sequence offset")?;
            out_buf
                .write_all(&layout.scores_base_offset.to_le_bytes())
                .map_err(|_| "Unable to write fixed score offset")?;
            out_buf
                .write_all(&layout.record_count.to_le_bytes())
                .map_err(|_| "Unable to write fixed layout count")?;
        }
        out_buf
            .write_all(&SEQLOC_PAGE_DIR_MAGIC.to_le_bytes())
            .map_err(|_| "Unable to write seqloc page directory magic")?;
        out_buf
            .write_all(
                &u32::try_from(self.pages.len())
                    .map_err(|_| "Too many seqloc pages")?
                    .to_le_bytes(),
            )
            .map_err(|_| "Unable to write seqloc page count")?;
        out_buf
            .write_all(
                &u32::try_from(self.count)
                    .map_err(|_| "Too many seqloc entries")?
                    .to_le_bytes(),
            )
            .map_err(|_| "Unable to write seqloc entry count")?;
        out_buf
            .write_all(&(self.page_target_records as u32).to_le_bytes())
            .map_err(|_| "Unable to write seqloc page target")?;
        out_buf
            .write_all(&(self.restart_interval as u32).to_le_bytes())
            .map_err(|_| "Unable to write seqloc restart interval")?;
        for page in &self.pages {
            out_buf
                .write_all(&page.first_ordinal.to_le_bytes())
                .map_err(|_| "Unable to write seqloc page first ordinal")?;
            out_buf
                .write_all(&page.record_count.to_le_bytes())
                .map_err(|_| "Unable to write seqloc page record count")?;
            out_buf
                .write_all(&page.page_offset.to_le_bytes())
                .map_err(|_| "Unable to write seqloc page offset")?;
            out_buf
                .write_all(&page.page_len.to_le_bytes())
                .map_err(|_| "Unable to write seqloc page len")?;
        }
        out_buf
            .write_all(&self.page_data)
            .map_err(|_| "Unable to write seqloc pages")?;

        Ok(self.location)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
/// Physical locator for one contiguous block segment.
pub struct Loc
{
    pub block: u32,
    pub start: u32,
    pub len: u32,
}

// NOTE: Bytemuck support can be added for zero-copy views.
impl From<&[u32]> for Loc
{
    fn from(loc: &[u32]) -> Self
    {
        #[cfg(debug_assertions)]
        assert!(loc.len() == 3, "Loc must be 3 u32's long");

        Self {
            block: loc[0],
            start: loc[1],
            len: loc[2],
        }
    }
}

impl Loc
{
    /// Converts the locator to the fixed-width on-disk
    /// representation.
    pub fn to_block_locator(self) -> BlockLocator
    {
        BlockLocator::new(self.block, self.start, self.len)
    }

    /// Converts the fixed-width on-disk representation back to a
    /// `Loc`.
    pub fn from_block_locator(locator: BlockLocator) -> Self
    {
        Self {
            block: locator.block(),
            start: locator.start(),
            len: locator.len(),
        }
    }

    #[inline]
    pub fn get_values(&self) -> [u32; 3]
    {
        [self.block, self.start, self.len]
    }

    #[inline]
    pub fn new(block: u32, start: u32, len: u32) -> Self
    {
        Self { block, start, len }
    }

    #[inline]
    pub fn is_empty(&self) -> bool
    {
        self.len == 0
    }

    /// Slice a loc
    /// Offset from the total sequence should be calculated before
    /// this step But this handles calculating from inside the loc
    /// itself...
    // NOTE: implement RangeInclusive overload when needed.
    #[inline]
    pub fn slice(&self, range: std::ops::Range<u32>) -> Loc
    {
        Loc {
            block: self.block,
            start: std::cmp::max(
                self.start.saturating_add(range.start),
                self.start,
            ),
            len: range.end.saturating_sub(range.start),
        }
    }
}

/// Reader for paged `SeqLoc` records.
pub struct SeqLocsStore
{
    preloaded: bool,
    location: u64,
    page_data_start: u64,
    page_data_len: u64,
    compression_metadata_len: u64,
    fixed_layouts_len: u64,
    fixed_layouts: Vec<FixedRecordLayout>,
    page_index_len: u64,
    pages: Vec<SeqLocPageMeta>,
    page_target_records: usize,
    restart_interval: usize,
    count: usize,
    pub preloaded_data: Vec<SeqLoc>,
    cached_page_index: Option<usize>,
    cached_page_records: Vec<SeqLoc>,
    compression: CompressionConfig,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
/// Summary of fixed-layout compaction inside a `SeqLocsStore`.
pub struct FixedLayoutStats
{
    /// Number of shared fixed-layout entries.
    pub layout_count: usize,
    /// Number of records covered by those entries.
    pub records_covered: usize,
    /// Bytes used by the fixed-layout table itself.
    pub table_bytes: u64,
    /// Bytes used by per-record fixed-layout references.
    pub ref_bytes: u64,
    /// Approximate bytes avoided versus explicit `Loc` storage.
    pub avoided_loc_bytes: u64,
}

fn invalid_seqloc(message: &'static str) -> std::io::Error
{
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

fn read_seqloc_compression(
    input: &mut impl Read,
) -> std::io::Result<(CompressionConfig, u32)>
{
    let marker = read_u32_le(input)?;
    let (compression_type, compression_level, next_marker) =
        if marker == SEQLOC_COMPRESSION_MAGIC {
            let mut codec = [0; 2];
            input.read_exact(&mut codec)?;
            let compression_type = compression_type_from_code(codec[0])
                .ok_or_else(|| {
                    invalid_seqloc("Invalid SeqLoc compression codec")
                })?;
            (
                compression_type,
                i8::from_le_bytes([codec[1]]),
                read_u32_le(input)?,
            )
        } else {
            (CompressionType::ZSTD, 1, marker)
        };
    Ok((
        CompressionConfig {
            compression_type,
            compression_level,
            pre_compression_transform: CompressionTransform::None,
            compression_dict: None,
        },
        next_marker,
    ))
}

fn read_fixed_layouts<R: Read>(
    input: &mut std::io::Take<R>,
    marker: u32,
) -> std::io::Result<(Vec<FixedRecordLayout>, u32)>
{
    if marker != FIXED_LAYOUTS_MAGIC {
        return Ok((Vec::new(), marker));
    }

    let count = read_u32_le(input)?;
    if u64::from(count) * FIXED_LAYOUT_ENTRY_BYTES as u64 > input.limit() {
        return Err(invalid_seqloc(
            "SeqLoc fixed layouts exceed their section",
        ));
    }
    let mut layouts = Vec::new();
    layouts.try_reserve_exact(count as usize).map_err(|error| {
        std::io::Error::new(std::io::ErrorKind::OutOfMemory, error)
    })?;
    for _ in 0..count {
        layouts.push(FixedRecordLayout {
            sequence_len: read_u32_le(input)?,
            scores_len: read_u32_le(input)?,
            sequence_base_offset: read_u64_le(input)?,
            scores_base_offset: read_u64_le(input)?,
            record_count: read_u32_le(input)?,
        });
    }
    Ok((layouts, read_u32_le(input)?))
}

struct SeqLocPageDirectory
{
    pages: Vec<SeqLocPageMeta>,
    count: u32,
    page_target_records: usize,
    restart_interval: usize,
}

fn read_seqloc_directory<R: Read>(
    input: &mut std::io::Take<R>,
    marker: u32,
) -> std::io::Result<SeqLocPageDirectory>
{
    if marker != SEQLOC_PAGE_DIR_MAGIC {
        return Err(invalid_seqloc("Invalid SeqLoc page directory magic"));
    }
    let page_count = read_u32_le(input)?;
    let count = read_u32_le(input)?;
    let page_target_records = read_u32_le(input)?.max(1) as usize;
    let restart_interval = read_u32_le(input)?.max(1) as usize;
    let table_size = u64::from(page_count) * SEQLOC_PAGE_DIR_ENTRY_BYTES as u64;
    let payload_len =
        input.limit().checked_sub(table_size).ok_or_else(|| {
            invalid_seqloc("SeqLoc page directory exceeds its section")
        })?;

    let mut pages = Vec::new();
    pages
        .try_reserve_exact(page_count as usize)
        .map_err(|error| {
            std::io::Error::new(std::io::ErrorKind::OutOfMemory, error)
        })?;
    let mut next_ordinal = 0u32;
    for _ in 0..page_count {
        let page = SeqLocPageMeta {
            first_ordinal: read_u32_le(input)?,
            record_count: read_u32_le(input)?,
            page_offset: read_u64_le(input)?,
            page_len: read_u32_le(input)?,
        };
        next_ordinal =
            validate_directory_page(&page, next_ordinal, payload_len)?;
        pages.push(page);
    }
    if next_ordinal != count {
        return Err(invalid_seqloc(
            "SeqLoc pages do not cover the directory count",
        ));
    }
    Ok(SeqLocPageDirectory {
        pages,
        count,
        page_target_records,
        restart_interval,
    })
}

fn validate_directory_page(
    page: &SeqLocPageMeta,
    next_ordinal: u32,
    payload_len: u64,
) -> std::io::Result<u32>
{
    if page.record_count == 0 || page.first_ordinal != next_ordinal {
        return Err(invalid_seqloc("SeqLoc page ordinals are not contiguous"));
    }
    let end = page
        .page_offset
        .checked_add(u64::from(page.page_len))
        .ok_or_else(|| invalid_seqloc("SeqLoc page offset overflow"))?;
    if page.page_len < 4 || end > payload_len {
        return Err(invalid_seqloc("SeqLoc page exceeds its payload"));
    }
    next_ordinal
        .checked_add(page.record_count)
        .ok_or_else(|| invalid_seqloc("SeqLoc ordinal count overflow"))
}

impl SeqLocsStore
{
    fn spans_for_range(base_offset: u64, len: u32, block_size: u32) -> u64
    {
        if len == 0 {
            return 0;
        }

        let block_size = u64::from(block_size);
        let start_in_block = base_offset % block_size;
        1 + ((start_in_block + u64::from(len) - 1) / block_size)
    }

    /// Prefetch the SeqLocs index into memory. Speeds up successive
    /// access, but can be a hefty one-time cost for large files.
    pub fn prefetch<R>(&mut self, in_buf: &mut R)
    where
        R: Read + Seek + BufRead,
    {
        self.get_all_seqlocs(in_buf)
            .expect("Unable to Prefetch All SeqLocs");

        log::info!("Prefetched {} seqlocs", self.preloaded_data.len());
    }

    pub fn len<R>(&mut self, _in_buf: &mut R) -> usize
    where
        R: Read + Seek + BufRead,
    {
        self.count
    }

    /// Get SeqLoc object from a file (buffer)
    pub fn from_existing<R>(pos: u64, in_buf: &mut R) -> Result<Self, String>
    where
        R: Read + Seek + BufRead,
    {
        Self::open(pos, in_buf).map_err(|error| error.to_string())
    }

    fn open<R: Read + Seek>(pos: u64, input: &mut R) -> std::io::Result<Self>
    {
        let stream_len = input.seek(SeekFrom::End(0))?;
        input.seek(SeekFrom::Start(pos))?;
        let payload_len = read_u64_le(input)?;
        let payload_end = pos
            .checked_add(LENGTH_PREFIX_BYTES as u64)
            .and_then(|start| start.checked_add(payload_len))
            .filter(|end| *end <= stream_len)
            .ok_or_else(|| {
                invalid_seqloc("SeqLoc section exceeds the input")
            })?;

        let mut section = input.take(payload_len);
        let (compression, marker) = read_seqloc_compression(&mut section)?;
        let before_layouts = section.limit();
        let compression_metadata_len = payload_len - before_layouts - 4;
        let (fixed_layouts, marker) = read_fixed_layouts(&mut section, marker)?;
        let before_pages = section.limit();
        let fixed_layouts_len = before_layouts - before_pages;
        let directory = read_seqloc_directory(&mut section, marker)?;
        let page_data_len = section.limit();
        Ok(Self {
            location: pos,
            page_data_start: payload_end - page_data_len,
            page_data_len,
            compression_metadata_len,
            fixed_layouts_len,
            fixed_layouts,
            page_index_len: before_pages - page_data_len + 4,
            pages: directory.pages,
            page_target_records: directory.page_target_records,
            restart_interval: directory.restart_interval,
            count: directory.count as usize,
            preloaded: false,
            preloaded_data: Vec::new(),
            cached_page_index: None,
            cached_page_records: Vec::new(),
            compression,
        })
    }

    /// Load up all SeqLocs from a file
    pub fn get_all_seqlocs<R>(
        &mut self,
        in_buf: &mut R,
    ) -> Result<(), &'static str>
    where
        R: Read + Seek + BufRead,
    {
        if self.preloaded {
            return Ok(());
        }

        log::info!("Prefetching SeqLocs");
        let mut records = Vec::new();
        for page in &self.pages {
            records.extend(self.read_page_records(in_buf, page)?);
        }

        self.preloaded_data = records;
        self.preloaded = true;
        Ok(())
    }

    /// Get a particular SeqLoc from the store
    pub fn get_seqloc<R>(
        &mut self,
        in_buf: &mut R,
        loc: u32,
    ) -> Result<Option<SeqLoc>, &'static str>
    where
        R: Read + Seek,
    {
        if self.preloaded {
            return Ok(self.preloaded_data.get(loc as usize).cloned());
        }
        let Some(page_index) = self.page_index_for_ordinal(loc) else {
            return Ok(None);
        };
        let page = &self.pages[page_index];
        let idx = usize::try_from(loc.saturating_sub(page.first_ordinal))
            .map_err(|_| "SeqLoc page index overflow")?;
        self.ensure_page_cached(in_buf, page_index)?;

        let seqloc = self
            .cached_page_records
            .get(idx)
            .cloned()
            .ok_or("Unable to decode seqloc page")?;

        Ok(Some(seqloc))
    }

    fn page_index_for_ordinal(&self, loc: u32) -> Option<usize>
    {
        let page_index = self.pages.partition_point(|page| {
            page.first_ordinal.saturating_add(page.record_count) <= loc
        });
        let page = self.pages.get(page_index)?;
        let start = page.first_ordinal;
        let end = start.saturating_add(page.record_count);
        if loc < start || loc >= end {
            return None;
        }
        Some(page_index)
    }

    fn ensure_page_cached<R>(
        &mut self,
        in_buf: &mut R,
        page_index: usize,
    ) -> Result<(), &'static str>
    where
        R: Read + Seek,
    {
        if self.cached_page_index == Some(page_index) {
            return Ok(());
        }

        let page = self
            .pages
            .get(page_index)
            .ok_or("Unable to decode seqloc page")?;
        let records = self.read_page_records(in_buf, page)?;
        self.cached_page_records = records;
        self.cached_page_index = Some(page_index);
        Ok(())
    }

    fn read_page_records<R: Read + Seek>(
        &self,
        input: &mut R,
        page: &SeqLocPageMeta,
    ) -> Result<Vec<SeqLoc>, &'static str>
    {
        let mut data = vec![0u8; page.page_len as usize];
        let offset = self.page_data_start + page.page_offset;
        input
            .seek(SeekFrom::Start(offset))
            .map_err(|_| "Unable to seek seqloc payload")?;
        input
            .read_exact(&mut data)
            .map_err(|_| "Unable to read seqloc payload")?;
        let mut records =
            decode_seqloc_page_all(&data, &self.compression, page.record_count)
                .map_err(|_| "Unable to decode seqloc page")?;
        for record in &mut records {
            if let Some(layout_id) = record.fixed_layout_id {
                let layout = self
                    .fixed_layouts
                    .get(layout_id as usize)
                    .ok_or("Invalid fixed layout id")?;
                if record.fixed_record_index >= layout.record_count {
                    return Err("Invalid fixed layout record index");
                }
                record.resolve_fixed_layout(
                    layout_id,
                    record.fixed_record_index,
                    layout,
                );
            }
        }
        Ok(records)
    }

    pub fn page_records_from_ordinal<R>(
        &mut self,
        in_buf: &mut R,
        loc: u32,
    ) -> Result<Option<(u32, &[SeqLoc])>, &'static str>
    where
        R: Read + Seek,
    {
        if self.preloaded {
            return Ok(self
                .preloaded_data
                .get(loc as usize..)
                .filter(|page| !page.is_empty())
                .map(|page| (loc, page)));
        }
        let Some(page_index) = self.page_index_for_ordinal(loc) else {
            return Ok(None);
        };
        self.ensure_page_cached(in_buf, page_index)?;
        Ok(Some((
            self.pages[page_index].first_ordinal,
            &self.cached_page_records,
        )))
    }

    pub fn payload_len_bytes(&self) -> u64
    {
        self.page_data_len
    }

    pub fn page_target_records(&self) -> usize
    {
        self.page_target_records
    }

    pub fn restart_interval(&self) -> usize
    {
        self.restart_interval
    }

    pub fn compression_metadata_len(&self) -> u64
    {
        self.compression_metadata_len
    }

    pub fn fixed_layouts_len(&self) -> u64
    {
        self.fixed_layouts_len
    }

    pub fn fixed_layout_stats(&self, block_size: u32) -> FixedLayoutStats
    {
        if self.fixed_layouts.is_empty() {
            return FixedLayoutStats::default();
        }

        let mut records_covered = 0usize;
        let mut avoided_loc_bytes = 0u64;

        for layout in &self.fixed_layouts {
            let record_count =
                usize::try_from(layout.record_count).unwrap_or(0);
            records_covered = records_covered.saturating_add(record_count);

            for record_index in 0..layout.record_count {
                let seq_offset = layout.sequence_base_offset.saturating_add(
                    u64::from(record_index) * u64::from(layout.sequence_len),
                );
                let score_offset = layout.scores_base_offset.saturating_add(
                    u64::from(record_index) * u64::from(layout.scores_len),
                );
                let seq_spans = Self::spans_for_range(
                    seq_offset,
                    layout.sequence_len,
                    block_size,
                );
                let score_spans = Self::spans_for_range(
                    score_offset,
                    layout.scores_len,
                    block_size,
                );
                avoided_loc_bytes = avoided_loc_bytes.saturating_add(
                    (seq_spans + score_spans)
                        .saturating_mul(u64::try_from(LOC_BYTES).unwrap()),
                );
            }
        }

        FixedLayoutStats {
            layout_count: self.fixed_layouts.len(),
            records_covered,
            table_bytes: self.fixed_layouts_len,
            ref_bytes: u64::try_from(records_covered)
                .unwrap_or(0)
                .saturating_mul(u64::try_from(FIXED_LAYOUT_REF_BYTES).unwrap()),
            avoided_loc_bytes,
        }
    }

    pub fn encoded_index_len(&self) -> u64
    {
        self.page_index_len
    }

    pub fn page_count(&self) -> usize
    {
        self.pages.len()
    }

    pub fn encoded_total_len(&self) -> u64
    {
        (LENGTH_PREFIX_BYTES as u64)
            .saturating_add(self.compression_metadata_len)
            .saturating_add(self.fixed_layouts_len)
            .saturating_add(self.page_index_len)
            .saturating_add(self.page_data_len)
    }

    pub fn location(&self) -> u64
    {
        self.location
    }

    pub fn compression_config(&self) -> &CompressionConfig
    {
        &self.compression
    }
}

#[cfg(test)]
mod tests
{
    use super::*;
    use std::io::BufWriter;

    #[test]
    fn sequence_len_excludes_other_record_lanes()
    {
        let mut seqloc = SeqLoc::new();
        seqloc.add_locs(
            &[Loc::new(0, 0, 12)],
            &[Loc::new(1, 0, 100), Loc::new(2, 0, 37)],
            &[Loc::new(3, 0, 90)],
            &[Loc::new(4, 0, 137)],
            &[Loc::new(5, 0, 24)],
            &[],
            &[],
        );

        assert_eq!(seqloc.len(), 137);
    }

    #[test]
    fn test_seqloc_slice()
    {
        let mut seqloc = SeqLoc::new();

        seqloc.sequence = 5;
        seqloc.add_locs(
            &[],
            &[
                Loc::new(0, 0, 10),
                Loc::new(1, 0, 10),
                Loc::new(2, 0, 10),
                Loc::new(3, 0, 10),
                Loc::new(4, 0, 10),
            ],
            &[],
            &[],
            &[],
            &[],
            &[],
        );

        println!("{:#?}", seqloc);
        let slice = seqloc.seq_slice(10, 0..10);
        assert_eq!(slice, vec![Loc::new(0, 0, 10)]);
        let slice = seqloc.seq_slice(10, 5..7);
        assert_eq!(slice, vec![Loc::new(0, 5, 2)]);
        let slice = seqloc.seq_slice(10, 15..17);
        assert_eq!(slice, vec![Loc::new(1, 5, 2)]);
        let slice = seqloc.seq_slice(10, 10..20);
        assert_eq!(slice, vec![Loc::new(1, 0, 10)]);
        let slice = seqloc.seq_slice(10, 20..30);
        assert_eq!(slice, vec![Loc::new(2, 0, 10)]);
        let slice = seqloc.seq_slice(10, 15..35);
        assert_eq!(
            slice,
            vec![Loc::new(1, 5, 5), Loc::new(2, 0, 10), Loc::new(3, 0, 5)]
        );
        let slice = seqloc.seq_slice(10, 5..9);
        assert_eq!(slice, vec![Loc::new(0, 5, 4)]);

        let mut seqloc = SeqLoc::new();
        let block_size = 262144;

        seqloc.add_locs(
            &[],
            &[
                Loc::new(3097440, 261735, 262144 - 261735),
                Loc::new(3097441, 0, 1274),
            ],
            &[],
            &[],
            &[],
            &[],
            &[],
        );

        //                                  x 261735 ----------> 262144
        // (262144 - 261735) = 409
        //     -------------------------------------------------
        //     <----- 1274
        // = 1274
        //     -------------------------------------------------
        //     So total is 409 + 1274 = 1683
        //
        //     We want 104567 to 104840 -- how?

        let slice = seqloc.seq_slice(block_size, 0..20);
        println!("{:?}", seqloc);
        assert_eq!(slice, vec![Loc::new(3097440, 261735, 20)]);

        let mut seqloc = SeqLoc::new();
        seqloc.add_locs(
            &[],
            &vec![
                Loc::new(1652696, 260695, 262144 - 260695),
                Loc::new(1652697, 0, 28424),
            ],
            &[],
            &[],
            &[],
            &[],
            &[],
        );

        //                               x 260695 ----------> 262144  (262144
        // - 260695) = 1449 -------------------------------------------------
        //   <----- 28424
        // = 28424
        //    -------------------------------------------------
        //    So total is 1449 + 28424 = 29873
        //    We want range 2679 to 2952
        //    So should be the second block
        //    (2, 2679, 2952)

        // 262144 - 260695 = 1449
        // 2679 - 1449 = 1230

        let slice = seqloc.seq_slice(block_size, 2679..2952);
        assert_eq!(slice, vec![Loc::new(1652697, 1230, 2952 - 2679)]);
    }

    // Make sure if seqloc has no header it returns a 0 length &[Loc]
    #[test]
    fn header_zero()
    {
        let seqloc = SeqLoc::new();
        assert_eq!(seqloc.get_headers().len(), 0);
    }

    #[test]
    fn encode_decode_seqloc()
    {
        let mut seqloc = SeqLoc::new();
        seqloc.sequence = 5;
        seqloc.add_locs(
            &[
                Loc::new(0, 0, 10),
                Loc::new(1, 0, 10),
                Loc::new(2, 0, 10),
                Loc::new(3, 0, 10),
                Loc::new(4, 0, 10),
            ],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
        );

        let compression = CompressionConfig {
            compression_type: CompressionType::NONE,
            compression_level: 0,
            pre_compression_transform: CompressionTransform::None,
            compression_dict: None,
        };
        let encoded = encode_seqloc(seqloc.clone(), &compression).unwrap();
        let decoded = decode_seqloc(&encoded, &compression).unwrap();
        assert_eq!(seqloc, decoded);
    }

    #[test]
    fn encode_seqloc_wire_format()
    {
        let mut seqloc = SeqLoc::new();
        seqloc.ids = 2;
        seqloc.sequence = 1;
        seqloc.masking = 3;
        seqloc.scores = 4;
        seqloc.signal = 5;
        seqloc.headers = 6;
        seqloc.mods = 7;
        seqloc.locs = vec![Loc::new(1, 2, 3), Loc::new(257, 512, 1024)];

        let expected = vec![
            2, 0, 1, 0, 3, 0, 4, 0, 5, 0, 6, 0, 7, 0, 0,
            0, // header + flags
            1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, // loc0
            1, 1, 0, 0, 0, 2, 0, 0, 0, 4, 0, 0, // loc1
        ];

        let compression = CompressionConfig {
            compression_type: CompressionType::NONE,
            compression_level: 0,
            pre_compression_transform: CompressionTransform::None,
            compression_dict: None,
        };

        let encoded = encode_seqloc(seqloc.clone(), &compression).unwrap();
        let decoded = decode_seqloc(&encoded, &compression).unwrap();

        assert_eq!(encoded, expected);
        assert_eq!(seqloc, decoded);
    }

    #[test]
    fn encode_seqloc_wire_format_extremes()
    {
        let seqloc = SeqLoc {
            ids: u16::MAX,
            sequence: u16::MAX,
            masking: u16::MAX,
            scores: u16::MAX,
            signal: u16::MAX,
            headers: u16::MAX,
            mods: u16::MAX,
            flags: 0,
            fixed_layout_id: None,
            fixed_record_index: 0,
            fixed_sequence_base_offset: 0,
            fixed_sequence_len: 0,
            fixed_scores_base_offset: 0,
            fixed_scores_len: 0,
            locs: vec![
                Loc::new(u32::MAX, 1, u32::MAX),
                Loc::new(u32::MAX - 1, u32::MAX - 2, u32::MAX - 3),
            ],
        };

        let expected = {
            let mut out = Vec::new();
            out.extend_from_slice(&u16::MAX.to_le_bytes());
            out.extend_from_slice(&u16::MAX.to_le_bytes());
            out.extend_from_slice(&u16::MAX.to_le_bytes());
            out.extend_from_slice(&u16::MAX.to_le_bytes());
            out.extend_from_slice(&u16::MAX.to_le_bytes());
            out.extend_from_slice(&u16::MAX.to_le_bytes());
            out.extend_from_slice(&u16::MAX.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&u32::MAX.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
            out.extend_from_slice(&u32::MAX.to_le_bytes());
            out.extend_from_slice(&(u32::MAX - 1).to_le_bytes());
            out.extend_from_slice(&(u32::MAX - 2).to_le_bytes());
            out.extend_from_slice(&(u32::MAX - 3).to_le_bytes());
            out
        };

        let compression = CompressionConfig {
            compression_type: CompressionType::NONE,
            compression_level: 0,
            pre_compression_transform: CompressionTransform::None,
            compression_dict: None,
        };

        let encoded = encode_seqloc(seqloc.clone(), &compression).unwrap();
        let decoded = decode_seqloc(&encoded, &compression).unwrap();

        assert_eq!(encoded.len(), SEQLOC_HEADER_V2_BYTES + 2 * LOC_BYTES);
        assert_eq!(encoded, expected);
        assert_eq!(seqloc, decoded);
    }

    #[test]
    pub fn encode_decode_seqlocstore()
    {
        let mut seqloc = SeqLoc::new();
        seqloc.add_locs(
            &[
                Loc::new(0, 0, 10),
                Loc::new(1, 0, 10),
                Loc::new(2, 0, 10),
                Loc::new(3, 0, 10),
                Loc::new(4, 0, 10),
            ],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
        );

        println!("{:?}", seqloc);

        let mut store = SeqLocsStoreBuilder::new();
        store.add_to_index(seqloc);

        let buf = Vec::new();
        let mut buf = std::io::Cursor::new(buf);
        let mut buf = BufWriter::new(&mut buf);

        store.write_to_buffer(&mut buf).expect("Unable to write");

        let mut buf = buf.into_inner().unwrap();

        let mut store = SeqLocsStore::from_existing(0, &mut buf).unwrap();
        let seqloc = store.get_seqloc(&mut buf, 1).unwrap();
        assert_eq!(seqloc, None);
        let seqloc = store.get_seqloc(&mut buf, 0).unwrap();
        assert_eq!(
            seqloc,
            Some(SeqLoc {
                sequence: 0,
                masking: 0,
                scores: 0,
                signal: 0,
                headers: 0,
                ids: 5,
                mods: 0,
                flags: 0,
                fixed_layout_id: None,
                fixed_record_index: 0,
                fixed_sequence_base_offset: 0,
                fixed_sequence_len: 0,
                fixed_scores_base_offset: 0,
                fixed_scores_len: 0,
                locs: vec![
                    Loc {
                        block: 0,
                        start: 0,
                        len: 10
                    },
                    Loc {
                        block: 1,
                        start: 0,
                        len: 10
                    },
                    Loc {
                        block: 2,
                        start: 0,
                        len: 10
                    },
                    Loc {
                        block: 3,
                        start: 0,
                        len: 10
                    },
                    Loc {
                        block: 4,
                        start: 0,
                        len: 10
                    }
                ]
            })
        );
    }

    #[test]
    pub fn encode_decode_seqlocstore_with_compression_header()
    {
        let mut seqloc = SeqLoc::new();
        seqloc.add_locs(
            &[
                Loc::new(10, 0, 256),
                Loc::new(10, 256, 256),
                Loc::new(11, 0, 128),
            ],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
        );

        let mut store =
            SeqLocsStoreBuilder::new().with_compression(CompressionConfig {
                compression_type: CompressionType::RLE,
                compression_level: 0,
                pre_compression_transform: CompressionTransform::None,
                compression_dict: None,
            });
        store.add_to_index(seqloc.clone());

        let buf = Vec::new();
        let mut buf = std::io::Cursor::new(buf);
        let mut buf = std::io::BufWriter::new(&mut buf);

        store.write_to_buffer(&mut buf).expect("Unable to write");

        let mut buf = buf.into_inner().unwrap();
        let mut store = SeqLocsStore::from_existing(0, &mut buf).unwrap();

        let seqloc_loaded = store.get_seqloc(&mut buf, 0).unwrap().unwrap();
        assert_eq!(seqloc, seqloc_loaded);
    }

    #[test]
    fn test_pos()
    {
        let mut seqloc = SeqLoc::new();
        seqloc.sequence = 5;
        seqloc.add_locs(
            &[
                Loc::new(0, 0, 10),
                Loc::new(1, 0, 10),
                Loc::new(2, 0, 10),
                Loc::new(3, 0, 10),
                Loc::new(4, 0, 10),
            ],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
        );

        assert_eq!(seqloc.ids_pos(), 0..5);
        assert_eq!(seqloc.sequence_pos(), 5..5);
        assert_eq!(seqloc.masking_pos(), 5..5);
        assert_eq!(seqloc.scores_pos(), 5..5);
        assert_eq!(seqloc.signal_pos(), 5..5);
        assert_eq!(seqloc.headers_pos(), 5..5);
        assert_eq!(seqloc.mods_pos(), 5..5);

        let mut seqloc = SeqLoc::new();
        let dummy_locs = vec![
            Loc::new(0, 0, 10),
            Loc::new(1, 0, 10),
            Loc::new(2, 0, 10),
            Loc::new(3, 0, 10),
            Loc::new(4, 0, 10),
        ];
        seqloc.add_locs(
            &dummy_locs,
            &dummy_locs,
            &dummy_locs,
            &dummy_locs,
            &dummy_locs,
            &dummy_locs,
            &dummy_locs,
        );

        assert_eq!(seqloc.ids_pos(), 0..5);
        assert_eq!(seqloc.sequence_pos(), 5..10);
        assert_eq!(seqloc.masking_pos(), 10..15);
        assert_eq!(seqloc.scores_pos(), 15..20);
        assert_eq!(seqloc.signal_pos(), 20..25);
        assert_eq!(seqloc.headers_pos(), 25..30);
        assert_eq!(seqloc.mods_pos(), 30..35);
    }

    #[test]
    fn preloaded_seqlocs_are_idempotent()
    {
        let mut seqloc = SeqLoc::new();
        let dummy_locs = vec![
            Loc::new(0, 0, 10),
            Loc::new(1, 0, 10),
            Loc::new(2, 0, 10),
            Loc::new(3, 0, 10),
            Loc::new(4, 0, 10),
        ];
        seqloc.add_locs(
            &dummy_locs,
            &dummy_locs,
            &dummy_locs,
            &dummy_locs,
            &dummy_locs,
            &dummy_locs,
            &dummy_locs,
        );

        let mut store = SeqLocsStoreBuilder::new();
        store.add_to_index(seqloc.clone());
        let mut store_buf = Vec::new();
        {
            let mut out = std::io::Cursor::new(&mut store_buf);
            let mut out = std::io::BufWriter::new(&mut out);
            store
                .write_to_buffer(&mut out)
                .expect("Unable to write seqloc store");
        }

        let mut in_buf = std::io::Cursor::new(store_buf);
        let mut store = SeqLocsStore::from_existing(0, &mut in_buf).unwrap();

        store.get_all_seqlocs(&mut in_buf).unwrap();
        let first = store.get_seqloc(&mut in_buf, 0).unwrap().unwrap();
        store.get_all_seqlocs(&mut in_buf).unwrap();
        let second = store.get_seqloc(&mut in_buf, 0).unwrap().unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn seqloc_store_pages_roundtrip_across_page_boundary()
    {
        let mut store = SeqLocsStoreBuilder::new();
        for i in 0..300u32 {
            let mut seqloc = SeqLoc::new();
            seqloc.add_locs(&[], &[Loc::new(i, 0, 4)], &[], &[], &[], &[], &[]);
            store.add_to_index(seqloc);
        }

        let mut buf = std::io::Cursor::new(Vec::new());
        store.write_to_buffer(&mut buf).expect("Unable to write");

        buf.seek(SeekFrom::Start(0)).expect("seek");
        let mut loaded = SeqLocsStore::from_existing(0, &mut buf).unwrap();

        let first = loaded.get_seqloc(&mut buf, 0).unwrap().unwrap();
        let middle = loaded.get_seqloc(&mut buf, 255).unwrap().unwrap();
        let last = loaded.get_seqloc(&mut buf, 299).unwrap().unwrap();

        assert_eq!(first.sequence_locs(4), vec![Loc::new(0, 0, 4)]);
        assert_eq!(middle.sequence_locs(4), vec![Loc::new(255, 0, 4)]);
        assert_eq!(last.sequence_locs(4), vec![Loc::new(299, 0, 4)]);
    }
    #[test]
    fn optional_seqloc_sections_are_independent()
    {
        let record = SeqLoc::new();
        let mut builder = SeqLocsStoreBuilder::new();
        builder.add_to_index(record.clone());
        let mut original = std::io::Cursor::new(Vec::new());
        builder.write_to_buffer(&mut original).unwrap();
        for (omit_compression, omit_layouts) in
            [(true, false), (false, true), (true, true)]
        {
            let mut bytes = original.get_ref().clone();
            if omit_layouts {
                let start =
                    LENGTH_PREFIX_BYTES + SEQLOC_COMPRESSION_METADATA_BYTES;
                bytes.drain(start..start + FIXED_LAYOUT_HEADER_BYTES);
            }
            if omit_compression {
                let start = LENGTH_PREFIX_BYTES;
                bytes.drain(start..start + SEQLOC_COMPRESSION_METADATA_BYTES);
            }
            let len = (bytes.len() - LENGTH_PREFIX_BYTES) as u64;
            bytes[..LENGTH_PREFIX_BYTES].copy_from_slice(&len.to_le_bytes());
            let mut input = std::io::Cursor::new(bytes);
            let mut store = SeqLocsStore::from_existing(0, &mut input).unwrap();
            assert_eq!(
                store.get_seqloc(&mut input, 0).unwrap(),
                Some(record.clone())
            );
            store.get_all_seqlocs(&mut input).unwrap();
            assert!(
                store
                    .page_records_from_ordinal(&mut input, 1)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn malformed_seqloc_directories_fail_during_open()
    {
        let mut builder = SeqLocsStoreBuilder::new();
        builder.add_to_index(SeqLoc::new());
        let mut original = std::io::Cursor::new(Vec::new());
        builder.write_to_buffer(&mut original).unwrap();
        let directory = LENGTH_PREFIX_BYTES
            + SEQLOC_COMPRESSION_METADATA_BYTES
            + FIXED_LAYOUT_HEADER_BYTES;
        let first_page = directory + SEQLOC_PAGE_DIR_HEADER_BYTES;
        for (offset, value) in [
            (directory + 4, u32::MAX),
            (directory + 8, 2),
            (first_page, 1),
            (first_page + 16, u32::MAX),
        ] {
            let mut bytes = original.get_ref().clone();
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            assert!(
                SeqLocsStore::from_existing(
                    0,
                    &mut std::io::Cursor::new(bytes)
                )
                .is_err()
            );
        }
        let bytes = original.into_inner();
        assert!(
            SeqLocsStore::from_existing(
                0,
                &mut std::io::Cursor::new(&bytes[..bytes.len() - 1])
            )
            .is_err()
        );
    }

    #[test]
    fn failed_page_validation_preserves_the_cached_page()
    {
        let first = SeqLoc::new();
        let mut broken = SeqLoc::new();
        broken.set_fixed_layout(1, 0, 0, 5, 0, 0);
        let mut builder =
            SeqLocsStoreBuilder::new().with_page_target_records(1);
        builder.add_to_index(first.clone());
        builder.add_to_index(broken);
        let mut input = std::io::Cursor::new(Vec::new());
        builder.write_to_buffer(&mut input).unwrap();
        let mut store = SeqLocsStore::from_existing(0, &mut input).unwrap();
        assert_eq!(
            store.get_seqloc(&mut input, 0).unwrap(),
            Some(first.clone())
        );
        assert_eq!(
            store.get_seqloc(&mut input, 1),
            Err("Invalid fixed layout id")
        );
        assert_eq!(store.get_seqloc(&mut input, 0).unwrap(), Some(first));
        assert!(store.get_all_seqlocs(&mut input).is_err());
        assert!(!store.preloaded);
        assert!(store.preloaded_data.is_empty());
    }
}

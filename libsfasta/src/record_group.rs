use std::{
    collections::{HashMap, HashSet},
    io::{self, Read, Seek, SeekFrom, Write},
};

use xxhash_rust::xxh3::xxh3_64;

use crate::{
    datatypes::{
        Sequence,
        compression_profile::{
            RecordGroupCompressionProfile, RecordGroupRandomAccessLayout,
        },
    },
    libcompression::{
        CompressionConfig, CompressionTransform, read_compression_config,
        write_compression_config,
    },
};

const MAGIC: &[u8; 4] = b"SFRG";
const GROUP_MAGIC: &[u8; 4] = b"SFGP";
const HASH_MAGIC: &[u8; 4] = b"SFHI";
const VERSION: u32 = 1;
const LANE_CHUNK_TARGET_BYTES: usize = 128 * 1024;
const PROTEIN_DICT_LANE_CHUNK_TARGET_BYTES: usize = 256 * 1024;
const PROTEIN_LIKE_MAX_RECORD_LEN: u32 = 8 * 1024;
const MAX_RECORDS_PER_GROUP: usize = 4096;
const HASH_BUCKET_TARGET: u64 = 128;

#[derive(Debug, Clone)]
pub struct RecordGroupCodecs
{
    ids: CompressionConfig,
    headers: CompressionConfig,
    sequences: CompressionConfig,
    qualities: CompressionConfig,
    metadata: CompressionConfig,
}

impl Default for RecordGroupCodecs
{
    fn default() -> Self
    {
        Self {
            ids: CompressionConfig::new().with_compression_level(6),
            headers: CompressionConfig::new().with_compression_level(6),
            sequences: CompressionConfig::new().with_compression_level(9),
            qualities: CompressionConfig::new().with_compression_level(9),
            metadata: CompressionConfig::new().with_compression_level(1),
        }
    }
}

impl From<&RecordGroupCompressionProfile> for RecordGroupCodecs
{
    fn from(profile: &RecordGroupCompressionProfile) -> Self
    {
        Self {
            ids: profile.ids.clone(),
            headers: profile.headers.clone(),
            sequences: profile.sequences.clone(),
            qualities: profile.qualities.clone(),
            metadata: profile.metadata.clone(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RecordGroupRecord
{
    pub id: Vec<u8>,
    pub header: Option<Vec<u8>>,
    pub sequence: Vec<u8>,
    pub qualities: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
struct GroupMeta
{
    first_ordinal: u32,
    record_count: u32,
    payload_offset: u64,
    payload_len: u64,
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

#[derive(Debug, Clone)]
struct HashBucket
{
    start: u32,
    count: u32,
}

#[derive(Debug, Clone)]
struct HashEntry
{
    fp32: u32,
    ordinal: u32,
}

#[derive(Debug, Clone, Copy)]
enum LaneKind
{
    Sequence,
    Quality,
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
    records: Vec<RecordMeta>,
    sequence_chunks: Vec<ChunkMeta>,
}

struct StreamingGroup
{
    ids: Vec<u8>,
    headers: Vec<u8>,
    records: Vec<RecordMeta>,
    sequences: Vec<u8>,
    qualities: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct RecordGroupStore
{
    offset: u64,
    total_bytes: u64,
    record_count: u64,
    has_qualities: bool,
    codecs: RecordGroupCodecs,
    groups: Vec<GroupMeta>,
    buckets: Vec<HashBucket>,
    entries: Vec<HashEntry>,
    cache: Option<GroupCore>,
    sequence_cache: Option<SequenceGroupCore>,
}

#[derive(Debug, Clone, Copy)]
pub struct RecordGroupQueryHit
{
    pub query_index: usize,
    pub group_index: usize,
}

impl RecordGroupStore
{
    pub fn from_reader<R>(input: &mut R, offset: u64) -> io::Result<Self>
    where
        R: Read + Seek,
    {
        input.seek(SeekFrom::Start(offset))?;
        expect_magic(input, MAGIC)?;
        let version = read_u32(input)?;
        if version != VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported record-group version",
            ));
        }
        let record_count = read_u64(input)?;
        let group_count = read_u32(input)? as usize;
        let has_qualities = read_u8(input)? != 0;
        let codecs = RecordGroupCodecs {
            ids: read_compression_config(input)?,
            headers: read_compression_config(input)?,
            sequences: read_compression_config(input)?,
            qualities: read_compression_config(input)?,
            metadata: read_compression_config(input)?,
        };
        let group_table_offset = read_u64(input)?;
        let hash_index_offset = read_u64(input)?;
        let header_end = input.stream_position()?;

        input.seek(SeekFrom::Start(group_table_offset))?;
        let mut groups = Vec::with_capacity(group_count);
        for _ in 0..group_count {
            groups.push(GroupMeta {
                first_ordinal: read_u32(input)?,
                record_count: read_u32(input)?,
                payload_offset: read_u64(input)?,
                payload_len: read_u64(input)?,
            });
        }
        let group_table_end = input.stream_position()?;

        input.seek(SeekFrom::Start(hash_index_offset))?;
        expect_magic(input, HASH_MAGIC)?;
        let bucket_count = read_u32(input)? as usize;
        let entry_count = read_u64(input)? as usize;
        let mut buckets = Vec::with_capacity(bucket_count);
        for _ in 0..bucket_count {
            buckets.push(HashBucket {
                start: read_u32(input)?,
                count: read_u32(input)?,
            });
        }
        let mut entries = Vec::with_capacity(entry_count);
        for _ in 0..entry_count {
            entries.push(HashEntry {
                fp32: read_u32(input)?,
                ordinal: read_u32(input)?,
            });
        }
        let hash_index_end = input.stream_position()?;
        let data_start = groups
            .iter()
            .map(|group| group.payload_offset)
            .chain([group_table_offset, hash_index_offset, offset])
            .min()
            .unwrap_or(offset);
        let data_end = groups
            .iter()
            .map(|group| group.payload_offset.saturating_add(group.payload_len))
            .chain([group_table_end, hash_index_end, header_end])
            .max()
            .unwrap_or(header_end);

        Ok(Self {
            offset,
            total_bytes: data_end.saturating_sub(data_start),
            record_count,
            has_qualities,
            codecs,
            groups,
            buckets,
            entries,
            cache: None,
            sequence_cache: None,
        })
    }

    pub fn len(&self) -> usize
    {
        usize::try_from(self.record_count).unwrap_or(usize::MAX)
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

    pub fn group_count(&self) -> usize
    {
        self.groups.len()
    }

    pub fn hash_entry_count(&self) -> usize
    {
        self.entries.len()
    }

    pub fn hash_bucket_count(&self) -> usize
    {
        self.buckets.len()
    }

    pub fn lookup_ordinal<R>(
        &mut self,
        input: &mut R,
        id: &str,
    ) -> io::Result<Option<u32>>
    where
        R: Read + Seek,
    {
        if self.buckets.is_empty() {
            return Ok(None);
        }
        let hash = xxh3_64(id.as_bytes());
        let bucket_idx = (hash % self.buckets.len() as u64) as usize;
        let bucket = &self.buckets[bucket_idx];
        let fp32 = (hash >> 32) as u32;
        let start = bucket.start as usize;
        let end = start.saturating_add(bucket.count as usize);
        let candidates = self.entries[start..end]
            .iter()
            .filter(|entry| entry.fp32 == fp32)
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
        _input: &mut R,
        ids: &[&str],
    ) -> io::Result<Vec<Option<u32>>>
    where
        R: Read + Seek,
    {
        if ids.is_empty() || self.buckets.is_empty() {
            return Ok(vec![None; ids.len()]);
        }

        let mut out = vec![None; ids.len()];
        for (query_idx, id) in ids.iter().enumerate() {
            let hash = xxh3_64(id.as_bytes());
            let bucket_idx = (hash % self.buckets.len() as u64) as usize;
            let bucket = &self.buckets[bucket_idx];
            let fp32 = (hash >> 32) as u32;
            let start = bucket.start as usize;
            let end = start.saturating_add(bucket.count as usize);
            for entry in &self.entries[start..end] {
                if entry.fp32 != fp32 {
                    continue;
                }
                out[query_idx] = Some(entry.ordinal);
                break;
            }
        }
        Ok(out)
    }

    pub fn lookup_query_hits_by_group<R>(
        &mut self,
        input: &mut R,
        ids: &[&str],
    ) -> io::Result<Vec<RecordGroupQueryHit>>
    where
        R: Read + Seek,
    {
        let ordinals = self.lookup_ordinals(input, ids)?;
        let mut hits = Vec::new();
        for (query_index, maybe_ordinal) in ordinals.into_iter().enumerate() {
            if let Some(ordinal) = maybe_ordinal {
                hits.push(RecordGroupQueryHit {
                    query_index,
                    group_index: self.group_index_for_ordinal(ordinal)?,
                });
            }
        }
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
        let group = self.load_group_core(input, group_idx)?;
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
        if ordinal as u64 >= self.record_count {
            return Ok(None);
        }
        let group_idx = self.group_index_for_ordinal(ordinal)?;
        let first_ordinal = self.groups[group_idx].first_ordinal;
        let group = self.load_group_core(input, group_idx)?;
        let local = (ordinal - first_ordinal) as usize;
        let meta = group.records[local];
        let id = slice(&group.ids, meta.id_start, meta.id_len).to_vec();
        let header = if meta.header_len == 0 {
            None
        } else {
            Some(
                slice(&group.headers, meta.header_start, meta.header_len)
                    .to_vec(),
            )
        };
        let sequence = self.read_lane_range(
            input,
            group_idx,
            LaneKind::Sequence,
            meta.sequence_start,
            meta.sequence_len,
        )?;
        let scores = if meta.quality_len == 0 {
            None
        } else {
            Some(self.read_lane_range(
                input,
                group_idx,
                LaneKind::Quality,
                meta.quality_start,
                meta.quality_len,
            )?)
        };
        Ok(Some(Sequence {
            id: Some(id),
            header,
            sequence: Some(sequence),
            scores,
            offset: 0,
        }))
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
        let group = self.load_group_sequence_core(input, group_idx)?;
        let local = (ordinal - first_ordinal) as usize;
        let meta = group.records[local];
        let sequence_chunks = group.sequence_chunks.clone();
        let codec = self.codecs.sequences.clone();
        read_lane_range(
            input,
            &codec,
            &sequence_chunks,
            meta.sequence_start,
            meta.sequence_len,
        )
        .map(Some)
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

        let mut out = vec![None; ordinals.len()];
        let mut cursor = 0usize;
        while cursor < hits.len() {
            let group_idx = hits[cursor].0;
            let first_ordinal = self.groups[group_idx].first_ordinal;
            let core = self.load_group_sequence_core(input, group_idx)?.clone();
            let mut sequence_chunk_cache: HashMap<usize, Vec<u8>> =
                HashMap::new();

            while cursor < hits.len() && hits[cursor].0 == group_idx {
                let (_, ordinal, query_idx) = hits[cursor];
                let local = (ordinal - first_ordinal) as usize;
                let meta = core.records[local];
                out[query_idx] = Some(read_lane_range_cached(
                    input,
                    &self.codecs.sequences,
                    &core.sequence_chunks,
                    meta.sequence_start,
                    meta.sequence_len,
                    &mut sequence_chunk_cache,
                )?);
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

    pub fn sequences_by_ids<R>(
        &mut self,
        input: &mut R,
        ids: &[&str],
    ) -> io::Result<Vec<Option<Sequence>>>
    where
        R: Read + Seek,
    {
        let ordinals = self.lookup_ordinals(input, ids)?;
        let mut hits = Vec::new();
        for (query_idx, maybe_ordinal) in ordinals.into_iter().enumerate() {
            if let Some(ordinal) = maybe_ordinal {
                let group_idx = self.group_index_for_ordinal(ordinal)?;
                hits.push((group_idx, ordinal, query_idx));
            }
        }
        hits.sort_unstable_by_key(|(group_idx, ordinal, _)| {
            (*group_idx, *ordinal)
        });

        let mut out = vec![None; ids.len()];
        let mut cursor = 0usize;
        while cursor < hits.len() {
            let group_idx = hits[cursor].0;
            let first_ordinal = self.groups[group_idx].first_ordinal;
            let core = self.load_group_core(input, group_idx)?.clone();
            let mut sequence_chunk_cache: HashMap<usize, Vec<u8>> =
                HashMap::new();

            while cursor < hits.len() && hits[cursor].0 == group_idx {
                let (_, ordinal, query_idx) = hits[cursor];
                let local = (ordinal - first_ordinal) as usize;
                let meta = core.records[local];
                let id_bytes = slice(&core.ids, meta.id_start, meta.id_len);
                if id_bytes == ids[query_idx].as_bytes() {
                    let sequence = read_lane_range_cached(
                        input,
                        &self.codecs.sequences,
                        &core.sequence_chunks,
                        meta.sequence_start,
                        meta.sequence_len,
                        &mut sequence_chunk_cache,
                    )?;
                    let header = if meta.header_len == 0 {
                        None
                    } else {
                        Some(
                            slice(
                                &core.headers,
                                meta.header_start,
                                meta.header_len,
                            )
                            .to_vec(),
                        )
                    };
                    out[query_idx] = Some(Sequence {
                        id: Some(id_bytes.to_vec()),
                        header,
                        sequence: Some(sequence),
                        scores: None,
                        offset: 0,
                    });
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
        let group = self.load_group_sequence_core(input, group_idx)?;
        let local = (ordinal - first_ordinal) as usize;
        let meta = group.records[local];
        let sequence_len = meta.sequence_len;
        let start = start.min(sequence_len);
        let end = end.min(sequence_len).max(start);
        let sequence_chunks = group.sequence_chunks.clone();
        let codec = self.codecs.sequences.clone();
        read_lane_range(
            input,
            &codec,
            &sequence_chunks,
            meta.sequence_start.saturating_add(start),
            end.saturating_sub(start),
        )
        .map(Some)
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
            let group = self.load_group_streaming(input, group_idx, false)?;
            for local in local_start..local_end {
                let record = group.records[local];
                out.push(b'>');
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
                let seq = slice(
                    &group.sequences,
                    record.sequence_start,
                    record.sequence_len,
                );
                if line_length == usize::MAX {
                    out.extend_from_slice(seq);
                    out.push(b'\n');
                } else {
                    for chunk in seq.chunks(line_length) {
                        out.extend_from_slice(chunk);
                        out.push(b'\n');
                    }
                    if seq.is_empty() {
                        out.push(b'\n');
                    }
                }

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
        if self
            .cache
            .as_ref()
            .is_some_and(|cached| cached.group_index == group_index)
        {
            return Ok(self.cache.as_ref().unwrap());
        }

        let meta = &self.groups[group_index];
        input.seek(SeekFrom::Start(meta.payload_offset))?;
        expect_magic(input, GROUP_MAGIC)?;
        let record_count = read_u32(input)? as usize;
        let ids_len = read_u64(input)? as usize;
        let headers_len = read_u64(input)? as usize;
        let _sequences_len = read_u64(input)? as usize;
        let _qualities_len = read_u64(input)? as usize;
        let metadata_len = read_u64(input)? as usize;
        let sequence_chunk_count = read_u32(input)? as usize;
        let quality_chunk_count = read_u32(input)? as usize;
        let ids = read_compressed_lane(input, &self.codecs.ids)?;
        let headers = read_compressed_lane(input, &self.codecs.headers)?;
        let metadata = read_compressed_lane(input, &self.codecs.metadata)?;
        let sequence_chunks = read_chunk_table(input, sequence_chunk_count)?;
        skip_chunk_payloads(input, &sequence_chunks)?;
        let quality_chunks = read_chunk_table(input, quality_chunk_count)?;
        skip_chunk_payloads(input, &quality_chunks)?;
        validate_len(ids.len(), ids_len)?;
        validate_len(headers.len(), headers_len)?;
        validate_len(metadata.len(), metadata_len)?;
        let records = decode_record_metadata(&metadata, record_count)?;

        self.cache = Some(GroupCore {
            group_index,
            ids,
            headers,
            records: records.clone(),
            sequence_chunks: sequence_chunks.clone(),
            quality_chunks,
        });
        self.sequence_cache = Some(SequenceGroupCore {
            group_index,
            records,
            sequence_chunks,
        });
        Ok(self.cache.as_ref().unwrap())
    }

    fn load_group_sequence_core<R>(
        &mut self,
        input: &mut R,
        group_index: usize,
    ) -> io::Result<&SequenceGroupCore>
    where
        R: Read + Seek,
    {
        if self
            .sequence_cache
            .as_ref()
            .is_some_and(|cached| cached.group_index == group_index)
        {
            return Ok(self.sequence_cache.as_ref().unwrap());
        }

        if self
            .cache
            .as_ref()
            .is_some_and(|cached| cached.group_index == group_index)
        {
            let cached = self.cache.as_ref().unwrap();
            self.sequence_cache = Some(SequenceGroupCore {
                group_index,
                records: cached.records.clone(),
                sequence_chunks: cached.sequence_chunks.clone(),
            });
            return Ok(self.sequence_cache.as_ref().unwrap());
        }

        let meta = &self.groups[group_index];
        input.seek(SeekFrom::Start(meta.payload_offset))?;
        expect_magic(input, GROUP_MAGIC)?;
        let record_count = read_u32(input)? as usize;
        let _ids_len = read_u64(input)? as usize;
        let _headers_len = read_u64(input)? as usize;
        let _sequences_len = read_u64(input)? as usize;
        let _qualities_len = read_u64(input)? as usize;
        let metadata_len = read_u64(input)? as usize;
        let sequence_chunk_count = read_u32(input)? as usize;
        let _quality_chunk_count = read_u32(input)? as usize;
        skip_compressed_lane(input)?;
        skip_compressed_lane(input)?;
        let metadata = read_compressed_lane(input, &self.codecs.metadata)?;
        validate_len(metadata.len(), metadata_len)?;
        let records = decode_record_metadata(&metadata, record_count)?;
        let sequence_chunks = read_chunk_table(input, sequence_chunk_count)?;

        self.sequence_cache = Some(SequenceGroupCore {
            group_index,
            records,
            sequence_chunks,
        });
        Ok(self.sequence_cache.as_ref().unwrap())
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
        let ids_len = read_u64(input)? as usize;
        let headers_len = read_u64(input)? as usize;
        let sequences_len = read_u64(input)? as usize;
        let qualities_len = read_u64(input)? as usize;
        let metadata_len = read_u64(input)? as usize;
        let sequence_chunk_count = read_u32(input)? as usize;
        let quality_chunk_count = read_u32(input)? as usize;
        let ids = read_compressed_lane(input, &self.codecs.ids)?;
        let headers = read_compressed_lane(input, &self.codecs.headers)?;
        let metadata = read_compressed_lane(input, &self.codecs.metadata)?;
        validate_len(ids.len(), ids_len)?;
        validate_len(headers.len(), headers_len)?;
        validate_len(metadata.len(), metadata_len)?;
        let records = decode_record_metadata(&metadata, record_count)?;

        let sequence_chunks = read_chunk_table(input, sequence_chunk_count)?;
        let sequences = read_full_lane_from_current_chunks(
            input,
            &self.codecs.sequences,
            sequences_len,
            &sequence_chunks,
        )?;

        let quality_chunks = read_chunk_table(input, quality_chunk_count)?;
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

    fn read_lane_range<R>(
        &mut self,
        input: &mut R,
        group_index: usize,
        lane: LaneKind,
        start: u32,
        len: u32,
    ) -> io::Result<Vec<u8>>
    where
        R: Read + Seek,
    {
        if len == 0 {
            return Ok(Vec::new());
        }
        let (chunks, codec) = {
            match lane {
                LaneKind::Sequence => {
                    let core =
                        self.load_group_sequence_core(input, group_index)?;
                    (
                        core.sequence_chunks.clone(),
                        self.codecs.sequences.clone(),
                    )
                }
                LaneKind::Quality => {
                    let core = self.load_group_core(input, group_index)?;
                    (core.quality_chunks.clone(), self.codecs.qualities.clone())
                }
            }
        };
        read_lane_range(input, &codec, &chunks, start, len)
    }
}

pub struct RecordGroupWriter
{
    codecs: RecordGroupCodecs,
    profile: RecordGroupCompressionProfile,
    groups: Vec<GroupMeta>,
    hash_records: Vec<(Vec<u8>, u32)>,
    pending: Vec<RecordGroupRecord>,
    pending_bytes: usize,
    next_ordinal: u32,
    has_qualities: bool,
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
            pending: Vec::new(),
            pending_bytes: 0,
            next_ordinal: 0,
            has_qualities: false,
        }
    }

    pub fn with_sequence_dictionary(
        mut self,
        dictionary: Option<Vec<u8>>,
    ) -> Self
    {
        self.codecs.sequences = self
            .codecs
            .sequences
            .clone()
            .with_compression_dict(dictionary);
        self.profile.sequences = self.codecs.sequences.clone();
        self
    }

    pub fn push<W>(
        &mut self,
        output: &mut W,
        record: RecordGroupRecord,
    ) -> io::Result<()>
    where
        W: Write + Seek,
    {
        self.pending_bytes = self.pending_bytes.saturating_add(
            record.id.len()
                + record.header.as_ref().map_or(0, Vec::len)
                + record.sequence.len()
                + record.qualities.as_ref().map_or(0, Vec::len),
        );
        if record.qualities.is_some() {
            self.has_qualities = true;
        }
        self.pending.push(record);
        if self.pending_bytes >= self.profile.group_target_bytes
            || self.pending.len() >= MAX_RECORDS_PER_GROUP
        {
            self.flush_group(output)?;
        }
        Ok(())
    }

    pub fn finish<W>(mut self, output: &mut W) -> io::Result<u64>
    where
        W: Write + Seek,
    {
        self.flush_group(output)?;
        let group_table_offset = output.stream_position()?;
        for group in &self.groups {
            write_u32(output, group.first_ordinal)?;
            write_u32(output, group.record_count)?;
            write_u64(output, group.payload_offset)?;
            write_u64(output, group.payload_len)?;
        }
        let hash_index_offset = output.stream_position()?;
        self.write_hash_index(output)?;

        let section_offset = output.stream_position()?;
        output.write_all(MAGIC)?;
        write_u32(output, VERSION)?;
        write_u64(output, u64::from(self.next_ordinal))?;
        write_u32(output, self.groups.len() as u32)?;
        write_u8(output, u8::from(self.has_qualities))?;
        write_compression_config(output, &self.codecs.ids)?;
        write_compression_config(output, &self.codecs.headers)?;
        write_compression_config(output, &self.codecs.sequences)?;
        write_compression_config(output, &self.codecs.qualities)?;
        write_compression_config(output, &self.codecs.metadata)?;
        write_u64(output, group_table_offset)?;
        write_u64(output, hash_index_offset)?;
        Ok(section_offset)
    }

    fn flush_group<W>(&mut self, output: &mut W) -> io::Result<()>
    where
        W: Write + Seek,
    {
        if self.pending.is_empty() {
            return Ok(());
        }
        let first_ordinal = self.next_ordinal;
        let payload_offset = output.stream_position()?;
        let mut ids = Vec::new();
        let mut headers = Vec::new();
        let mut sequences = Vec::new();
        let mut qualities = Vec::new();
        let mut metas = Vec::with_capacity(self.pending.len());

        for record in self.pending.drain(..) {
            let ordinal = self.next_ordinal;
            self.next_ordinal = self.next_ordinal.saturating_add(1);
            self.hash_records.push((record.id.clone(), ordinal));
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
            metas.push(RecordMeta {
                id_start,
                id_len: record.id.len() as u32,
                header_start,
                header_len: record
                    .header
                    .as_ref()
                    .map_or(0, |h| h.len() as u32),
                sequence_start,
                sequence_len: record.sequence.len() as u32,
                quality_start,
                quality_len: record
                    .qualities
                    .as_ref()
                    .map_or(0, |q| q.len() as u32),
            });
        }

        let sequence_chunks =
            self.compress_sequence_chunks(&metas, &sequences)?;
        let quality_chunk_target = normalized_chunk_target(
            self.profile.quality_chunk_bytes,
            usize::MAX,
        );
        let metadata = encode_record_metadata(&metas);
        output.write_all(GROUP_MAGIC)?;
        write_u32(output, metas.len() as u32)?;
        write_u64(output, ids.len() as u64)?;
        write_u64(output, headers.len() as u64)?;
        write_u64(output, sequences.len() as u64)?;
        write_u64(output, qualities.len() as u64)?;
        write_u64(output, metadata.len() as u64)?;
        let quality_chunks = compress_lane_chunks(
            &self.codecs.qualities,
            &qualities,
            quality_chunk_target,
        )?;
        write_u32(output, sequence_chunks.len() as u32)?;
        write_u32(output, quality_chunks.len() as u32)?;
        write_compressed_lane(output, &self.codecs.ids, &ids)?;
        write_compressed_lane(output, &self.codecs.headers, &headers)?;
        write_compressed_lane(output, &self.codecs.metadata, &metadata)?;
        write_chunked_lane(output, sequence_chunks)?;
        write_chunked_lane(output, quality_chunks)?;
        let payload_len =
            output.stream_position()?.saturating_sub(payload_offset);
        self.groups.push(GroupMeta {
            first_ordinal,
            record_count: metas.len() as u32,
            payload_offset,
            payload_len,
        });
        self.pending_bytes = 0;
        Ok(())
    }

    fn compress_sequence_chunks(
        &self,
        records: &[RecordMeta],
        sequences: &[u8],
    ) -> io::Result<Vec<EncodedChunk>>
    {
        match self.profile.random_access_layout {
            RecordGroupRandomAccessLayout::WholeGroup => compress_lane_chunks(
                &self.codecs.sequences,
                sequences,
                usize::MAX,
            ),
            RecordGroupRandomAccessLayout::ByteChunks => {
                let chunk_target =
                    choose_sequence_chunk_target(records, &self.profile);
                compress_lane_chunks(
                    &self.codecs.sequences,
                    sequences,
                    chunk_target,
                )
            }
            RecordGroupRandomAccessLayout::RecordSlabs => {
                compress_sequence_record_slabs(
                    &self.codecs.sequences,
                    records,
                    sequences,
                    self.profile.record_slab_records,
                )
            }
        }
    }

    fn write_hash_index<W>(&mut self, output: &mut W) -> io::Result<()>
    where
        W: Write,
    {
        let mut seen = HashSet::new();
        let mut unique = Vec::new();
        for (id, ordinal) in &self.hash_records {
            if seen.insert(id.clone()) {
                unique.push((id.as_slice(), *ordinal));
            }
        }
        let bucket_count = (unique.len() as u64)
            .div_ceil(HASH_BUCKET_TARGET)
            .next_power_of_two()
            .max(1) as usize;
        let mut by_bucket: Vec<Vec<HashEntry>> = vec![Vec::new(); bucket_count];
        for (id, ordinal) in unique {
            let hash = xxh3_64(id);
            let bucket = (hash % bucket_count as u64) as usize;
            by_bucket[bucket].push(HashEntry {
                fp32: (hash >> 32) as u32,
                ordinal,
            });
        }
        let mut buckets = Vec::with_capacity(bucket_count);
        let mut entries = Vec::new();
        for bucket_entries in by_bucket {
            let start = entries.len() as u32;
            let count = bucket_entries.len() as u32;
            entries.extend(bucket_entries);
            buckets.push(HashBucket { start, count });
        }

        output.write_all(HASH_MAGIC)?;
        write_u32(output, buckets.len() as u32)?;
        write_u64(output, entries.len() as u64)?;
        for bucket in buckets {
            write_u32(output, bucket.start)?;
            write_u32(output, bucket.count)?;
        }
        for entry in entries {
            write_u32(output, entry.fp32)?;
            write_u32(output, entry.ordinal)?;
        }
        Ok(())
    }
}

struct EncodedChunk
{
    uncompressed_start: u32,
    uncompressed_len: u32,
    compressed: Vec<u8>,
}

fn compress_lane_chunks(
    codec: &CompressionConfig,
    bytes: &[u8],
    chunk_target: usize,
) -> io::Result<Vec<EncodedChunk>>
{
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let chunk_target = chunk_target.max(1);
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < bytes.len() {
        let end = (start + chunk_target).min(bytes.len());
        chunks.push(EncodedChunk {
            uncompressed_start: start as u32,
            uncompressed_len: (end - start) as u32,
            compressed: codec.compress(&bytes[start..end])?,
        });
        start = end;
    }
    Ok(chunks)
}

fn compress_sequence_record_slabs(
    codec: &CompressionConfig,
    records: &[RecordMeta],
    sequences: &[u8],
    records_per_slab: usize,
) -> io::Result<Vec<EncodedChunk>>
{
    if sequences.is_empty() {
        return Ok(Vec::new());
    }
    let records_per_slab = records_per_slab.max(1);
    let mut chunks = Vec::new();
    let mut cursor = 0usize;
    while cursor < records.len() {
        let first = records[cursor];
        let end_record = (cursor + records_per_slab).min(records.len()) - 1;
        let last = records[end_record];
        let start = first.sequence_start as usize;
        let end = last.sequence_start as usize + last.sequence_len as usize;
        chunks.push(EncodedChunk {
            uncompressed_start: first.sequence_start,
            uncompressed_len: (end - start) as u32,
            compressed: codec.compress(&sequences[start..end])?,
        });
        cursor += records_per_slab;
    }
    Ok(chunks)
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
    if !has_qualities && max_record_len <= PROTEIN_LIKE_MAX_RECORD_LEN {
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
    let table_pos = output.stream_position()?;
    for _ in &chunks {
        write_u32(output, 0)?;
        write_u32(output, 0)?;
        write_u64(output, 0)?;
        write_u32(output, 0)?;
    }
    let mut metas = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let payload_offset = output.stream_position()?;
        output.write_all(&chunk.compressed)?;
        metas.push(ChunkMeta {
            uncompressed_start: chunk.uncompressed_start,
            uncompressed_len: chunk.uncompressed_len,
            payload_offset,
            compressed_len: chunk.compressed.len() as u32,
        });
    }
    let end_pos = output.stream_position()?;
    output.seek(SeekFrom::Start(table_pos))?;
    for meta in &metas {
        write_u32(output, meta.uncompressed_start)?;
        write_u32(output, meta.uncompressed_len)?;
        write_u64(output, meta.payload_offset)?;
        write_u32(output, meta.compressed_len)?;
    }
    output.seek(SeekFrom::Start(end_pos))?;
    Ok(())
}

fn read_chunk_table<R>(
    input: &mut R,
    count: usize,
) -> io::Result<Vec<ChunkMeta>>
where
    R: Read,
{
    let mut chunks = Vec::with_capacity(count);
    for _ in 0..count {
        chunks.push(ChunkMeta {
            uncompressed_start: read_u32(input)?,
            uncompressed_len: read_u32(input)?,
            payload_offset: read_u64(input)?,
            compressed_len: read_u32(input)?,
        });
    }
    Ok(chunks)
}

fn skip_chunk_payloads<R>(input: &mut R, chunks: &[ChunkMeta]) -> io::Result<()>
where
    R: Seek,
{
    let Some(end) = chunks
        .iter()
        .map(|chunk| {
            chunk
                .payload_offset
                .saturating_add(u64::from(chunk.compressed_len))
        })
        .max()
    else {
        return Ok(());
    };
    input.seek(SeekFrom::Start(end))?;
    Ok(())
}

fn read_chunk_payload<R>(
    input: &mut R,
    codec: &CompressionConfig,
    chunk: &ChunkMeta,
) -> io::Result<Vec<u8>>
where
    R: Read + Seek,
{
    input.seek(SeekFrom::Start(chunk.payload_offset))?;
    let mut compressed = vec![0; chunk.compressed_len as usize];
    input.read_exact(&mut compressed)?;
    let decoded = codec.decompress(&compressed)?;
    validate_len(decoded.len(), chunk.uncompressed_len as usize)?;
    Ok(decoded)
}

fn read_lane_range_cached<R>(
    input: &mut R,
    codec: &CompressionConfig,
    chunks: &[ChunkMeta],
    start: u32,
    len: u32,
    cache: &mut HashMap<usize, Vec<u8>>,
) -> io::Result<Vec<u8>>
where
    R: Read + Seek,
{
    if len == 0 {
        return Ok(Vec::new());
    }
    let end = start.saturating_add(len);
    let mut out = Vec::with_capacity(len as usize);
    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let chunk_start = chunk.uncompressed_start;
        let chunk_end = chunk_start.saturating_add(chunk.uncompressed_len);
        if chunk_end <= start || chunk_start >= end {
            continue;
        }
        if !cache.contains_key(&chunk_idx) {
            let decoded = read_chunk_payload(input, codec, chunk)?;
            cache.insert(chunk_idx, decoded);
        }
        let decoded = cache.get(&chunk_idx).unwrap();
        let take_start = start.saturating_sub(chunk_start) as usize;
        let take_end = end.min(chunk_end).saturating_sub(chunk_start) as usize;
        out.extend_from_slice(&decoded[take_start..take_end]);
    }
    validate_len(out.len(), len as usize)?;
    Ok(out)
}

fn read_lane_range<R>(
    input: &mut R,
    codec: &CompressionConfig,
    chunks: &[ChunkMeta],
    start: u32,
    len: u32,
) -> io::Result<Vec<u8>>
where
    R: Read + Seek,
{
    if len == 0 {
        return Ok(Vec::new());
    }
    let end = start.saturating_add(len);
    let mut out = Vec::with_capacity(len as usize);
    for chunk in chunks {
        let chunk_start = chunk.uncompressed_start;
        let chunk_end = chunk_start.saturating_add(chunk.uncompressed_len);
        if chunk_end <= start || chunk_start >= end {
            continue;
        }
        let decoded = read_chunk_payload(input, codec, chunk)?;
        let take_start = start.saturating_sub(chunk_start) as usize;
        let take_end = end.min(chunk_end).saturating_sub(chunk_start) as usize;
        out.extend_from_slice(&decoded[take_start..take_end]);
    }
    validate_len(out.len(), len as usize)?;
    Ok(out)
}

fn read_full_lane_from_current_chunks<R>(
    input: &mut R,
    codec: &CompressionConfig,
    expected_len: usize,
    chunks: &[ChunkMeta],
) -> io::Result<Vec<u8>>
where
    R: Read,
{
    let mut out = Vec::with_capacity(expected_len);
    for chunk in chunks {
        let mut compressed = vec![0; chunk.compressed_len as usize];
        input.read_exact(&mut compressed)?;
        let decoded = codec.decompress(&compressed)?;
        validate_len(decoded.len(), chunk.uncompressed_len as usize)?;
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
) -> io::Result<()>
where
    W: Write,
{
    let compressed = codec.compress(bytes)?;
    write_u64(output, compressed.len() as u64)?;
    output.write_all(&compressed)
}

fn read_compressed_lane<R>(
    input: &mut R,
    codec: &CompressionConfig,
) -> io::Result<Vec<u8>>
where
    R: Read,
{
    let len = read_u64(input)? as usize;
    let mut compressed = vec![0; len];
    input.read_exact(&mut compressed)?;
    codec.decompress(&compressed)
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

fn write_varint_u32(out: &mut Vec<u8>, mut value: u32)
{
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn read_varint_u32(input: &mut &[u8]) -> io::Result<u32>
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

use super::{
    COMPRESSED_SCRATCH_MAX_RETAINED_BYTES, ChunkMeta, DecodedLaneCache,
    PARTIAL_TRANSFORM_MAX_FRACTION_DENOMINATOR, QualityCodec,
    decompress_known_len_into, order2, validate_len,
};
use crate::libcompression::{
    CompressionConfig, CompressionTransform, CompressionType,
};
use std::{
    io::{self, Read, Seek, SeekFrom},
    mem::MaybeUninit,
    ops::Range,
    ptr,
    sync::Arc,
};

pub(super) trait ChunkDecoder {
    fn config(&self) -> &CompressionConfig;

    fn validate_chunk_size(&self, chunk: &ChunkMeta) -> io::Result<()> {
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
    ) -> io::Result<()> {
        decompress_known_len_into(self.config(), bytes, len, out)
    }
}

impl ChunkDecoder for CompressionConfig {
    fn config(&self) -> &CompressionConfig {
        self
    }
}

impl ChunkDecoder for QualityCodec {
    fn config(&self) -> &CompressionConfig {
        &self.config
    }

    fn decode_chunk(
        &self,
        bytes: &[u8],
        len: usize,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        if let Some(model) = &self.model {
            model.decode(bytes, len, out)
        } else {
            self.config.decode_chunk(bytes, len, out)
        }
    }
}

impl<T: ChunkDecoder> ChunkDecoder for Arc<T> {
    fn config(&self) -> &CompressionConfig {
        self.as_ref().config()
    }

    fn decode_chunk(
        &self,
        bytes: &[u8],
        len: usize,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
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
    trim_chunk_scratch(compressed);
    validate_len(decoded.len(), chunk.uncompressed_len as usize)?;
    Ok(decoded)
}

fn lane_chunk_windows(
    chunks: &[ChunkMeta],
    start: u32,
    end: u32,
) -> impl Iterator<Item = (usize, &ChunkMeta, Range<usize>)> {
    let first = chunks.partition_point(|chunk| {
        chunk
            .uncompressed_start
            .saturating_add(chunk.uncompressed_len)
            <= start
    });
    chunks
        .iter()
        .enumerate()
        .skip(first)
        .take_while(move |(_, chunk)| chunk.uncompressed_start < end)
        .map(move |(index, chunk)| {
            let from = start.saturating_sub(chunk.uncompressed_start) as usize;
            let to = (end - chunk.uncompressed_start)
                .min(chunk.uncompressed_len) as usize;
            (index, chunk, from..to)
        })
}

struct LaneDecoder<'a, R, D> {
    input: &'a mut R,
    decoder: &'a D,
    cache: &'a mut DecodedLaneCache,
    compressed: &'a mut Vec<u8>,
}

impl<R: Read + Seek, D: ChunkDecoder> LaneDecoder<'_, R, D> {
    fn group_index(&self, chunks: &[ChunkMeta]) -> io::Result<usize> {
        match self.cache.active_group {
            Some((index, count)) if count == chunks.len() => Ok(index),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "decoded lane cache was not prepared for this chunk table",
            )),
        }
    }

    fn raw_payload_offset(
        &self,
        chunk: &ChunkMeta,
        key: (usize, usize),
        start: usize,
    ) -> io::Result<Option<u64>> {
        let codec = self.decoder.config();
        if codec.compression_type != CompressionType::NONE
            || codec.pre_compression_transform != CompressionTransform::None
            || self.cache.chunks.contains_key(&key)
        {
            return Ok(None);
        }
        validate_len(
            chunk.compressed_len as usize,
            chunk.uncompressed_len as usize,
        )?;
        chunk
            .payload_offset
            .checked_add(start as u64)
            .map(Some)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "raw sequence range offset overflow",
                )
            })
    }

    fn copy_chunk(
        &mut self,
        chunk: &ChunkMeta,
        key: (usize, usize),
        window: Range<usize>,
        planned_bytes: impl FnOnce() -> usize,
        range_scratch: Option<&mut Vec<u8>>,
        emit: impl FnOnce(&[u8]),
    ) -> io::Result<()> {
        if self.cache.chunks.contains_key(&key) {
            self.cache.touch(key);
            emit(&self.cache.chunks[&key][window]);
            return Ok(());
        }

        let chunk_len = chunk.uncompressed_len as usize;
        let codec = self.decoder.config();
        if codec.pre_compression_transform != CompressionTransform::None {
            let use_partial = || {
                planned_bytes()
                    .saturating_mul(PARTIAL_TRANSFORM_MAX_FRACTION_DENOMINATOR)
                    <= chunk_len
                    && (chunk_len > self.cache.max_bytes
                        || !self.cache.partially_decoded.contains(&key))
            };
            if self.cache.transformed_key == Some(key) || use_partial() {
                return self.copy_transformed(
                    chunk,
                    key,
                    window,
                    range_scratch,
                    emit,
                );
            }
        }

        let decoded = read_chunk_payload(
            self.input,
            self.decoder,
            chunk,
            self.compressed,
        )?;
        emit(&decoded[window]);
        if decoded.len() <= self.cache.max_bytes {
            let inserted = self.cache.insert(key.1, decoded);
            debug_assert!(inserted);
        }
        Ok(())
    }

    fn copy_transformed(
        &mut self,
        chunk: &ChunkMeta,
        key: (usize, usize),
        window: Range<usize>,
        range_scratch: Option<&mut Vec<u8>>,
        emit: impl FnOnce(&[u8]),
    ) -> io::Result<()> {
        let cached = self.cache.transformed_key == Some(key);
        let chunk_len = chunk.uncompressed_len as usize;
        let codec = self.decoder.config();
        if !cached {
            self.load_transformed(chunk)?;
        }

        let scratch = range_scratch.unwrap_or(&mut self.cache.range_scratch);
        codec.reverse_range_into(
            &self.cache.transformed_scratch,
            chunk_len,
            window.start,
            window.len(),
            scratch,
        )?;
        validate_len(scratch.len(), window.len())?;
        emit(scratch);
        if !cached {
            trim_chunk_scratch(scratch);
            if chunk_len <= self.cache.max_bytes {
                self.cache.record_partial_decode(key.1);
            }
            if self.cache.transformed_scratch_exceeds_retention_limit() {
                self.cache.transformed_scratch = Vec::new();
            } else {
                self.cache.transformed_key = Some(key);
            }
        }
        Ok(())
    }

    fn load_transformed(&mut self, chunk: &ChunkMeta) -> io::Result<()> {
        self.decoder.validate_chunk_size(chunk)?;
        self.input.seek(SeekFrom::Start(chunk.payload_offset))?;
        self.compressed.resize(chunk.compressed_len as usize, 0);
        self.input.read_exact(self.compressed)?;

        self.cache.transformed_key = None;
        let codec = self.decoder.config();
        if codec.compression_type == CompressionType::NONE {
            std::mem::swap(
                self.compressed,
                &mut self.cache.transformed_scratch,
            );
        } else {
            codec.decompress_pre_transform_into(
                self.compressed,
                chunk.uncompressed_len as usize,
                &mut self.cache.transformed_scratch,
            )?;
        }
        trim_chunk_scratch(self.compressed);
        Ok(())
    }
}

fn trim_chunk_scratch(bytes: &mut Vec<u8>) {
    if bytes.capacity() > COMPRESSED_SCRATCH_MAX_RETAINED_BYTES {
        *bytes = Vec::new();
    }
}

pub(super) fn read_lane_range_cached<R: Read + Seek>(
    input: &mut R,
    decoder: &impl ChunkDecoder,
    chunks: &[ChunkMeta],
    start: u32,
    len: u32,
    cache: &mut DecodedLaneCache,
    compressed: &mut Vec<u8>,
) -> io::Result<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let end = start.checked_add(len).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "sequence window range overflow",
        )
    })?;
    let mut lane = LaneDecoder {
        input,
        decoder,
        cache,
        compressed,
    };
    let group_index = lane.group_index(chunks)?;
    let mut out = Vec::with_capacity(len as usize);
    for (index, chunk, window) in lane_chunk_windows(chunks, start, end) {
        let key = (group_index, index);
        if let Some(offset) =
            lane.raw_payload_offset(chunk, key, window.start)?
        {
            lane.input.seek(SeekFrom::Start(offset))?;
            let at = out.len();
            let next = at.checked_add(window.len()).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "sequence window output overflow",
                )
            })?;
            out.resize(next, 0);
            lane.input.read_exact(&mut out[at..])?;
        } else {
            let requested = window.len();
            lane.copy_chunk(
                chunk,
                key,
                window,
                || requested,
                None,
                |bytes| out.extend_from_slice(bytes),
            )?;
        }
    }
    validate_len(out.len(), len as usize)?;
    Ok(out)
}

pub(super) fn write_uninit_bytes(out: &mut [MaybeUninit<u8>], bytes: &[u8]) {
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

pub(super) fn increment_lane_chunk_uses(
    chunks: &[ChunkMeta],
    start: u32,
    len: u32,
    uses: &mut [u32],
    mut on_first_touch: impl FnMut(usize, &ChunkMeta),
) -> io::Result<()> {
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
    let mut covered = 0usize;
    for (chunk_idx, chunk, window) in lane_chunk_windows(chunks, start, end) {
        covered = covered.saturating_add(window.len());
        if uses[chunk_idx] == 0 {
            on_first_touch(chunk_idx, chunk);
        }
        uses[chunk_idx] = uses[chunk_idx].saturating_add(1);
    }
    validate_len(covered, len as usize)
}

pub(super) fn read_lane_range_cached_into<R: Read + Seek>(
    input: &mut R,
    codec: &CompressionConfig,
    chunks: &[ChunkMeta],
    start: u32,
    out: &mut [MaybeUninit<u8>],
    cache: &mut DecodedLaneCache,
    compressed: &mut Vec<u8>,
    partial_chunk_uses: Option<&[u32]>,
    range_scratch: &mut Vec<u8>,
) -> io::Result<()> {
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
    let mut lane = LaneDecoder {
        input,
        decoder: codec,
        cache,
        compressed,
    };
    let group_index = lane.group_index(chunks)?;
    let mut written = 0usize;
    for (index, chunk, window) in lane_chunk_windows(chunks, start, end) {
        let key = (group_index, index);
        let next = written.checked_add(window.len()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "sequence window output overflow",
            )
        })?;
        let dst = out.get_mut(written..next).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "sequence window exceeds output row",
            )
        })?;
        if let Some(offset) =
            lane.raw_payload_offset(chunk, key, window.start)?
        {
            lane.input.seek(SeekFrom::Start(offset))?;
            range_scratch.resize(dst.len(), 0);
            lane.input.read_exact(range_scratch)?;
            write_uninit_bytes(dst, range_scratch);
        } else {
            let requested = window.len();
            let planned = || {
                partial_chunk_uses.map_or(requested, |uses| {
                    let count = uses.get(index).copied().unwrap_or(0) as usize;
                    count.saturating_mul(len as usize)
                })
            };
            lane.copy_chunk(
                chunk,
                key,
                window,
                planned,
                Some(range_scratch),
                |bytes| {
                    write_uninit_bytes(dst, bytes);
                },
            )?;
        }
        written = next;
    }
    validate_len(written, out.len())
}

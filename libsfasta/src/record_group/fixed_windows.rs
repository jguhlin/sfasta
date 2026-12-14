use super::{
    DECODED_LANE_CACHE_MAX_ENTRIES, DecodedLaneCache, FixedWindowBatch,
    FixedWindowBatchBuilder, PARTIAL_TRANSFORM_MIN_BATCH, RecordGroupStore,
    SequenceGroupCore,
    lane::{increment_lane_chunk_uses, read_lane_range_cached_into},
};
use crate::libcompression::{
    CompressionConfig, CompressionTransform, CompressionType,
};
use std::io::{self, Read, Seek};

struct WindowHit
{
    group: usize,
    ordinal: u32,
    start: u32,
    row: usize,
}

impl WindowHit
{
    fn absolute_start(
        &self,
        core: &SequenceGroupCore,
        first_ordinal: u32,
        width: u32,
    ) -> io::Result<Option<u32>>
    {
        let meta = core.record((self.ordinal - first_ordinal) as usize);
        let Some(end) = self.start.checked_add(width) else {
            return Ok(None);
        };
        if end > meta.sequence_len {
            return Ok(None);
        }
        meta.sequence_start
            .checked_add(self.start)
            .map(Some)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "sequence window offset overflow",
                )
            })
    }
}

fn by_group(hits: &[WindowHit]) -> impl Iterator<Item = &[WindowHit]>
{
    hits.chunk_by(|left, right| left.group == right.group)
}

fn window_offsets<'a>(
    hits: &'a [WindowHit],
    core: &'a SequenceGroupCore,
    first_ordinal: u32,
    width: u32,
) -> impl Iterator<Item = io::Result<(u32, usize)>> + 'a
{
    hits.iter().filter_map(move |hit| {
        hit.absolute_start(core, first_ordinal, width)
            .transpose()
            .map(|offset| offset.map(|start| (start, hit.row)))
    })
}

pub(super) fn read<R: Read + Seek>(
    store: &mut RecordGroupStore,
    input: &mut R,
    requests: &[(u32, u32)],
    window_len: u32,
    padding: u8,
) -> io::Result<FixedWindowBatch>
{
    let mut output =
        FixedWindowBatchBuilder::new(requests.len(), window_len, padding)?;
    let mut hits = Vec::with_capacity(requests.len());
    for (row, &(ordinal, start)) in requests.iter().enumerate() {
        if u64::from(ordinal) < store.record_count {
            hits.push(WindowHit {
                group: store.group_index_for_ordinal(ordinal)?,
                ordinal,
                start,
                row,
            });
        }
    }
    hits.sort_unstable_by_key(|hit| {
        (hit.group, hit.ordinal, hit.start, hit.row)
    });

    let codec = store.codecs.sequences.clone();
    let transformed =
        codec.pre_compression_transform != CompressionTransform::None;
    let raw_direct =
        codec.compression_type == CompressionType::NONE && !transformed;
    let partial_transform =
        transformed && requests.len() >= PARTIAL_TRANSFORM_MIN_BATCH;

    store.with_sequence_decode_state(|store, cache, compressed| {
        // Direct raw reads bypass the decoded-frame cache.
        let batch_scoped = !raw_direct
            && cache_needs_epoch(store, input, &hits, window_len, cache)?;
        let persistent = batch_scoped.then(|| {
            std::mem::replace(cache, DecodedLaneCache::empty_batch_epoch())
        });
        let result = decode_groups(
            store,
            input,
            &hits,
            &codec,
            cache,
            compressed,
            &mut output,
            batch_scoped,
            partial_transform,
        );
        if let Some(persistent) = persistent {
            *cache = persistent;
        }
        result
    })?;
    Ok(output.finish())
}

fn cache_needs_epoch<R: Read + Seek>(
    store: &mut RecordGroupStore,
    input: &mut R,
    hits: &[WindowHit],
    width: u32,
    cache: &DecodedLaneCache,
) -> io::Result<bool>
{
    let mut bytes = cache
        .decoded_bytes
        .saturating_add(cache.transformed_scratch.capacity());
    let mut frames = cache
        .chunks
        .len()
        .saturating_add(usize::from(cache.transformed_key.is_some()));
    for group in by_group(hits) {
        let group_idx = group[0].group;
        let first_ordinal = store.groups[group_idx].first_ordinal;
        let core = store.load_group_sequence_core(input, group_idx)?;
        let mut uses = vec![0; core.sequence_chunks.len()];
        for window in window_offsets(group, core, first_ordinal, width) {
            let (start, _) = window?;
            let mut exceeds_budget = false;
            increment_lane_chunk_uses(
                &core.sequence_chunks,
                start,
                width,
                &mut uses,
                |chunk_idx, chunk| {
                    let key = (group_idx, chunk_idx);
                    if !cache.chunks.contains_key(&key)
                        && cache.transformed_key != Some(key)
                    {
                        bytes = bytes
                            .saturating_add(chunk.uncompressed_len as usize);
                        frames = frames.saturating_add(1);
                        exceeds_budget = bytes > cache.max_bytes
                            || frames > DECODED_LANE_CACHE_MAX_ENTRIES;
                    }
                },
            )?;
            // Later windows can only add frames to the retained working set.
            if exceeds_budget {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn decode_groups<R: Read + Seek>(
    store: &mut RecordGroupStore,
    input: &mut R,
    hits: &[WindowHit],
    codec: &CompressionConfig,
    cache: &mut DecodedLaneCache,
    compressed: &mut Vec<u8>,
    output: &mut FixedWindowBatchBuilder,
    batch_scoped: bool,
    partial_transform: bool,
) -> io::Result<()>
{
    let mut range_scratch = Vec::new();
    let width = output.window_len;
    for group in by_group(hits) {
        let group_idx = group[0].group;
        let first_ordinal = store.groups[group_idx].first_ordinal;
        let core = store.load_group_sequence_core(input, group_idx)?;
        let chunks = &core.sequence_chunks;
        let mut uses =
            (partial_transform || batch_scoped).then(|| vec![0; chunks.len()]);
        let mut planned = Vec::with_capacity(group.len());
        for window in window_offsets(group, core, first_ordinal, width) {
            let (start, row) = window?;
            if let Some(uses) = &mut uses {
                increment_lane_chunk_uses(
                    chunks,
                    start,
                    width,
                    uses,
                    |_, _| {},
                )?;
            }
            planned.push((start, row));
        }
        if batch_scoped {
            let largest_frame = chunks
                .iter()
                .zip(uses.as_deref().unwrap_or_default())
                .filter(|&(_, &uses)| uses != 0)
                .map(|(chunk, _)| chunk.uncompressed_len as usize)
                .max()
                .unwrap_or(0);
            cache.set_max_bytes(largest_frame);
        }
        cache.prepare(group_idx, chunks.len());
        let partial_uses = if partial_transform {
            uses.as_deref()
        } else {
            None
        };
        for (start, row) in planned {
            // SAFETY: success from read_lane_range_cached_into means the
            // complete row was initialized.
            unsafe {
                output.initialize_row(row, |row| {
                    read_lane_range_cached_into(
                        input,
                        codec,
                        chunks,
                        start,
                        row,
                        cache,
                        compressed,
                        partial_uses,
                        &mut range_scratch,
                    )
                })?;
            }
        }
    }
    Ok(())
}

use super::{
    ChunkMeta, DecodedLaneCache, GroupCore, QualityCodec, RecordGroupStore,
    RecordMeta, Sequence, lane::ChunkDecoder, read_lane_range_cached, slice,
};
use crate::libcompression::CompressionConfig;
use std::io::{self, Read, Seek};

#[derive(Clone, Copy)]
pub(super) struct Fields
{
    pub(super) id: bool,
    pub(super) header: bool,
    pub(super) sequence: bool,
    pub(super) scores: bool,
}

impl Fields
{
    const ALL: Self = Self {
        id: true,
        header: true,
        sequence: true,
        scores: true,
    };
}

pub(super) fn read<R: Read + Seek>(
    store: &mut RecordGroupStore,
    input: &mut R,
    ordinal: u32,
    fields: Fields,
) -> io::Result<Option<Sequence>>
{
    if u64::from(ordinal) >= store.record_count {
        return Ok(None);
    }
    if !(fields.id || fields.header || fields.sequence || fields.scores) {
        return Ok(Some(Sequence::default()));
    }

    let group = store.group_index_for_ordinal(ordinal)?;
    let local = (ordinal - store.groups[group].first_ordinal) as usize;
    let sequence_codec = store.codecs.sequences.clone();
    if fields.header || fields.scores {
        let quality_codec = store.codecs.qualities.clone();
        let mut quality_cache =
            std::mem::take(&mut store.decoded_quality_chunks);
        let result = store.with_sequence_decode_state(
            |store, sequence_cache, scratch| {
                let core = store.load_group_core(input, group)?;
                decode_group_record(
                    input,
                    &sequence_codec,
                    &quality_codec,
                    group,
                    core,
                    core.records[local],
                    sequence_cache,
                    &mut quality_cache,
                    scratch,
                    fields,
                )
            },
        );
        store.decoded_quality_chunks = quality_cache;
        return result.map(Some);
    }

    store.with_sequence_decode_state(|store, cache, scratch| {
        let record = if fields.id {
            let core = store.load_group_id_sequence_core(input, group)?;
            let meta = core.records[local];
            let id = slice(&core.ids, meta.id_start, meta.id_len).to_vec();
            let sequence = read_field(
                input,
                &sequence_codec,
                group,
                &core.sequence_chunks,
                fields
                    .sequence
                    .then_some((meta.sequence_start, meta.sequence_len)),
                cache,
                scratch,
            )?;
            Sequence {
                id: Some(id),
                sequence,
                ..Sequence::default()
            }
        } else {
            let core = store.load_group_sequence_core(input, group)?;
            let meta = core.record(local);
            let sequence = read_field(
                input,
                &sequence_codec,
                group,
                &core.sequence_chunks,
                Some((meta.sequence_start, meta.sequence_len)),
                cache,
                scratch,
            )?;
            Sequence {
                sequence,
                ..Sequence::default()
            }
        };
        Ok(Some(record))
    })
}

pub(super) fn decode_full_group_record<R: Read + Seek>(
    input: &mut R,
    sequence_codec: &CompressionConfig,
    quality_codec: &QualityCodec,
    group: usize,
    core: &GroupCore,
    meta: RecordMeta,
    sequence_cache: &mut DecodedLaneCache,
    quality_cache: &mut DecodedLaneCache,
    scratch: &mut Vec<u8>,
) -> io::Result<Sequence>
{
    decode_group_record(
        input,
        sequence_codec,
        quality_codec,
        group,
        core,
        meta,
        sequence_cache,
        quality_cache,
        scratch,
        Fields::ALL,
    )
}

fn decode_group_record<R: Read + Seek>(
    input: &mut R,
    sequence_codec: &CompressionConfig,
    quality_codec: &QualityCodec,
    group: usize,
    core: &GroupCore,
    meta: RecordMeta,
    sequence_cache: &mut DecodedLaneCache,
    quality_cache: &mut DecodedLaneCache,
    scratch: &mut Vec<u8>,
    fields: Fields,
) -> io::Result<Sequence>
{
    let sequence = read_field(
        input,
        sequence_codec,
        group,
        &core.sequence_chunks,
        fields
            .sequence
            .then_some((meta.sequence_start, meta.sequence_len)),
        sequence_cache,
        scratch,
    )?;
    let scores = read_field(
        input,
        quality_codec,
        group,
        &core.quality_chunks,
        (fields.scores && meta.quality_len != 0)
            .then_some((meta.quality_start, meta.quality_len)),
        quality_cache,
        scratch,
    )?;
    Ok(Sequence {
        id: fields
            .id
            .then(|| slice(&core.ids, meta.id_start, meta.id_len).to_vec()),
        header: (fields.header && meta.header_len != 0).then(|| {
            slice(&core.headers, meta.header_start, meta.header_len).to_vec()
        }),
        sequence,
        scores,
        offset: 0,
    })
}

fn read_field<R: Read + Seek>(
    input: &mut R,
    codec: &impl ChunkDecoder,
    group: usize,
    chunks: &[ChunkMeta],
    range: Option<(u32, u32)>,
    cache: &mut DecodedLaneCache,
    scratch: &mut Vec<u8>,
) -> io::Result<Option<Vec<u8>>>
{
    let Some((start, len)) = range else {
        return Ok(None);
    };
    cache.prepare(group, chunks.len());
    read_lane_range_cached(input, codec, chunks, start, len, cache, scratch)
        .map(Some)
}

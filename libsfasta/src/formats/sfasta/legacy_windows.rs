use super::{BytesBlockStore, Loc, SeqLoc};
use std::io::{Read, Seek};

pub(super) fn append_fixed_span<R>(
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

pub(super) fn append_sequence_window<R: Read + Seek + Send + Sync>(
    store: &mut BytesBlockStore,
    input: &mut R,
    block_size: u32,
    seqloc: &SeqLoc,
    start: u32,
    end: u32,
    out: &mut Vec<u8>,
) -> Result<(), &'static str>
{
    let len = end.saturating_sub(start);
    if seqloc.has_fixed_sequence() {
        let offset = seqloc.fixed_sequence_base_offset
            + u64::from(seqloc.fixed_record_index)
                * u64::from(seqloc.fixed_sequence_len)
            + u64::from(start);
        return append_fixed_span(store, input, block_size, offset, len, out);
    }

    let locs = seqloc.get_sequence();
    if let [loc] = locs {
        let slice = Loc::new(loc.block, loc.start.saturating_add(start), len);
        store.append_loc(input, &slice, out);
        return Ok(());
    }

    let mut skip = start;
    let mut remaining = len;
    for loc in locs {
        if remaining == 0 {
            break;
        }
        if skip >= loc.len {
            skip -= loc.len;
            continue;
        }
        let take = remaining.min(loc.len - skip);
        store.append_loc(
            input,
            &Loc::new(loc.block, loc.start.saturating_add(skip), take),
            out,
        );
        remaining -= take;
        skip = 0;
    }
    Ok(())
}

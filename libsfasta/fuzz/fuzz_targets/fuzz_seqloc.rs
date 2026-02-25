#![no_main]
use libfuzzer_sys::fuzz_target;

use libsfasta::datatypes::{seq_loc::SeqLoc, SeqLocsStore, SeqLocsStoreBuilder};
use libsfasta::datatypes::seq_loc::Loc;

fn read_u16_le(data: &[u8], idx: &mut usize) -> Option<u16>
{
    if *idx + 2 > data.len() {
        return None;
    }
    let mut bytes = [0u8; 2];
    bytes.copy_from_slice(&data[*idx..*idx + 2]);
    *idx += 2;
    Some(u16::from_le_bytes(bytes))
}

fn read_u32_le(data: &[u8], idx: &mut usize) -> Option<u32>
{
    if *idx + 4 > data.len() {
        return None;
    }
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&data[*idx..*idx + 4]);
    *idx += 4;
    Some(u32::from_le_bytes(bytes))
}

fn parse_fuzz_seqloc(data: &[u8]) -> Option<SeqLoc>
{
    let mut idx = 0;
    let ids = read_u16_le(data, &mut idx)?;
    let sequence = read_u16_le(data, &mut idx)?;
    let masking = read_u16_le(data, &mut idx)?;
    let scores = read_u16_le(data, &mut idx)?;
    let signal = read_u16_le(data, &mut idx)?;
    let headers = read_u16_le(data, &mut idx)?;
    let mods = read_u16_le(data, &mut idx)?;

    let count: usize = ids
        .saturating_add(sequence)
        .saturating_add(masking)
        .saturating_add(scores)
        .saturating_add(signal)
        .saturating_add(headers)
        .saturating_add(mods) as usize;

    // Keep fuzzed payload bounded to avoid pathological allocations.
    let max_possible = (data.len().saturating_sub(idx)) / 12;
    let max_count = core::cmp::min(count, max_possible.min(2048));

    let mut locs = Vec::with_capacity(max_count);
    for _ in 0..max_count {
        if idx + 12 > data.len() {
            break;
        }
        let block = read_u32_le(data, &mut idx)?;
        let start = read_u32_le(data, &mut idx)?;
        let len = read_u32_le(data, &mut idx)?;
        locs.push(Loc::new(block, start, len));
    }

    let mut seqloc = SeqLoc::new();
    seqloc.ids = ids;
    seqloc.sequence = sequence;
    seqloc.masking = masking;
    seqloc.scores = scores;
    seqloc.signal = signal;
    seqloc.headers = headers;
    seqloc.mods = mods;
    seqloc.locs = locs;
    Some(seqloc)
}

fuzz_target!(|data: &[u8]| {
    let mut seqloc = match parse_fuzz_seqloc(data) {
        Some(value) => value,
        None => return,
    };

    // Normalize any count mismatch where parsed loc payload is short.
    let total_counts = seqloc.ids as usize
        + seqloc.sequence as usize
        + seqloc.masking as usize
        + seqloc.scores as usize
        + seqloc.signal as usize
        + seqloc.headers as usize
        + seqloc.mods as usize;
    if seqloc.locs.len() > total_counts {
        seqloc.locs.truncate(total_counts);
    }

    let mut builder = SeqLocsStoreBuilder::new();

    let index = builder.add_to_index(seqloc.clone());
    assert_eq!(index, 0);

    let mut buffer = Vec::new();
    let location = {
        let mut out = std::io::Cursor::new(&mut buffer);
        builder
            .write_to_buffer(&mut out)
            .expect("Unable to write SeqLoc store")
    };
    assert_eq!(location, 0);

    let mut input = std::io::Cursor::new(buffer);
    let mut store = SeqLocsStore::from_existing(0, &mut input)
        .expect("Unable to open SeqLoc store");
    let decoded = store
        .get_seqloc(&mut input, 0)
        .expect("Unable to decode SeqLoc")
        .expect("Expected one SeqLoc");

    assert_eq!(seqloc, decoded);
});

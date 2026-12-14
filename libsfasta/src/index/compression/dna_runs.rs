use super::{
    MAX_DECOMPRESS_SIZE, PACK2_DNA_TABLE, decode_varint_u64, encode_varint_u64,
    read_transform_decoded_len, unpack_nucleotides_2bit_base_range_into,
    validate_transform_range,
};
use std::io;

const RAW: u32 = u32::MAX;
const HEADER: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit
{
    None,
    Lowercase,
    Literal(u8),
}

impl Edit
{
    fn for_byte(byte: u8) -> Self
    {
        match byte {
            b'A' | b'C' | b'G' | b'T' => Self::None,
            b'a' | b'c' | b'g' | b't' => Self::Lowercase,
            _ => Self::Literal(byte),
        }
    }
}

/// Inspect at most 64 KiB per sampled record, spread across its
/// length. Starting a fresh run at each window makes the estimate
/// conservative.
pub(crate) fn sample_dna_edits(input: &[u8]) -> (usize, usize)
{
    const WINDOW: usize = 2048;
    let stride = WINDOW.max(input.len().div_ceil(32));
    let mut edits = 0;
    let mut runs = 0;
    for region in input.chunks(stride) {
        let mut previous = Edit::None;
        for &byte in &region[..region.len().min(WINDOW)] {
            let edit = Edit::for_byte(byte);
            if edit != Edit::None {
                edits += 1;
                runs += usize::from(edit != previous);
            }
            previous = edit;
        }
    }
    (edits, runs)
}

// Skip long uniform regions a vector-sized block at a time. The first
// few scalar checks keep short, alternating edit runs cheap.
fn run_end(input: &[u8], start: usize, edit: Edit) -> usize
{
    let mut pos = start + 1;
    let probe_end = (start + 8).min(input.len());
    while pos < probe_end {
        if Edit::for_byte(input[pos]) != edit {
            return pos;
        }
        pos += 1;
    }
    let rest = &input[pos..];
    let matching = match edit {
        Edit::None => canonical_prefix::<false>(rest),
        Edit::Lowercase => canonical_prefix::<true>(rest),
        Edit::Literal(value) => {
            rest.as_chunks::<32>()
                .0
                .iter()
                .take_while(|block| **block == [value; 32])
                .count()
                * 32
        }
    };
    pos += matching;
    while pos < input.len() && Edit::for_byte(input[pos]) == edit {
        pos += 1;
    }
    pos
}

#[inline]
fn canonical_prefix<const LOWER: bool>(bytes: &[u8]) -> usize
{
    let case = if LOWER { 32 } else { 0 };
    let mut count = 0;
    for block in bytes.as_chunks::<32>().0 {
        // Evaluate every lane so the compiler can vectorize the reduction.
        if !block.iter().fold(true, |valid, &b| {
            valid
                & ((b == b'A' + case)
                    | (b == b'C' + case)
                    | (b == b'G' + case)
                    | (b == b'T' + case))
        }) {
            break;
        }
        count += 32;
    }
    count
}

pub(super) fn pack_2bit_runs(input: &[u8]) -> io::Result<Vec<u8>>
{
    if input.len() > MAX_DECOMPRESS_SIZE - HEADER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "2-bit run frame exceeds codec limit",
        ));
    }
    let mut out = Vec::with_capacity(HEADER + input.len().div_ceil(4));
    out.extend_from_slice(&(input.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    let pack = |quad: [u8; 4]| {
        let [a, b, c, d] = quad.map(|v| PACK2_DNA_TABLE[v as usize] & 3);
        (a << 6) | (b << 4) | (c << 2) | d
    };
    let (quads, tail) = input.as_chunks::<4>();
    out.extend(quads.iter().copied().map(pack));
    if !tail.is_empty() {
        let mut quad = [b'A'; 4];
        quad[..tail.len()].copy_from_slice(tail);
        out.push(pack(quad));
    }
    let mut count = 0u32;
    let mut pos = 0;
    let mut previous_end = 0;
    while pos < input.len() {
        let edit = Edit::for_byte(input[pos]);
        let start = pos;
        pos = run_end(input, start, edit);
        if edit == Edit::None {
            continue;
        }
        encode_varint_u64((start - previous_end) as u64, &mut out);
        let literal = matches!(edit, Edit::Literal(_));
        encode_varint_u64(
            ((pos - start - 1) as u64) * 2 + u64::from(literal),
            &mut out,
        );
        if let Edit::Literal(byte) = edit {
            out.push(byte);
        }
        if out.len() >= HEADER + input.len() {
            // Later frames can contain a different alphabet from the sample.
            out.truncate(4);
            out.extend_from_slice(&RAW.to_le_bytes());
            out.extend_from_slice(input);
            return Ok(out);
        }
        previous_end = pos;
        count += 1;
    }
    out[4..HEADER].copy_from_slice(&count.to_le_bytes());
    Ok(out)
}

fn invalid() -> io::Error
{
    io::Error::new(io::ErrorKind::InvalidData, "invalid 2-bit run frame")
}

// Both the gap and the tagged length fit in five LEB128 bytes.
fn take_number(bytes: &mut &[u8]) -> io::Result<u64>
{
    let mut used = 0;
    let value = decode_varint_u64(&bytes[..bytes.len().min(5)], &mut used)?;
    *bytes = &bytes[used..];
    Ok(value)
}

pub(super) fn unpack_2bit_runs_range(
    input: &[u8],
    expected_len: usize,
    start: usize,
    len: usize,
    output: &mut Vec<u8>,
) -> io::Result<()>
{
    const NAME: &str = "2-bit runs";
    let total = read_transform_decoded_len(input, NAME)?;
    let end = validate_transform_range(total, expected_len, start, len, NAME)?;
    let (head, payload) =
        input.split_first_chunk::<HEADER>().ok_or_else(invalid)?;
    if total > MAX_DECOMPRESS_SIZE - HEADER || payload.len() > total {
        return Err(invalid());
    }
    let count = u32::from_le_bytes(head[4..].try_into().unwrap());
    output.clear();
    if count == RAW {
        if payload.len() != total {
            return Err(invalid());
        }
        output.extend_from_slice(&payload[start..end]);
        return Ok(());
    }
    let (packed, mut edits) = payload
        .split_at_checked(total.div_ceil(4))
        .ok_or_else(invalid)?;
    if count as usize > edits.len() / 2 {
        return Err(invalid());
    }
    unpack_nucleotides_2bit_base_range_into(packed, start, end, output);
    let mut previous_end = 0usize;
    for _ in 0..count {
        let gap =
            usize::try_from(take_number(&mut edits)?).map_err(|_| invalid())?;
        let tag = take_number(&mut edits)?;
        let run_len = usize::try_from(1 + (tag >> 1)).map_err(|_| invalid())?;
        let run_start = previous_end.checked_add(gap).ok_or_else(invalid)?;
        let run_end = run_start
            .checked_add(run_len)
            .filter(|&e| e <= total)
            .ok_or_else(invalid)?;
        let literal = if tag & 1 != 0 {
            let (&byte, rest) = edits.split_first().ok_or_else(invalid)?;
            edits = rest;
            Some(byte)
        } else {
            None
        };
        let lo = start.max(run_start);
        let hi = end.min(run_end);
        if lo < hi {
            let part = &mut output[lo - start..hi - start];
            if let Some(byte) = literal {
                part.fill(byte);
            } else {
                part.make_ascii_lowercase();
            }
        }
        previous_end = run_end;
    }
    if !edits.is_empty() {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests
{
    use super::*;

    #[test]
    fn block_run_ends_match_scalar_at_each_alignment()
    {
        let mut input = Vec::new();
        for len in [1, 7, 8, 9, 31, 32, 39, 40, 41, 64, 129] {
            for pattern in [b"ACGT".as_slice(), b"tgca", b"N", b"u", &[0xff]] {
                input.extend(pattern.iter().copied().cycle().take(len));
            }
        }
        for start in 0..input.len() {
            let edit = Edit::for_byte(input[start]);
            let expected = start
                + input[start..]
                    .iter()
                    .take_while(|&&b| Edit::for_byte(b) == edit)
                    .count();
            assert_eq!(run_end(&input, start, edit), expected);
        }
    }

    #[test]
    fn wire_bytes_and_all_slice_boundaries()
    {
        // Four lowercase bases, then four identical literals. The two
        // edits are adjacent. The last base occupies a partial quad.
        let source = b"ACGTacgtNNNNT";
        let frame = pack_2bit_runs(source).unwrap();
        assert_eq!(
            frame,
            [
                13, 0, 0, 0, 2, 0, 0, 0, 0x1b, 0x1b, 0, 0xc0, 4, 6, 0, 7, b'N'
            ]
        );
        let mut output = vec![255; 100];
        for start in 0..=source.len() {
            for end in start..=source.len() {
                unpack_2bit_runs_range(
                    &frame,
                    source.len(),
                    start,
                    end - start,
                    &mut output,
                )
                .unwrap();
                assert_eq!(output, source[start..end]);
            }
        }
    }

    #[test]
    fn literal_runs_and_raw_frames_preserve_every_byte()
    {
        let mut literals = b"acgt".repeat(80);
        for byte in 0..=255 {
            literals.extend(std::iter::repeat_n(byte, 130));
        }
        let raw: Vec<u8> = (0..=255).collect();
        let empty = Vec::new();
        let mut output = Vec::new();
        for (source, expect_raw) in
            [(&literals, false), (&raw, true), (&empty, false)]
        {
            let frame = pack_2bit_runs(source).unwrap();
            assert_eq!(frame[4..8] == RAW.to_le_bytes(), expect_raw);
            assert!(frame.len() <= source.len() + HEADER);
            for (start, end) in [
                (0, source.len()),
                (source.len() / 3, source.len() / 2),
                (source.len(), source.len()),
            ] {
                unpack_2bit_runs_range(
                    &frame,
                    source.len(),
                    start,
                    end - start,
                    &mut output,
                )
                .unwrap();
                assert_eq!(output, source[start..end]);
            }
        }
    }

    #[test]
    fn partial_reads_validate_edits_outside_the_requested_slice()
    {
        let mut frame = pack_2bit_runs(&[b'N'; 64]).unwrap();
        let mut output = Vec::new();
        let validate = |bytes: &[u8], output: &mut Vec<u8>| {
            unpack_2bit_runs_range(bytes, 64, 0, 1, output)
                .unwrap_err()
                .kind()
        };
        // The literal run now ends beyond the frame.
        frame[HEADER + 16] = 1;
        assert_eq!(validate(&frame, &mut output), io::ErrorKind::InvalidData);
        frame[HEADER + 16] = 0;
        assert_eq!(
            validate(&frame[..frame.len() - 1], &mut output),
            io::ErrorKind::InvalidData
        );
        frame.push(0);
        assert_eq!(validate(&frame, &mut output), io::ErrorKind::InvalidData);
        frame.truncate(HEADER + 16);
        frame.extend([0x80; 6]);
        assert_eq!(validate(&frame, &mut output), io::ErrorKind::InvalidData);
        frame[4..8].copy_from_slice(&RAW.to_le_bytes());
        assert_eq!(validate(&frame, &mut output), io::ErrorKind::InvalidData);
        assert!(unpack_2bit_runs_range(&frame, 62, 0, 1, &mut output).is_err());
        assert!(
            unpack_2bit_runs_range(&frame, 64, 64, 1, &mut output).is_err()
        );
    }
}

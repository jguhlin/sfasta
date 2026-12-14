// Measure the CPU cost of decoding buckets visited by a real query
// manifest. Build from the previous SFHI archive, then verify every
// encoded row.
use std::{
    env,
    fs::{self, File},
    hint::black_box,
    io::{Read, Seek, SeekFrom},
    time::Instant,
};
use xxhash_rust::xxh3::xxh3_64;

type Row = (u16, u32);

fn word(bytes: &[u8]) -> u32
{
    u32::from_le_bytes(bytes.try_into().unwrap())
}
fn long(bytes: &[u8]) -> u64
{
    u64::from_le_bytes(bytes.try_into().unwrap())
}
fn tag(bytes: &[u8]) -> u16
{
    u16::from_le_bytes(bytes.try_into().unwrap())
}

fn varint(mut value: u32, dst: &mut Vec<u8>)
{
    while value >= 128 {
        dst.push(value as u8 | 128);
        value >>= 7;
    }
    dst.push(value as u8);
}

struct Bucket
{
    absolute: Vec<u8>,
    fixed: Vec<u8>,
    variable: Vec<u8>,
    count: usize,
}

impl Bucket
{
    fn new(rows: &[u8], width: usize) -> Self
    {
        let mut fixed = Vec::new();
        let mut variable = Vec::new();
        for row in rows.chunks_exact(6) {
            variable.extend_from_slice(&row[..2]);
        }
        let mut previous = 0;
        for row in rows.chunks_exact(6) {
            let ordinal = word(&row[2..]);
            let gap = ordinal - previous;
            fixed.extend_from_slice(&row[..2]);
            fixed.extend_from_slice(&gap.to_le_bytes()[..width]);
            varint(gap, &mut variable);
            previous = ordinal;
        }
        Self {
            absolute: rows.to_vec(),
            fixed,
            variable,
            count: rows.len() / 6,
        }
    }

    fn decode(&self, mode: &str, width: usize, out: &mut Vec<Row>)
    {
        out.clear();
        let mut ordinal = 0u32;
        match mode {
            "absolute" => {
                out.extend(
                    self.absolute
                        .chunks_exact(6)
                        .map(|r| (tag(&r[..2]), word(&r[2..]))),
                );
            }
            "fixed" => {
                for r in self.fixed.chunks_exact(2 + width) {
                    let gap = match width {
                        1 => u32::from(r[2]),
                        2 => u32::from(tag(&r[2..])),
                        3 => u32::from_le_bytes([r[2], r[3], r[4], 0]),
                        4 => word(&r[2..]),
                        _ => unreachable!(),
                    };
                    ordinal = ordinal.checked_add(gap).unwrap();
                    out.push((tag(&r[..2]), ordinal));
                }
            }
            "variable" => {
                let (tags, deltas) = self.variable.split_at(2 * self.count);
                let mut bytes = deltas.iter().copied();
                for fingerprint in tags.chunks_exact(2) {
                    let mut gap = 0;
                    let mut shift = 0;
                    loop {
                        let b = bytes.next().unwrap();
                        gap |= u32::from(b & 127) << shift;
                        if b < 128 {
                            break;
                        }
                        shift += 7;
                    }
                    ordinal = ordinal.checked_add(gap).unwrap();
                    out.push((tag(fingerprint), ordinal));
                }
                assert!(bytes.next().is_none());
            }
            _ => unreachable!(),
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>>
{
    let args: Vec<_> = env::args().collect();
    let dataset = &args[1];
    let mut file = File::open(&args[2])?;
    let mut offset = [0; 8];
    file.seek(SeekFrom::End(-24))?;
    file.read_exact(&mut offset)?;
    file.seek(SeekFrom::Start(long(&offset)))?;
    let mut header = [0; 16];
    file.read_exact(&mut header)?;
    assert_eq!(&header[..4], b"SFHI");
    let count = word(&header[4..8]) as usize;
    let mut directory = vec![0; count * 8];
    let mut payload = vec![0; long(&header[8..]) as usize * 6];
    file.read_exact(&mut directory)?;
    file.read_exact(&mut payload)?;
    let mut spans = Vec::new();
    let mut max_gap = 0u32;
    for r in directory.chunks_exact(8) {
        let first = word(&r[..4]) as usize;
        let end = first + word(&r[4..]) as usize;
        let span = &payload[first * 6..end * 6];
        let mut previous = 0;
        for r in span.chunks_exact(6) {
            let ordinal = word(&r[2..]);
            max_gap = max_gap.max(ordinal - previous);
            previous = ordinal;
        }
        spans.push(span);
    }
    let width = ((32 - max_gap.leading_zeros()).div_ceil(8) as usize).max(1);
    let buckets: Vec<_> = spans.iter().map(|r| Bucket::new(r, width)).collect();
    let mut rows = Vec::new();
    for b in &buckets {
        let mut expected = Vec::new();
        b.decode("absolute", width, &mut expected);
        for mode in ["fixed", "variable"] {
            b.decode(mode, width, &mut rows);
            assert_eq!(expected, rows);
        }
    }
    let manifest = fs::read_to_string(&args[3])?;
    let mut selected: Vec<_> = manifest
        .lines()
        .map(|line| {
            (xxh3_64(line.split('\t').nth(1).unwrap().as_bytes())
                % count as u64) as usize
        })
        .collect();
    selected.sort_unstable();
    selected.dedup();
    let all: Vec<_> = (0..count).collect();
    for (shape, list) in [("mixed", &selected), ("all", &all)] {
        let n: usize = list.iter().map(|&i| buckets[i].count).sum();
        let repeats = 1_000_000_usize.div_ceil(n.max(1));
        let mut modes = ["absolute", "fixed", "variable"];
        for round in 0..10 {
            modes.rotate_left(1);
            for mode in modes {
                let start = Instant::now();
                for _ in 0..repeats {
                    for &i in list {
                        buckets[i].decode(mode, width, &mut rows);
                        black_box(rows.as_slice());
                    }
                }
                let ms =
                    start.elapsed().as_secs_f64() * 1000.0 / repeats as f64;
                println!(
                    "{dataset},{shape},{mode},{round},{},{n},{ms:.6}",
                    list.len()
                );
            }
        }
    }
    Ok(())
}

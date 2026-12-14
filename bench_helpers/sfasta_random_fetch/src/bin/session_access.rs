use std::{fs, hint::black_box, path::Path, time::Instant};

use libsfasta::prelude::{
    OrdinalSequenceSliceRequest, SequenceSliceRequest, SfastaReadSession,
};

enum Operation
{
    Ids(Vec<String>),
    IdSlices(Vec<(String, u32, u32)>),
    OrdinalSlices(Vec<OrdinalSequenceSliceRequest>),
}

fn main()
{
    if let Err(error) = real_main() {
        eprintln!("session_access: {error}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<(), String>
{
    let mut args = std::env::args().skip(1);
    let file = args.next().ok_or_else(|| usage().to_string())?;
    let backend = args.next().ok_or_else(|| usage().to_string())?;
    let operation_name = args.next().ok_or_else(|| usage().to_string())?;
    let manifest = args.next().ok_or_else(|| usage().to_string())?;
    let threads = parse_arg::<usize>(args.next(), "threads")?;
    let passes = parse_arg::<usize>(args.next(), "passes")?;
    if threads == 0 || passes == 0 || args.next().is_some() {
        return Err(usage().to_string());
    }

    let operation = load_operation(Path::new(&manifest), &operation_name)?;
    let open_start = Instant::now();
    let mut session = match backend.as_str() {
        "pread" => SfastaReadSession::open_pread(&file)?,
        "mmap" => SfastaReadSession::open_mmap(&file)?,
        "mmap-random" => SfastaReadSession::open_mmap_random(&file)?,
        _ => return Err(format!("unknown backend {backend:?}")),
    };
    let open_ms = open_start.elapsed().as_secs_f64() * 1_000.0;

    for pass in 1..=passes {
        let start = Instant::now();
        let results = match &operation {
            Operation::Ids(ids) => {
                session.get_sequence_bytes_by_ids_parallel(ids, threads)?
            }
            Operation::IdSlices(requests) => {
                let borrowed = requests
                    .iter()
                    .map(|(id, start, end)| SequenceSliceRequest {
                        id,
                        start: *start,
                        end: *end,
                    })
                    .collect::<Vec<_>>();
                session
                    .get_sequence_slices_by_ids_parallel(&borrowed, threads)?
            }
            Operation::OrdinalSlices(requests) => session
                .get_sequence_slices_by_ordinals_parallel(requests, threads)?,
        };
        let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
        let (found, bytes, digest) = summarize(&results);
        black_box(&results);
        println!(
            "backend={backend} op={operation_name} pass={pass} open_ms={open_ms:.3} query_ms={elapsed_ms:.3} found={found} bytes={bytes} digest={digest:016x}"
        );
    }
    Ok(())
}

fn parse_arg<T>(value: Option<String>, label: &str) -> Result<T, String>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    value
        .ok_or_else(|| usage().to_string())?
        .parse::<T>()
        .map_err(|error| format!("invalid {label}: {error}"))
}

fn load_operation(path: &Path, operation: &str) -> Result<Operation, String>
{
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("unable to read {}: {error}", path.display()))?;
    match operation {
        "ids" => Ok(Operation::Ids(
            contents
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .map(str::to_string)
                .collect(),
        )),
        "id-slices" => {
            let mut requests = Vec::new();
            for (line_number, line) in contents.lines().enumerate() {
                let fields = line.split_whitespace().collect::<Vec<_>>();
                if fields.is_empty() || fields[0].starts_with('#') {
                    continue;
                }
                if fields.len() != 3 {
                    return Err(format!(
                        "{}:{}: expected ID, start, end",
                        path.display(),
                        line_number + 1
                    ));
                }
                requests.push((
                    fields[0].to_string(),
                    parse_u32(path, line_number, fields[1])?,
                    parse_u32(path, line_number, fields[2])?,
                ));
            }
            Ok(Operation::IdSlices(requests))
        }
        "ordinal-slices" => {
            let mut requests = Vec::new();
            for (line_number, line) in contents.lines().enumerate() {
                let fields = line.split_whitespace().collect::<Vec<_>>();
                if fields.is_empty() || fields[0].starts_with('#') {
                    continue;
                }
                if fields.len() != 2 && fields.len() != 3 {
                    return Err(format!(
                        "{}:{}: expected ordinal, start, and optional end",
                        path.display(),
                        line_number + 1
                    ));
                }
                let start = parse_u32(path, line_number, fields[1])?;
                let end = if let Some(end) = fields.get(2) {
                    parse_u32(path, line_number, end)?
                } else {
                    start.checked_add(1_000).ok_or_else(|| {
                        format!(
                            "{}:{}: start plus 1,000 exceeds u32",
                            path.display(),
                            line_number + 1
                        )
                    })?
                };
                requests.push(OrdinalSequenceSliceRequest {
                    ordinal: parse_u32(path, line_number, fields[0])?,
                    start,
                    end,
                });
            }
            Ok(Operation::OrdinalSlices(requests))
        }
        _ => Err(format!("unknown operation {operation:?}")),
    }
}

fn parse_u32(path: &Path, line_number: usize, value: &str)
    -> Result<u32, String>
{
    value.parse::<u32>().map_err(|error| {
        format!(
            "{}:{}: invalid integer {value:?}: {error}",
            path.display(),
            line_number + 1
        )
    })
}

fn summarize(results: &[Option<Vec<u8>>]) -> (usize, usize, u64)
{
    let mut found = 0usize;
    let mut bytes = 0usize;
    let mut digest = 0xcbf2_9ce4_8422_2325u64;
    for (index, result) in results.iter().enumerate() {
        for byte in (index as u64).to_le_bytes() {
            digest = (digest ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        }
        if let Some(sequence) = result {
            found += 1;
            bytes += sequence.len();
            for &byte in sequence {
                digest =
                    (digest ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
    }
    (found, bytes, digest)
}

fn usage() -> &'static str
{
    "usage: session_access <file.sfasta> <pread|mmap|mmap-random> \
     <ids|id-slices|ordinal-slices> <manifest> <threads> <passes>"
}

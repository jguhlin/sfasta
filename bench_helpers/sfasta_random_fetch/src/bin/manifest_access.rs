use std::{
    fs,
    hint::black_box,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use libsfasta::{
    io::MmapReader,
    prelude::{SequenceSliceRequest, Sfasta, SfastaParser},
};

const WINDOW_LEN: u32 = 1000;
const PADDING: u8 = b'N';

#[derive(Clone, Copy)]
enum Backend
{
    Buffered,
    Mmap,
    Pread,
}

impl Backend
{
    fn parse(value: &str) -> Result<Self, String>
    {
        match value {
            "buffered" => Ok(Self::Buffered),
            "mmap" => Ok(Self::Mmap),
            "pread" => Ok(Self::Pread),
            _ => Err(format!("unknown backend {value:?}")),
        }
    }

    fn name(self) -> &'static str
    {
        match self {
            Self::Buffered => "buffered",
            Self::Mmap => "mmap",
            Self::Pread => "pread",
        }
    }
}

#[derive(Clone, Copy)]
enum Operation
{
    Lookup,
    IdSlices,
    Fixed,
    FixedPhysical,
}

impl Operation
{
    fn parse(value: &str) -> Result<Self, String>
    {
        match value {
            "lookup" => Ok(Self::Lookup),
            "id-slices" => Ok(Self::IdSlices),
            "fixed" => Ok(Self::Fixed),
            "fixed-physical" => Ok(Self::FixedPhysical),
            _ => Err(format!("unknown operation {value:?}")),
        }
    }

    fn name(self) -> &'static str
    {
        match self {
            Self::Lookup => "lookup",
            Self::IdSlices => "id-slices",
            Self::Fixed => "fixed",
            Self::FixedPhysical => "fixed-physical",
        }
    }
}

struct OwnedIdSlice
{
    id: String,
    start: u32,
    end: u32,
}

enum Manifest
{
    Ids(Vec<String>),
    IdSlices(Vec<OwnedIdSlice>),
    Fixed(Vec<(u32, u32)>),
}

enum PreparedManifest<'a>
{
    Ids(Vec<&'a str>),
    IdSlices(Vec<SequenceSliceRequest<'a>>),
    Fixed(&'a [(u32, u32)]),
}

impl Manifest
{
    fn len(&self) -> usize
    {
        match self {
            Self::Ids(values) => values.len(),
            Self::IdSlices(values) => values.len(),
            Self::Fixed(values) => values.len(),
        }
    }
}

struct QuerySummary
{
    found: usize,
    output_bytes: usize,
    digest: u64,
}

fn main()
{
    if let Err(error) = real_main() {
        eprintln!("manifest_access: {error}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<(), String>
{
    let mut args = std::env::args().skip(1);
    let sfasta_path =
        PathBuf::from(args.next().ok_or_else(|| usage().to_string())?);
    let backend =
        Backend::parse(&args.next().ok_or_else(|| usage().to_string())?)?;
    let operation =
        Operation::parse(&args.next().ok_or_else(|| usage().to_string())?)?;
    let manifest_path =
        PathBuf::from(args.next().ok_or_else(|| usage().to_string())?);
    let passes = args
        .next()
        .map(|value| value.parse::<usize>().map_err(|error| error.to_string()))
        .transpose()?
        .unwrap_or(1);
    if passes == 0 || args.next().is_some() {
        return Err(usage().to_string());
    }

    // Manifest parsing and validation are deliberately outside all
    // timings.
    let manifest = load_manifest(&manifest_path, operation)?;
    if manifest.len() == 0 {
        return Err(format!("{} is empty", manifest_path.display()));
    }
    let prepared = prepare_manifest(&manifest, operation)?;

    let open_start = Instant::now();
    let mut reader = open_reader(&sfasta_path, backend)?;
    let open_elapsed = open_start.elapsed();

    println!(
        "backend\top\trequests\tpass\topen_ms\tquery_ms\tfound\toutput_bytes\tdigest"
    );
    for pass in 1..=passes {
        let query_start = Instant::now();
        let pending = run_query(&mut reader, operation, &prepared)?;
        let query_elapsed = query_start.elapsed();
        let summary = summarize(pending);
        black_box(summary.digest);
        println!(
            "{}\t{}\t{}\t{}\t{:.3}\t{:.3}\t{}\t{}\t{:016x}",
            backend.name(),
            operation.name(),
            manifest.len(),
            pass,
            millis(open_elapsed),
            millis(query_elapsed),
            summary.found,
            summary.output_bytes,
            summary.digest,
        );
    }
    Ok(())
}

fn usage() -> &'static str
{
    "usage: manifest_access <file.sfasta> <buffered|mmap|pread> \
     <lookup|id-slices|fixed|fixed-physical> <manifest> [passes]"
}

fn open_reader(path: &Path, backend: Backend)
    -> Result<Sfasta<'static>, String>
{
    match backend {
        Backend::Buffered => SfastaParser::open(path),
        Backend::Pread => SfastaParser::open_pread(path),
        Backend::Mmap => {
            // Use the strict constructor so a failed map is visible instead
            // of SfastaParser::open_mmap silently falling back to pread. The
            // manifest workloads are random, so disable read-ahead on Unix.
            let mmap = MmapReader::open_random(path).map_err(|error| {
                format!("unable to mmap {}: {error}", path.display())
            })?;
            SfastaParser::open_from_buffer(mmap)
        }
    }
}

fn load_manifest(path: &Path, operation: Operation)
    -> Result<Manifest, String>
{
    let text = fs::read_to_string(path).map_err(|error| {
        format!("unable to read {}: {error}", path.display())
    })?;
    match operation {
        Operation::Lookup => {
            let mut ids = Vec::new();
            for (index, line) in text.lines().enumerate() {
                let id = line.trim();
                if id.is_empty() || id.split_whitespace().count() != 1 {
                    return Err(line_error(path, index, "expected one ID"));
                }
                ids.push(id.to_string());
            }
            Ok(Manifest::Ids(ids))
        }
        Operation::IdSlices => {
            let mut requests = Vec::new();
            for (index, line) in text.lines().enumerate() {
                let fields = line.split_whitespace().collect::<Vec<_>>();
                if fields.len() != 3 {
                    return Err(line_error(
                        path,
                        index,
                        "expected ID, start, and end",
                    ));
                }
                let start = parse_u32(path, index, fields[1], "start")?;
                let end = parse_u32(path, index, fields[2], "end")?;
                if end.checked_sub(start) != Some(WINDOW_LEN) {
                    return Err(line_error(
                        path,
                        index,
                        "ID slice must be exactly 1000 bases",
                    ));
                }
                requests.push(OwnedIdSlice {
                    id: fields[0].to_string(),
                    start,
                    end,
                });
            }
            Ok(Manifest::IdSlices(requests))
        }
        Operation::Fixed | Operation::FixedPhysical => {
            let mut requests = Vec::new();
            for (index, line) in text.lines().enumerate() {
                let fields = line.split_whitespace().collect::<Vec<_>>();
                if fields.len() != 2 {
                    return Err(line_error(
                        path,
                        index,
                        "expected ordinal and start",
                    ));
                }
                requests.push((
                    parse_u32(path, index, fields[0], "ordinal")?,
                    parse_u32(path, index, fields[1], "start")?,
                ));
            }
            Ok(Manifest::Fixed(requests))
        }
    }
}

fn parse_u32(
    path: &Path,
    index: usize,
    value: &str,
    field: &str,
) -> Result<u32, String>
{
    value.parse::<u32>().map_err(|error| {
        line_error(path, index, &format!("invalid {field}: {error}"))
    })
}

fn line_error(path: &Path, index: usize, message: &str) -> String
{
    format!("{}:{}: {message}", path.display(), index + 1)
}

fn prepare_manifest<'a>(
    manifest: &'a Manifest,
    operation: Operation,
) -> Result<PreparedManifest<'a>, String>
{
    match (operation, manifest) {
        (Operation::Lookup, Manifest::Ids(ids)) => Ok(PreparedManifest::Ids(
            ids.iter().map(String::as_str).collect(),
        )),
        (Operation::IdSlices, Manifest::IdSlices(requests)) => {
            Ok(PreparedManifest::IdSlices(
                requests
                    .iter()
                    .map(|request| SequenceSliceRequest {
                        id: &request.id,
                        start: request.start,
                        end: request.end,
                    })
                    .collect(),
            ))
        }
        (
            Operation::Fixed | Operation::FixedPhysical,
            Manifest::Fixed(requests),
        ) => Ok(PreparedManifest::Fixed(requests)),
        _ => Err("operation and manifest type mismatch".to_string()),
    }
}

enum PendingSummary
{
    Ordinals(Vec<Option<u32>>),
    Slices(Vec<Option<Vec<u8>>>),
    Fixed
    {
        bytes: Vec<u8>,
        valid: Vec<bool>,
        physical_to_input: Option<Vec<usize>>,
    },
}

fn run_query(
    reader: &mut Sfasta<'_>,
    operation: Operation,
    manifest: &PreparedManifest<'_>,
) -> Result<PendingSummary, String>
{
    match (operation, manifest) {
        (Operation::Lookup, PreparedManifest::Ids(ids)) => reader
            .lookup_ordinals(ids)
            .map(PendingSummary::Ordinals)
            .map_err(str::to_string),
        (Operation::IdSlices, PreparedManifest::IdSlices(requests)) => reader
            .get_sequence_slices_by_ids(requests)
            .map(PendingSummary::Slices)
            .map_err(str::to_string),
        (Operation::Fixed, PreparedManifest::Fixed(requests)) => reader
            .get_fixed_sequence_windows_by_ordinals(
                requests, WINDOW_LEN, PADDING,
            )
            .map(|batch| PendingSummary::Fixed {
                bytes: batch.bytes,
                valid: batch.valid,
                physical_to_input: None,
            })
            .map_err(str::to_string),
        (Operation::FixedPhysical, PreparedManifest::Fixed(requests)) => reader
            .get_fixed_sequence_windows_by_ordinals_physical(
                requests, WINDOW_LEN, PADDING,
            )
            .map(|batch| PendingSummary::Fixed {
                bytes: batch.bytes,
                valid: batch.valid,
                physical_to_input: Some(batch.physical_to_input),
            })
            .map_err(str::to_string),
        _ => Err("operation and manifest type mismatch".to_string()),
    }
}

fn summarize(pending: PendingSummary) -> QuerySummary
{
    let mut digest = 0xcbf29ce484222325u64;
    match pending {
        PendingSummary::Ordinals(values) => {
            let mut found = 0usize;
            for value in values {
                match value {
                    Some(ordinal) => {
                        found += 1;
                        digest = digest_bytes(digest, &ordinal.to_le_bytes());
                    }
                    None => digest = digest_bytes(digest, &[0xff; 4]),
                }
            }
            QuerySummary {
                found,
                output_bytes: found * std::mem::size_of::<u32>(),
                digest,
            }
        }
        PendingSummary::Slices(values) => {
            let mut found = 0usize;
            let mut output_bytes = 0usize;
            for value in values {
                match value {
                    Some(bytes) => {
                        found += 1;
                        output_bytes += bytes.len();
                        digest = digest_bytes(digest, &bytes);
                    }
                    None => digest = digest_bytes(digest, &[0xff]),
                }
            }
            QuerySummary {
                found,
                output_bytes,
                digest,
            }
        }
        PendingSummary::Fixed {
            bytes,
            valid,
            physical_to_input,
        } => {
            let found = valid.iter().filter(|&&value| value).count();
            digest = digest_bytes(digest, &bytes);
            for value in valid {
                digest = digest_bytes(digest, &[u8::from(value)]);
            }
            if let Some(mapping) = physical_to_input {
                for value in mapping {
                    digest = digest_bytes(digest, &value.to_le_bytes());
                }
            }
            QuerySummary {
                found,
                output_bytes: bytes.len(),
                digest,
            }
        }
    }
}

fn digest_bytes(mut digest: u64, bytes: &[u8]) -> u64
{
    for &byte in bytes {
        digest ^= byte as u64;
        digest = digest.wrapping_mul(0x100000001b3);
    }
    digest
}

fn millis(duration: Duration) -> f64
{
    duration.as_secs_f64() * 1000.0
}

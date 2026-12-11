use std::{
    fs::{self, File},
    hint::black_box,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Instant,
};

use libsfasta::{
    io::MmapReader,
    prelude::{
        FixedWindowBatch, OrdinalSequenceSliceRequest,
        PhysicalFixedWindowBatch, Sfasta, SfastaParser,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IoBackend
{
    Buffered,
    Mmap,
    Pread,
}

struct RunOptions
{
    repeats: usize,
    backend: IoBackend,
    requests_path: Option<PathBuf>,
}

impl IoBackend
{
    fn parse(value: &str) -> Result<Self, String>
    {
        match value {
            "buffered" => Ok(Self::Buffered),
            "mmap" => Ok(Self::Mmap),
            "pread" => Ok(Self::Pread),
            _ => Err(format!(
                "unknown I/O backend {value:?}; expected buffered, mmap, or pread"
            )),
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

fn open_sfasta<'sfa>(
    path: &Path,
    backend: IoBackend,
) -> Result<Sfasta<'sfa>, String>
{
    match backend {
        IoBackend::Buffered => SfastaParser::open(path),
        IoBackend::Mmap => {
            // Keep benchmark labels honest: use a strict mapping rather than
            // the public convenience API's transparent pread fallback. These
            // workloads are random, so opt out of kernel read-ahead on Unix.
            let reader = MmapReader::open_random(path).map_err(|error| {
                format!("unable to mmap {}: {error}", path.display())
            })?;
            SfastaParser::open_from_buffer(reader)
        }
        IoBackend::Pread => SfastaParser::open_pread(path),
    }
}

fn main()
{
    if let Err(err) = real_main() {
        eprintln!("ml_windows: {err}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<(), String> {
    let benchmark = Benchmark::parse()?;
    let mode = BenchmarkMode::parse(&benchmark.name)?;
    let backend = benchmark.options.backend;
    let repeats = benchmark.options.repeats;
    match mode {
        BenchmarkMode::Open => {
            benchmark.require_generated_requests("open")?;
            open_benchmark(&benchmark.path, &benchmark.name, repeats, backend)
        }
        BenchmarkMode::Sample(order) => {
            benchmark.require_generated_requests("sample")?;
            sample_benchmark(&benchmark, order)
        }
        BenchmarkMode::Lookup(kind, order) => {
            let batches = benchmark.prepare_batches(order, 1)?;
            run_lookup_batches(&benchmark, kind, &batches, false, true)
        }
        BenchmarkMode::Stream { kind, order, cold } => {
            stream_benchmark(&benchmark, kind, order, cold)
        }
    }
}

struct Benchmark {
    path: PathBuf,
    count: usize,
    window_len: u32,
    seed: u64,
    threads: usize,
    name: String,
    options: RunOptions,
}

impl Benchmark {
    fn parse() -> Result<Self, String> {
        let mut args = std::env::args().skip(1);
        let benchmark = Self {
            path: PathBuf::from(
                args.next().ok_or_else(|| usage().to_string())?,
            ),
            count: parse_arg(args.next(), "count")?,
            window_len: parse_arg(args.next(), "window length")?,
            seed: parse_arg(args.next(), "seed")?,
            threads: parse_arg(args.next(), "threads")?,
            name: args.next().ok_or_else(|| usage().to_string())?,
            options: parse_optional_args(args)?,
        };
        if benchmark.count == 0
            || benchmark.window_len == 0
            || benchmark.options.repeats == 0
        {
            return Err(usage().to_string());
        }
        Ok(benchmark)
    }

    fn require_generated_requests(
        &self,
        operation: &str,
    ) -> Result<(), String> {
        if self.options.requests_path.is_some() {
            return Err(format!(
                "{operation} mode cannot be combined with --requests"
            ));
        }
        Ok(())
    }

    fn prepare_batches(
        &self,
        order: RequestOrder,
        count: usize,
    ) -> Result<Vec<RequestBatch>, String> {
        if let Some(path) = &self.options.requests_path {
            let requests = load_requests(path, self.count, self.window_len)?;
            let batch = RequestBatch::prepare(requests, order);
            return Ok(vec![batch; count]);
        }

        let mut sampler = open_sfasta(&self.path, self.options.backend)?;
        (0..count)
            .map(|iteration| {
                let seed = self
                    .seed
                    .wrapping_add((iteration as u64).wrapping_mul(0x9e37_79b9));
                let requests = sampler
                    .sample_windows_by_length(
                        self.count,
                        self.window_len,
                        self.window_len,
                        seed,
                    )
                    .map_err(str::to_string)?;
                require_request_count(&requests, self.count)?;
                Ok(RequestBatch::prepare(requests, order))
            })
            .collect()
    }
}

#[derive(Clone, Copy)]
enum RequestOrder {
    Sorted,
    Shuffled,
}

impl RequestOrder {
    fn apply(self, requests: &mut [OrdinalSequenceSliceRequest]) {
        if let Self::Sorted = self {
            requests.sort_unstable_by_key(|request| {
                (request.ordinal, request.start, request.end)
            });
        }
    }
}

enum BenchmarkMode {
    Open,
    Sample(RequestOrder),
    Lookup(LookupKind, RequestOrder),
    Stream {
        kind: LookupKind,
        order: RequestOrder,
        cold: bool,
    },
}

impl BenchmarkMode {
    fn parse(name: &str) -> Result<Self, String> {
        let (operation, order) = match name.rsplit_once('-') {
            Some((operation, "sorted")) => (operation, RequestOrder::Sorted),
            Some((operation, "shuffled")) => {
                (operation, RequestOrder::Shuffled)
            }
            _ => return Err(format!("unknown mode {name}\n{}", usage())),
        };
        if operation == "open" || operation.starts_with("open-") {
            return Ok(Self::Open);
        }
        if operation == "sample" || operation.starts_with("sample-") {
            return Ok(Self::Sample(order));
        }
        if let Some(operation) = operation.strip_prefix("cold-stream-") {
            return Self::stream(operation, order, true);
        }
        if let Some(operation) = operation.strip_prefix("stream-") {
            return Self::stream(operation, order, false);
        }

        let kind = match operation {
            "scalar" => LookupKind::Scalar,
            "batch" => LookupKind::Open(WindowFormat::Batch),
            "warm-batch" => LookupKind::Keep(WindowFormat::Batch, None),
            "parallel" => LookupKind::Parallel,
            "packed" => LookupKind::Open(WindowFormat::Packed),
            "warm-packed" => LookupKind::Keep(WindowFormat::Packed, None),
            "physical" => LookupKind::Open(WindowFormat::Physical),
            "warm-physical" => LookupKind::Keep(WindowFormat::Physical, None),
            label if label.starts_with("warm-packed-") => {
                LookupKind::Keep(WindowFormat::Packed, None)
            }
            label if label.starts_with("warm-physical-") => {
                LookupKind::Keep(WindowFormat::Physical, None)
            }
            label if label.starts_with("packed-") => {
                LookupKind::Open(WindowFormat::Packed)
            }
            label if label.starts_with("physical-") => {
                LookupKind::Open(WindowFormat::Physical)
            }
            _ => return Err(format!("unknown mode {name}\n{}", usage())),
        };
        Ok(Self::Lookup(kind, order))
    }

    fn stream(
        operation: &str,
        order: RequestOrder,
        cold: bool,
    ) -> Result<Self, String> {
        let kind = match operation {
            "packed" => LookupKind::Open(WindowFormat::Packed),
            "persistent-packed" => LookupKind::Keep(WindowFormat::Packed, None),
            "persistent-packed-cache0" => {
                LookupKind::Keep(WindowFormat::Packed, Some(0))
            }
            "persistent-packed-cache64" => {
                LookupKind::Keep(WindowFormat::Packed, Some(64 << 20))
            }
            "persistent-packed-cache256" => {
                LookupKind::Keep(WindowFormat::Packed, Some(256 << 20))
            }
            "physical" => LookupKind::Open(WindowFormat::Physical),
            "persistent-physical" => {
                LookupKind::Keep(WindowFormat::Physical, None)
            }
            "parallel" => LookupKind::Parallel,
            "pool" => LookupKind::Pool,
            _ => return Err(format!("unknown stream operation {operation}")),
        };
        Ok(Self::Stream { kind, order, cold })
    }
}

#[derive(Clone, Copy)]
enum WindowFormat {
    Batch,
    Packed,
    Physical,
}

enum LookupKind {
    Scalar,
    Open(WindowFormat),
    Keep(WindowFormat, Option<usize>),
    Parallel,
    Pool,
}

enum LookupRunner {
    Scalar,
    Open(WindowFormat),
    Keep(WindowFormat, Box<Sfasta<'static>>),
    Parallel,
    Pool(PersistentPool),
}

impl LookupRunner {
    fn new(benchmark: &Benchmark, kind: LookupKind) -> Result<Self, String> {
        let path = &benchmark.path;
        let backend = benchmark.options.backend;
        match kind {
            LookupKind::Scalar => Ok(Self::Scalar),
            LookupKind::Open(format) => Ok(Self::Open(format)),
            LookupKind::Keep(format, cache) => {
                let mut reader = open_sfasta(path, backend)?;
                if let Some(bytes) = cache {
                    reader.set_decoded_lane_cache_max_bytes(bytes);
                }
                Ok(Self::Keep(format, Box::new(reader)))
            }
            LookupKind::Parallel => {
                require_buffered_parallel_backend(backend, &benchmark.name)?;
                Ok(Self::Parallel)
            }
            LookupKind::Pool => Ok(Self::Pool(PersistentPool::new(
                path,
                benchmark.threads,
                backend,
            )?)),
        }
    }

    fn measure(
        &mut self,
        benchmark: &Benchmark,
        batch: &RequestBatch,
    ) -> Result<((u64, usize), std::time::Duration), String> {
        let start = Instant::now();
        let result = match self {
            Self::Scalar => WindowResults::Batch(scalar_windows(
                &benchmark.path,
                &batch.slices,
                benchmark.options.backend,
            )?),
            Self::Open(format) => {
                let mut reader =
                    open_sfasta(&benchmark.path, benchmark.options.backend)?;
                let result =
                    format.read(&mut reader, batch, benchmark.window_len)?;
                if matches!(format, WindowFormat::Batch) {
                    drop(reader);
                    result
                } else {
                    // Packed and physical modes historically stop the timer
                    // with the one-shot reader still alive.
                    let elapsed = start.elapsed();
                    return Ok((result.digest(&batch.slices), elapsed));
                }
            }
            Self::Keep(format, reader) => {
                format.read(reader, batch, benchmark.window_len)?
            }
            Self::Parallel => WindowResults::Batch(
                SfastaParser::get_sequence_slices_by_ordinals_parallel(
                    &benchmark.path,
                    &batch.slices,
                    benchmark.threads,
                )?,
            ),
            Self::Pool(pool) => WindowResults::Batch(pool.run(&batch.slices)?),
        };
        let elapsed = start.elapsed();
        Ok((result.digest(&batch.slices), elapsed))
    }
}

impl WindowFormat {
    fn read(
        self,
        reader: &mut Sfasta<'_>,
        batch: &RequestBatch,
        window_len: u32,
    ) -> Result<WindowResults, String> {
        Ok(match self {
            Self::Batch => WindowResults::Batch(
                reader.get_sequence_slices_by_ordinals(&batch.slices)?,
            ),
            Self::Packed => WindowResults::Packed(
                reader.get_fixed_sequence_windows_by_ordinals(
                    &batch.fixed,
                    window_len,
                    b'N',
                )?,
            ),
            Self::Physical => WindowResults::Physical(
                reader.get_fixed_sequence_windows_by_ordinals_physical(
                    &batch.fixed,
                    window_len,
                    b'N',
                )?,
            ),
        })
    }
}

enum WindowResults {
    Batch(Vec<Option<Vec<u8>>>),
    Packed(FixedWindowBatch),
    Physical(PhysicalFixedWindowBatch),
}

impl WindowResults {
    fn digest(self, requests: &[OrdinalSequenceSliceRequest]) -> (u64, usize) {
        let result = match &self {
            Self::Batch(results) => digest_results(requests, results),
            Self::Packed(results) => digest_fixed_results(requests, results),
            Self::Physical(results) => {
                digest_physical_fixed_results(requests, results)
            }
        };
        black_box(&self);
        result
    }
}

#[derive(Clone)]
struct RequestBatch {
    slices: Vec<OrdinalSequenceSliceRequest>,
    fixed: Vec<(u32, u32)>,
}

impl RequestBatch {
    fn prepare(
        mut slices: Vec<OrdinalSequenceSliceRequest>,
        order: RequestOrder,
    ) -> Self {
        order.apply(&mut slices);
        let fixed = slices
            .iter()
            .map(|request| (request.ordinal, request.start))
            .collect();
        Self { slices, fixed }
    }
}

fn stream_benchmark(
    benchmark: &Benchmark,
    kind: LookupKind,
    order: RequestOrder,
    cold: bool,
) -> Result<(), String> {
    let batches =
        benchmark.prepare_batches(order, benchmark.options.repeats)?;
    run_lookup_batches(
        benchmark,
        kind,
        &batches,
        cold,
        benchmark.options.requests_path.is_some(),
    )
}

fn run_lookup_batches(
    benchmark: &Benchmark,
    kind: LookupKind,
    batches: &[RequestBatch],
    cold: bool,
    fixed_requests: bool,
) -> Result<(), String> {
    let mut runner = LookupRunner::new(benchmark, kind)?;
    let mut reference = None;
    for (iteration, batch) in batches
        .iter()
        .cycle()
        .take(benchmark.options.repeats)
        .enumerate()
    {
        if cold {
            evict_file_pages(&benchmark.path)?;
        }
        let (result, elapsed) = runner.measure(benchmark, batch)?;
        if fixed_requests && *reference.get_or_insert(result) != result {
            return Err("non-deterministic result across repeats".into());
        }
        print_lookup_result(
            iteration,
            &benchmark.name,
            batch.slices.len(),
            result,
            elapsed,
            benchmark.options.backend,
        );
    }
    Ok(())
}

fn print_lookup_result(
    iteration: usize,
    mode: &str,
    count: usize,
    (digest, bytes): (u64, usize),
    elapsed: std::time::Duration,
    backend: IoBackend,
) {
    println!(
        "iteration={iteration} mode={mode} backend={} count={count} bytes={bytes} digest={digest:016x} elapsed_ms={:.3}",
        backend.name(),
        elapsed.as_secs_f64() * 1_000.0
    );
}

fn open_benchmark(
    path: &Path,
    mode: &str,
    repeats: usize,
    backend: IoBackend,
) -> Result<(), String> {
    let mut reference = None;
    for iteration in 0..repeats {
        let start = Instant::now();
        let mut reader = open_sfasta(path, backend)?;
        let entries = reader.sequence_count();
        let groups = reader
            .record_groups
            .as_ref()
            .map(|store| store.group_count())
            .unwrap_or(0);
        let elapsed = start.elapsed();
        let digest = digest_open(reader.version, entries, groups);
        if let Some(expected) = reference {
            if expected != digest {
                return Err(
                    "non-deterministic open result across repeats".into()
                );
            }
        } else {
            reference = Some(digest);
        }
        black_box(&reader);
        println!(
            "iteration={iteration} mode={mode} backend={} entries={entries} groups={groups} bytes=0 digest={digest:016x} elapsed_ms={:.3}",
            backend.name(),
            elapsed.as_secs_f64() * 1_000.0
        );
    }
    Ok(())
}

fn sample_benchmark(
    benchmark: &Benchmark,
    order: RequestOrder,
) -> Result<(), String> {
    let backend = benchmark.options.backend;
    // Open is intentionally outside the timer: this mode isolates
    // `sample_windows_by_length`, including its variable-length metadata
    // scan.
    let mut reader = open_sfasta(&benchmark.path, backend)?;
    for iteration in 0..benchmark.options.repeats {
        let iteration_seed = benchmark
            .seed
            .wrapping_add((iteration as u64).wrapping_mul(0x9e37_79b9));
        let start = Instant::now();
        let mut requests = reader
            .sample_windows_by_length(
                benchmark.count,
                benchmark.window_len,
                benchmark.window_len,
                iteration_seed,
            )
            .map_err(str::to_string)?;
        let elapsed = start.elapsed();
        require_request_count(&requests, benchmark.count)?;
        order.apply(&mut requests);
        let digest = digest_requests(&requests);
        black_box(&requests);
        print_lookup_result(
            iteration,
            &benchmark.name,
            requests.len(),
            (digest, 0),
            elapsed,
            backend,
        );
    }
    Ok(())
}

fn load_requests(
    path: &Path,
    count: usize,
    window_len: u32,
) -> Result<Vec<OrdinalSequenceSliceRequest>, String>
{
    let text = fs::read_to_string(path).map_err(|error| {
        format!("unable to read {}: {error}", path.display())
    })?;
    let mut requests = Vec::with_capacity(count);
    for (line_index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields = line.split_whitespace().collect::<Vec<_>>();
        if fields.len() != 2 {
            return Err(format!(
                "{}:{}: expected ordinal and start columns",
                path.display(),
                line_index + 1
            ));
        }
        if fields[0].eq_ignore_ascii_case("ordinal")
            && fields[1].eq_ignore_ascii_case("start")
        {
            continue;
        }
        let ordinal = fields[0].parse::<u32>().map_err(|error| {
            format!(
                "{}:{}: invalid ordinal: {error}",
                path.display(),
                line_index + 1
            )
        })?;
        let start = fields[1].parse::<u32>().map_err(|error| {
            format!(
                "{}:{}: invalid start: {error}",
                path.display(),
                line_index + 1
            )
        })?;
        let end = start.checked_add(window_len).ok_or_else(|| {
            format!(
                "{}:{}: start plus window length exceeds u32",
                path.display(),
                line_index + 1
            )
        })?;
        requests.push(OrdinalSequenceSliceRequest {
            ordinal,
            start,
            end,
        });
        if requests.len() == count {
            break;
        }
    }
    if requests.len() != count {
        return Err(format!(
            "{} contains {} usable requests, fewer than requested count {count}",
            path.display(),
            requests.len()
        ));
    }
    Ok(requests)
}

fn require_request_count(
    requests: &[OrdinalSequenceSliceRequest],
    expected: usize,
) -> Result<(), String>
{
    if requests.len() == expected {
        Ok(())
    } else {
        Err(format!(
            "requested {expected} windows but sampler returned {}; no eligible sequences may meet the window-length requirement",
            requests.len()
        ))
    }
}

fn digest_open(version: u64, entries: usize, groups: usize) -> u64
{
    let mut digest = 0xcbf2_9ce4_8422_2325u64;
    for value in [version, entries as u64, groups as u64] {
        for byte in value.to_le_bytes() {
            digest = (digest ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        }
    }
    digest
}

fn digest_requests(requests: &[OrdinalSequenceSliceRequest]) -> u64
{
    let mut digest = 0u64;
    for request in requests {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for value in [request.ordinal, request.start, request.end] {
            for byte in value.to_le_bytes() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
        digest = digest.wrapping_add(hash);
    }
    digest
}

fn require_buffered_parallel_backend(
    backend: IoBackend,
    mode: &str,
) -> Result<(), String>
{
    if backend == IoBackend::Buffered {
        Ok(())
    } else {
        Err(format!(
            "mode {mode:?} owns its readers internally and currently supports only the buffered backend"
        ))
    }
}

#[cfg(unix)]
fn evict_file_pages(path: &Path) -> Result<(), String>
{
    use std::os::fd::AsRawFd;

    unsafe extern "C" {
        fn posix_fadvise(
            fd: std::ffi::c_int,
            offset: i64,
            len: i64,
            advice: std::ffi::c_int,
        ) -> std::ffi::c_int;
    }
    const POSIX_FADV_DONTNEED: std::ffi::c_int = 4;

    let file = File::open(path).map_err(|err| err.to_string())?;
    let status =
        unsafe { posix_fadvise(file.as_raw_fd(), 0, 0, POSIX_FADV_DONTNEED) };
    if status == 0 {
        Ok(())
    } else {
        Err(format!("posix_fadvise(DONTNEED) failed with {status}"))
    }
}

#[cfg(not(unix))]
fn evict_file_pages(_path: &Path) -> Result<(), String>
{
    Err("cold stream benchmark requires POSIX fadvise".into())
}

enum PoolCommand
{
    Run(Vec<(usize, OrdinalSequenceSliceRequest)>),
    Shutdown,
}

type IndexedSequenceResults = Result<Vec<(usize, Option<Vec<u8>>)>, String>;

enum PoolReply
{
    Ready(usize, Result<(), String>),
    Done(usize, IndexedSequenceResults),
}

struct PersistentPool
{
    senders: Vec<mpsc::Sender<PoolCommand>>,
    replies: mpsc::Receiver<PoolReply>,
    handles: Vec<thread::JoinHandle<()>>,
}

impl PersistentPool
{
    fn new(
        path: &Path,
        threads: usize,
        backend: IoBackend,
    ) -> Result<Self, String>
    {
        let worker_count = threads.max(1);
        let (reply_tx, replies) = mpsc::channel();
        let mut senders = Vec::with_capacity(worker_count);
        let mut handles = Vec::with_capacity(worker_count);
        for worker_id in 0..worker_count {
            let (command_tx, command_rx) = mpsc::channel();
            senders.push(command_tx);
            let reply_tx = reply_tx.clone();
            let path = path.to_path_buf();
            handles.push(thread::spawn(move || {
                let mut reader = match open_sfasta(&path, backend) {
                    Ok(reader) => {
                        let _ =
                            reply_tx.send(PoolReply::Ready(worker_id, Ok(())));
                        reader
                    }
                    Err(err) => {
                        let _ = reply_tx
                            .send(PoolReply::Ready(worker_id, Err(err)));
                        return;
                    }
                };
                while let Ok(command) = command_rx.recv() {
                    match command {
                        PoolCommand::Shutdown => break,
                        PoolCommand::Run(indexed) => {
                            let requests = indexed
                                .iter()
                                .map(|(_, request)| *request)
                                .collect::<Vec<_>>();
                            let result = reader
                                .get_sequence_slices_by_ordinals(&requests)
                                .map(|sequences| {
                                    indexed
                                        .into_iter()
                                        .zip(sequences)
                                        .map(|((idx, _), sequence)| {
                                            (idx, sequence)
                                        })
                                        .collect()
                                })
                                .map_err(str::to_string);
                            if reply_tx
                                .send(PoolReply::Done(worker_id, result))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            }));
        }
        drop(reply_tx);

        for _ in 0..worker_count {
            match replies.recv().map_err(|err| err.to_string())? {
                PoolReply::Ready(_worker_id, result) => result?,
                PoolReply::Done(_, _) => {
                    return Err("pool received work before ready".into());
                }
            }
        }
        Ok(Self {
            senders,
            replies,
            handles,
        })
    }

    fn run(
        &mut self,
        requests: &[OrdinalSequenceSliceRequest],
    ) -> Result<Vec<Option<Vec<u8>>>, String>
    {
        let indexed = requests.iter().copied().enumerate().collect();
        let chunks = partition_pool_requests(indexed, self.senders.len());
        let mut pending = 0usize;
        for (worker_id, chunk) in chunks.into_iter().enumerate() {
            if chunk.is_empty() {
                continue;
            }
            self.senders[worker_id]
                .send(PoolCommand::Run(chunk))
                .map_err(|err| err.to_string())?;
            pending += 1;
        }

        let mut output = vec![None; requests.len()];
        for _ in 0..pending {
            let (_worker_id, values) =
                match self.replies.recv().map_err(|err| err.to_string())? {
                    PoolReply::Done(worker_id, result) => (worker_id, result?),
                    PoolReply::Ready(_, _) => {
                        return Err("pool worker became ready twice".into());
                    }
                };
            for (idx, sequence) in values {
                output[idx] = sequence;
            }
        }
        Ok(output)
    }
}

impl Drop for PersistentPool
{
    fn drop(&mut self)
    {
        for sender in &self.senders {
            let _ = sender.send(PoolCommand::Shutdown);
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn partition_pool_requests(
    mut requests: Vec<(usize, OrdinalSequenceSliceRequest)>,
    threads: usize,
) -> Vec<Vec<(usize, OrdinalSequenceSliceRequest)>>
{
    if requests.is_empty() {
        return vec![Vec::new(); threads.max(1)];
    }
    requests.sort_unstable_by_key(|(idx, request)| {
        (request.ordinal, request.start, request.end, *idx)
    });
    let thread_count = threads.max(1).min(requests.len());
    let target_len = requests.len().div_ceil(thread_count);
    let mut units = Vec::new();
    let mut cursor = 0usize;
    while cursor < requests.len() {
        let ordinal = requests[cursor].1.ordinal;
        let group_end = requests[cursor..]
            .partition_point(|(_, request)| request.ordinal == ordinal)
            + cursor;
        let group_len = group_end - cursor;
        let min_start = requests[cursor].1.start;
        let max_end = requests[cursor..group_end]
            .iter()
            .map(|(_, request)| request.end)
            .max()
            .unwrap_or(min_start);
        let split_group = group_len > target_len
            && max_end.saturating_sub(min_start) >= 512 * 1024;
        if split_group {
            for shard in requests[cursor..group_end].chunks(target_len) {
                units.push(shard.to_vec());
            }
        } else {
            units.push(requests[cursor..group_end].to_vec());
        }
        cursor = group_end;
    }

    let mut chunks = vec![Vec::new(); thread_count];
    let mut target = 0usize;
    for mut unit in units {
        if target + 1 < thread_count
            && !chunks[target].is_empty()
            && chunks[target].len().saturating_add(unit.len()) > target_len
        {
            target += 1;
        }
        chunks[target].append(&mut unit);
    }
    chunks
}

fn scalar_windows(
    path: &Path,
    requests: &[OrdinalSequenceSliceRequest],
    backend: IoBackend,
) -> Result<Vec<Option<Vec<u8>>>, String>
{
    let mut reader = open_sfasta(path, backend)?;
    requests
        .iter()
        .map(|request| {
            reader
                .get_sequence_window_by_ordinal(
                    request.ordinal,
                    request.start,
                    request.end,
                )
                .map_err(str::to_string)
        })
        .collect()
}

fn digest_results(
    requests: &[OrdinalSequenceSliceRequest],
    sequences: &[Option<Vec<u8>>],
) -> (u64, usize)
{
    let mut digest = 0u64;
    let mut bytes = 0usize;
    for (request, sequence) in requests.iter().zip(sequences) {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for value in [request.ordinal, request.start, request.end] {
            for byte in value.to_le_bytes() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
        if let Some(sequence) = sequence {
            bytes = bytes.saturating_add(sequence.len());
            for &byte in sequence {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        } else {
            hash ^= u64::MAX;
        }
        digest = digest.wrapping_add(hash);
    }
    (digest, bytes)
}

fn digest_fixed_results(
    requests: &[OrdinalSequenceSliceRequest],
    batch: &FixedWindowBatch,
) -> (u64, usize)
{
    let row_len = batch.window_len as usize;
    let mut digest = 0u64;
    let mut bytes = 0usize;
    for (query_idx, request) in requests.iter().enumerate() {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for value in [request.ordinal, request.start, request.end] {
            for byte in value.to_le_bytes() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
        if batch.valid[query_idx] {
            let row_start = query_idx * row_len;
            bytes = bytes.saturating_add(row_len);
            for &byte in &batch.bytes[row_start..row_start + row_len] {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        } else {
            hash ^= u64::MAX;
        }
        digest = digest.wrapping_add(hash);
    }
    (digest, bytes)
}

fn digest_physical_fixed_results(
    requests: &[OrdinalSequenceSliceRequest],
    batch: &PhysicalFixedWindowBatch,
) -> (u64, usize)
{
    let row_len = batch.window_len as usize;
    let mut digest = 0u64;
    let mut bytes = 0usize;
    for (physical_idx, &input_idx) in batch.physical_to_input.iter().enumerate()
    {
        let request = &requests[input_idx];
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for value in [request.ordinal, request.start, request.end] {
            for byte in value.to_le_bytes() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
        if batch.valid[physical_idx] {
            let row_start = physical_idx * row_len;
            bytes = bytes.saturating_add(row_len);
            for &byte in &batch.bytes[row_start..row_start + row_len] {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        } else {
            hash ^= u64::MAX;
        }
        digest = digest.wrapping_add(hash);
    }
    (digest, bytes)
}

fn parse_arg<T>(value: Option<String>, name: &str) -> Result<T, String>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    value
        .ok_or_else(|| usage().to_string())?
        .parse::<T>()
        .map_err(|err| format!("invalid {name}: {err}"))
}

fn parse_optional_args(
    mut args: impl Iterator<Item = String>,
) -> Result<RunOptions, String>
{
    let mut repeats = 1usize;
    let mut backend = IoBackend::Buffered;
    let mut requests_path = None;
    let mut repeats_set = false;
    let mut backend_set = false;
    while let Some(value) = args.next() {
        if value == "--requests" {
            if requests_path.is_some() {
                return Err("--requests may only be specified once".into());
            }
            requests_path =
                Some(PathBuf::from(args.next().ok_or_else(|| {
                    "--requests requires a path".to_string()
                })?));
        } else if let Ok(parsed) = value.parse::<usize>() {
            if repeats_set {
                return Err("repeat count may only be specified once".into());
            }
            repeats = parsed;
            repeats_set = true;
        } else {
            if backend_set {
                return Err("I/O backend may only be specified once".into());
            }
            backend = IoBackend::parse(&value)?;
            backend_set = true;
        }
    }
    Ok(RunOptions {
        repeats,
        backend,
        requests_path,
    })
}

fn usage() -> &'static str
{
    "usage: ml_windows <file.sfasta> <count> <window-len> <seed> <threads> \
     <open|sample|scalar|batch|warm-batch|parallel|packed|warm-packed|physical|warm-physical>-<shuffled|sorted> [repeats] [buffered|mmap|pread] [--requests ordinal_start.tsv]; \
     stream modes: [cold-]stream-<packed|persistent-packed|persistent-packed-cache0|persistent-packed-cache64|persistent-packed-cache256|physical|persistent-physical|parallel|pool>-<shuffled|sorted>; \
     --requests reads two whitespace-separated columns (ordinal, start), uses the first <count> rows, and derives end from <window-len>"
}

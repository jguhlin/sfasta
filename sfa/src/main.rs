// // When not windows, use mimalloc
// #[cfg(not(windows))]
// #[global_allocator]
// #[cfg(not(windows))]
// static GLOBAL: MiMalloc = MiMalloc;

// static MEM: &str = "Mimalloc";

// use mimalloc::MiMalloc;
//
// #[global_allocator]
// static GLOBAL: MiMalloc = MiMalloc;

extern crate clap;
extern crate indicatif;
extern crate rand;
extern crate rand_chacha;

mod atomic_output;
mod convert;
mod stats;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod run;

use std::{
    collections::VecDeque,
    env,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
};

use clap::{Parser, Subcommand, ValueEnum};
use crossbeam::channel::{bounded, Receiver, Sender};

use libsfasta::{prelude::*, record_group::RecordGroupStore};

type CliResult<T = ()> = Result<T, String>;

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum RandomIoBackend
{
    /// Choose buffered I/O for tiny one-shot queries and positional
    /// reads for parallel or streamed record-group queries.
    #[default]
    Auto,
    /// Ordinary buffered reads; portable, but streamed batches do not
    /// retain a shared record-group session.
    Buffered,
    /// Persistent positional reads over one opened file identity.
    Pread,
    /// Persistent read-only memory map with normal OS advice.
    Mmap,
    /// Persistent read-only memory map with random-access advice.
    MmapRandom,
}

// const GIT_VERSION: &str = git_version!();

#[cfg(unix)]
fn advise_file(
    file: &File,
    advice: nix::fcntl::PosixFadviseAdvice,
    context: &str,
)
{
    if let Err(reason) = nix::fcntl::posix_fadvise(file, 0, 0, advice) {
        // This is an optimization hint, not a prerequisite for correct I/O.
        // Network and userspace filesystems may legitimately reject it.
        log::debug!(
            "Unable to apply file-access advice to {context}; continuing without it: {reason}"
        );
    }
}

fn inspect_incompatible_sfasta_profile(
    input: &str,
    strict: bool,
) -> Result<(), String>
{
    let compression_profile =
        match SfastaParser::inspect_compression_profile(input) {
            Ok(compression_profile) => compression_profile,
            Err(reason) => {
                let msg = format!(
                "Unable to inspect compression profile for {input}: {reason}"
            );
                if strict {
                    return Err(msg);
                }
                log::warn!("{msg}");
                return Ok(());
            }
        };

    if compression_profile.is_supported() {
        return Ok(());
    }

    let compatibility = compression_profile.compatibility_matrix();
    let msg = format!(
        "Input file {input} uses an unsupported compression profile: {} ({})",
        compression_profile.short_name(),
        compatibility.description
    );
    let mut details = String::new();
    if !compatibility.id_index_lookup_supported {
        details.push_str(
            "  ID index lookup compatibility is not guaranteed for this profile.\n",
        );
    }
    if !compatibility.async_lookup_supported {
        details.push_str(
            "  Async index lookup compatibility is not guaranteed for this profile.\n",
        );
    }

    let full = if details.is_empty() {
        msg.clone()
    } else {
        format!("{msg}\n{details}")
    };

    if strict {
        return Err(full);
    }

    log::warn!("{msg}");
    if !compatibility.id_index_lookup_supported {
        log::warn!(
            "  ID index lookup compatibility is not guaranteed for this profile."
        );
    }
    if !compatibility.async_lookup_supported {
        log::warn!(
            "  Async index lookup compatibility is not guaranteed for this profile."
        );
    }

    Ok(())
}

// NOTE: GIT_VERSION integration can be wired into clap output later.

#[derive(Parser)]
#[clap(arg_required_else_help = true)]
#[clap(name = "sfasta")]
#[clap(author = "Joseph Guhlin <joseph.guhlin@gmail.com>")]
#[clap(about = "Sequence Storage optimized for fast random access", long_about = None)]
#[clap(version = clap::crate_version!())]
struct Cli
{
    #[clap(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)] // Clap owns this one-shot command value.
enum Commands
{
    /// Adds files to myapp
    View
    {
        input: String,
        /// Wrap FASTA sequence output at this many bases per line.
        #[clap(long, default_value_t = 80)]
        line_length: usize,
        /// Emit sequence on a single line without wrapping.
        #[clap(long)]
        no_wrap: bool,
        /// Emit FASTQ instead of FASTA. Requires quality scores.
        #[clap(long)]
        fastq: bool,
        /// Worker threads for linear export.
        #[clap(short, long, default_value_t = 1)]
        threads: usize,
        /// Reject files using unknown compression profiles
        #[clap(long)]
        strict: bool,
    },
    List
    {
        input: String,
        /// Reject files using unknown compression profiles
        #[clap(long)]
        strict: bool,
    },
    Faidx
    {
        input: String,
        /// IDs to query (space-separated). Omit to load from
        /// --ids-file or --stdin.
        ids: Vec<String>,
        #[clap(long = "async")]
        /// Use the legacy paged-index async path. Current
        /// record-group files already use grouped parallel
        /// reads.
        async_mode: bool,
        /// Read query IDs from a UTF-8 text file (one or more IDs per
        /// line).
        #[clap(long)]
        ids_file: Option<String>,
        /// Read query IDs from stdin (one or more IDs per line).
        #[clap(long)]
        stdin: bool,
        #[clap(short, long, default_value_t = 1)]
        threads: usize,
        /// Random-read backend for current record-group files.
        #[clap(long, value_enum, default_value_t = RandomIoBackend::Auto)]
        io_backend: RandomIoBackend,
        /// Wrap FASTA sequence output at this many bases per line.
        #[clap(long, default_value_t = 60)]
        line_length: usize,
        /// Emit sequence on a single line without wrapping.
        #[clap(long)]
        no_wrap: bool,
        /// Reject files using unknown compression profiles
        #[clap(long)]
        strict: bool,
    },
    Convert(convert::ConvertArgs),
    Summarize
    {
        input: String
    },
    Stats
    {
        /// Rescan every record-group lane directory and verify the
        /// persisted accounting summary
        #[clap(long)]
        exact: bool,
        input: String,
    },
    Bp
    {
        input: String
    },
    Index
    {
        input: String
    },
    Split
    {
        input: String,
        output: String,
        training: f32,
        seed: usize,
        #[clap(short, long)]
        length_mode: bool,
    },
    Run
    {
        /// Path to the matching translator library. Defaults to the
        /// library installed beside sfa.
        #[clap(short, long)]
        preload: Option<String>,
        /// The command to run under LD_PRELOAD.
        #[clap(value_name = "COMMAND")]
        #[clap(trailing_var_arg = true, num_args = 1..)]
        command: Vec<String>,
    },
}

fn main()
{
    sigpipe::reset();
    env_logger::init();

    let cli = Cli::parse();

    let result = match cli.command {
        Commands::View {
            input,
            line_length,
            no_wrap,
            fastq,
            threads,
            strict,
        } => view(&input, line_length, no_wrap, fastq, threads, strict),
        Commands::List { input, strict } => list(&input, strict),
        Commands::Faidx {
            input,
            ids,
            ids_file,
            stdin,
            async_mode,
            threads,
            io_backend,
            line_length,
            no_wrap,
            strict,
        } => faidx(
            &input,
            &ids,
            ids_file,
            stdin,
            async_mode,
            threads,
            io_backend,
            line_length,
            no_wrap,
            strict,
        ),
        Commands::Convert(args) => convert::run(args),
        Commands::Summarize { input: _ } => unsupported_subcommand("summarize"),
        Commands::Stats { input, exact } => stats::run(&input, exact),
        Commands::Bp { input: _ } => unsupported_subcommand("bp"),
        Commands::Index { input: _ } => unsupported_subcommand("index"),
        Commands::Split {
            input: _,
            output: _,
            training: _,
            seed: _,
            length_mode: _,
        } => unsupported_subcommand("split"),
        Commands::Run { preload, command } => {
            run_with_preload(preload, command)
        }
    };

    if let Err(reason) = result {
        eprintln!("{reason}");
        std::process::exit(1);
    }

    // NOTE: command-specific implementations that are not yet
    // available are intentionally disabled in this release.
}

fn unsupported_subcommand(name: &str) -> CliResult
{
    Err(format!("{name} is not implemented in this build"))
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn run_with_preload(preload: Option<String>, command: Vec<String>) -> ! {
    std::process::exit(run::run(preload, command));
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn run_with_preload(_preload: Option<String>, _command: Vec<String>) -> ! {
    eprintln!("sfa run requires Linux/glibc with FUSE support");
    std::process::exit(125);
}

const DEFAULT_FAIDX_QUERY_BATCH_SIZE: usize = 4096;

struct QueryBatchReader<R>
where
    R: Read,
{
    reader: BufReader<R>,
    pending: VecDeque<String>,
    line: String,
}

impl<R: Read> QueryBatchReader<R>
{
    fn new(reader: R) -> Self
    {
        Self {
            reader: BufReader::new(reader),
            pending: VecDeque::new(),
            line: String::new(),
        }
    }

    fn next_batch(
        &mut self,
        batch_size: usize,
    ) -> std::io::Result<Option<Vec<String>>>
    {
        let mut batch = Vec::with_capacity(batch_size);
        while batch.len() < batch_size {
            while let Some(item) = self.pending.pop_front() {
                batch.push(item);
                if batch.len() >= batch_size {
                    return Ok(Some(batch));
                }
            }

            self.line.clear();
            let bytes = self.reader.read_line(&mut self.line)?;
            if bytes == 0 {
                return if batch.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(batch))
                };
            }

            self.pending.extend(
                self.line
                    .split_whitespace()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToString::to_string),
            );
        }

        Ok(Some(batch))
    }
}

fn read_query_ids_from_reader<R: Read>(
    reader: R,
    query_ids: &mut Vec<String>,
) -> std::io::Result<()>
{
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    while reader.read_line(&mut line)? > 0 {
        query_ids.extend(
            line.split_whitespace()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string),
        );
        line.clear();
    }
    Ok(())
}

fn collect_query_ids(
    mut query_ids: Vec<String>,
    ids_file: Option<String>,
    read_stdin: bool,
) -> Result<Vec<String>, String>
{
    if let Some(path) = ids_file {
        let file = File::open(&path).map_err(|reason| {
            format!("Unable to open ID file {path}: {reason}")
        })?;
        read_query_ids_from_reader(file, &mut query_ids).map_err(|reason| {
            format!("Unable to read ID file {path}: {reason}")
        })?;
    }

    if read_stdin {
        let stdin = std::io::stdin();
        let stdin = stdin.lock();
        read_query_ids_from_reader(stdin, &mut query_ids).map_err(
            |reason| format!("Unable to read IDs from stdin: {reason}"),
        )?;
    }

    if query_ids.is_empty() {
        return Err("No query IDs provided".to_string());
    }

    Ok(query_ids)
}

fn run_faidx_batch(
    input: &str,
    query_ids: &[String],
    threads: usize,
    async_mode: bool,
    line_length: usize,
    session: Option<&mut SfastaReadSession>,
) -> Result<(usize, usize), String>
{
    let mut missing = 0usize;
    let sequences = if let Some(session) = session {
        session.get_sequence_by_ids_parallel(query_ids, threads)
    } else {
        SfastaParser::get_sequence_by_ids_parallel(
            input, query_ids, threads, async_mode,
        )
    }
    .map_err(|why| format!("Unable to execute faidx: {why}"))?;

    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();

    let mut found = 0usize;
    for (id, maybe_sequence) in query_ids.iter().zip(sequences.iter()) {
        let Some(sequence) = maybe_sequence else {
            eprintln!("warning: ID not found: {id}");
            missing += 1;
            continue;
        };

        found += 1;
        let record = format_faidx_record(id, sequence, line_length);
        stdout
            .write_all(record.as_bytes())
            .map_err(|why| format!("Unable to write FASTA output: {why}"))?;
    }

    Ok((found, missing))
}

// NOTE: Subsequence support
#[allow(clippy::too_many_arguments)]
fn faidx(
    input: &str,
    ids: &Vec<String>,
    ids_file: Option<String>,
    stdin_ids: bool,
    async_mode: bool,
    threads: usize,
    io_backend: RandomIoBackend,
    line_length: usize,
    no_wrap: bool,
    strict: bool,
) -> CliResult
{
    inspect_incompatible_sfasta_profile(input, strict)?;

    let line_length = if no_wrap { usize::MAX } else { line_length };
    if line_length == 0 {
        return Err("--line-length must be greater than 0".to_string());
    }

    let auto_session = threads > 1
        || ids_file.is_some()
        || stdin_ids
        || ids.len() >= DEFAULT_FAIDX_QUERY_BATCH_SIZE;
    let mut session = match io_backend {
        RandomIoBackend::Auto if auto_session => {
            SfastaReadSession::try_open_pread(input)?
        }
        RandomIoBackend::Auto | RandomIoBackend::Buffered => None,
        RandomIoBackend::Pread => SfastaReadSession::try_open_pread(input)?,
        RandomIoBackend::Mmap => SfastaReadSession::try_open_mmap(input)?,
        RandomIoBackend::MmapRandom => {
            SfastaReadSession::try_open_mmap_random(input)?
        }
    };

    let mut total_queries = 0usize;
    let mut total_missing = 0usize;

    if ids_file.is_none() && !stdin_ids {
        let query_ids = collect_query_ids(ids.to_vec(), ids_file, stdin_ids)
            .map_err(|reason| {
                format!("Unable to collect query IDs: {reason}")
            })?;
        total_queries = query_ids.len();
        let (_found, missing) = run_faidx_batch(
            input,
            &query_ids,
            threads,
            async_mode,
            line_length,
            session.as_mut(),
        )?;
        total_missing = missing;

        if total_missing > 0 {
            eprintln!(
                "warning: {total_missing} / {total_queries} IDs not found"
            );
        }
        let _ = std::io::stdout().lock().flush();
        return Ok(());
    }

    if !ids.is_empty() {
        total_queries += ids.len();
        let (_found, missing) = run_faidx_batch(
            input,
            ids.as_slice(),
            threads,
            async_mode,
            line_length,
            session.as_mut(),
        )
        .map_err(|reason| format!("Unable to execute faidx: {reason}"))?;
        total_missing += missing;
    }

    if let Some(path) = ids_file {
        let file = File::open(&path).map_err(|reason| {
            format!("Unable to open ID file {path}: {reason}")
        })?;
        let mut reader = QueryBatchReader::new(file);
        while let Some(batch) =
            reader.next_batch(DEFAULT_FAIDX_QUERY_BATCH_SIZE).map_err(
                |reason| format!("Unable to read ID file {path}: {reason}"),
            )?
        {
            total_queries += batch.len();
            let (_found, missing) = run_faidx_batch(
                input,
                &batch,
                threads,
                async_mode,
                line_length,
                session.as_mut(),
            )
            .map_err(|reason| {
                format!("Unable to process query batch: {reason}")
            })?;
            total_missing += missing;
        }
    }

    if stdin_ids {
        let stdin = std::io::stdin();
        let stdin = stdin.lock();
        let mut reader = QueryBatchReader::new(stdin);
        while let Some(batch) =
            reader.next_batch(DEFAULT_FAIDX_QUERY_BATCH_SIZE).map_err(
                |reason| format!("Unable to read IDs from stdin: {reason}"),
            )?
        {
            total_queries += batch.len();
            let (_found, missing) = run_faidx_batch(
                input,
                &batch,
                threads,
                async_mode,
                line_length,
                session.as_mut(),
            )
            .map_err(|reason| {
                format!("Unable to process query batch: {reason}")
            })?;
            total_missing += missing;
        }
    }

    if total_queries == 0 {
        return Err("No query IDs provided".to_string());
    }

    if total_missing > 0 {
        eprintln!("warning: {total_missing} / {total_queries} IDs not found");
    }
    let _ = std::io::stdout().lock().flush();
    Ok(())
}

fn format_faidx_record(
    query: &str,
    sequence: &Sequence,
    line_length: usize,
) -> String
{
    let mut out = String::new();
    let header = sequence.header.as_ref().map_or_else(String::new, |header| {
        format!(" {}", String::from_utf8_lossy(header))
    });

    out.push('>');
    out.push_str(query);
    out.push_str(&header);
    out.push('\n');
    if let Some(sequence) = &sequence.sequence {
        if line_length == usize::MAX {
            out.push_str(&String::from_utf8_lossy(sequence));
        } else {
            let iter = sequence.chunks_exact(line_length);
            let remainder = iter.remainder();
            iter.for_each(|chunk| {
                out.push_str(&String::from_utf8_lossy(chunk));
                out.push('\n');
            });
            out.push_str(&String::from_utf8_lossy(remainder));
        }
        out.push('\n');
    } else {
        out.push('\n');
    }

    out
}

const PARALLEL_VIEW_RECORDS_PER_JOB: usize = 8192;
const PARALLEL_VIEW_OUTPUT_CHUNK_BYTES: usize = 1 << 20;
const PARALLEL_VIEW_BUFFERED_CHUNKS_PER_JOB: usize = 4;

#[derive(Clone, Copy)]
enum ViewOutputFormat
{
    Fasta
    {
        line_length: usize,
    },
    Fastq,
}

enum ViewOutputPacket
{
    Data(Vec<u8>),
    Done(Result<(), String>),
}

struct ViewJob
{
    start: usize,
    end: usize,
    output: Sender<ViewOutputPacket>,
}

struct ChunkedViewWriter
{
    output: Sender<ViewOutputPacket>,
    pending: Vec<u8>,
}

impl ChunkedViewWriter
{
    fn new(output: Sender<ViewOutputPacket>) -> Self
    {
        Self {
            output,
            pending: Vec::with_capacity(PARALLEL_VIEW_OUTPUT_CHUNK_BYTES),
        }
    }

    fn send(&self, chunk: Vec<u8>) -> std::io::Result<()>
    {
        self.output
            .send(ViewOutputPacket::Data(chunk))
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "parallel view output receiver closed",
                )
            })
    }

    fn finish(mut self, result: Result<(), String>)
    {
        let result = match result {
            Ok(()) => self.flush().map_err(|reason| {
                format!("Unable to buffer view output: {reason}")
            }),
            Err(reason) => Err(reason),
        };
        let _ = self.output.send(ViewOutputPacket::Done(result));
    }
}

impl Write for ChunkedViewWriter
{
    fn write(&mut self, mut buf: &[u8]) -> std::io::Result<usize>
    {
        let input_len = buf.len();
        if !self.pending.is_empty() {
            let take = buf
                .len()
                .min(PARALLEL_VIEW_OUTPUT_CHUNK_BYTES - self.pending.len());
            self.pending.extend_from_slice(&buf[..take]);
            buf = &buf[take..];
            if self.pending.len() == PARALLEL_VIEW_OUTPUT_CHUNK_BYTES {
                let chunk = std::mem::replace(
                    &mut self.pending,
                    Vec::with_capacity(PARALLEL_VIEW_OUTPUT_CHUNK_BYTES),
                );
                self.send(chunk)?;
            }
        }

        while buf.len() >= PARALLEL_VIEW_OUTPUT_CHUNK_BYTES {
            self.send(buf[..PARALLEL_VIEW_OUTPUT_CHUNK_BYTES].to_vec())?;
            buf = &buf[PARALLEL_VIEW_OUTPUT_CHUNK_BYTES..];
        }
        self.pending.extend_from_slice(buf);
        Ok(input_len)
    }

    fn flush(&mut self) -> std::io::Result<()>
    {
        if !self.pending.is_empty() {
            let chunk = std::mem::replace(
                &mut self.pending,
                Vec::with_capacity(PARALLEL_VIEW_OUTPUT_CHUNK_BYTES),
            );
            self.send(chunk)?;
        }
        Ok(())
    }
}

fn parallel_view_worker(
    input: String,
    jobs: Receiver<ViewJob>,
    ready: Sender<Result<(), String>>,
    format: ViewOutputFormat,
    record_groups: Option<RecordGroupStore>,
)
{
    enum ViewReader
    {
        Parsed(Sfasta<'static>),
        RecordGroups
        {
            input: BufReader<File>,
            store: RecordGroupStore,
        },
    }

    let local = (|| -> Result<ViewReader, String> {
        let file = File::open(&input)
            .map_err(|reason| format!("Unable to open file: {reason}"))?;
        #[cfg(unix)]
        advise_file(
            &file,
            nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
            &input,
        );

        if let Some(store) = record_groups {
            Ok(ViewReader::RecordGroups {
                input: BufReader::new(file),
                store,
            })
        } else {
            SfastaParser::open_from_buffer(BufReader::new(file))
                .map(ViewReader::Parsed)
                .map_err(|reason| reason.to_string())
        }
    })();

    let mut local = match local {
        Ok(local) => {
            let _ = ready.send(Ok(()));
            local
        }
        Err(reason) => {
            let _ = ready.send(Err(reason));
            return;
        }
    };

    for job in jobs {
        let mut writer = ChunkedViewWriter::new(job.output);
        let result = match (&mut local, format) {
            (
                ViewReader::Parsed(local),
                ViewOutputFormat::Fasta { line_length },
            ) => local
                .write_fasta_range(&mut writer, job.start, job.end, line_length)
                .map_err(|reason| reason.to_string()),
            (ViewReader::Parsed(local), ViewOutputFormat::Fastq) => local
                .write_fastq_range(&mut writer, job.start, job.end)
                .map_err(|reason| reason.to_string()),
            (
                ViewReader::RecordGroups { input, store },
                ViewOutputFormat::Fasta { line_length },
            ) => store
                .write_fasta_range(
                    input,
                    &mut writer,
                    job.start,
                    job.end,
                    line_length,
                )
                .map_err(|reason| reason.to_string()),
            (
                ViewReader::RecordGroups { input, store },
                ViewOutputFormat::Fastq,
            ) => store
                .write_fastq_range(input, &mut writer, job.start, job.end)
                .map_err(|reason| reason.to_string()),
        };
        writer.finish(result);
    }
}

fn stream_view_job<W>(
    output: &Receiver<ViewOutputPacket>,
    writer: &mut W,
) -> Result<(), String>
where
    W: Write,
{
    loop {
        match output.recv() {
            Ok(ViewOutputPacket::Data(chunk)) => {
                writer.write_all(&chunk).map_err(|reason| {
                    format!("Unable to stream view output: {reason}")
                })?;
            }
            Ok(ViewOutputPacket::Done(result)) => return result,
            Err(_) => {
                return Err(
                    "Parallel view worker stopped before completing its job"
                        .to_string(),
                );
            }
        }
    }
}

fn write_view_parallel<W>(
    input: &str,
    writer: &mut W,
    ranges: Vec<(usize, usize)>,
    threads: usize,
    format: ViewOutputFormat,
    record_groups: Option<&RecordGroupStore>,
) -> Result<(), String>
where
    W: Write,
{
    if ranges.is_empty() {
        return Ok(());
    }

    let threads = threads.max(1).min(ranges.len());
    let (jobs_tx, jobs_rx) = bounded::<ViewJob>(threads);
    let (ready_tx, ready_rx) = bounded::<Result<(), String>>(threads);
    let mut handles = Vec::with_capacity(threads);
    for _ in 0..threads {
        let input = input.to_string();
        let jobs = jobs_rx.clone();
        let ready = ready_tx.clone();
        let record_groups = record_groups.map(RecordGroupStore::fresh_worker);
        handles.push(std::thread::spawn(move || {
            parallel_view_worker(input, jobs, ready, format, record_groups);
        }));
    }
    drop(jobs_rx);
    drop(ready_tx);

    let mut result = Ok(());
    for _ in 0..threads {
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                result = Err(format!("Unable to start view worker: {reason}"));
                break;
            }
            Err(_) => {
                result = Err("View worker stopped during startup".to_string());
                break;
            }
        }
    }

    let mut ranges = ranges.into_iter();
    let mut pending = VecDeque::with_capacity(threads);
    if result.is_ok() {
        for _ in 0..threads {
            let Some((start, end)) = ranges.next() else {
                break;
            };
            let (output_tx, output_rx) =
                bounded(PARALLEL_VIEW_BUFFERED_CHUNKS_PER_JOB);
            if jobs_tx
                .send(ViewJob {
                    start,
                    end,
                    output: output_tx,
                })
                .is_err()
            {
                result = Err("All parallel view workers stopped".to_string());
                break;
            }
            pending.push_back(output_rx);
        }
    }

    while result.is_ok() {
        let Some(output) = pending.pop_front() else {
            break;
        };
        if let Err(reason) = stream_view_job(&output, writer) {
            result = Err(reason);
            break;
        }

        if let Some((start, end)) = ranges.next() {
            let (output_tx, output_rx) =
                bounded(PARALLEL_VIEW_BUFFERED_CHUNKS_PER_JOB);
            if jobs_tx
                .send(ViewJob {
                    start,
                    end,
                    output: output_tx,
                })
                .is_err()
            {
                result = Err("All parallel view workers stopped".to_string());
                break;
            }
            pending.push_back(output_rx);
        }
    }

    drop(pending);
    drop(jobs_tx);
    for handle in handles {
        if handle.join().is_err() && result.is_ok() {
            result = Err("Parallel view worker panicked".to_string());
        }
    }
    result
}

fn fixed_view_ordinal_ranges(total: usize) -> Vec<(usize, usize)>
{
    (0..total)
        .step_by(PARALLEL_VIEW_RECORDS_PER_JOB)
        .map(|start| {
            (
                start,
                start
                    .saturating_add(PARALLEL_VIEW_RECORDS_PER_JOB)
                    .min(total),
            )
        })
        .collect()
}

fn coalesce_view_group_ranges(
    group_ranges: &[(usize, usize)],
) -> Vec<(usize, usize)>
{
    let mut jobs = Vec::new();
    let mut current: Option<(usize, usize, usize)> = None;
    for &(start, end) in group_ranges {
        if start >= end {
            continue;
        }

        if let Some((job_start, job_end, records)) = current.take() {
            if start != job_end {
                jobs.push((job_start, job_end));
                current = Some((start, end, end - start));
            } else {
                current =
                    Some((job_start, end, records.saturating_add(end - start)));
            }
        } else {
            current = Some((start, end, end - start));
        }

        if current.is_some_and(|(_, _, records)| {
            records >= PARALLEL_VIEW_RECORDS_PER_JOB
        }) {
            let (job_start, job_end, _) = current.take().unwrap();
            jobs.push((job_start, job_end));
        }
    }

    if let Some((start, end, _)) = current {
        jobs.push((start, end));
    }
    jobs
}

// NOTE: Line length is currently fixed in this path.
fn view(
    input: &str,
    line_length: usize,
    no_wrap: bool,
    fastq: bool,
    threads: usize,
    strict: bool,
) -> CliResult
{
    inspect_incompatible_sfasta_profile(input, strict)?;

    let sfasta_filename = input;

    let in_buf = File::open(sfasta_filename)
        .map_err(|reason| format!("Unable to open file: {reason}"))?;

    #[cfg(unix)]
    advise_file(
        &in_buf,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
        sfasta_filename,
    );

    let mut sfasta = SfastaParser::open_from_buffer(BufReader::new(in_buf))
        .map_err(|reason| format!("Unable to open sfasta: {reason}"))?;

    if sfasta.seqlocs.is_none() && sfasta.record_groups.is_none() {
        return Err("File is empty or corrupt".to_string());
    }

    let line_length = if no_wrap { usize::MAX } else { line_length };
    if line_length == 0 {
        return Err("--line-length must be greater than 0".to_string());
    }

    let stdout = std::io::stdout().lock();
    let mut stdout = std::io::BufWriter::new(stdout);
    let total = sfasta.sequence_count();
    let parallel_ranges = if threads > 1 {
        if let Some(record_groups) = sfasta.record_groups.as_ref() {
            coalesce_view_group_ranges(&record_groups.group_ordinal_ranges())
        } else {
            fixed_view_ordinal_ranges(total)
        }
    } else {
        Vec::new()
    };
    let use_parallel = parallel_ranges.len() > 1;
    let parallel_record_groups = if use_parallel {
        sfasta.record_groups.take()
    } else {
        None
    };
    if fastq {
        if use_parallel {
            drop(sfasta);
            write_view_parallel(
                input,
                &mut stdout,
                parallel_ranges,
                threads,
                ViewOutputFormat::Fastq,
                parallel_record_groups.as_ref(),
            )?;
        } else {
            sfasta.write_fastq(&mut stdout).map_err(|reason| {
                format!("Unable to stream FASTQ output: {reason}")
            })?;
        }
    } else if use_parallel {
        drop(sfasta);
        write_view_parallel(
            input,
            &mut stdout,
            parallel_ranges,
            threads,
            ViewOutputFormat::Fasta { line_length },
            parallel_record_groups.as_ref(),
        )?;
    } else {
        sfasta
            .write_fasta(&mut stdout, line_length)
            .map_err(|reason| {
                format!("Unable to stream FASTA output: {reason}")
            })?;
    }

    stdout
        .flush()
        .map_err(|reason| format!("Unable to flush stdout buffer: {reason}"))?;
    Ok(())
}

fn list(input: &str, strict: bool) -> CliResult
{
    inspect_incompatible_sfasta_profile(input, strict)?;

    let sfasta_filename = input;

    let in_buf = File::open(sfasta_filename)
        .map_err(|reason| format!("Unable to open file: {reason}"))?;

    #[cfg(unix)]
    advise_file(
        &in_buf,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
        sfasta_filename,
    );

    let in_buf = BufReader::new(in_buf);
    let mut sfasta = SfastaParser::open_from_buffer(in_buf)
        .map_err(|reason| format!("Unable to open sfasta: {reason}"))?;

    if sfasta.seqlocs.is_none() && sfasta.record_groups.is_none() {
        return Err("File is empty or corrupt".to_string());
    }

    let stdout = std::io::stdout();
    let mut stdout = std::io::BufWriter::with_capacity(1 << 20, stdout.lock());
    for i in 0..sfasta.len() {
        let id = sfasta
            .get_id_by_ordinal(i as u32)
            .map_err(|reason| format!("Unable to fetch ID: {reason}"))?;
        writeln!(stdout, "{id}").map_err(|reason| {
            format!("Unable to write list output: {reason}")
        })?;
    }
    stdout
        .flush()
        .map_err(|reason| format!("Unable to flush list output: {reason}"))?;

    Ok(())
}

pub fn generic_open_file(
    filename: &str,
) -> CliResult<(usize, bool, Box<dyn Read + Send>)>
{
    let filesize = fs::metadata(filename)
        .map_err(|_| format!("Unable to open file: {}", filename))?
        .len();

    let file = File::open(filename)
        .map_err(|why| format!("Couldn't open {}: {}", filename, why))?;

    let mut compressed: bool = false;

    let fasta: Box<dyn Read + Send> = if filename.ends_with("gz") {
        compressed = true;
        Box::new(flate2::read::MultiGzDecoder::new(file))
    } else if filename.ends_with("snappy")
        || filename.ends_with("sz")
        || filename.ends_with("sfai")
    {
        compressed = true;
        Box::new(snap::read::FrameDecoder::new(file))
    } else {
        Box::new(file)
    };

    Ok((filesize as usize, compressed, fasta))
}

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
mod faidx;
mod stats;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod run;

use std::{
    collections::VecDeque,
    env,
    fs::{self, File},
    io::{BufReader, Read, Write},
};

use clap::{Parser, Subcommand};
use crossbeam::channel::{bounded, Receiver, Sender};

use libsfasta::{prelude::*, record_group::RecordGroupStore};

type CliResult<T = ()> = Result<T, String>;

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
    Faidx(faidx::FaidxArgs),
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
        Commands::Faidx(args) => faidx::run(args),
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

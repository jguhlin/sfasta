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

use std::{
    collections::VecDeque,
    env,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::Command,
};

use clap::{Parser, Subcommand, ValueEnum};
use crossbeam::channel::{bounded, Receiver, Sender};
use indicatif::{ProgressBar, ProgressStyle};

use atomic_output::AtomicOutput;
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

fn style_pb(pb: ProgressBar) -> ProgressBar
{
    let style = ProgressStyle::default_bar()
        .template("[{spinner:.green}] 🧬 {bar:25.green/yellow} {bytes:.cyan}/{total_bytes:.blue} ({eta})")
        .expect("progress bar template should stay valid")
        .progress_chars("█▇▆▅▄▃▂▁  ")
        .tick_chars("ACTGN");
    pb.set_style(style);
    pb
}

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
    Convert
    {
        input: String,

        /// Output path (defaults to INPUT with a .sfasta extension)
        #[clap(short = 'o', long, value_name = "PATH")]
        output: Option<PathBuf>,

        /// Directory for the same-filesystem staging file used during
        /// atomic output replacement
        #[clap(long, value_name = "DIR")]
        temp_dir: Option<PathBuf>,

        /// Omit IDs and header suffixes; retain ordinal sequence
        /// access
        #[clap(long)]
        sequence_only: bool,

        /// Compress original sequence bytes without nucleotide packing
        #[clap(long)]
        raw_sequences: bool,

        /// Use the experimental previous-two rANS quality codec for FASTQ
        #[clap(long)]
        experimental_quality_rans2: bool,

        /// Train previous-two rANS on a sample across the FASTQ
        /// before encoding
        #[clap(long, conflicts_with = "experimental_quality_rans2")]
        experimental_quality_rans2_representative: bool,

        /// Number of compression threads (Total usage will be this +
        /// 2, typically)
        #[clap(short, long)]
        #[clap(default_value_t = 4)]
        threads: u8,

        /// Read metadata from a file (YAML format)
        #[clap(long)]
        metadata: Option<String>,

        /// Omit the ID hash index; ordinal and linear access remain
        /// available.
        #[clap(short, long)]
        noindex: bool,

        /// Fast Zstd profile with coarser record-group chunks
        #[clap(long)]
        fast: bool,
        /// DNA-oriented default profile using masked 2-bit packing
        #[clap(long)]
        default_dna: bool,
        /// Fastest Zstd profile using negative compression level and
        /// coarse chunks
        #[clap(long)]
        fastest: bool,
        /// Size-oriented Zstd-9 profile with 1 MiB record groups
        #[clap(long)]
        small: bool,
        /// Size-first XZ-9 profile with 2 MiB record groups
        #[clap(long)]
        smallest: bool,
        /// Archive-oriented XZ-9 profile with whole-group payloads
        #[clap(long)]
        archive_xz: bool,
        /// Archive-oriented DNA profile using whole-group payloads
        /// and masked 2-bit packing
        #[clap(long)]
        archive_dna: bool,
        /// DNA archive profile with first-order rANS and 8 KiB FASTQ
        /// quality chunks
        #[clap(long)]
        archive_dna_rans: bool,
        /// Archive-oriented Zstd-22 profile with 4 MiB whole groups
        #[clap(long)]
        archive: bool,

        /// Use a custom base profile (YAML; mutually exclusive with
        /// built-in profiles)
        #[clap(short, long)]
        profile: Option<String>,

        /// Apply compact record-group geometry; preserve base-profile
        /// lane codecs and transforms
        #[clap(long)]
        rg_compact: bool,

        /// Apply balanced record-group geometry; preserve
        /// base-profile lane codecs and transforms
        #[clap(long)]
        rg_balanced: bool,

        /// Apply random-access record-group geometry; preserve
        /// base-profile lane codecs and transforms
        #[clap(long)]
        rg_random: bool,

        /// Apply adaptive random-access geometry: 48 KiB chunks
        /// within long records and 64 KiB chunks across short records
        #[clap(long)]
        rg_adaptive: bool,

        /// Apply fast-random record-group geometry; preserve
        /// base-profile lane codecs and transforms
        #[clap(long)]
        rg_fast_random: bool,

        /// Block size for sequence blocks in kb
        /// 512 (512kbp) is the default
        #[clap(short, long)]
        blocksize: Option<u32>,

        /// Reader buffer size for FASTA/FASTQ parsing in KiB
        #[clap(long)]
        parse_buffer_kb: Option<usize>,

        /// Override all lane codecs with Zstandard; preserve geometry
        /// and transforms
        #[clap(long)]
        zstd: bool,

        /// Override all lane codecs with LZ4; preserve geometry and
        /// transforms
        #[clap(long)]
        lz4: bool,

        /// Override all lane codecs with XZ; preserve geometry and
        /// transforms
        #[clap(long)]
        xz: bool,

        /// Override all lane codecs with Brotli
        #[clap(long)]
        brotli: bool,

        /// Override all lane codecs with Snappy
        #[clap(long)]
        snappy: bool,

        /// Override all lane codecs with GZIP
        #[clap(long)]
        gzip: bool,

        /// Override all lane codecs with BZIP2
        #[clap(long)]
        bzip2: bool,

        /// Override all lane codecs with OpenZL
        #[clap(long)]
        openzl: bool,

        /// Override all lane codecs to disable compression
        #[clap(long)]
        nocompression: bool,

        /// Compression level for the selected manual codec
        #[clap(short, long)]
        level: Option<i8>,

        /// Train a Zstd dictionary for the sequence lane.
        #[clap(long)]
        dict: bool,

        /// Maximum number of input records sampled for dictionary
        /// training.
        #[clap(long)]
        #[clap(default_value_t = 100)]
        dict_samples: u64,

        /// Dictionary size in KiB.
        #[clap(long)]
        #[clap(default_value_t = 110)]
        dict_size: u64,
    },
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
        /// Optional explicit preload library path (defaults to
        /// target/release|debug/libsfasta_translator.so when
        /// available).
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
        Commands::Convert {
            input,
            output,
            temp_dir,
            sequence_only,
            raw_sequences,
            experimental_quality_rans2,
            experimental_quality_rans2_representative,
            threads,
            noindex,
            fast,
            default_dna,
            fastest,
            small,
            smallest,
            archive,
            archive_xz,
            archive_dna,
            archive_dna_rans,
            profile,
            rg_compact,
            rg_balanced,
            rg_random,
            rg_adaptive,
            rg_fast_random,
            blocksize,
            zstd,
            xz,
            brotli,
            snappy,
            gzip,
            bzip2,
            openzl,
            nocompression,
            level,
            dict,
            dict_samples,
            dict_size,
            metadata,
            lz4,
            parse_buffer_kb,
        } => convert(
            &input,
            output,
            temp_dir,
            sequence_only,
            raw_sequences,
            experimental_quality_rans2,
            experimental_quality_rans2_representative,
            threads as usize,
            noindex,
            fast,
            default_dna,
            fastest,
            small,
            smallest,
            archive,
            archive_xz,
            archive_dna,
            archive_dna_rans,
            profile,
            rg_compact,
            rg_balanced,
            rg_random,
            rg_adaptive,
            rg_fast_random,
            blocksize,
            zstd,
            lz4,
            xz,
            brotli,
            snappy,
            gzip,
            bzip2,
            openzl,
            nocompression,
            level,
            dict,
            dict_samples,
            dict_size,
            metadata,
            parse_buffer_kb,
        ),
        Commands::Summarize { input: _ } => unsupported_subcommand("summarize"),
        Commands::Stats { input, exact } => stats(&input, exact),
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

fn format_bytes(bytes: u64) -> String
{
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

fn format_ratio(part: u64, total: u64) -> String
{
    if total == 0 {
        return "0.00%".to_string();
    }
    format!("{:.2}%", (part as f64 / total as f64) * 100.0)
}

fn print_line(label: &str, bytes: u64, total: u64, detail: Option<&str>)
{
    if let Some(detail) = detail {
        println!(
            "{label:>14}  {:>10}  {:>12}  {:>7}  {}",
            format_bytes(bytes),
            bytes,
            format_ratio(bytes, total),
            detail,
        );
    } else {
        println!(
            "{label:>14}  {:>10}  {:>12}  {:>7}",
            format_bytes(bytes),
            bytes,
            format_ratio(bytes, total),
        );
    }
}

#[cfg(unix)]
fn preload_library_path(custom: Option<String>) -> Result<PathBuf, String>
{
    if let Some(path) = custom {
        let candidate = PathBuf::from(path);
        if candidate.exists() {
            return Ok(candidate);
        }
        return Err(format!(
            "Specified preload library not found: {}",
            candidate.display()
        ));
    }

    if let Ok(path) = env::var("SFASTA_PRELOAD") {
        let candidate = PathBuf::from(path);
        if candidate.exists() {
            return Ok(candidate);
        }
    }

    let exe = env::current_exe()
        .map_err(|x| format!("Unable to determine executable path: {x}"))?;
    let exe_dir = exe
        .parent()
        .ok_or("Unable to determine executable directory")?;

    let lib_name = "libsfasta_translator.so";
    let mut candidates = vec![exe_dir.join(lib_name)];
    if let Some(parent) = exe_dir.parent() {
        candidates.push(
            parent
                .join("preload")
                .join("target")
                .join("release")
                .join(lib_name),
        );
        candidates.push(
            parent
                .join("preload")
                .join("target")
                .join("debug")
                .join(lib_name),
        );
        candidates.push(parent.join("target").join("release").join(lib_name));
        candidates.push(parent.join("target").join("debug").join(lib_name));
    }

    candidates
        .iter()
        .find(|path| path.exists())
        .cloned()
        .ok_or_else(|| {
            "Could not locate libsfasta_translator.so. Build it with `cargo build -p preload --release` or pass `--preload <path>`."
                .to_string()
        })
}

#[cfg(unix)]
fn run_with_preload(custom_preload: Option<String>, command: Vec<String>) -> !
{
    let lib = preload_library_path(custom_preload).unwrap_or_else(|reason| {
        eprintln!("{reason}");
        std::process::exit(1);
    });

    let mut iter = command.into_iter();
    let executable = iter.next().unwrap_or_else(|| {
        eprintln!("sfa run requires a command");
        std::process::exit(1);
    });

    let args: Vec<String> = iter.collect();

    let mut child = Command::new(&executable);
    child.args(&args);

    let mut ld_preload = env::var("LD_PRELOAD").unwrap_or_default();
    if !ld_preload.is_empty() {
        ld_preload.push(':');
    }
    ld_preload.push_str(&lib.to_string_lossy());
    child.env("LD_PRELOAD", ld_preload);

    let status = child.status().unwrap_or_else(|e| {
        eprintln!("Failed to execute command '{executable}': {e}");
        std::process::exit(1);
    });
    std::process::exit(status.code().unwrap_or(1));
}

#[cfg(not(unix))]
fn run_with_preload(_custom_preload: Option<String>, _command: Vec<String>)
    -> !
{
    eprintln!(
        "sfa run requires LD_PRELOAD-compatible runtime and is currently supported on Unix only."
    );
    std::process::exit(1);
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
    let mut stdout = std::io::BufWriter::new(stdout.lock());

    let mut found = 0usize;
    for (id, maybe_sequence) in query_ids.iter().zip(sequences.iter()) {
        let Some(sequence) = maybe_sequence else {
            eprintln!("warning: ID not found: {id}");
            missing += 1;
            continue;
        };

        found += 1;
        write_faidx_record(&mut stdout, id, sequence, line_length)
            .map_err(|why| format!("Unable to write FASTA output: {why}"))?;
    }

    stdout.flush()
        .map_err(|why| format!("Unable to write FASTA output: {why}"))?;
    Ok((found, missing))
}

fn stats(input: &str, exact: bool) -> CliResult
{
    let stats = if exact {
        inspect_sfasta_file_exact(input)
    } else {
        inspect_sfasta_file(input)
    }
    .map_err(|reason| format!("Unable to inspect {input}: {reason}"))?;

    println!("file: {input}");
    println!("version: {}", stats.version);
    println!(
        "compression profile: {}",
        stats.compression_profile.short_name()
    );
    println!(
        "size: {} ({})",
        format_bytes(stats.file_bytes),
        stats.file_bytes
    );
    println!();
    print_line("header", stats.header_bytes, stats.file_bytes, None);
    println!("Accounted bytes");

    let print_store =
        |label: &str, store: &BlockStoreStats, file_bytes: u64| {
            let detail = format!(
                "blocks={} block_size={} compression={:?}",
                store.block_count,
                store.block_size,
                store.compression.compression_type
            );
            print_line(label, store.total_bytes, file_bytes, Some(&detail));
            print_line("  header", store.header_bytes, store.total_bytes, None);
            print_line(
                "  payload",
                store.block_data_bytes,
                store.total_bytes,
                None,
            );
            print_line(
                "  blk_index",
                store.block_index_bytes,
                store.total_bytes,
                None,
            );
            if store.record_index_bytes > 0 {
                print_line(
                    "  rec_index",
                    store.record_index_bytes,
                    store.total_bytes,
                    None,
                );
            }
            if store.trailing_bytes > 0 {
                print_line(
                    "  trailing",
                    store.trailing_bytes,
                    store.total_bytes,
                    None,
                );
            }
        };

    if let Some(store) = &stats.sequences {
        print_store("sequence", store, stats.file_bytes);
    }
    if let Some(store) = &stats.scores {
        print_store("scores", store, stats.file_bytes);
    }
    if let Some(store) = &stats.headers {
        print_store("headers", store, stats.file_bytes);
    }
    if let Some(store) = &stats.masking {
        print_store("masking", store, stats.file_bytes);
    }
    if let Some(store) = &stats.ids {
        let detail = format!(
            "entries={} pages={} page_target={} restart={}",
            store.entries,
            store.page_count,
            store.page_target_records,
            store.restart_interval
        );
        print_line("ids", store.total_bytes, stats.file_bytes, Some(&detail));
    }

    if let Some(store) = &stats.seqlocs {
        let detail = format!(
            "entries={} pages={} page_target={} restart={} compression={:?} fixed_layouts={} covered={}",
            store.entries,
            store.page_count,
            store.page_target_records,
            store.restart_interval,
            store.compression.compression_type,
            store.fixed_layouts.layout_count,
            store.fixed_layouts.records_covered,
        );
        print_line(
            "seqlocs",
            store.total_bytes,
            stats.file_bytes,
            Some(&detail),
        );
        print_line(
            "  len_prefix",
            store.length_prefix_bytes,
            store.total_bytes,
            None,
        );
        if store.compression_metadata_bytes > 0 {
            print_line(
                "  comp_meta",
                store.compression_metadata_bytes,
                store.total_bytes,
                None,
            );
        }
        if store.fixed_layout_table_bytes > 0 {
            print_line(
                "  fixed_tbl",
                store.fixed_layout_table_bytes,
                store.total_bytes,
                None,
            );
        }
        print_line("  payload", store.payload_bytes, store.total_bytes, None);
        print_line("  index", store.index_bytes, store.total_bytes, None);
        if store.fixed_layouts.layout_count > 0 {
            print_line(
                "  fixed_ref",
                store.fixed_layouts.ref_bytes,
                store.total_bytes,
                Some("stored in payload"),
            );
            print_line(
                "  avoided_locs",
                store.fixed_layouts.avoided_loc_bytes,
                store.total_bytes,
                Some("explicit seq/score loc bytes avoided"),
            );
        }
    }

    if let Some(index) = &stats.id_index {
        let detail =
            format!("entries={} pages={}", index.entries, index.page_count);
        print_line(
            "id_index",
            index.total_bytes,
            stats.file_bytes,
            Some(&detail),
        );
        print_line("  pages", index.page_bytes, index.total_bytes, None);
        print_line("  metadata", index.metadata_bytes, index.total_bytes, None);
    }

    if let Some(store) = &stats.record_groups {
        let detail = format!(
            "entries={} groups={} hash_entries={} hash_buckets={}",
            store.entries, store.groups, store.hash_entries, store.hash_buckets
        );
        print_line(
            "record_groups",
            store.total_bytes,
            stats.file_bytes,
            Some(&detail),
        );
        print_line(
            "  section_hdr",
            store.section_header_bytes,
            store.total_bytes,
            None,
        );
        if store.dictionary_bytes > 0 {
            print_line(
                "  dictionaries",
                store.dictionary_bytes,
                store.total_bytes,
                None,
            );
        }
        print_line(
            "  payload",
            store.group_payload_bytes,
            store.total_bytes,
            None,
        );
        print_line(
            "    group_hdr",
            store.group_header_bytes,
            store.group_payload_bytes,
            None,
        );
        print_line(
            "    id_lane",
            store.ids_bytes,
            store.group_payload_bytes,
            None,
        );
        print_line(
            "    header_lane",
            store.headers_bytes,
            store.group_payload_bytes,
            None,
        );
        print_line(
            "    record_meta",
            store.record_metadata_bytes,
            store.group_payload_bytes,
            None,
        );
        print_line(
            "    seq_meta",
            store.sequence_metadata_bytes,
            store.group_payload_bytes,
            None,
        );
        print_line(
            "    seq_chunk_tbl",
            store.sequence_chunk_metadata_bytes,
            store.group_payload_bytes,
            None,
        );
        print_line(
            "    seq_payload",
            store.sequence_payload_bytes,
            store.group_payload_bytes,
            None,
        );
        if store.quality_chunk_metadata_bytes > 0
            || store.quality_payload_bytes > 0
        {
            print_line(
                "    qual_chunk_tbl",
                store.quality_chunk_metadata_bytes,
                store.group_payload_bytes,
                None,
            );
            print_line(
                "    qual_payload",
                store.quality_payload_bytes,
                store.group_payload_bytes,
                None,
            );
        }
        if store.ordinal_length_index_bytes > 0 {
            let detail = format!(
                "logical={} fixed_pages={} packed_pages={}",
                store.ordinal_length_logical_bytes,
                store.ordinal_length_fixed_pages,
                store.ordinal_length_packed_pages,
            );
            print_line(
                "  ordinal_lens",
                store.ordinal_length_index_bytes,
                store.total_bytes,
                Some(&detail),
            );
            print_line(
                "    payload",
                store.ordinal_length_payload_bytes,
                store.ordinal_length_index_bytes,
                None,
            );
            print_line(
                "    directory",
                store.ordinal_length_directory_bytes,
                store.ordinal_length_index_bytes,
                None,
            );
            print_line(
                "    footer",
                store.ordinal_length_footer_bytes,
                store.ordinal_length_index_bytes,
                None,
            );
        }
        print_line(
            "  group_table",
            store.group_table_bytes,
            store.total_bytes,
            None,
        );
        print_line(
            "  hash_header",
            store.hash_header_bytes,
            store.total_bytes,
            None,
        );
        print_line(
            "  hash_buckets",
            store.hash_bucket_bytes,
            store.total_bytes,
            None,
        );
        print_line(
            "  hash_entries",
            store.hash_entry_bytes,
            store.total_bytes,
            None,
        );
        if store.accounting_footer_bytes > 0 {
            print_line(
                "  accounting",
                store.accounting_footer_bytes,
                store.total_bytes,
                None,
            );
        }
        if store.residual_bytes > 0 {
            print_line(
                "  residual",
                store.residual_bytes,
                store.total_bytes,
                None,
            );
        }
    }

    print_line("accounted", stats.accounted_bytes, stats.file_bytes, None);
    if stats.residual_bytes > 0 {
        print_line("residual", stats.residual_bytes, stats.file_bytes, None);
    }

    Ok(())
}

fn log_sfasta_stats_debug(path: &Path)
{
    if !log::log_enabled!(log::Level::Debug) {
        return;
    }

    let stats = match inspect_sfasta_file(path) {
        Ok(stats) => stats,
        Err(reason) => {
            log::debug!(
                "Unable to inspect newly written sfasta {}: {}",
                path.display(),
                reason
            );
            return;
        }
    };

    log::debug!(
        "SFASTA size accounting for {}: total={} accounted={} residual={}",
        path.display(),
        stats.file_bytes,
        stats.accounted_bytes,
        stats.residual_bytes
    );
    log::debug!("  header={}", stats.header_bytes);

    let log_store = |label: &str, store: &BlockStoreStats| {
        log::debug!(
            "  {} total={} payload={} blk_index={} rec_index={} header={} blocks={} block_size={} compression={:?}",
            label,
            store.total_bytes,
            store.block_data_bytes,
            store.block_index_bytes,
            store.record_index_bytes,
            store.header_bytes,
            store.block_count,
            store.block_size,
            store.compression.compression_type
        );
    };

    if let Some(store) = &stats.sequences {
        log_store("sequence", store);
    }
    if let Some(store) = &stats.scores {
        log_store("scores", store);
    }
    if let Some(store) = &stats.headers {
        log_store("headers", store);
    }
    if let Some(store) = &stats.masking {
        log_store("masking", store);
    }
    if let Some(store) = &stats.ids {
        log::debug!(
            "  ids total={} entries={} page_count={} page_target={} restart_interval={}",
            store.total_bytes,
            store.entries,
            store.page_count,
            store.page_target_records,
            store.restart_interval
        );
    }
    if let Some(store) = &stats.seqlocs {
        log::debug!(
            "  seqlocs total={} payload={} index={} entries={} page_count={} page_target={} restart_interval={} compression={:?} fixed_layouts={} covered={} table_bytes={} ref_bytes={} avoided_loc_bytes={}",
            store.total_bytes,
            store.payload_bytes,
            store.index_bytes,
            store.entries,
            store.page_count,
            store.page_target_records,
            store.restart_interval,
            store.compression.compression_type,
            store.fixed_layouts.layout_count,
            store.fixed_layouts.records_covered,
            store.fixed_layout_table_bytes,
            store.fixed_layouts.ref_bytes,
            store.fixed_layouts.avoided_loc_bytes,
        );
    }
    if let Some(index) = &stats.id_index {
        log::debug!(
            "  id_index total={} pages={} metadata={} entries={} page_count={}",
            index.total_bytes,
            index.page_bytes,
            index.metadata_bytes,
            index.entries,
            index.page_count
        );
    }
    if let Some(store) = &stats.record_groups {
        log::debug!(
            "  record_groups total={} accounted={} residual={} entries={} groups={} section_header={} dictionaries={} payload={} group_table={} hash_header={} hash_buckets={} hash_entries={}",
            store.total_bytes,
            store.accounted_bytes,
            store.residual_bytes,
            store.entries,
            store.groups,
            store.section_header_bytes,
            store.dictionary_bytes,
            store.group_payload_bytes,
            store.group_table_bytes,
            store.hash_header_bytes,
            store.hash_bucket_bytes,
            store.hash_entry_bytes,
        );
        log::debug!(
            "    group_header={} ids={} headers={} record_metadata={} sequence_metadata={} sequence_chunk_metadata={} sequence_payload={} quality_chunk_metadata={} quality_payload={}",
            store.group_header_bytes,
            store.ids_bytes,
            store.headers_bytes,
            store.record_metadata_bytes,
            store.sequence_metadata_bytes,
            store.sequence_chunk_metadata_bytes,
            store.sequence_payload_bytes,
            store.quality_chunk_metadata_bytes,
            store.quality_payload_bytes,
        );
        if store.ordinal_length_index_bytes > 0 {
            log::debug!(
                "    ordinal_lengths={} payload={} directory={} footer={} logical={} fixed_pages={} packed_pages={}",
                store.ordinal_length_index_bytes,
                store.ordinal_length_payload_bytes,
                store.ordinal_length_directory_bytes,
                store.ordinal_length_footer_bytes,
                store.ordinal_length_logical_bytes,
                store.ordinal_length_fixed_pages,
                store.ordinal_length_packed_pages,
            );
        }
    }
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

fn write_faidx_record<W: Write>(
    output: &mut W,
    query: &str,
    sequence: &Sequence,
    line_length: usize,
) -> std::io::Result<()>
{
    write!(output, ">{query}")?;
    if let Some(header) = &sequence.header {
        write!(output, " {}", String::from_utf8_lossy(header))?;
    }
    output.write_all(b"\n")?;
    if let Some(bases) = &sequence.sequence {
        let mut write_line = |line: &[u8]| {
            if line.is_ascii() {
                output.write_all(line)?;
            } else {
                output.write_all(String::from_utf8_lossy(line).as_bytes())?;
            }
            output.write_all(b"\n")
        };
        let mut chunks = bases.chunks_exact(line_length);
        for line in chunks.by_ref() {
            write_line(line)?;
        }
        write_line(chunks.remainder())
    } else {
        output.write_all(b"\n")
    }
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

enum ViewRange
{
    Records
    {
        start: usize, end: usize
    },
    FastaBases
    {
        ordinal: u32,
        bases: std::ops::Range<u32>,
    },
}

struct ViewJob
{
    range: ViewRange,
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
        let result = match (job.range, &mut local, format) {
            (
                ViewRange::Records { start, end },
                ViewReader::Parsed(local),
                ViewOutputFormat::Fasta { line_length },
            ) => local
                .write_fasta_range(&mut writer, start, end, line_length)
                .map_err(|reason| reason.to_string()),
            (
                ViewRange::Records { start, end },
                ViewReader::Parsed(local),
                ViewOutputFormat::Fastq,
            ) => local
                .write_fastq_range(&mut writer, start, end)
                .map_err(|reason| reason.to_string()),
            (
                ViewRange::Records { start, end },
                ViewReader::RecordGroups { input, store },
                ViewOutputFormat::Fasta { line_length },
            ) => store
                .write_fasta_range(input, &mut writer, start, end, line_length)
                .map_err(|reason| reason.to_string()),
            (
                ViewRange::Records { start, end },
                ViewReader::RecordGroups { input, store },
                ViewOutputFormat::Fastq,
            ) => store
                .write_fastq_range(input, &mut writer, start, end)
                .map_err(|reason| reason.to_string()),
            (
                ViewRange::FastaBases { ordinal, bases },
                ViewReader::RecordGroups { input, store },
                ViewOutputFormat::Fasta { line_length },
            ) => store
                .write_fasta_record_fragment(
                    input,
                    &mut writer,
                    ordinal,
                    bases,
                    line_length,
                )
                .map_err(|reason| reason.to_string()),
            (ViewRange::FastaBases { .. }, _, _) => {
                Err("FASTA fragments require a record-group FASTA export"
                    .to_owned())
            }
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
    ranges: Vec<ViewRange>,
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
            let Some(range) = ranges.next() else {
                break;
            };
            let (output_tx, output_rx) =
                bounded(PARALLEL_VIEW_BUFFERED_CHUNKS_PER_JOB);
            if jobs_tx
                .send(ViewJob {
                    range,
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

        if let Some(range) = ranges.next() {
            let (output_tx, output_rx) =
                bounded(PARALLEL_VIEW_BUFFERED_CHUNKS_PER_JOB);
            if jobs_tx
                .send(ViewJob {
                    range,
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

fn fixed_view_ordinal_ranges(total: usize) -> Vec<ViewRange>
{
    (0..total)
        .step_by(PARALLEL_VIEW_RECORDS_PER_JOB)
        .map(|start| ViewRange::Records {
            start,
            end: start
                .saturating_add(PARALLEL_VIEW_RECORDS_PER_JOB)
                .min(total),
        })
        .collect()
}

fn coalesce_view_group_ranges(
    groups: impl Iterator<Item = (std::ops::Range<usize>, u32)>,
    format: ViewOutputFormat,
) -> Vec<ViewRange>
{
    // Use approximately one worker queue of sequence data per job.
    const BASES_PER_JOB: u32 = 4 * 1024 * 1024;
    let mut jobs = Vec::new();
    let mut start = 0;
    let mut end = 0;
    let mut bases = 0u32;
    for (group, sequence_bytes) in groups {
        debug_assert_eq!(group.start, end);
        if matches!(format, ViewOutputFormat::Fasta { .. })
            && group.len() == 1
            && sequence_bytes > BASES_PER_JOB
        {
            if start < end {
                jobs.push(ViewRange::Records { start, end });
            }
            for offset in (0..sequence_bytes).step_by(BASES_PER_JOB as usize) {
                jobs.push(ViewRange::FastaBases {
                    ordinal: group.start as u32,
                    bases: offset
                        ..offset
                            .saturating_add(BASES_PER_JOB)
                            .min(sequence_bytes),
                });
            }
            end = group.end;
            start = end;
            bases = 0;
            continue;
        }
        end = group.end;
        bases = bases.saturating_add(sequence_bytes);
        if bases >= BASES_PER_JOB
            || end - start >= PARALLEL_VIEW_RECORDS_PER_JOB
        {
            jobs.push(ViewRange::Records { start, end });
            start = end;
            bases = 0;
        }
    }
    if start < end {
        jobs.push(ViewRange::Records { start, end });
    }
    jobs
}

#[cfg(test)]
#[test]
fn chromosome_jobs_cover_each_base_and_keep_fastq_records_whole()
{
    let block = 4 * 1024 * 1024;
    let groups = [(0..3, 27), (3..4, 2 * block + 1), (4..6, 80)];
    let jobs = coalesce_view_group_ranges(
        groups.clone().into_iter(),
        ViewOutputFormat::Fasta { line_length: 80 },
    );
    assert!(matches!(
        jobs.as_slice(),
        [
            ViewRange::Records { start: 0, end: 3 },
            ViewRange::FastaBases { ordinal: 3, bases: a },
            ViewRange::FastaBases { ordinal: 3, bases: b },
            ViewRange::FastaBases { ordinal: 3, bases: c },
            ViewRange::Records { start: 4, end: 6 },
        ] if a == &(0..block) && b == &(block..2 * block)
            && c == &(2 * block..2 * block + 1)
    ));
    assert!(matches!(
        coalesce_view_group_ranges(groups.into_iter(), ViewOutputFormat::Fastq).as_slice(),
        [ViewRange::Records { start: 0, end: 4 }, ViewRange::Records { start: 4, end: 6 }]
    ));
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
    let format = if fastq {
        ViewOutputFormat::Fastq
    } else {
        ViewOutputFormat::Fasta { line_length }
    };
    let parallel_ranges = if threads > 1 {
        if let Some(record_groups) = sfasta.record_groups.as_ref() {
            coalesce_view_group_ranges(
                record_groups.group_ranges_with_sequence_bytes(),
                format,
            )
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

// NOTE: Set metadata
// NOTE: Set masking option
// NOTE: Set block sizes, index compression type, etc...
fn select_single_option<T: Copy>(
    options: &[(bool, T, &'static str)],
    description: &str,
) -> Result<Option<(T, &'static str)>, String>
{
    let selected = options
        .iter()
        .filter(|(enabled, _, _)| *enabled)
        .map(|(_, value, name)| (*value, *name))
        .collect::<Vec<_>>();
    if selected.len() > 1 {
        let names = selected
            .iter()
            .map(|(_, name)| *name)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "Choose at most one {description}; selected {names}"
        ));
    }
    Ok(selected.into_iter().next())
}

fn built_in_compression_profile(
    kind: CompressionProfileKind,
) -> CompressionProfile
{
    match kind {
        CompressionProfileKind::Default => CompressionProfile::preset_default(),
        CompressionProfileKind::DefaultDna => CompressionProfile::default_dna(),
        CompressionProfileKind::Fast => CompressionProfile::fast(),
        CompressionProfileKind::Fastest => CompressionProfile::fastest(),
        CompressionProfileKind::Small => CompressionProfile::small(),
        CompressionProfileKind::Smallest => CompressionProfile::smallest(),
        CompressionProfileKind::Archive => CompressionProfile::archive(),
        CompressionProfileKind::ArchiveXz => CompressionProfile::archive_xz(),
        CompressionProfileKind::ArchiveDna => CompressionProfile::archive_dna(),
        CompressionProfileKind::ArchiveDnaRans => {
            CompressionProfile::archive_dna_rans()
        }
        CompressionProfileKind::Custom => {
            unreachable!("custom profiles are loaded from YAML")
        }
    }
}

fn validate_conversion_destination(
    input: &Path,
    destination: &Path,
    temp_dir: Option<&Path>,
) -> CliResult
{
    if destination.as_os_str().is_empty() {
        return Err("Output path must not be empty".to_string());
    }
    if destination.is_dir() {
        return Err(format!(
            "Output path is a directory: {}",
            destination.display()
        ));
    }

    let destination_dir = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let destination_dir_metadata =
        fs::metadata(destination_dir).map_err(|reason| {
            format!(
                "Unable to access output directory {}: {reason}",
                destination_dir.display()
            )
        })?;
    if !destination_dir_metadata.is_dir() {
        return Err(format!(
            "Output parent is not a directory: {}",
            destination_dir.display()
        ));
    }

    if let Some(temp_dir) = temp_dir {
        match fs::metadata(temp_dir) {
            Ok(metadata) if !metadata.is_dir() => {
                return Err(format!(
                    "Temporary output path is not a directory: {}",
                    temp_dir.display()
                ));
            }
            Ok(_) => {}
            Err(reason) if reason.kind() == std::io::ErrorKind::NotFound => {}
            Err(reason) => {
                return Err(format!(
                    "Unable to access temporary output directory {}: {reason}",
                    temp_dir.display()
                ));
            }
        }
    }

    let input_canonical = fs::canonicalize(input)
        .map_err(|reason| format!("Unable to resolve input path: {reason}"))?;
    match fs::canonicalize(destination) {
        Ok(destination_canonical)
            if destination_canonical == input_canonical =>
        {
            return Err("Input and output paths must be different".to_string());
        }
        Ok(_) => {}
        Err(reason) if reason.kind() == std::io::ErrorKind::NotFound => {}
        Err(reason) => {
            return Err(format!("Unable to resolve output path: {reason}"));
        }
    }

    #[cfg(unix)]
    if let Ok(destination_metadata) = fs::metadata(destination) {
        use std::os::unix::fs::MetadataExt;

        let input_metadata = fs::metadata(input)
            .map_err(|reason| format!("Unable to inspect input: {reason}"))?;
        if input_metadata.dev() == destination_metadata.dev()
            && input_metadata.ino() == destination_metadata.ino()
        {
            return Err("Input and output paths must be different".to_string());
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn convert(
    fasta_filename: &str,
    output: Option<PathBuf>,
    temp_dir: Option<PathBuf>,
    sequence_only: bool,
    raw_sequences: bool,
    experimental_quality_rans2: bool,
    experimental_quality_rans2_representative: bool,
    threads: usize,
    noindex: bool,
    fast: bool,
    default_dna: bool,
    fastest: bool,
    small: bool,
    smallest: bool,
    archive: bool,
    archive_xz: bool,
    archive_dna: bool,
    archive_dna_rans: bool,
    profile: Option<String>,
    rg_compact: bool,
    rg_balanced: bool,
    rg_random: bool,
    rg_adaptive: bool,
    rg_fast_random: bool,
    blocksize: Option<u32>,
    zstd: bool,
    lz4: bool,
    xz: bool,
    brotli: bool,
    snappy: bool,
    gzip: bool,
    bzip2: bool,
    openzl: bool,
    nocompression: bool,
    level: Option<i8>,
    dict: bool,
    dict_samples: u64,
    dict_size: u64,
    metadata: Option<String>,
    parse_buffer_kb: Option<usize>,
) -> CliResult
{
    if threads == 0 {
        return Err("--threads must be at least 1".to_string());
    }

    let base_profile = select_single_option(
        &[
            (fast, CompressionProfileKind::Fast, "--fast"),
            (
                default_dna,
                CompressionProfileKind::DefaultDna,
                "--default-dna",
            ),
            (fastest, CompressionProfileKind::Fastest, "--fastest"),
            (small, CompressionProfileKind::Small, "--small"),
            (smallest, CompressionProfileKind::Smallest, "--smallest"),
            (archive, CompressionProfileKind::Archive, "--archive"),
            (
                archive_xz,
                CompressionProfileKind::ArchiveXz,
                "--archive-xz",
            ),
            (
                archive_dna,
                CompressionProfileKind::ArchiveDna,
                "--archive-dna",
            ),
            (
                archive_dna_rans,
                CompressionProfileKind::ArchiveDnaRans,
                "--archive-dna-rans",
            ),
        ],
        "base compression profile",
    )?;
    if profile.is_some() {
        if let Some((_, name)) = base_profile {
            return Err(format!(
                "Choose at most one base compression profile; --profile cannot be combined with {name}"
            ));
        }
    }

    let record_group_layout = select_single_option(
        &[
            (rg_compact, RecordGroupPreset::Compact, "--rg-compact"),
            (rg_balanced, RecordGroupPreset::Balanced, "--rg-balanced"),
            (rg_random, RecordGroupPreset::Random, "--rg-random"),
            (rg_adaptive, RecordGroupPreset::Adaptive, "--rg-adaptive"),
            (
                rg_fast_random,
                RecordGroupPreset::FastRandom,
                "--rg-fast-random",
            ),
        ],
        "record-group layout preset",
    )?;

    let manual_codec = select_single_option(
        &[
            (zstd, CompressionType::ZSTD, "--zstd"),
            (lz4, CompressionType::LZ4, "--lz4"),
            (xz, CompressionType::XZ, "--xz"),
            (brotli, CompressionType::BROTLI, "--brotli"),
            (snappy, CompressionType::SNAPPY, "--snappy"),
            (gzip, CompressionType::GZIP, "--gzip"),
            (bzip2, CompressionType::BZIP2, "--bzip2"),
            (openzl, CompressionType::OpenZL, "--openzl"),
            (nocompression, CompressionType::NONE, "--nocompression"),
        ],
        "manual compression codec",
    )?;
    if level.is_some() && manual_codec.is_none() {
        return Err(
            "--level requires exactly one manual compression codec flag"
                .to_string(),
        );
    }

    let mut compression_profile = if let Some(profile_path) = profile.as_ref() {
        let yaml = std::fs::read_to_string(profile_path).map_err(|reason| {
            format!("Unable to read profile file: {reason}")
        })?;
        yaml_serde::from_str(&yaml)
            .map_err(|reason| format!("Unable to parse profile: {reason}"))?
    } else if let Some((kind, name)) = base_profile {
        log::info!(
            "Using {} compression profile",
            name.trim_start_matches("--")
        );
        built_in_compression_profile(kind)
    } else {
        CompressionProfile::preset_default()
    };

    if let Some((layout, name)) = record_group_layout {
        log::info!(
            "Applying {} record-group geometry; preserving base-profile lane policies",
            name.trim_start_matches("--rg-")
        );
        compression_profile.apply_record_group_layout(layout);
    }

    if let Some((codec, name)) = manual_codec {
        let level = level.unwrap_or_else(|| codec.default_compression_level());
        log::info!(
            "Applying {name} level {level} to all stores; preserving profile geometry and reversible transforms"
        );
        compression_profile.override_codecs(codec, level);
    }

    if !experimental_quality_rans2
        && !experimental_quality_rans2_representative
        && compression_profile.record_groups.qualities.compression_type
            == CompressionType::Rans
        && !CompressionType::rans_available()
    {
        return Err(
            "rANS quality compression requires a Unix build with the rans feature"
                .to_string(),
        );
    }

    let metadata =
        if let Some(metadata_path) = metadata.as_ref() {
            let yaml =
                std::fs::read_to_string(metadata_path).map_err(|reason| {
                    format!("Unable to read metadata file: {reason}")
                })?;
            Some(yaml_serde::from_str(&yaml).map_err(|reason| {
                format!("Unable to parse metadata: {reason}")
            })?)
        } else {
            None
        };

    if let Some(size) = blocksize {
        if u64::from(size) * 1024 >= u64::from(u32::MAX) {
            return Err("Block size too large".to_string());
        }
    }
    let parse_buffer_bytes = parse_buffer_kb
        .map(|size| size.checked_mul(1024).ok_or("Parse buffer size overflow"))
        .transpose()?;
    let dict_size_bytes = if dict {
        Some(
            dict_size
                .checked_mul(1024)
                .ok_or("Dictionary size overflow")?,
        )
    } else {
        None
    };

    let input_path = Path::new(fasta_filename);
    let output_name =
        output.unwrap_or_else(|| input_path.with_extension("sfasta"));

    let fs_metadata = fs::metadata(fasta_filename)
        .map_err(|reason| format!("Unable to get filesize: {reason}"))?;
    validate_conversion_destination(
        input_path,
        &output_name,
        temp_dir.as_deref(),
    )?;
    let pb = ProgressBar::new(fs_metadata.len());
    let pb = style_pb(pb);

    let (_, buf) = generic_open_file_pb(pb, fasta_filename)?;

    let mut converter = Converter::default();
    converter.with_compression_profile(compression_profile);
    if raw_sequences {
        converter.with_raw_sequences();
    }
    if experimental_quality_rans2 {
        converter.with_experimental_order2_quality();
    }
    converter.with_threads(threads);
    log::info!("Using {} threads", threads);
    if sequence_only {
        log::info!(
            "Omitting identifiers; only ordinal sequence access is available"
        );
        converter.without_identifiers();
    }

    if let Some(metadata) = metadata {
        converter.with_metadata(metadata);
    }

    if let Some(size) = blocksize {
        converter.with_block_size(size as usize);
    }

    if let Some(parse_buffer_bytes) = parse_buffer_bytes {
        converter.with_parse_reader_buffer_bytes(parse_buffer_bytes);
    }

    if let Some(dict_size_bytes) = dict_size_bytes {
        converter.with_dict(dict_samples, dict_size_bytes);
    }

    if noindex {
        log::info!("Building without an ID index");
        converter.without_index();
    }

    converter.maybe_apply_small_file_heuristics(fs_metadata.len());

    let mut in_buf = BufReader::new(buf);

    let (atomic_output, output_file) =
        AtomicOutput::create(&output_name, temp_dir.as_deref()).map_err(
            |reason| {
                format!(
                    "Unable to create conversion staging file for {}: {reason}",
                    output_name.display()
                )
            },
        )?;
    let staging_path = atomic_output.temporary_path().to_path_buf();
    let out_fh = Box::new(std::io::BufWriter::new(output_file));
    let conversion = if experimental_quality_rans2_representative {
        converter.try_convert_with_representative_quality(&mut in_buf, out_fh)
    } else {
        converter.try_convert(&mut in_buf, out_fh)
    };
    let out_fh = conversion.map_err(|reason| {
        format!(
            "Unable to convert {} into staging file {}: {reason}",
            fasta_filename,
            staging_path.display()
        )
    })?;
    let output_file = (*out_fh).into_inner().map_err(|reason| {
        format!(
            "Unable to flush conversion staging file {}: {}",
            staging_path.display(),
            reason.error()
        )
    })?;
    atomic_output.commit(output_file).map_err(|reason| {
        format!(
            "Unable to commit converted output {}: {reason}",
            output_name.display()
        )
    })?;

    log_sfasta_stats_debug(&output_name);
    Ok(())
}

pub fn generic_open_file_pb(
    pb: ProgressBar,
    filename: &str,
) -> CliResult<(usize, indicatif::ProgressBarIter<File>)>
{
    let filesize = fs::metadata(filename)
        .map_err(|_| format!("Unable to open file: {}", filename))?
        .len();

    let file = File::open(filename)
        .map_err(|why| format!("Couldn't open {}: {}", filename, why))?;

    #[cfg(unix)]
    advise_file(
        &file,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
        filename,
    );

    // let mut compressed: bool = false;
    let file = pb.wrap_read(file);

    // let fasta: Box<dyn Read + Send> = if filename.ends_with("gz") {
    // compressed = true;
    // Box::new(flate2::read::MultiGzDecoder::new(file))
    // } else if filename.ends_with("snappy") || filename.ends_with("sz")
    // || filename.ends_with("sfai") { compressed = true;
    // Box::new(snap::read::FrameDecoder::new(file))
    // } else {
    // Box::new(file)
    // };

    Ok((filesize as usize, file))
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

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

use std::{
    collections::VecDeque,
    env,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::Command,
};

use clap::{Parser, Subcommand};
use indicatif::{ProgressBar, ProgressStyle};

use libsfasta::prelude::*;

// const GIT_VERSION: &str = git_version!();

fn style_pb(pb: ProgressBar) -> ProgressBar
{
    let style = ProgressStyle::default_bar()
        .template("[{spinner:.green}] 🧬 {bar:25.green/yellow} {bytes:.cyan}/{total_bytes:.blue} ({eta})")
        .unwrap()
        .progress_chars("█▇▆▅▄▃▂▁  ")
        .tick_chars("ACTGN");
    pb.set_style(style);
    pb
}

fn inspect_incompatible_sfasta_profile(
    input: &str,
    strict: bool,
) -> Result<(), String>
{
    let sfasta = match SfastaParser::open(input) {
        Ok(sfasta) => sfasta,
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

    if sfasta.compression_profile.is_supported() {
        return Ok(());
    }

    let compatibility = sfasta.compression_profile.compatibility_matrix();
    let msg = format!(
        "Input file {input} uses a custom/unknown compression profile: {} ({})",
        sfasta.compression_profile.short_name(),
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

    log::warn!(
        "Input file {input} uses a custom/unknown compression profile: {} ({})",
        sfasta.compression_profile.short_name(),
        compatibility.description
    );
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
enum Commands
{
    /// Adds files to myapp
    View
    {
        input: String,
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
        /// Use async index page fetch path (recommended for random
        /// workloads with many threads).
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
        /// Reject files using unknown compression profiles
        #[clap(long)]
        strict: bool,
    },
    Convert
    {
        input: String,

        /// Number of compression threads (Total usage will be this +
        /// 2, typically)
        #[clap(short, long)]
        #[clap(default_value_t = 4)]
        threads: u8,

        /// Read metadata from a file (YAML format)
        #[clap(long)]
        metadata: Option<String>,

        #[clap(short, long)]
        noindex: bool,

        /// Fast compression profile
        #[clap(long)]
        fast: bool,
        /// Fastest compression profile
        #[clap(long)]
        fastest: bool,
        /// Small compression profile
        #[clap(long)]
        small: bool,
        /// Smallest compression profile
        #[clap(long)]
        smallest: bool,
        /// Archive-oriented XZ compression profile
        #[clap(long)]
        archive_xz: bool,
        /// Archive-oriented compression profile
        #[clap(long)]
        archive: bool,

        /// Use a custom profile (in YAML format)
        #[clap(short, long)]
        profile: Option<String>,

        /// Block size for sequence blocks in kb
        /// 512 (512kbp) is the default
        #[clap(short, long)]
        blocksize: Option<u32>,

        /// Reader buffer size for FASTA/FASTQ parsing in KiB
        #[clap(long)]
        parse_buffer_kb: Option<usize>,

        /// Zstandard compression for all. Prefer to use a profile
        #[clap(long)]
        zstd: bool,

        /// LZ4 compression for all
        #[clap(long)]
        lz4: bool,

        /// XZ compression for all
        #[clap(long)]
        xz: bool,

        /// Brotli compression for all
        #[clap(long)]
        brotli: bool,

        /// Snappy compression for all
        #[clap(long)]
        snappy: bool,

        /// GZIP compression for all
        #[clap(long)]
        gzip: bool,

        /// BZIP2 compression for all
        #[clap(long)]
        bzip2: bool,

        /// OpenZL compression for all
        #[clap(long)]
        openzl: bool,

        /// Disable compression
        #[clap(long)]
        nocompression: bool,

        /// Compression level for all
        #[clap(short, long)]
        level: Option<i8>,

        /// Create a dictionary for the block stores?
        #[clap(long)]
        dict: bool,

        /// Number of sample blocks to take for dictionary training
        #[clap(long)]
        #[clap(default_value_t = 100)]
        dict_samples: u64,

        /// Dict size in kb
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
        input: String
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

    match cli.command {
        Commands::View { input, strict } => view(&input, strict),
        Commands::List { input, strict } => list(&input, strict),
        Commands::Faidx {
            input,
            ids,
            ids_file,
            stdin,
            async_mode,
            threads,
            strict,
        } => faidx(&input, &ids, ids_file, stdin, async_mode, threads, strict),
        Commands::Convert {
            input,
            threads,
            noindex,
            fast,
            fastest,
            small,
            smallest,
            archive,
            archive_xz,
            profile,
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
            threads as usize,
            noindex,
            fast,
            fastest,
            small,
            smallest,
            archive,
            archive_xz,
            profile,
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
        Commands::Stats { input: _ } => unsupported_subcommand("stats"),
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
    }

    // NOTE: command-specific implementations that are not yet
    // available are intentionally disabled in this release.
}

fn unsupported_subcommand(name: &str) -> !
{
    eprintln!("{name} is not implemented in this build");
    std::process::exit(1);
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
    eprintln!("sfa run requires LD_PRELOAD-compatible runtime and is currently supported on Unix only.");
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
) -> Result<(usize, usize), String>
{
    let sfasta_filename = input.to_string();
    let mut missing = 0usize;
    let sequences = SfastaParser::get_sequence_by_ids_parallel(
        &sfasta_filename,
        query_ids,
        threads,
        async_mode,
    )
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
fn faidx(
    input: &str,
    ids: &Vec<String>,
    ids_file: Option<String>,
    stdin_ids: bool,
    async_mode: bool,
    threads: usize,
    strict: bool,
)
{
    if let Err(reason) = inspect_incompatible_sfasta_profile(input, strict) {
        panic!("{reason}");
    }

    let line_length = 60;

    let mut total_queries = 0usize;
    let mut total_missing = 0usize;

    if ids_file.is_none() && !stdin_ids {
        let query_ids = collect_query_ids(ids.to_vec(), ids_file, stdin_ids)
            .unwrap_or_else(|reason| {
                panic!("Unable to collect query IDs: {reason}");
            });
        total_queries = query_ids.len();
        let (_found, missing) = run_faidx_batch(
            input,
            &query_ids,
            threads,
            async_mode,
            line_length,
        )
        .unwrap_or_else(|reason| panic!("{reason}"));
        total_missing = missing;

        if total_missing > 0 {
            eprintln!(
                "warning: {total_missing} / {total_queries} IDs not found"
            );
        }
        let _ = std::io::stdout().lock().flush();
        return;
    }

    if !ids.is_empty() {
        total_queries += ids.len();
        let (_found, missing) = run_faidx_batch(
            input,
            ids.as_slice(),
            threads,
            async_mode,
            line_length,
        )
        .unwrap_or_else(|reason| panic!("Unable to execute faidx: {reason}"));
        total_missing += missing;
    }

    if let Some(path) = ids_file {
        let file = File::open(&path).unwrap_or_else(|reason| {
            panic!("Unable to open ID file {path}: {reason}")
        });
        let mut reader = QueryBatchReader::new(file);
        while let Ok(Some(batch)) =
            reader.next_batch(DEFAULT_FAIDX_QUERY_BATCH_SIZE)
        {
            total_queries += batch.len();
            let (_found, missing) = run_faidx_batch(
                input,
                &batch,
                threads,
                async_mode,
                line_length,
            )
            .unwrap_or_else(|reason| {
                panic!("Unable to process query batch: {reason}")
            });
            total_missing += missing;
        }
    }

    if stdin_ids {
        let stdin = std::io::stdin();
        let stdin = stdin.lock();
        let mut reader = QueryBatchReader::new(stdin);
        while let Ok(Some(batch)) =
            reader.next_batch(DEFAULT_FAIDX_QUERY_BATCH_SIZE)
        {
            total_queries += batch.len();
            let (_found, missing) = run_faidx_batch(
                input,
                &batch,
                threads,
                async_mode,
                line_length,
            )
            .unwrap_or_else(|reason| {
                panic!("Unable to process query batch: {reason}")
            });
            total_missing += missing;
        }
    }

    if total_queries == 0 {
        panic!("No query IDs provided");
    }

    if total_missing > 0 {
        eprintln!("warning: {total_missing} / {total_queries} IDs not found");
    }
    let _ = std::io::stdout().lock().flush();
}

fn format_faidx_record(
    query: &str,
    sequence: &Sequence,
    line_length: usize,
) -> String
{
    let mut out = String::new();
    let header = sequence.header.as_ref().map_or_else(String::new, |header| {
        format!(" {}", std::str::from_utf8(header).unwrap())
    });

    out.push('>');
    out.push_str(query);
    out.push_str(&header);
    out.push('\n');
    if let Some(sequence) = &sequence.sequence {
        let iter = sequence.chunks_exact(line_length);
        let remainder = iter.remainder();
        iter.for_each(|chunk| {
            out.push_str(std::str::from_utf8(chunk).unwrap());
            out.push('\n');
        });
        out.push_str(std::str::from_utf8(remainder).unwrap());
        out.push('\n');
    } else {
        out.push('\n');
    }

    out
}

// NOTE: Line length is currently fixed in this path.
fn view(input: &str, strict: bool)
{
    if let Err(reason) = inspect_incompatible_sfasta_profile(input, strict) {
        panic!("{reason}");
    }

    let sfasta_filename = input;

    let in_buf = File::open(sfasta_filename).expect("Unable to open file");

    #[cfg(unix)]
    nix::fcntl::posix_fadvise(
        &in_buf,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
    )
    .expect("Fadvise Failed");

    let mut sfasta =
        SfastaParser::open_from_buffer(BufReader::new(in_buf)).unwrap();

    if sfasta.seqlocs.is_none() {
        panic!("File is empty or corrupt");
    }

    let line_length = 80usize;

    let stdout = std::io::stdout().lock();
    let mut stdout = std::io::BufWriter::new(stdout);

    sfasta.get_seqlocs().unwrap();

    for i in 0..sfasta.len() {
        let Some(seqloc) = sfasta.get_seqloc(i).unwrap() else {
            continue;
        };

        let Some(sequence) = sfasta.get_sequence_by_seqloc(&seqloc).unwrap()
        else {
            continue;
        };

        let query =
            String::from_utf8_lossy(sequence.id.as_deref().unwrap_or(&[]))
                .to_string();
        stdout.write_all(b">").unwrap();
        stdout.write_all(query.as_bytes()).unwrap();
        if let Some(header) = sequence.header {
            stdout.write_all(b" ").unwrap();
            stdout.write_all(&header).unwrap();
        }
        stdout.write_all(b"\n").unwrap();

        if let Some(sequence_bytes) = sequence.sequence {
            let chunks = sequence_bytes.chunks_exact(line_length);
            let remainder = chunks.remainder();
            chunks.for_each(|chunk| {
                stdout.write_all(chunk).unwrap();
                stdout.write_all(b"\n").unwrap();
            });
            if !remainder.is_empty() {
                stdout.write_all(remainder).unwrap();
                stdout.write_all(b"\n").unwrap();
            }
        } else {
            stdout.write_all(b"\n").unwrap();
        }
    }

    stdout.flush().expect("Unable to flush stdout buffer");
}

fn list(input: &str, strict: bool)
{
    if let Err(reason) = inspect_incompatible_sfasta_profile(input, strict) {
        panic!("{reason}");
    }

    let sfasta_filename = input;

    let in_buf = File::open(sfasta_filename).expect("Unable to open file");

    #[cfg(unix)]
    nix::fcntl::posix_fadvise(
        &in_buf,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
    )
    .expect("Fadvise Failed");

    let in_buf = BufReader::new(in_buf);
    let mut sfasta = SfastaParser::open_from_buffer(in_buf).unwrap();

    if sfasta.seqlocs.is_none() {
        panic!("File is empty of corrupt");
    }

    for i in 0..sfasta.len() {
        let seqloc = match sfasta.get_seqloc(i) {
            Ok(Some(x)) => x,
            Ok(None) => panic!("No SeqLoc found"),
            Err(_) => panic!("Unable to fetch seqloc"),
        }
        .clone();
        let id = &sfasta.get_id(seqloc.get_ids()).unwrap();
        println!("{}", id);
    }
}

// NOTE: Set metadata
// NOTE: Set masking option
// NOTE: Set block sizes, index compression type, etc...
fn convert(
    fasta_filename: &str,
    threads: usize,
    noindex: bool,
    fast: bool,
    fastest: bool,
    small: bool,
    smallest: bool,
    archive: bool,
    archive_xz: bool,
    profile: Option<String>,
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
)
{
    let fs_metadata =
        fs::metadata(fasta_filename).expect("Unable to get filesize");
    let pb = ProgressBar::new(fs_metadata.len());
    let pb = style_pb(pb);

    let path = Path::new(fasta_filename);
    let output_name = path.with_extension("sfasta");
    let output = match File::create(output_name) {
        Err(why) => panic!("couldn't create: {}", why),
        Ok(file) => file,
    };

    let buf = generic_open_file_pb(pb, fasta_filename);
    let buf = buf.1;

    let mut converter = Converter::default();
    converter.with_threads(threads);
    log::info!("Using {} threads", threads);

    if fast {
        log::info!("Using fast compression profile");
        let profile = CompressionProfile::fast();
        converter.with_compression_profile(profile);
    }
    if fastest {
        log::info!("Using fastest compression profile");
        let profile = CompressionProfile::fastest();
        converter.with_compression_profile(profile);
    }
    if small {
        log::info!("Using small compression profile");
        let profile = CompressionProfile::small();
        converter.with_compression_profile(profile);
    }
    if smallest {
        log::info!("Using smallest compression profile");
        let profile = CompressionProfile::smallest();
        converter.with_compression_profile(profile);
    }
    if archive_xz {
        log::info!("Using archive-xz compression profile");
        let profile = CompressionProfile::archive_xz();
        converter.with_compression_profile(profile);
    }
    if archive {
        log::info!("Using archive compression profile");
        let profile = CompressionProfile::archive();
        converter.with_compression_profile(profile);
    }

    if profile.is_some() {
        let profile = profile.as_ref().unwrap();
        let profile = std::fs::read_to_string(profile)
            .expect("Unable to read profile file");
        let profile: CompressionProfile =
            serde_yml::from_str(&profile).expect("Unable to parse profile");
        converter.with_compression_profile(profile);
    }

    if metadata.is_some() {
        let metadata = metadata.as_ref().unwrap();
        let metadata = std::fs::read_to_string(metadata)
            .expect("Unable to read metadata file");
        let metadata: Metadata =
            serde_yml::from_str(&metadata).expect("Unable to parse metadata");
        converter.with_metadata(metadata);
    }

    let mut compression_type = CompressionType::default();

    let mut compression_set = false;
    if zstd {
        compression_type = CompressionType::ZSTD;
        compression_set = true;
    }
    if xz {
        compression_type = CompressionType::XZ;
        if compression_set {
            log::warn!("Multiple compression types specified -- Using XZ");
        }
        compression_set = true;
    }
    if brotli {
        compression_type = CompressionType::BROTLI;
        if compression_set {
            log::warn!("Multiple compression types specified -- Using Brotli");
        }
        compression_set = true;
    }
    if gzip {
        println!("🤨");
        compression_type = CompressionType::GZIP;
        if compression_set {
            log::warn!("Multiple compression types specified -- Using Gzip");
        }
        compression_set = true;
    }
    if snappy {
        compression_type = CompressionType::SNAPPY;
        if compression_set {
            log::warn!("Multiple compression types specified -- Using Snappy");
        }
        compression_set = true;
    }
    if nocompression {
        compression_type = CompressionType::NONE;
        if compression_set {
            log::warn!("Multiple compression types specified -- Using None");
        }
        compression_set = true;
    }
    if bzip2 {
        compression_type = CompressionType::BZIP2;
        if compression_set {
            log::warn!("Multiple compression types specified -- Using Bzip2");
        }
        compression_set = true;
    }
    if openzl {
        compression_type = CompressionType::OpenZL;
        if compression_set {
            log::warn!("Multiple compression types specified -- Using OpenZL");
        }
        compression_set = true;
    }
    if lz4 {
        compression_type = CompressionType::LZ4;
        if compression_set {
            log::warn!("Multiple compression types specified -- Using LZ4");
        }
        compression_set = true;
    }

    if compression_set {
        let level = match level {
            Some(x) => x,
            None => compression_type.default_compression_level(),
        };

        converter.with_compression(compression_type, level);

        // If any profiles were set, issue a warning that they were overridden
        if fast
            || fastest
            || small
            || smallest
            || archive
            || archive_xz
            || profile.is_some()
        {
            log::warn!(
                "Compression profile overridden by manual compression settings"
            );
        }
    }

    if let Some(size) = blocksize {
        if size as usize * 1024 > u32::MAX as usize {
            panic!("Block size too large");
        }
        converter.with_block_size(size as usize);
    }

    if let Some(parse_buffer_kb) = parse_buffer_kb {
        converter.with_parse_reader_buffer_bytes(
            parse_buffer_kb
                .checked_mul(1024)
                .expect("Parse buffer size overflow"),
        );
    }

    if dict {
        converter.with_dict(dict_samples, dict_size * 1024);
    }

    if noindex {
        log::info!("Building without an ID index");
        converter.without_index();
    }

    converter.maybe_apply_small_file_heuristics(fs_metadata.len());

    let mut in_buf = BufReader::new(buf);

    let out_fh = Box::new(std::io::BufWriter::new(output));

    let _out_fh = converter.convert(&mut in_buf, out_fh);
}

pub fn generic_open_file_pb(
    pb: ProgressBar,
    filename: &str,
) -> (usize, indicatif::ProgressBarIter<File>)
{
    let filesize = fs::metadata(filename)
        .unwrap_or_else(|_| {
            panic!("{}", &format!("Unable to open file: {}", filename))
        })
        .len();

    let file = match File::open(filename) {
        Err(why) => panic!("Couldn't open {}: {}", filename, why),
        Ok(file) => file,
    };

    #[cfg(unix)]
    nix::fcntl::posix_fadvise(
        &file,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
    )
    .expect("Fadvise Failed");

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

    (filesize as usize, file)
}

pub fn generic_open_file(filename: &str)
    -> (usize, bool, Box<dyn Read + Send>)
{
    let filesize = fs::metadata(filename)
        .unwrap_or_else(|_| {
            panic!("{}", &format!("Unable to open file: {}", filename))
        })
        .len();

    let file = match File::open(filename) {
        Err(why) => panic!("Couldn't open {}: {}", filename, why),
        Ok(file) => file,
    };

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

    (filesize as usize, compressed, fasta)
}

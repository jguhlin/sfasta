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

use clap::{Parser, Subcommand, ValueEnum};
use indicatif::{ProgressBar, ProgressStyle};

use libsfasta::{conversion::PagedStoreGeometry, prelude::*};

type CliResult<T = ()> = Result<T, String>;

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

#[derive(Clone, Debug, ValueEnum)]
enum PageGeometryMode
{
    Random,
    Balanced,
    Archive,
}

#[derive(Subcommand)]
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
        /// DNA-oriented default profile using masked 2-bit packing
        #[clap(long)]
        default_dna: bool,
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
        /// Archive-oriented DNA compression profile using masked
        /// 2-bit packing
        #[clap(long)]
        archive_dna: bool,
        /// Archive-oriented compression profile
        #[clap(long)]
        archive: bool,

        /// Use a custom profile (in YAML format)
        #[clap(short, long)]
        profile: Option<String>,

        /// Use compact record-group layout for best size and linear
        /// output
        #[clap(long)]
        rg_compact: bool,

        /// Use balanced record-group layout for default random/linear
        /// tradeoff
        #[clap(long)]
        rg_balanced: bool,

        /// Use random-access record-group layout
        #[clap(long)]
        rg_random: bool,

        /// Use fast random-access record-group layout with larger
        /// files
        #[clap(long)]
        rg_fast_random: bool,

        /// Block size for sequence blocks in kb
        /// 512 (512kbp) is the default
        #[clap(short, long)]
        blocksize: Option<u32>,

        /// Reader buffer size for FASTA/FASTQ parsing in KiB
        #[clap(long)]
        parse_buffer_kb: Option<usize>,

        /// Minimum contiguous same-length run before fixed-layout
        /// SeqLoc compaction is used. Set to 0 to disable.
        #[clap(long, default_value_t = 32)]
        fixed_layout_min_run: usize,

        /// Named page-geometry policy for SeqLoc and ordinal-ID paged
        /// stores. Explicit numeric page/restart flags
        /// override this.
        #[clap(long, value_enum)]
        page_geometry: Option<PageGeometryMode>,

        /// SeqLoc page target in records.
        #[clap(long)]
        seqlocs_page_target_records: Option<usize>,

        /// SeqLoc restart interval in records.
        #[clap(long)]
        seqlocs_restart_interval: Option<usize>,

        /// Ordinal ID page target in records.
        #[clap(long)]
        ordinal_id_page_target_records: Option<usize>,

        /// Ordinal ID restart interval in records.
        #[clap(long)]
        ordinal_id_restart_interval: Option<usize>,

        /// ID index B+ tree leaf order.
        #[clap(long)]
        id_index_order: Option<usize>,

        /// ID index B+ tree internal branch factor.
        #[clap(long)]
        id_index_branch_factor: Option<usize>,

        /// ID index front-coded restart interval.
        #[clap(long)]
        id_index_front_coded_restart: Option<usize>,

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
            line_length,
            no_wrap,
            strict,
        ),
        Commands::Convert {
            input,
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
            profile,
            rg_compact,
            rg_balanced,
            rg_random,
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
            fixed_layout_min_run,
            page_geometry,
            seqlocs_page_target_records,
            seqlocs_restart_interval,
            ordinal_id_page_target_records,
            ordinal_id_restart_interval,
            id_index_order,
            id_index_branch_factor,
            id_index_front_coded_restart,
        } => convert(
            &input,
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
            profile,
            rg_compact,
            rg_balanced,
            rg_random,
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
            fixed_layout_min_run,
            page_geometry,
            seqlocs_page_target_records,
            seqlocs_restart_interval,
            ordinal_id_page_target_records,
            ordinal_id_restart_interval,
            id_index_order,
            id_index_branch_factor,
            id_index_front_coded_restart,
        ),
        Commands::Summarize { input: _ } => unsupported_subcommand("summarize"),
        Commands::Stats { input } => stats(&input),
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
) -> Result<(usize, usize), String>
{
    let sfasta_filename = input.to_string();
    let mut missing = 0usize;
    let sequences = {
        let file = File::open(&sfasta_filename)
            .map_err(|why| format!("Unable to open file: {why}"))?;
        let mut sfasta =
            SfastaParser::open_from_buffer(BufReader::new(file))
                .map_err(|why| format!("Unable to open sfasta: {why}"))?;
        if sfasta.record_groups.is_some() && sfasta.has_quality_scores() {
            let borrowed =
                query_ids.iter().map(String::as_str).collect::<Vec<_>>();
            sfasta
                .get_sequence_by_ids(&borrowed)
                .map_err(|why| format!("Unable to execute faidx: {why}"))?
        } else {
            drop(sfasta);
            SfastaParser::get_sequence_by_ids_parallel(
                &sfasta_filename,
                query_ids,
                threads,
                async_mode,
            )
            .map_err(|why| format!("Unable to execute faidx: {why}"))?
        }
    };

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

fn stats(input: &str) -> CliResult
{
    let stats = inspect_sfasta_file(input)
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
    nix::fcntl::posix_fadvise(
        &in_buf,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
    )
    .map_err(|reason| format!("Fadvise failed: {reason}"))?;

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
    if fastq {
        if threads > 1 {
            let total = sfasta.sequence_count();
            let threads = threads.max(1).min(total.max(1));
            let ranges = split_ranges(total, threads);
            let mut handles = Vec::with_capacity(ranges.len());
            for (start, end) in ranges {
                let input = input.to_string();
                handles.push(std::thread::spawn(
                    move || -> Result<Vec<u8>, String> {
                        let file = File::open(&input)
                            .map_err(|e| format!("Unable to open file: {e}"))?;
                        #[cfg(unix)]
                        nix::fcntl::posix_fadvise(
                            &file,
                            0,
                            0,
                            nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
                        )
                        .map_err(|e| format!("Fadvise Failed: {e}"))?;

                        let mut local = SfastaParser::open_from_buffer(
                            BufReader::new(file),
                        )
                        .map_err(|e| e.to_string())?;
                        let mut buf = Vec::new();
                        local
                            .write_fastq_range(&mut buf, start, end)
                            .map_err(|e| e.to_string())?;
                        Ok(buf)
                    },
                ));
            }

            for handle in handles {
                let chunk = handle
                    .join()
                    .map_err(|_| "FASTQ export worker panicked".to_string())?
                    .map_err(|reason| {
                        format!("FASTQ export worker failed: {reason}")
                    })?;
                stdout.write_all(&chunk).map_err(|reason| {
                    format!("Unable to stream FASTQ output: {reason}")
                })?;
            }
        } else {
            sfasta.write_fastq(&mut stdout).map_err(|reason| {
                format!("Unable to stream FASTQ output: {reason}")
            })?;
        }
    } else if threads > 1 {
        let total = sfasta.sequence_count();
        let threads = threads.max(1).min(total.max(1));
        let ranges = split_ranges(total, threads);
        let mut handles = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            let input = input.to_string();
            handles.push(std::thread::spawn(
                move || -> Result<Vec<u8>, String> {
                    let file = File::open(&input)
                        .map_err(|e| format!("Unable to open file: {e}"))?;
                    #[cfg(unix)]
                    nix::fcntl::posix_fadvise(
                        &file,
                        0,
                        0,
                        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
                    )
                    .map_err(|e| format!("Fadvise Failed: {e}"))?;

                    let mut local =
                        SfastaParser::open_from_buffer(BufReader::new(file))
                            .map_err(|e| e.to_string())?;
                    let mut buf = Vec::new();
                    local
                        .write_fasta_range(&mut buf, start, end, line_length)
                        .map_err(|e| e.to_string())?;
                    Ok(buf)
                },
            ));
        }

        for handle in handles {
            let chunk = handle
                .join()
                .map_err(|_| "FASTA export worker panicked".to_string())?
                .map_err(|reason| {
                    format!("FASTA export worker failed: {reason}")
                })?;
            stdout.write_all(&chunk).map_err(|reason| {
                format!("Unable to stream FASTA output: {reason}")
            })?;
        }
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

fn split_ranges(total: usize, parts: usize) -> Vec<(usize, usize)>
{
    let parts = parts.max(1);
    let base = total / parts;
    let extra = total % parts;
    let mut start = 0usize;
    let mut out = Vec::with_capacity(parts);
    for i in 0..parts {
        let len = base + usize::from(i < extra);
        let end = start + len;
        if start != end {
            out.push((start, end));
        }
        start = end;
    }
    out
}

fn list(input: &str, strict: bool) -> CliResult
{
    inspect_incompatible_sfasta_profile(input, strict)?;

    let sfasta_filename = input;

    let in_buf = File::open(sfasta_filename)
        .map_err(|reason| format!("Unable to open file: {reason}"))?;

    #[cfg(unix)]
    nix::fcntl::posix_fadvise(
        &in_buf,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
    )
    .map_err(|reason| format!("Fadvise failed: {reason}"))?;

    let in_buf = BufReader::new(in_buf);
    let mut sfasta = SfastaParser::open_from_buffer(in_buf)
        .map_err(|reason| format!("Unable to open sfasta: {reason}"))?;

    if sfasta.seqlocs.is_none() && sfasta.record_groups.is_none() {
        return Err("File is empty or corrupt".to_string());
    }

    for i in 0..sfasta.len() {
        let id = sfasta
            .get_id_by_ordinal(i as u32)
            .map_err(|reason| format!("Unable to fetch ID: {reason}"))?;
        println!("{}", id);
    }

    Ok(())
}

// NOTE: Set metadata
// NOTE: Set masking option
// NOTE: Set block sizes, index compression type, etc...
#[allow(clippy::too_many_arguments)]
fn convert(
    fasta_filename: &str,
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
    profile: Option<String>,
    rg_compact: bool,
    rg_balanced: bool,
    rg_random: bool,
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
    fixed_layout_min_run: usize,
    page_geometry: Option<PageGeometryMode>,
    seqlocs_page_target_records: Option<usize>,
    seqlocs_restart_interval: Option<usize>,
    ordinal_id_page_target_records: Option<usize>,
    ordinal_id_restart_interval: Option<usize>,
    id_index_order: Option<usize>,
    id_index_branch_factor: Option<usize>,
    id_index_front_coded_restart: Option<usize>,
) -> CliResult
{
    let fs_metadata = fs::metadata(fasta_filename)
        .map_err(|reason| format!("Unable to get filesize: {reason}"))?;
    let pb = ProgressBar::new(fs_metadata.len());
    let pb = style_pb(pb);

    let path = Path::new(fasta_filename);
    let output_name = path.with_extension("sfasta");
    let output = File::create(&output_name).map_err(|why| {
        format!("Unable to create {}: {why}", output_name.display())
    })?;

    let (_, buf) = generic_open_file_pb(pb, fasta_filename)?;

    let mut converter = Converter::default();
    converter.with_threads(threads);
    converter.with_fixed_layout_min_run_len(fixed_layout_min_run);
    log::info!("Using {} threads", threads);
    log::info!(
        "Using fixed-layout minimum run length {}",
        fixed_layout_min_run
    );

    let record_group_preset_count =
        [rg_compact, rg_balanced, rg_random, rg_fast_random]
            .into_iter()
            .filter(|selected| *selected)
            .count();
    if record_group_preset_count > 1 {
        return Err(
            "Choose at most one of --rg-compact, --rg-balanced, --rg-random, or --rg-fast-random"
                .to_string(),
        );
    }

    if fast {
        log::info!("Using fast compression profile");
        let profile = CompressionProfile::fast();
        converter.with_compression_profile(profile);
    }
    if default_dna {
        log::info!("Using default-dna compression profile");
        let profile = CompressionProfile::default_dna();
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
    if archive_dna {
        log::info!("Using archive-dna compression profile");
        let profile = CompressionProfile::archive_dna();
        converter.with_compression_profile(profile);
    }
    if archive {
        log::info!("Using archive compression profile");
        let profile = CompressionProfile::archive();
        converter.with_compression_profile(profile);
    }

    if rg_compact {
        log::info!("Using compact record-group layout preset");
        converter.with_record_group_preset(RecordGroupPreset::Compact);
    }
    if rg_balanced {
        log::info!("Using balanced record-group layout preset");
        converter.with_record_group_preset(RecordGroupPreset::Balanced);
    }
    if rg_random {
        log::info!("Using random-access record-group layout preset");
        converter.with_record_group_preset(RecordGroupPreset::Random);
    }
    if rg_fast_random {
        log::info!("Using fast random-access record-group layout preset");
        converter.with_record_group_preset(RecordGroupPreset::FastRandom);
    }

    if let Some(profile) = profile.as_ref() {
        let profile = std::fs::read_to_string(profile).map_err(|reason| {
            format!("Unable to read profile file: {reason}")
        })?;
        let profile: CompressionProfile = serde_yml::from_str(&profile)
            .map_err(|reason| format!("Unable to parse profile: {reason}"))?;
        converter.with_compression_profile(profile);
    }

    if let Some(page_geometry) = page_geometry {
        let geometry = match page_geometry {
            PageGeometryMode::Random => PagedStoreGeometry::Random,
            PageGeometryMode::Balanced => PagedStoreGeometry::Balanced,
            PageGeometryMode::Archive => PagedStoreGeometry::Archive,
        };
        converter.with_paged_store_geometry(geometry);
    }

    let (
        mut id_index_order_final,
        mut id_index_branch_factor_final,
        mut id_index_front_coded_restart_final,
    ) = converter.id_index_geometry();
    if let Some(order) = id_index_order {
        id_index_order_final = order.max(1);
    }
    if let Some(branch_factor) = id_index_branch_factor {
        id_index_branch_factor_final = branch_factor.max(2);
    }
    if let Some(front_coded_restart) = id_index_front_coded_restart {
        id_index_front_coded_restart_final = front_coded_restart.max(1);
    }
    converter.with_id_index_geometry(
        id_index_order_final,
        id_index_branch_factor_final,
        id_index_front_coded_restart_final,
    );

    if let Some(page_target_records) = seqlocs_page_target_records {
        let (_, default_restart_interval) = converter.seqloc_page_geometry();
        let restart_interval =
            seqlocs_restart_interval.unwrap_or(default_restart_interval);
        converter
            .with_seqloc_page_geometry(page_target_records, restart_interval);
    } else if let Some(restart_interval) = seqlocs_restart_interval {
        let (page_target_records, _) = converter.seqloc_page_geometry();
        converter
            .with_seqloc_page_geometry(page_target_records, restart_interval);
    }

    if let Some(page_target_records) = ordinal_id_page_target_records {
        let (_, default_restart_interval) =
            converter.ordinal_id_page_geometry();
        let restart_interval =
            ordinal_id_restart_interval.unwrap_or(default_restart_interval);
        converter.with_ordinal_id_page_geometry(
            page_target_records,
            restart_interval,
        );
    } else if let Some(restart_interval) = ordinal_id_restart_interval {
        let (page_target_records, _) = converter.ordinal_id_page_geometry();
        converter.with_ordinal_id_page_geometry(
            page_target_records,
            restart_interval,
        );
    }

    let (seqloc_page_target_records, seqloc_restart_interval) =
        converter.seqloc_page_geometry();
    let (ordinal_id_page_target_records, ordinal_id_restart_interval) =
        converter.ordinal_id_page_geometry();

    log::info!(
        "SeqLoc page geometry: target_records={} restart_interval={}",
        seqloc_page_target_records,
        seqloc_restart_interval
    );
    log::info!(
        "Ordinal ID page geometry: target_records={} restart_interval={}",
        ordinal_id_page_target_records,
        ordinal_id_restart_interval
    );
    log::info!(
        "ID index geometry: order={} branch_factor={} front_coded_restart={}",
        id_index_order_final,
        id_index_branch_factor_final,
        id_index_front_coded_restart_final
    );

    if let Some(metadata) = metadata.as_ref() {
        let metadata = std::fs::read_to_string(metadata).map_err(|reason| {
            format!("Unable to read metadata file: {reason}")
        })?;
        let metadata: Metadata = serde_yml::from_str(&metadata)
            .map_err(|reason| format!("Unable to parse metadata: {reason}"))?;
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
            || archive_dna
            || rg_compact
            || rg_balanced
            || rg_random
            || rg_fast_random
            || profile.is_some()
        {
            log::warn!(
                "Compression profile overridden by manual compression settings"
            );
        }
    }

    if let Some(size) = blocksize {
        if size as usize * 1024 > u32::MAX as usize {
            return Err("Block size too large".to_string());
        }
        converter.with_block_size(size as usize);
    }

    if let Some(parse_buffer_kb) = parse_buffer_kb {
        converter.with_parse_reader_buffer_bytes(
            parse_buffer_kb
                .checked_mul(1024)
                .ok_or("Parse buffer size overflow")?,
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
    nix::fcntl::posix_fadvise(
        &file,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
    )
    .map_err(|reason| format!("Fadvise failed: {reason}"))?;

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

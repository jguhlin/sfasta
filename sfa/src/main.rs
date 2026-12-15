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
mod view;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod run;

use std::{
    env,
    fs::{self, File},
    io::{BufReader, Read, Write},
};

use clap::{Parser, Subcommand};

use libsfasta::prelude::*;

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
    /// Export archive records as FASTA or FASTQ
    View(view::ViewArgs),
    /// List record IDs in archive order
    List
    {
        input: String,
        /// Reject files using unknown compression profiles
        #[clap(long)]
        strict: bool,
    },
    /// Fetch records by exact ID and write FASTA in request order
    Faidx(faidx::FaidxArgs),
    /// Convert FASTA or FASTQ to a compressed SFASTA archive
    Convert(convert::ConvertArgs),
    /// Reserved command (unavailable in this release)
    Summarize
    {
        input: String
    },
    /// Report archive size and space used by each component
    Stats
    {
        /// Rescan every record-group lane directory and verify the
        /// persisted accounting summary
        #[clap(long)]
        exact: bool,
        input: String,
    },
    /// Reserved command (unavailable in this release)
    Bp
    {
        input: String
    },
    /// Reserved command (unavailable in this release)
    Index
    {
        input: String
    },
    /// Reserved command (unavailable in this release)
    Split
    {
        input: String,
        output: String,
        training: f32,
        seed: usize,
        #[clap(short, long)]
        length_mode: bool,
    },
    /// Run a tool with seekable FASTA/FASTQ on Linux with glibc and FUSE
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
        Commands::View(args) => view::run(args),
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

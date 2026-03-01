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
    collections::HashMap,
    env,
    fs::{self, File},
    io::{BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Command,
    thread,
};

#[cfg(unix)]
use std::os::fd::AsRawFd;

use clap::{Parser, Subcommand};
use futures::executor::block_on;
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

// TODO: Print out GIT_VERSION in the version text with CLAP (as well
// as the Cargo.toml version).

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
        ids: Vec<String>,
        #[clap(long = "async")]
        async_mode: bool,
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
        /// target/release|debug/libsfasta_translator.so when available).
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
            async_mode,
            threads,
            strict,
        } => faidx(&input, &ids, async_mode, threads, strict),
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
        ),
        Commands::Summarize { input: _ } => todo!(),
        Commands::Stats { input: _ } => todo!(),
        Commands::Bp { input: _ } => todo!(),
        Commands::Index { input: _ } => todo!(),
        Commands::Split {
            input: _,
            output: _,
            training: _,
            seed: _,
            length_mode: _,
        } => todo!(),
        Commands::Run { preload, command } => {
            run_with_preload(preload, command)
        }
    }

    // if let Some(matches) = matches.subcommand_matches("convert") {
    // convert(&matches);
    // }
    //
    // if let Some(matches) = matches.subcommand_matches("stats") {
    // let filename = matches.value_of("input").unwrap();
    // let file = match File::open(filename) {
    // Err(why) => panic!("Couldn't open {}: {}", filename,
    // why.to_string()), Ok(file) => file,
    // };
    //
    // let file = BufReader::with_capacity(8 * 1024 * 1024, file);
    // let sfasta = SfastaParser::open_from_buffer(file);
    // println!("Successfully opened SFASTA");
    // println!("Found: {} entries",
    // sfasta.index.as_ref().unwrap().len()); println!("{:#?}",
    // sfasta.index.as_ref().unwrap().ids); }
    //
    // TODO: Make this faster but putting the decompression into
    // another thread... Probs not worth it (NT takes ~10m on my
    // machine) if let Some(matches) =
    // matches.subcommand_matches("summarize") {
    // let fasta_filename = matches.value_of("input").unwrap();
    // let metadata = fs::metadata(fasta_filename).expect("Unable to
    // get filesize"); let pb = ProgressBar::new(metadata.len());
    // let pb = style_pb(pb);
    //
    // let buf = generic_open_file_pb(pb, fasta_filename);
    // let buf = pb.wrap_read(buf.2);
    // let summary = summarize_fasta(&mut BufReader::with_capacity(4 *
    // 1024 * 1024, buf.2)); println!("File: {}", fasta_filename);
    // println!("Total Entries: {}", summary.0);
    // println!("Total Sequence: {}",
    // summary.2.iter().sum::<usize>()); }
    //
    // if let Some(matches) = matches.subcommand_matches("faidx") {
    // let sfasta_filename = matches.value_of("input").unwrap();
    //
    // let in_buf = File::open(sfasta_filename).expect("Unable to open
    // file"); let sfasta =
    // SfastaParser::open_from_buffer(BufReader::with_capacity(4 *
    // 1024 * 1024, in_buf));
    //
    // let ids = matches.values_of("ids").unwrap();
    // for i in ids {
    // let results = sfasta
    // .find(i)
    // .expect(&format!("Unable to find {} in file {}", i,
    // sfasta_filename)) .unwrap();
    // for result in results {
    // let sequence = sfasta
    // .get_sequence(&result.3)
    // .expect("Unable to fetch sequence");
    // println!(">{}", i);
    // println!("{}", from_utf8(&sequence).unwrap());
    // }
    // }
    // }
    //
    // TODO: Store sequence IDs in insertion order at the end of the
    // file insertion-order output should be a custom function
    // (Decompress entire block, output sequences appropriately)
    // So don't need this more random (and slower) method anymore...
    // if let Some(matches) = matches.subcommand_matches("view") {
    // TODO: Add ability to store sequences in order, to reorder
    // sequences, and to identify when sequences are in order and
    // display them that way...
    //
    // let sfasta_filename = matches.value_of("input").unwrap();
    //
    // let in_buf = File::open(sfasta_filename).expect("Unable to open
    // file"); let mut sfasta =
    // SfastaParser::open_from_buffer(BufReader::with_capacity(8 *
    // 1024 * 1024, in_buf));
    //
    // TODO: We could process this in blocks to be more memory
    // efficient... sfasta.decompress_all_ids();
    //
    // let mut bump = Bump::new();
    //
    // for seqid in
    // sfasta.index.as_ref().unwrap().ids.as_ref().unwrap() {
    // let results = sfasta
    // .find(&seqid)
    // .expect(&format!("Unable to find {} in file {}, even though it
    // is in the index! File is likely corrupt, or this
    // is a serious bug.", &seqid, sfasta_filename)) .unwrap();
    //
    // TODO: Disabled bumpalo... for now...
    // for result in results {
    // let sequence = sfasta
    // .get_sequence(&result.3)
    // .expect("Unable to fetch sequence");
    // println!(">{}", seqid);
    // println!("{}", from_utf8(&sequence).unwrap());
    // }
    //
    // bump.reset();
    // }
    // }
    //
    // if let Some(matches) = matches.subcommand_matches("list") {
    // let sfasta_filename = matches.value_of("input").unwrap();
    //
    // let in_buf = File::open(sfasta_filename).expect("Unable to open
    // file"); let mut sfasta =
    // SfastaParser::open_from_buffer(BufReader::with_capacity(32 *
    // 1024 * 1024, in_buf));
    //
    // sfasta.decompress_all_ids();
    //
    // for i in sfasta.index.as_ref().unwrap().ids.as_ref().unwrap().
    // iter() { println!("{}", i);
    // }
    // }

    // if let Some(matches) = matches.subcommand_matches("stats") {
    // stats(&matches);
    // }
    // if let Some(matches) = matches.subcommand_matches("split") {
    // split(&matches);
    // }
    // if let Some(matches) = matches.subcommand_matches("index") {
    // index_file(&matches);
    // }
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

// TODO: Subsequence support
fn faidx(
    input: &str,
    ids: &Vec<String>,
    async_mode: bool,
    threads: usize,
    strict: bool,
)
{
    if ids.is_empty() {
        return;
    }

    if let Err(reason) = inspect_incompatible_sfasta_profile(input, strict) {
        panic!("{reason}");
    }

    let sfasta_filename = input.to_string();
    let line_length = 60;
    let requested_threads = if threads == 0 { 1 } else { threads };
    let mut queries = Vec::with_capacity(ids.len());
    for (index, id) in ids.iter().enumerate() {
        queries.push((index, id.clone()));
    }

    if requested_threads == 1 {
        let output = faidx_worker_lookup(
            &sfasta_filename,
            queries,
            async_mode,
            line_length,
        )
        .expect("Unable to execute faidx");
        let stdout = std::io::stdout();
        let mut stdout = stdout.lock();
        output.into_iter().for_each(|(_, record)| {
            stdout
                .write_all(record.as_bytes())
                .expect("Unable to write to stdout");
        });
        let _ = stdout.flush();
        return;
    }

    let mut chunks = vec![Vec::new(); requested_threads];
    for (chunk_idx, item) in queries.into_iter().enumerate() {
        let target = chunk_idx % requested_threads;
        chunks[target].push(item);
    }

    let mut handles = Vec::with_capacity(chunks.len());
    for chunk in chunks.into_iter().filter(|chunk| !chunk.is_empty()) {
        let filename = sfasta_filename.clone();
        let async_mode = async_mode;
        let line_length = line_length;
        handles.push(thread::spawn(move || {
            faidx_worker_lookup(&filename, chunk, async_mode, line_length)
                .unwrap_or_else(|why| panic!("Worker failed: {why}"))
        }));
    }

    let mut ordered = Vec::new();
    for handle in handles {
        let mut batch = handle.join().expect("Worker thread panicked");
        ordered.append(&mut batch);
    }

    ordered.sort_by_key(|(idx, _)| *idx);
    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    for (_, record) in ordered.into_iter() {
        stdout
            .write_all(record.as_bytes())
            .expect("Unable to write to stdout");
    }
    let _ = stdout.flush();
}

fn faidx_worker_lookup(
    filename: &str,
    ids: Vec<(usize, String)>,
    async_mode: bool,
    line_length: usize,
) -> Result<Vec<(usize, String)>, String>
{
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let in_buf = File::open(filename).expect("Unable to open file");

    #[cfg(unix)]
    nix::fcntl::posix_fadvise(
        in_buf.as_raw_fd(),
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
    )
    .expect("Fadvise Failed");

    let in_buf = BufReader::new(in_buf);
    let mut sfasta = SfastaParser::open_from_buffer(in_buf).unwrap();

    let strings: Vec<String> = ids.iter().map(|(_, id)| id.clone()).collect();
    let borrowed: Vec<&str> = strings.iter().map(String::as_str).collect();

    let sequences = if async_mode {
        let page_map = sfasta.id_index_pages().ok_or_else(|| {
            "ID index pages unavailable for async mode".to_string()
        })?;
        let mut index_pages = HashMap::with_capacity(page_map.len());
        page_map.into_iter().for_each(|(page_id, offset, len)| {
            index_pages.insert(page_id, (offset, len));
        });
        let mut fetch_page = {
            let index_pages = index_pages;
            let filename = filename.to_string();
            move |page_id| {
                let page = index_pages.get(&page_id).copied();
                let filename = filename.clone();
                async move {
                    let Some(page) = page else {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "Unknown index page",
                        ));
                    };

                    let mut file = File::open(&filename).map_err(|why| {
                        std::io::Error::new(
                            std::io::ErrorKind::Other,
                            why.to_string(),
                        )
                    })?;
                    let mut buffer = vec![0u8; page.1];
                    file.seek(SeekFrom::Start(page.0))?;
                    file.read_exact(&mut buffer)?;
                    Ok(buffer)
                }
            }
        };

        block_on(sfasta.get_sequence_by_ids_async(&borrowed, &mut fetch_page))
            .map_err(|why| why.to_string())?
    } else {
        sfasta
            .get_sequence_by_ids(&borrowed)
            .map_err(|why| why.to_string())?
    };

    let mut output = Vec::with_capacity(ids.len());
    for ((idx, id), sequence) in ids.iter().zip(sequences.into_iter()) {
        let sequence = match sequence {
            Some(sequence) => sequence,
            None => panic!("No sequence found for {id}"),
        };

        output.push((*idx, format_faidx_record(id, &sequence, line_length)));
    }

    Ok(output)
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

// TODO: Line length as an argument
fn view(input: &str, strict: bool)
{
    if let Err(reason) = inspect_incompatible_sfasta_profile(input, strict) {
        panic!("{reason}");
    }

    let sfasta_filename = input;

    let in_buf = File::open(sfasta_filename).expect("Unable to open file");

    #[cfg(unix)]
    nix::fcntl::posix_fadvise(
        in_buf.as_raw_fd(),
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_RANDOM,
    )
    .expect("Fadvise Failed");

    let sfasta =
        SfastaParser::open_from_buffer(BufReader::new(in_buf)).unwrap();

    if sfasta.seqlocs.is_none() {
        panic!("File is empty or corrupt");
    }

    let _line_length = 80;

    let stdout = std::io::stdout().lock();
    let _stdout = std::io::BufWriter::new(stdout);
    let _common = b"> \n";

    // let seqlocs = sfasta.get_seqlocs().unwrap().unwrap().to_vec();

    // for seqloc in seqlocs {
    // let id = sfasta.get_id(seqloc.get_ids()).unwrap();
    //
    // stdout.write_all(&common[..1]).unwrap();
    // stdout.write_all(id.as_bytes()).unwrap();
    //
    // if seqloc.has_headers() {
    // stdout
    // .write_all(
    // sfasta
    // .get_header(seqloc.get_headers())
    // .expect("Unable to fetch header")
    // .as_bytes(),
    // )
    // .unwrap();
    // }
    //
    // stdout.write_all(b"\n").unwrap();
    //
    // let sequence = sfasta
    // .get_sequence(seqloc.get_sequence(), seqloc.get_masking())
    // .expect("Unable to fetch sequence");
    //
    // #[cfg(nightly)]
    // {
    // let newlines = (0..1).map(|_|
    // std::io::IoSlice::new(b"\n")).cycle(); let x = sequence
    // .chunks(line_length)
    // .map(|x| std::io::IoSlice::new(x))
    // .zip(newlines)
    // .map(|x| [x.0, x.1])
    // .flatten()
    // .collect::<Vec<_>>();
    // stdout.write_all_vectored(&mut x).unwrap();
    // }
    //
    // #[cfg(not(nightly))]
    // {
    // sequence.chunks(line_length).for_each(|x| {
    // stdout.write_all(x).unwrap();
    // stdout.write_all(b"\n").unwrap();
    // });
    // }
    //
    // 60 matches samtools faidx output
    // But 80 is common elsewhere...
    //
    // print_sequence(&mut stdout, &sequence, 80);
    // stdout.flush().expect("Unable to flush stdout buffer");
    //
    // }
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
        in_buf.as_raw_fd(),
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

// TODO: Set metadata
// TODO: Set masking option
// TODO: Block sizes, index compression type, etc...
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
        file.as_raw_fd(),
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

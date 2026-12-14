use crate::{atomic_output::AtomicOutput, CliResult};
use clap::Args;
use indicatif::{ProgressBar, ProgressStyle};
use libsfasta::prelude::*;
use std::{
    fs::{self, File},
    io::{BufReader, Read, Seek},
    path::{Path, PathBuf},
};

#[derive(Args)]
pub(super) struct ConvertArgs {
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
}

pub(super) fn run(args: ConvertArgs) -> CliResult {
    let settings = args.resolve_settings()?;
    let input_path = Path::new(&args.input);
    let output_name = args
        .output
        .clone()
        .unwrap_or_else(|| input_path.with_extension("sfasta"));

    let fs_metadata = fs::metadata(input_path)
        .map_err(|reason| format!("Unable to get filesize: {reason}"))?;
    validate_conversion_destination(
        input_path,
        &output_name,
        args.temp_dir.as_deref(),
    )?;
    let file = File::open(input_path)
        .map_err(|error| format!("Couldn't open {}: {error}", args.input))?;
    #[cfg(unix)]
    crate::advise_file(
        &file,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
        &args.input,
    );
    let pb = style_pb(ProgressBar::new(fs_metadata.len()));
    let mut input = BufReader::new(pb.wrap_read(file));
    let mut converter = args.build_converter(settings);
    converter.maybe_apply_small_file_heuristics(fs_metadata.len());
    publish_archive(
        converter,
        &mut input,
        &args.input,
        &output_name,
        args.temp_dir.as_deref(),
        args.experimental_quality_rans2_representative,
    )?;
    log_sfasta_stats_debug(&output_name);
    Ok(())
}

struct ConversionSettings {
    compression_profile: CompressionProfile,
    metadata: Option<Metadata>,
    parse_buffer_bytes: Option<usize>,
    dict_size_bytes: Option<u64>,
}

impl ConvertArgs {
    fn resolve_settings(&self) -> CliResult<ConversionSettings> {
        if self.threads == 0 {
            return Err("--threads must be at least 1".to_string());
        }
        let compression_profile = self.resolve_profile()?;
        let metadata = if let Some(metadata_path) = self.metadata.as_ref() {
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

        if let Some(size) = self.blocksize {
            if u64::from(size) * 1024 >= u64::from(u32::MAX) {
                return Err("Block size too large".to_string());
            }
        }
        let parse_buffer_bytes =
            self.parse_buffer_kb.map(parse_buffer_bytes).transpose()?;
        let dict_size_bytes = if self.dict {
            Some(
                self.dict_size
                    .checked_mul(1024)
                    .ok_or("Dictionary size overflow")?,
            )
        } else {
            None
        };

        Ok(ConversionSettings {
            compression_profile,
            metadata,
            parse_buffer_bytes,
            dict_size_bytes,
        })
    }

    fn build_converter(&self, settings: ConversionSettings) -> Converter {
        let mut converter = Converter::default();
        converter.with_compression_profile(settings.compression_profile);
        if self.raw_sequences {
            converter.with_raw_sequences();
        }
        if self.experimental_quality_rans2 {
            converter.with_experimental_order2_quality();
        }
        converter.with_threads(usize::from(self.threads));
        log::info!("Using {} threads", self.threads);
        if self.sequence_only {
            log::info!(
            "Omitting identifiers; only ordinal sequence access is available"
        );
            converter.without_identifiers();
        }

        if let Some(metadata) = settings.metadata {
            converter.with_metadata(metadata);
        }

        if let Some(size) = self.blocksize {
            converter.with_block_size(size as usize);
        }

        if let Some(parse_buffer_bytes) = settings.parse_buffer_bytes {
            converter.with_parse_reader_buffer_bytes(parse_buffer_bytes);
        }

        if let Some(dict_size_bytes) = settings.dict_size_bytes {
            converter.with_dict(self.dict_samples, dict_size_bytes);
        }

        if self.noindex {
            log::info!("Building without an ID index");
            converter.without_index();
        }

        converter
    }

    fn resolve_profile(&self) -> CliResult<CompressionProfile> {
        let base_profile = self.base_profile()?;
        if self.profile.is_some() {
            if let Some((_, name)) = base_profile {
                return Err(format!(
                "Choose at most one base compression profile; --profile cannot be combined with {name}"
            ));
            }
        }

        let record_group_layout = self.record_group_layout()?;
        let manual_codec = self.manual_codec()?;
        if self.level.is_some() && manual_codec.is_none() {
            return Err(
                "--level requires exactly one manual compression codec flag"
                    .to_string(),
            );
        }

        let mut compression_profile =
            if let Some(profile_path) = self.profile.as_ref() {
                let yaml = std::fs::read_to_string(profile_path).map_err(
                    |reason| format!("Unable to read profile file: {reason}"),
                )?;
                yaml_serde::from_str(&yaml).map_err(|reason| {
                    format!("Unable to parse profile: {reason}")
                })?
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
            let level = self
                .level
                .unwrap_or_else(|| codec.default_compression_level());
            log::info!(
            "Applying {name} level {level} to all stores; preserving profile geometry and reversible transforms"
        );
            compression_profile.override_codecs(codec, level);
        }

        if !self.experimental_quality_rans2
            && !self.experimental_quality_rans2_representative
            && compression_profile.record_groups.qualities.compression_type
                == CompressionType::Rans
            && !CompressionType::rans_available()
        {
            return Err(
            "rANS quality compression requires a Unix build with the rans feature"
                .to_string(),
        );
        }

        Ok(compression_profile)
    }

    fn base_profile(
        &self,
    ) -> CliResult<Option<(CompressionProfileKind, &'static str)>> {
        select_single_option(
            &[
                (self.fast, CompressionProfileKind::Fast, "--fast"),
                (
                    self.default_dna,
                    CompressionProfileKind::DefaultDna,
                    "--default-dna",
                ),
                (self.fastest, CompressionProfileKind::Fastest, "--fastest"),
                (self.small, CompressionProfileKind::Small, "--small"),
                (
                    self.smallest,
                    CompressionProfileKind::Smallest,
                    "--smallest",
                ),
                (self.archive, CompressionProfileKind::Archive, "--archive"),
                (
                    self.archive_xz,
                    CompressionProfileKind::ArchiveXz,
                    "--archive-xz",
                ),
                (
                    self.archive_dna,
                    CompressionProfileKind::ArchiveDna,
                    "--archive-dna",
                ),
                (
                    self.archive_dna_rans,
                    CompressionProfileKind::ArchiveDnaRans,
                    "--archive-dna-rans",
                ),
            ],
            "base compression profile",
        )
    }

    fn record_group_layout(
        &self,
    ) -> CliResult<Option<(RecordGroupPreset, &'static str)>> {
        select_single_option(
            &[
                (self.rg_compact, RecordGroupPreset::Compact, "--rg-compact"),
                (
                    self.rg_balanced,
                    RecordGroupPreset::Balanced,
                    "--rg-balanced",
                ),
                (self.rg_random, RecordGroupPreset::Random, "--rg-random"),
                (
                    self.rg_adaptive,
                    RecordGroupPreset::Adaptive,
                    "--rg-adaptive",
                ),
                (
                    self.rg_fast_random,
                    RecordGroupPreset::FastRandom,
                    "--rg-fast-random",
                ),
            ],
            "record-group layout preset",
        )
    }

    fn manual_codec(
        &self,
    ) -> CliResult<Option<(CompressionType, &'static str)>> {
        select_single_option(
            &[
                (self.zstd, CompressionType::ZSTD, "--zstd"),
                (self.lz4, CompressionType::LZ4, "--lz4"),
                (self.xz, CompressionType::XZ, "--xz"),
                (self.brotli, CompressionType::BROTLI, "--brotli"),
                (self.snappy, CompressionType::SNAPPY, "--snappy"),
                (self.gzip, CompressionType::GZIP, "--gzip"),
                (self.bzip2, CompressionType::BZIP2, "--bzip2"),
                (self.openzl, CompressionType::OpenZL, "--openzl"),
                (self.nocompression, CompressionType::NONE, "--nocompression"),
            ],
            "manual compression codec",
        )
    }
}

fn parse_buffer_bytes(size: usize) -> CliResult<usize> {
    if size == 0 {
        return Err("--parse-buffer-kb must be at least 1".into());
    }
    size.checked_mul(1024)
        .ok_or_else(|| "Parse buffer size overflow".into())
}

fn publish_archive<R: Read + Seek + Send>(
    converter: Converter,
    input: &mut R,
    fasta_filename: &str,
    output_name: &Path,
    temp_dir: Option<&Path>,
    experimental_quality_rans2_representative: bool,
) -> CliResult {
    let (atomic_output, output_file) =
        AtomicOutput::create(output_name, temp_dir).map_err(|reason| {
            format!(
                "Unable to create conversion staging file for {}: {reason}",
                output_name.display()
            )
        })?;
    let staging_path = atomic_output.temporary_path().to_path_buf();
    let out_fh = Box::new(std::io::BufWriter::new(output_file));
    let conversion = if experimental_quality_rans2_representative {
        converter.try_convert_with_representative_quality(input, out_fh)
    } else {
        converter.try_convert(input, out_fh)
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

    Ok(())
}

fn select_single_option<T: Copy>(
    options: &[(bool, T, &'static str)],
    description: &str,
) -> Result<Option<(T, &'static str)>, String> {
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
) -> CompressionProfile {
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
) -> CliResult {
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

fn style_pb(pb: ProgressBar) -> ProgressBar {
    let style = ProgressStyle::default_bar()
        .template("[{spinner:.green}] 🧬 {bar:25.green/yellow} {bytes:.cyan}/{total_bytes:.blue} ({eta})")
        .expect("progress bar template should stay valid")
        .progress_chars("█▇▆▅▄▃▂▁  ")
        .tick_chars("ACTGN");
    pb.set_style(style);
    pb
}

fn log_sfasta_stats_debug(path: &Path) {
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

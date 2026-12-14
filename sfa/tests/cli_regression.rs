use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn sfa_bin() -> &'static str
{
    env!("CARGO_BIN_EXE_sfa")
}

fn workspace_root() -> PathBuf
{
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn temp_dir(prefix: &str) -> PathBuf
{
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time")
        .as_nanos();
    let dir = std::env::temp_dir()
        .join(format!("{prefix}-{}-{now}", std::process::id()));
    fs::create_dir_all(&dir).expect("create tempdir");
    dir
}

fn run_ok(mut cmd: Command) -> String
{
    let output = cmd.output().expect("spawn command");
    assert!(
        output.status.success(),
        "command failed: status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf8 stdout")
}

fn run_err(mut cmd: Command) -> String
{
    let output = cmd.output().expect("spawn command");
    assert!(
        !output.status.success(),
        "command unexpectedly succeeded: stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stderr).expect("utf8 stderr")
}

#[test]
fn cli_convert_view_faidx_and_stats_roundtrip()
{
    let dir = temp_dir("sfasta-cli-regression");
    let fixture =
        workspace_root().join("libsfasta/test_data/test_convert.fasta");
    let input = dir.join("test_convert.fasta");
    let output = dir.join("test_convert.sfasta");
    fs::copy(&fixture, &input).expect("copy fixture");

    run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--threads")
            .arg("1")
            .arg(input.as_os_str());
        cmd
    });

    assert!(output.exists(), "converted sfasta missing");

    let viewed = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view")
            .arg("--line-length")
            .arg("17")
            .arg(output.as_os_str());
        cmd
    });
    assert!(viewed.starts_with(">test1 Extra data for the header!"));
    assert!(viewed.contains("ACTGNNATCGNANANAN"));
    let viewed_no_wrap = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view").arg("--no-wrap").arg(output.as_os_str());
        cmd
    });
    assert!(viewed_no_wrap.starts_with(">test1 Extra data for the header!"));
    assert!(!viewed_no_wrap.contains("ACTGNNATCGNANANAN\nACT"));
    let viewed_parallel = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view")
            .arg("--line-length")
            .arg("17")
            .arg("--threads")
            .arg("2")
            .arg(output.as_os_str());
        cmd
    });
    assert_eq!(viewed, viewed_parallel);

    let listed = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("list").arg(output.as_os_str());
        cmd
    });
    let expected_list = fs::read_to_string(&input)
        .expect("read FASTA input")
        .lines()
        .filter_map(|line| line.strip_prefix('>'))
        .map(|header| {
            header
                .split_ascii_whitespace()
                .next()
                .expect("FASTA header ID")
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert_eq!(listed, expected_list);

    #[cfg(target_os = "linux")]
    {
        let full = fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .expect("open /dev/full");
        let result = Command::new(sfa_bin())
            .arg("list")
            .arg(output.as_os_str())
            .stdout(std::process::Stdio::from(full))
            .output()
            .expect("run list with full stdout");
        assert!(!result.status.success());
        assert_eq!(
            String::from_utf8(result.stderr).expect("utf8 stderr"),
            "Unable to flush list output: No space left on device (os error 28)\n"
        );
    }

    let faidx = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("faidx")
            .arg("--line-length")
            .arg("17")
            .arg(output.as_os_str())
            .arg("test1");
        cmd
    });
    assert!(faidx.starts_with(">test1"));
    assert!(faidx.contains('\n'));
    assert!(faidx.contains("ACTGNNATCGNANANAN"));
    let faidx_no_wrap = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("faidx")
            .arg("--no-wrap")
            .arg(output.as_os_str())
            .arg("test1");
        cmd
    });
    assert!(faidx_no_wrap.starts_with(">test1"));
    assert!(!faidx_no_wrap.contains("ACTGNNATCGNANANAN\nACT"));

    for backend in ["buffered", "pread", "mmap", "mmap-random"] {
        let backend_output = run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("faidx")
                .arg("--no-wrap")
                .arg("--io-backend")
                .arg(backend)
                .arg(output.as_os_str())
                .arg("test1");
            cmd
        });
        assert_eq!(backend_output, faidx_no_wrap, "backend={backend}");
    }

    // Cross the streamed query-batch boundary so the persistent
    // positional session is reused instead of reparsing/reopening the
    // archive for the second batch.
    let ids_file = dir.join("repeated-ids.txt");
    fs::write(&ids_file, "test1\n".repeat(4_101))
        .expect("write repeated ID file");
    let streamed_auto = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("faidx")
            .arg("--no-wrap")
            .arg("--threads")
            .arg("2")
            .arg("--ids-file")
            .arg(ids_file.as_os_str())
            .arg(output.as_os_str());
        cmd
    });
    let streamed_pread = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("faidx")
            .arg("--no-wrap")
            .arg("--threads")
            .arg("2")
            .arg("--io-backend")
            .arg("pread")
            .arg("--ids-file")
            .arg(ids_file.as_os_str())
            .arg(output.as_os_str());
        cmd
    });
    assert_eq!(streamed_auto, streamed_pread);
    assert_eq!(
        streamed_auto
            .lines()
            .filter(|line| line.starts_with(">test1"))
            .count(),
        4_101,
    );

    let stats = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("stats").arg(output.as_os_str());
        cmd
    });
    assert!(stats.contains("version: 1"));
    assert!(stats.contains("compression profile:"));
    assert!(stats.contains("Accounted bytes"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_convert_explicit_output_atomically_replaces_destination()
{
    let dir = temp_dir("sfasta-cli-explicit-output");
    let staging_dir = dir.join("staging");
    fs::create_dir_all(&staging_dir).expect("create staging dir");
    let fixture =
        workspace_root().join("libsfasta/test_data/test_convert.fasta");
    let input = dir.join("input.fasta");
    let output = dir.join("chosen-output.sfa-data");
    fs::copy(&fixture, &input).expect("copy fixture");
    fs::write(&output, b"existing destination").expect("write sentinel");

    run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--threads")
            .arg("1")
            .arg("-o")
            .arg(output.as_os_str())
            .arg("--temp-dir")
            .arg(staging_dir.as_os_str())
            .arg(input.as_os_str());
        cmd
    });

    assert_ne!(
        fs::read(&output).expect("read converted output"),
        b"existing destination"
    );
    assert!(
        !input.with_extension("sfasta").exists(),
        "explicit output must not also create the default path"
    );
    assert_eq!(
        fs::read_dir(&staging_dir)
            .expect("read staging dir")
            .count(),
        0,
        "successful commit must not leave staging files"
    );

    let viewed = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view").arg(output.as_os_str());
        cmd
    });
    assert!(viewed.starts_with(">test1 Extra data for the header!"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_sequence_only_retains_ordinal_linear_view()
{
    let dir = temp_dir("sfasta-cli-sequence-only");
    let input = dir.join("training.fasta");
    let output = dir.join("training.ordinal.sfasta");
    fs::write(
        &input,
        b">alpha descriptive metadata\nACGTACGT\n>beta more metadata\nTTGGCCAA\n",
    )
    .expect("write input");

    run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--threads")
            .arg("1")
            .arg("--sequence-only")
            .arg("--output")
            .arg(output.as_os_str())
            .arg(input.as_os_str());
        cmd
    });

    let viewed = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view").arg("--no-wrap").arg(output.as_os_str());
        cmd
    });
    assert_eq!(viewed, ">\nACGTACGT\n>\nTTGGCCAA\n");

    let listed = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("list").arg(output.as_os_str());
        cmd
    });
    assert_eq!(listed, "\n\n");

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_early_failure_preserves_destination_and_leaves_no_temporary_file()
{
    let dir = temp_dir("sfasta-cli-atomic-early-failure");
    let input = dir.join("missing.fasta");
    let output = dir.join("existing.sfasta");
    let staging_dir = dir.join("staging");
    fs::create_dir_all(&staging_dir).expect("create staging dir");
    fs::write(&output, b"existing destination").expect("write sentinel");

    let stderr = run_err({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--output")
            .arg(output.as_os_str())
            .arg("--temp-dir")
            .arg(staging_dir.as_os_str())
            .arg(input.as_os_str());
        cmd
    });
    assert!(stderr.contains("Unable to get filesize"));
    assert_eq!(
        fs::read(&output).expect("read sentinel"),
        b"existing destination"
    );
    assert_eq!(
        fs::read_dir(&staging_dir)
            .expect("read staging dir")
            .count(),
        0
    );

    let same_path = dir.join("same-path.fasta");
    let same_path_bytes = b">sequence\nACGT\n";
    fs::write(&same_path, same_path_bytes).expect("write same-path input");
    let stderr = run_err({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--output")
            .arg(same_path.as_os_str())
            .arg("--temp-dir")
            .arg(staging_dir.as_os_str())
            .arg(same_path.as_os_str());
        cmd
    });
    assert!(stderr.contains("Input and output paths must be different"));
    assert_eq!(fs::read(&same_path).expect("read input"), same_path_bytes);
    assert_eq!(
        fs::read_dir(&staging_dir)
            .expect("read staging dir")
            .count(),
        0
    );

    let zero_thread_output = dir.join("zero-thread.sfasta");
    let stderr = run_err({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--threads")
            .arg("0")
            .arg("--output")
            .arg(zero_thread_output.as_os_str())
            .arg(&same_path);
        cmd
    });
    assert!(stderr.contains("--threads must be at least 1"));
    assert!(!zero_thread_output.exists());

    let mut cmd = Command::new(sfa_bin());
    cmd.args(["convert", "--parse-buffer-kb", "0", "--output"])
        .arg(&output)
        .arg("--temp-dir")
        .arg(&staging_dir)
        .arg(&same_path);
    let stderr = run_err(cmd);
    assert!(stderr.contains("--parse-buffer-kb must be at least 1"));
    assert_eq!(fs::read(&output).unwrap(), b"existing destination");
    assert_eq!(fs::read_dir(&staging_dir).unwrap().count(), 0);

    let malformed_input = dir.join("malformed.fastq");
    let malformed_output = dir.join("malformed.sfasta");
    for valid_records in [1, 2049] {
        let mut fastq = b"@valid\nACGT\n+\nIIII\n".repeat(valid_records);
        fastq.extend_from_slice(b"@truncated\nACGT\n+\nII\n");
        fs::write(&malformed_input, fastq).expect("write malformed FASTQ");
        fs::write(&malformed_output, b"keep this destination")
            .expect("write malformed-output sentinel");
        let stderr = run_err({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("convert")
                .arg("--threads")
                .arg("2")
                .arg("--output")
                .arg(malformed_output.as_os_str())
                .arg("--temp-dir")
                .arg(staging_dir.as_os_str())
                .arg(malformed_input.as_os_str());
            cmd
        });
        assert!(stderr.contains("Unable to convert"));
        assert!(stderr.contains("unable to parse FASTA/Q record"));
        assert_eq!(
            fs::read(&malformed_output).expect("read malformed-output sentinel"),
            b"keep this destination"
        );
        assert_eq!(
            fs::read_dir(&staging_dir)
                .expect("read staging dir after failed conversion")
                .count(),
            0
        );
    }

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_record_group_preset_flags_convert()
{
    let dir = temp_dir("sfasta-cli-rg-presets");
    let fixture =
        workspace_root().join("libsfasta/test_data/test_convert.fasta");

    for preset in [
        "--rg-compact",
        "--rg-balanced",
        "--rg-random",
        "--rg-adaptive",
        "--rg-fast-random",
    ] {
        let stem = preset.trim_start_matches("--").replace('-', "_");
        let input = dir.join(format!("{stem}.fasta"));
        let output = dir.join(format!("{stem}.sfasta"));
        fs::copy(&fixture, &input).expect("copy fixture");

        run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("convert")
                .arg("--threads")
                .arg("1")
                .arg(preset)
                .arg(input.as_os_str());
            cmd
        });

        assert!(output.exists(), "converted sfasta missing for {preset}");
        let viewed = run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("view").arg(output.as_os_str());
            cmd
        });
        assert!(viewed.starts_with(">test1 Extra data for the header!"));
        let stats = run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("stats").arg(output.as_os_str());
            cmd
        });
        assert!(stats.contains("record_groups"));
        if preset == "--rg-adaptive" {
            let exact_stats = run_ok({
                let mut cmd = Command::new(sfa_bin());
                cmd.arg("stats").arg("--exact").arg(output.as_os_str());
                cmd
            });
            assert_eq!(stats, exact_stats);
            assert!(stats.contains("accounting"));
        }
    }

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_record_group_preset_flags_are_mutually_exclusive()
{
    let dir = temp_dir("sfasta-cli-rg-conflict");
    let fixture =
        workspace_root().join("libsfasta/test_data/test_convert.fasta");
    let input = dir.join("conflict.fasta");
    fs::copy(&fixture, &input).expect("copy fixture");

    let stderr = run_err({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--threads")
            .arg("1")
            .arg("--rg-compact")
            .arg("--rg-random")
            .arg(input.as_os_str());
        cmd
    });
    assert!(stderr.contains("Choose at most one"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_profile_and_codec_conflicts_do_not_touch_output()
{
    let dir = temp_dir("sfasta-cli-profile-conflicts");
    let fixture =
        workspace_root().join("libsfasta/test_data/test_convert.fasta");
    let input = dir.join("conflict.fasta");
    let output = dir.join("conflict.sfasta");
    fs::copy(&fixture, &input).expect("copy fixture");
    fs::write(&output, b"keep existing output").expect("write sentinel");

    let stderr = run_err({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--fast")
            .arg("--small")
            .arg(input.as_os_str());
        cmd
    });
    assert!(stderr.contains("Choose at most one base compression profile"));
    assert_eq!(
        fs::read(&output).expect("read sentinel"),
        b"keep existing output"
    );

    let stderr = run_err({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--zstd")
            .arg("--xz")
            .arg(input.as_os_str());
        cmd
    });
    assert!(stderr.contains("Choose at most one manual compression codec"));
    assert_eq!(
        fs::read(&output).expect("read sentinel"),
        b"keep existing output"
    );

    let stderr = run_err({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--level")
            .arg("5")
            .arg(input.as_os_str());
        cmd
    });
    assert!(stderr.contains("--level requires exactly one"));
    assert_eq!(
        fs::read(&output).expect("read sentinel"),
        b"keep existing output"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_record_group_layout_composes_with_base_profile()
{
    let dir = temp_dir("sfasta-cli-profile-layout");
    let fixture =
        workspace_root().join("libsfasta/test_data/test_convert.fasta");
    let input = dir.join("archive_dna_random.fasta");
    let output = dir.join("archive_dna_random.sfasta");
    fs::copy(&fixture, &input).expect("copy fixture");

    run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--threads")
            .arg("1")
            .arg("--archive-dna")
            .arg("--rg-random")
            .arg(input.as_os_str());
        cmd
    });

    let stats = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("stats").arg(output.as_os_str());
        cmd
    });
    assert!(stats.contains("compression profile: archive-dna"));

    let viewed = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view").arg(output.as_os_str());
        cmd
    });
    assert!(viewed.starts_with(">test1 Extra data for the header!"));

    let _ = fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn cli_archive_dna_rans_fastq_roundtrip()
{
    let dir = temp_dir("sfasta-cli-rans");
    let input = dir.join("reads.fastq");
    let archive = dir.join("reads.sfasta");
    let sequence = "ACGTNacgt".repeat(455);
    let qualities = "!###AABBBBBBBCCDDDDIII".repeat(196);
    let qualities = &qualities[..sequence.len()];
    let mut fastq = String::new();
    for id in ["read1", "read2", "read3", "read4", "read5"] {
        fastq.push_str(&format!(
            "@{id} description\n{sequence}\n+\n{qualities}\n"
        ));
    }
    fs::write(&input, &fastq).expect("write generated FASTQ");
    run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--archive-dna-rans")
            .arg("--output")
            .arg(&archive)
            .arg(&input);
        cmd
    });
    let stats = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("stats").arg("--exact").arg(&archive);
        cmd
    });
    assert!(stats.contains("compression profile: archive-dna-rans\n"));
    let view = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view")
            .arg("--fastq")
            .arg("--threads")
            .arg("2")
            .arg("--strict")
            .arg(&archive);
        cmd
    });
    assert_eq!(view, fastq);
    let query = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("faidx").arg("--no-wrap").arg(&archive).arg("read3");
        cmd
    });
    assert_eq!(query, format!(">read3 description\n{sequence}\n"));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_experimental_quality_rans2_roundtrips_indexed_fastq()
{
    for mode in [
        "--experimental-quality-rans2",
        "--experimental-quality-rans2-representative",
    ] {
        check_quality_rans2_roundtrip(mode);
    }
}

fn check_quality_rans2_roundtrip(mode: &str)
{
    use libsfasta::prelude::SfastaParser;

    let dir = temp_dir("sfasta-cli-order2-quality");
    let representative = mode.ends_with("-representative");
    let input = dir.join(if representative {
        "reads.fastq.gz"
    } else {
        "reads.fastq"
    });
    let output = dir.join("reads.sfasta");
    let a = "ACGTacgtn".repeat(2193);
    let b = "AGCUYR".repeat(119);
    let qa = "IIIIIABBI".repeat(2193);
    let qb = "#AAAII".repeat(119);
    let fastq = format!("@long record\n{a}\n+\n{qa}\n@short\n{b}\n+\n{qb}\n");
    if representative {
        use std::io::Write;

        let mut gzip = flate2::write::GzEncoder::new(
            fs::File::create(&input).unwrap(),
            flate2::Compression::fast(),
        );
        gzip.write_all(fastq.as_bytes()).unwrap();
        gzip.finish().unwrap();
    } else {
        fs::write(&input, &fastq).unwrap();
    }

    run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--archive-dna")
            .arg("--raw-sequences")
            .arg(mode)
            .arg("--threads")
            .arg("4")
            .arg("--output")
            .arg(&output)
            .arg(&input);
        cmd
    });
    let mut reader = SfastaParser::open_pread(&output).unwrap();
    let by_ordinal = reader.get_sequence_by_index(0).unwrap().unwrap();
    assert_eq!(by_ordinal.sequence.as_deref(), Some(a.as_bytes()));
    assert_eq!(by_ordinal.scores.as_deref(), Some(qa.as_bytes()));
    let by_name = reader.get_sequence_by_id("short").unwrap().unwrap();
    assert_eq!(by_name.scores.as_deref(), Some(qb.as_bytes()));
    let rendered = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view")
            .arg("--fastq")
            .arg("--no-wrap")
            .arg("--threads")
            .arg("4")
            .arg(&output);
        cmd
    });
    assert_eq!(rendered, fastq);
    let fasta = dir.join("sequence.fa");
    fs::write(&fasta, format!(">seq\n{b}\n")).unwrap();
    let error = run_err({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg(mode)
            .arg("--output")
            .arg(&output)
            .arg(&fasta);
        cmd
    });
    assert!(error.contains("requires FASTQ qualit"), "{error}");
    let mut reader = SfastaParser::open_pread(&output).unwrap();
    assert_eq!(
        reader
            .get_sequence_by_id("short")
            .unwrap()
            .unwrap()
            .scores
            .as_deref(),
        Some(qb.as_bytes()),
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_raw_sequences_overrides_packing_and_preserves_fastq()
{
    use libsfasta::index::compression::CompressionConfig;

    let dir = temp_dir("sfasta-cli-raw-sequences");
    let input = dir.join("reads.fastq");
    let archive = dir.join("reads.sfasta");
    let sequence = "ACGTACGTacgtUNRys".repeat(80);
    let qualities = "I".repeat(sequence.len());
    let fastq = format!("@read1 description\n{sequence}\n+\n{qualities}\n");
    fs::write(&input, &fastq).expect("write generated FASTQ");

    for profile in ["--archive", "--archive-dna"] {
        run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("convert")
                .arg(profile)
                .arg("--raw-sequences")
                .arg("--output")
                .arg(&archive)
                .arg(&input);
            cmd
        });
        let stats = run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("stats").arg("--exact").arg(&archive);
            cmd
        });
        let expected_payload_len = CompressionConfig::new()
            .with_compression_level(22)
            .compress(sequence.as_bytes())
            .expect("compress raw sequence bytes")
            .len();
        let seq_stats = stats
            .lines()
            .find(|line| line.trim_start().starts_with("seq_payload "))
            .expect("sequence lane in archive stats");
        assert_eq!(
            seq_stats
                .split_whitespace()
                .nth_back(1)
                .unwrap()
                .parse::<usize>()
                .unwrap(),
            expected_payload_len
        );
        let view = run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("view")
                .arg("--fastq")
                .arg("--no-wrap")
                .arg(&archive);
            cmd
        });
        assert_eq!(view, fastq);
        let indexed = run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("faidx").arg("--no-wrap").arg(&archive).arg("read1");
            cmd
        });
        assert_eq!(indexed, format!(">read1 description\n{sequence}\n"));
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_fastq_view_roundtrip()
{
    let dir = temp_dir("sfasta-cli-fastq");
    let fixture = workspace_root().join("libsfasta/test_data/test.fastq");
    let input = dir.join("test.fastq");
    let output = dir.join("test.sfasta");
    fs::copy(&fixture, &input).expect("copy fixture");

    run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--threads")
            .arg("1")
            .arg(input.as_os_str());
        cmd
    });

    assert!(output.exists(), "converted sfasta missing");

    let fastq = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view").arg("--fastq").arg(output.as_os_str());
        cmd
    });
    assert!(fastq.starts_with("@synthetic_read_1"));
    assert!(fastq.contains("\n+\n"));

    let fastq_parallel = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view")
            .arg("--fastq")
            .arg("--threads")
            .arg("2")
            .arg(output.as_os_str());
        cmd
    });
    assert_eq!(fastq, fastq_parallel);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_record_group_fastq_faidx_parallel_matches_serial_at_threshold()
{
    const QUERY_ORDINALS: [usize; 16] =
        [0, 64, 7, 95, 31, 72, 1, 80, 45, 65, 12, 94, 55, 68, 3, 90];

    let dir = temp_dir("sfasta-cli-fastq-faidx-parallel");
    let input = dir.join("reads.fastq");
    let output = dir.join("reads.sfasta");
    let sequence = "ACGT".repeat(1024);
    let qualities = "I".repeat(sequence.len());
    let mut fastq = String::with_capacity(96 * 8250);
    for ordinal in 0..96 {
        fastq.push_str(&format!(
            "@read_{ordinal:05} metadata_{ordinal:05}\n{sequence}\n+\n{qualities}\n"
        ));
    }
    fs::write(&input, fastq).expect("write generated FASTQ");

    run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--threads")
            .arg("1")
            .arg("--rg-balanced")
            .arg(input.as_os_str());
        cmd
    });
    assert!(output.exists(), "converted sfasta missing");

    let query_ids = (0..65)
        .map(|query_idx| {
            format!(
                "read_{:05}",
                QUERY_ORDINALS[query_idx % QUERY_ORDINALS.len()]
            )
        })
        .collect::<Vec<_>>();

    let serial = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("faidx")
            .arg("--no-wrap")
            .arg("--threads")
            .arg("1")
            .arg(output.as_os_str())
            .args(&query_ids);
        cmd
    });
    let parallel = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("faidx")
            .arg("--no-wrap")
            .arg("--threads")
            .arg("4")
            .arg(output.as_os_str())
            .args(&query_ids);
        cmd
    });

    assert_eq!(parallel, serial);
    assert!(serial.starts_with(">read_00000 metadata_00000\n"));
    assert_eq!(
        serial.lines().filter(|line| line.starts_with('>')).count(),
        query_ids.len()
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_parallel_view_preserves_order_across_bounded_jobs()
{
    let dir = temp_dir("sfasta-cli-parallel-view-jobs");
    let input = dir.join("many_records.fasta");
    let output = dir.join("many_records.sfasta");
    let sequence = "ACGT".repeat(64);
    let mut fasta = String::with_capacity(9000 * 300);
    for ordinal in 0..9000 {
        fasta.push_str(&format!(
            ">record_{ordinal:05} header_{ordinal:05}\n{sequence}\n"
        ));
    }
    fs::write(&input, fasta).expect("write generated FASTA");

    run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--threads")
            .arg("1")
            .arg("--rg-balanced")
            .arg(input.as_os_str());
        cmd
    });
    assert!(output.exists(), "converted sfasta missing");

    let serial = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view")
            .arg("--line-length")
            .arg("37")
            .arg("--threads")
            .arg("1")
            .arg(output.as_os_str());
        cmd
    });
    let parallel = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view")
            .arg("--line-length")
            .arg("37")
            .arg("--threads")
            .arg("3")
            .arg(output.as_os_str());
        cmd
    });

    assert_eq!(serial, parallel);
    assert!(parallel.starts_with(">record_00000 header_00000\n"));
    assert!(parallel.contains(">record_08192 header_08192\n"));
    assert!(parallel.contains(">record_08999 header_08999\n"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_parallel_fastq_view_preserves_order_across_bounded_jobs()
{
    let dir = temp_dir("sfasta-cli-parallel-fastq-jobs");
    let input = dir.join("many_reads.fastq");
    let output = dir.join("many_reads.sfasta");
    let sequence = "ACGT".repeat(32);
    let qualities = "I".repeat(sequence.len());
    let mut fastq = String::with_capacity(8300 * 300);
    for ordinal in 0..8300 {
        fastq.push_str(&format!(
            "@read_{ordinal:05} metadata_{ordinal:05}\n{sequence}\n+\n{qualities}\n"
        ));
    }
    fs::write(&input, fastq).expect("write generated FASTQ");

    run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert")
            .arg("--threads")
            .arg("1")
            .arg("--rg-balanced")
            .arg(input.as_os_str());
        cmd
    });
    assert!(output.exists(), "converted sfasta missing");

    let serial = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view")
            .arg("--fastq")
            .arg("--threads")
            .arg("1")
            .arg(output.as_os_str());
        cmd
    });
    let parallel = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("view")
            .arg("--fastq")
            .arg("--threads")
            .arg("3")
            .arg(output.as_os_str());
        cmd
    });

    assert_eq!(serial, parallel);
    assert!(parallel.starts_with("@read_00000 metadata_00000\n"));
    assert!(parallel.contains("@read_08192 metadata_08192\n"));
    assert!(parallel.contains("@read_08299 metadata_08299\n"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_faidx_keeps_source_order_across_streamed_batches()
{
    use std::{io::Write, process::Stdio};

    let fixture = workspace_root()
        .join("libsfasta/test_data/test_sequence_conversion.sfasta");
    let dir = temp_dir("sfasta-cli-faidx-sources");
    let ids_file = dir.join("query-ids.txt");
    fs::write(&ids_file, "test3 ".repeat(4097) + "missing-file\n")
        .expect("write query IDs");

    let mut child = Command::new(sfa_bin())
        .args(["faidx", "--no-wrap", "--stdin", "--ids-file"])
        .arg(&ids_file)
        .arg(&fixture)
        .args(["test4", "missing-positional"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn faidx");
    child.stdin.take().unwrap()
        .write_all("test2\u{3000}test4 missing-stdin\n".as_bytes())
        .expect("write query IDs to stdin");
    let output = child.wait_with_output().expect("wait for faidx");
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        concat!(
            "warning: ID not found: missing-positional\n",
            "warning: ID not found: missing-file\n",
            "warning: ID not found: missing-stdin\n",
            "warning: 3 / 4103 IDs not found\n",
        )
    );
    let expected = run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.args(["faidx", "--no-wrap"]).arg(&fixture)
            .arg("test4").args(std::iter::repeat_n("test3", 4097))
            .args(["test2", "test4"]);
        cmd
    });
    assert_eq!(output.stdout, expected.as_bytes());

    let empty = Command::new(sfa_bin())
        .args(["faidx", "--stdin"])
        .arg(fixture)
        .stdin(Stdio::null())
        .output()
        .expect("run faidx with no IDs");
    assert!(!empty.status.success());
    assert!(empty.stdout.is_empty());
    assert_eq!(empty.stderr, b"No query IDs provided\n");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_faidx_preserves_lossy_text_at_line_boundaries()
{
    let dir = temp_dir("sfasta-cli-faidx-wrap");
    let source = dir.join("wrap.fa");
    let archive = dir.join("wrap.sfasta");
    fs::write(&source, b">id note\xff\nA\xc3\xa9T\n").unwrap();
    run_ok({
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("convert").arg("-o").arg(&archive).arg(&source);
        cmd
    });
    for (flags, expected) in [
        (&["--no-wrap"][..], ">id note�\nAéT\n"),
        (&["--line-length", "2"][..], ">id note�\nA�\n�T\n\n"),
    ] {
        let mut cmd = Command::new(sfa_bin());
        cmd.arg("faidx").args(flags).arg(&archive).arg("id");
        assert_eq!(run_ok(cmd), expected);
    }
    fs::remove_dir_all(dir).unwrap();
}

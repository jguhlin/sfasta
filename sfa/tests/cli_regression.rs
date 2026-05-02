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
fn cli_record_group_preset_flags_convert()
{
    let dir = temp_dir("sfasta-cli-rg-presets");
    let fixture =
        workspace_root().join("libsfasta/test_data/test_convert.fasta");

    for preset in [
        "--rg-compact",
        "--rg-balanced",
        "--rg-random",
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

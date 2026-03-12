use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn main()
{
    if let Err(err) = real_main() {
        eprintln!("xtask: {err}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<(), String>
{
    let mut args = env::args().skip(1);
    match (args.next().as_deref(), args.next().as_deref()) {
        (Some("compat"), Some("all")) => {
            compat_samtools()?;
            compat_minimap2()?;
            compat_diamond()?;
            Ok(())
        }
        (Some("compat"), Some("samtools")) => compat_samtools(),
        (Some("compat"), Some("minimap2")) => compat_minimap2(),
        (Some("compat"), Some("diamond")) => compat_diamond(),
        _ => {
            eprintln!(
                "usage: cargo xtask compat <all|samtools|minimap2|diamond>"
            );
            Ok(())
        }
    }
}

fn workspace_root() -> PathBuf
{
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn temp_dir(prefix: &str) -> Result<PathBuf, String>
{
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let dir =
        env::temp_dir().join(format!("{prefix}-{}-{now}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn tool_exists(name: &str) -> bool
{
    Command::new("sh")
        .arg("-lc")
        .arg(format!("command -v {name} >/dev/null 2>&1"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn run_ok(cmd: &mut Command) -> Result<String, String>
{
    let output = cmd.output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "command failed: {:?}\nstdout={}\nstderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn ensure_local_binaries() -> Result<(PathBuf, PathBuf), String>
{
    let root = workspace_root();
    let status = Command::new("cargo")
        .arg("build")
        .arg("-p")
        .arg("sfasta")
        .arg("-p")
        .arg("preload")
        .arg("--quiet")
        .current_dir(&root)
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err("cargo build -p sfasta -p preload failed".to_string());
    }
    let sfa = root.join("target/debug/sfa");
    let preload = root.join("target/debug/libsfasta_translator.so");
    if !sfa.exists() {
        return Err(format!("missing binary: {}", sfa.display()));
    }
    if !preload.exists() {
        return Err(format!("missing preload library: {}", preload.display()));
    }
    Ok((sfa, preload))
}

fn make_dna_fixture(
    dir: &Path,
    sfa: &Path,
) -> Result<(PathBuf, PathBuf, PathBuf), String>
{
    let fasta = dir.join("ref.fasta");
    let sfasta = dir.join("ref.sfasta");
    let missing_gz = dir.join("ref.fasta.gz");
    fs::write(
        &fasta,
        b">seq1 demo header\nACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGT\n>seq2 other\nGGGGCCCCAAAATTTTGGGGCCCCAAAATTTTGGGGCCCCAAAATTTT\n",
    )
    .map_err(|e| e.to_string())?;
    run_ok(
        Command::new(sfa)
            .arg("convert")
            .arg("--threads")
            .arg("1")
            .arg(fasta.as_os_str()),
    )?;
    fs::rename(dir.join("ref.sfasta"), &sfasta).map_err(|e| e.to_string())?;
    let compat_path = dir.join("ref.fasta.sfasta");
    fs::copy(&sfasta, &compat_path).map_err(|e| e.to_string())?;
    Ok((fasta, compat_path, missing_gz))
}

fn make_protein_fixture(
    dir: &Path,
    sfa: &Path,
) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), String>
{
    let fasta = dir.join("protein.fasta");
    let sfasta = dir.join("protein.sfasta");
    let compat_path = dir.join("protein.fasta.sfasta");
    let missing_gz = dir.join("protein.fasta.gz");
    fs::write(
        &fasta,
        b">prot1 example\nMTEYKLVVVGAGGVGKSALTIQLIQNHFVDEYDPTI\n",
    )
    .map_err(|e| e.to_string())?;
    fs::write(
        dir.join("query.faa"),
        b">q1\nMTEYKLVVVGAGGVGKSALTIQLIQNHFVDEYDPTI\n",
    )
    .map_err(|e| e.to_string())?;
    run_ok(
        Command::new(sfa)
            .arg("convert")
            .arg("--threads")
            .arg("1")
            .arg(fasta.as_os_str()),
    )?;
    fs::rename(dir.join("protein.sfasta"), &sfasta)
        .map_err(|e| e.to_string())?;
    fs::copy(&sfasta, &compat_path).map_err(|e| e.to_string())?;
    Ok((fasta, compat_path, missing_gz, dir.join("query.faa")))
}

fn compat_samtools() -> Result<(), String>
{
    if !tool_exists("samtools") {
        eprintln!(
            "xtask: skipping samtools compatibility check (not installed)"
        );
        return Ok(());
    }

    let (sfa, preload) = ensure_local_binaries()?;
    let dir = temp_dir("sfasta-compat-samtools")?;
    let (_fasta, sfasta_path, missing_gz) = make_dna_fixture(&dir, &sfa)?;
    fs::copy(&sfasta_path, &missing_gz).map_err(|e| e.to_string())?;

    let stdout = run_ok(
        Command::new(&sfa)
            .arg("run")
            .arg("--preload")
            .arg(preload.as_os_str())
            .arg("--")
            .arg("samtools")
            .arg("dict")
            .arg(missing_gz.as_os_str()),
    )?;
    if !stdout.contains("@SQ\tSN:seq1") {
        return Err(format!("unexpected samtools output: {stdout}"));
    }
    eprintln!("xtask: samtools compatibility passed");
    let _ = fs::remove_dir_all(dir);
    Ok(())
}

fn compat_minimap2() -> Result<(), String>
{
    if !tool_exists("minimap2") {
        eprintln!(
            "xtask: skipping minimap2 compatibility check (not installed)"
        );
        return Ok(());
    }

    let (sfa, preload) = ensure_local_binaries()?;
    let dir = temp_dir("sfasta-compat-minimap2")?;
    let (_fasta, sfasta_path, missing_gz) = make_dna_fixture(&dir, &sfa)?;
    fs::copy(&sfasta_path, &missing_gz).map_err(|e| e.to_string())?;
    let query = dir.join("query.fa");
    fs::write(
        &query,
        b">query1\nACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGTACGT\n",
    )
    .map_err(|e| e.to_string())?;

    let stdout = run_ok(
        Command::new(&sfa)
            .arg("run")
            .arg("--preload")
            .arg(preload.as_os_str())
            .arg("--")
            .arg("minimap2")
            .arg("-x")
            .arg("sr")
            .arg("-c")
            .arg(missing_gz.as_os_str())
            .arg(query.as_os_str()),
    )?;
    if !stdout.contains("query1") || !stdout.contains("seq1") {
        return Err(format!("unexpected minimap2 output: {stdout}"));
    }
    eprintln!("xtask: minimap2 compatibility passed");
    let _ = fs::remove_dir_all(dir);
    Ok(())
}

fn compat_diamond() -> Result<(), String>
{
    if !tool_exists("diamond") {
        eprintln!(
            "xtask: skipping diamond compatibility check (not installed)"
        );
        return Ok(());
    }

    let (sfa, preload) = ensure_local_binaries()?;
    let dir = temp_dir("sfasta-compat-diamond")?;
    let (_fasta, sfasta_path, missing_gz, query) =
        make_protein_fixture(&dir, &sfa)?;
    fs::copy(&sfasta_path, &missing_gz).map_err(|e| e.to_string())?;
    let db = dir.join("diamond_db");

    run_ok(
        Command::new(&sfa)
            .arg("run")
            .arg("--preload")
            .arg(preload.as_os_str())
            .arg("--")
            .arg("diamond")
            .arg("makedb")
            .arg("--in")
            .arg(missing_gz.as_os_str())
            .arg("-d")
            .arg(db.as_os_str()),
    )?;

    let stdout = run_ok(
        Command::new("diamond")
            .arg("blastp")
            .arg("--db")
            .arg(db.as_os_str())
            .arg("--query")
            .arg(query.as_os_str())
            .arg("--outfmt")
            .arg("6"),
    )?;
    if !stdout.contains("q1") || !stdout.contains("prot1") {
        return Err(format!("unexpected diamond output: {stdout}"));
    }
    eprintln!("xtask: diamond compatibility passed");
    let _ = fs::remove_dir_all(dir);
    Ok(())
}

#[cfg(unix)]
mod unix_only
{
    use std::{
        fs,
        io::Write,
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

    fn build_preload_lib() -> Option<PathBuf>
    {
        let status = Command::new("cargo")
            .arg("build")
            .arg("-p")
            .arg("preload")
            .arg("--quiet")
            .current_dir(workspace_root())
            .status()
            .ok()?;
        if !status.success() {
            return None;
        }
        let lib = workspace_root().join("target/debug/libsfasta_translator.so");
        lib.exists().then_some(lib)
    }

    fn compile_zlib_reader(dir: &Path) -> Option<PathBuf>
    {
        let gcc = match Command::new("gcc").arg("--version").output() {
            Ok(output) if output.status.success() => "gcc",
            _ => return None,
        };

        let src = dir.join("read_gz.c");
        let exe = dir.join("read_gz");
        let mut fh = fs::File::create(&src).ok()?;
        fh.write_all(
            br#"#include <stdio.h>
#include <zlib.h>
int main(int argc, char **argv) {
    if (argc != 2) return 64;
    gzFile f = gzopen(argv[1], "rb");
    if (!f) return 65;
    char buf[256];
    int n = gzread(f, buf, sizeof(buf) - 1);
    if (n < 0) {
        int err = 0;
        const char *msg = gzerror(f, &err);
        fprintf(stderr, "gzread error: %s\n", msg ? msg : "unknown");
        gzclose(f);
        return 66;
    }
    buf[n] = '\0';
    fwrite(buf, 1, (size_t)n, stdout);
    gzclose(f);
    return 0;
}
"#,
        )
        .ok()?;

        let status = Command::new(gcc)
            .arg(src.as_os_str())
            .arg("-lz")
            .arg("-O2")
            .arg("-o")
            .arg(exe.as_os_str())
            .status()
            .ok()?;
        if !status.success() {
            return None;
        }
        Some(exe)
    }

    #[test]
    fn sfa_run_preload_serves_missing_gz_from_sfasta()
    {
        let Some(preload_lib) = build_preload_lib() else {
            eprintln!(
                "skipping preload integration: preload library not available"
            );
            return;
        };

        let dir = temp_dir("sfasta-preload-e2e");
        let fasta = dir.join("assembly.fasta");
        let converted = dir.join("assembly.sfasta");
        let sfasta = dir.join("assembly.fasta.sfasta");
        let missing_gz = dir.join("assembly.fasta.gz");
        fs::write(&fasta, b">seq1 demo header\nACGTACGTACGT\n")
            .expect("write fasta");

        run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("convert")
                .arg("--threads")
                .arg("1")
                .arg(fasta.as_os_str());
            cmd
        });

        fs::rename(&converted, &sfasta).expect("rename converted sfasta");
        assert!(sfasta.exists(), "converted sfasta missing");
        assert!(
            !missing_gz.exists(),
            "missing gz fixture should stay absent"
        );

        let Some(helper) = compile_zlib_reader(&dir) else {
            eprintln!(
                "skipping preload integration: gcc/zlib toolchain unavailable"
            );
            let _ = fs::remove_dir_all(dir);
            return;
        };

        let output = run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("run")
                .arg("--preload")
                .arg(preload_lib.as_os_str())
                .arg("--")
                .arg(helper.as_os_str())
                .arg(missing_gz.as_os_str());
            cmd
        });

        assert!(output.starts_with(">seq1 demo header\nACGTACGTACGT"));

        let _ = fs::remove_dir_all(dir);
    }
}

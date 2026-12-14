#[cfg(target_os = "linux")]
mod linux
{
    use std::{
        env, fs,
        io::Write,
        path::{Path, PathBuf},
        process::Command,
        time::{SystemTime, UNIX_EPOCH},
    };

    use binseq::{
        cbq::{ColumnarBlockWriter, FileHeaderBuilder},
        SequencingRecordBuilder,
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

    fn build_preload_lib() -> PathBuf
    {
        let workspace = workspace_root();
        let target = env::var_os("CARGO_TARGET_DIR").map_or_else(
            || workspace.join("target"),
            |dir| workspace.join(dir),
        );
        run_ok({
            let mut cmd = Command::new("cargo");
            cmd.args(["build", "--locked", "-p", "preload", "--quiet"])
                .current_dir(&workspace);
            cmd
        });
        let lib = target.join("debug/libsfasta_translator.so");
        assert!(lib.is_file(), "preload library missing: {}", lib.display());
        lib
    }

    fn compile_zlib_reader(dir: &Path) -> PathBuf
    {
        let src = dir.join("read_gz.c");
        let exe = dir.join("read_gz");
        let mut fh = fs::File::create(&src).expect("create zlib helper");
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
        .expect("write C helper");

        run_ok({
            let mut cmd = Command::new("gcc");
            cmd.arg(&src).arg("-lz").args(["-O2", "-o"]).arg(&exe);
            cmd
        });
        exe
    }

    fn compile_plain_readers(dir: &Path) -> (PathBuf, PathBuf)
    {
        let fopen_src = dir.join("read_plain_fopen.c");
        let fopen_exe = dir.join("read_plain_fopen");
        fs::write(
            &fopen_src,
            br#"#include <stdio.h>
int main(int argc, char **argv) {
    if (argc != 2) return 64;
    FILE *f = fopen(argv[1], "rb");
    if (!f) return 65;
    char buf[256];
    size_t n = fread(buf, 1, sizeof(buf) - 1, f);
    buf[n] = '\0';
    fwrite(buf, 1, n, stdout);
    fclose(f);
    return 0;
}
"#,
        )
        .expect("write C helper");
        run_ok({
            let mut cmd = Command::new("gcc");
            cmd.arg(&fopen_src).args(["-O2", "-o"]).arg(&fopen_exe);
            cmd
        });

        let open_src = dir.join("read_plain_open.c");
        let open_exe = dir.join("read_plain_open");
        fs::write(
            &open_src,
            br#"#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc != 2) return 64;
    int fd = open(argv[1], O_RDONLY);
    if (fd < 0) return 65;
    char buf[256];
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    if (n < 0) {
        close(fd);
        return 66;
    }
    buf[n] = '\0';
    fwrite(buf, 1, (size_t)n, stdout);
    close(fd);
    return 0;
}
"#,
        )
        .expect("write C helper");
        run_ok({
            let mut cmd = Command::new("gcc");
            cmd.arg(&open_src).args(["-O2", "-o"]).arg(&open_exe);
            cmd
        });

        (fopen_exe, open_exe)
    }

    #[test]
    fn sfa_run_preload_serves_missing_gz_from_sfasta()
    {
        let preload_lib = build_preload_lib();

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

        let helper = compile_zlib_reader(&dir);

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

    #[test]
    fn sfa_run_preload_serves_direct_sfasta_to_plain_file_consumers()
    {
        let preload_lib = build_preload_lib();

        let dir = temp_dir("sfasta-preload-plain-e2e");
        let fasta = dir.join("assembly.fasta");
        let sfasta = dir.join("assembly.sfasta");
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

        let (fopen_helper, open_helper) = compile_plain_readers(&dir);

        let fopen_output = run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("run")
                .arg("--preload")
                .arg(preload_lib.as_os_str())
                .arg("--")
                .arg(fopen_helper.as_os_str())
                .arg(sfasta.as_os_str());
            cmd
        });
        assert!(fopen_output.starts_with(">seq1 demo header\nACGTACGTACGT"));

        let open_output = run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("run")
                .arg("--preload")
                .arg(preload_lib.as_os_str())
                .arg("--")
                .arg(open_helper.as_os_str())
                .arg(sfasta.as_os_str());
            cmd
        });
        assert!(open_output.starts_with(">seq1 demo header\nACGTACGTACGT"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sfa_run_preload_serves_direct_cbq_to_plain_file_consumers()
    {
        let preload_lib = build_preload_lib();

        let dir = temp_dir("sfasta-preload-cbq-plain-e2e");
        let cbq = dir.join("assembly.cbq");
        let header = FileHeaderBuilder::default().with_qualities(false).build();
        let file = fs::File::create(&cbq).expect("create CBQ fixture");
        let mut writer =
            ColumnarBlockWriter::new(file, header).expect("write CBQ header");
        let record = SequencingRecordBuilder::default()
            .s_header(b"seq1 demo header")
            .s_seq(b"ACGTACGTACGT")
            .build()
            .expect("build CBQ record");
        assert!(writer.push(record).expect("write CBQ record"));
        writer.finish().expect("finish CBQ fixture");
        drop(writer);

        let (fopen_helper, open_helper) = compile_plain_readers(&dir);

        let fopen_output = run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("run")
                .arg("--preload")
                .arg(preload_lib.as_os_str())
                .arg("--")
                .arg(fopen_helper.as_os_str())
                .arg(cbq.as_os_str());
            cmd
        });
        assert!(fopen_output.starts_with(">seq1 demo header\nACGTACGTACGT"));

        let open_output = run_ok({
            let mut cmd = Command::new(sfa_bin());
            cmd.arg("run")
                .arg("--preload")
                .arg(preload_lib.as_os_str())
                .arg("--")
                .arg(open_helper.as_os_str())
                .arg(cbq.as_os_str());
            cmd
        });
        assert!(open_output.starts_with(">seq1 demo header\nACGTACGTACGT"));

        let _ = fs::remove_dir_all(dir);
    }
}

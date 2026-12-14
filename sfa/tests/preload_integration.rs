#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod linux
{
    use std::{
        env, fs,
        io::{BufRead, BufReader, Write},
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::OnceLock,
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

    fn fuse_enabled() -> bool {
        env::var_os("SFASTA_TEST_FUSE").as_deref() == Some(std::ffi::OsStr::new("1"))
    }

    fn build_preload_lib() -> PathBuf
    {
        static LIBRARY: OnceLock<PathBuf> = OnceLock::new();
        LIBRARY.get_or_init(|| {
        let workspace = workspace_root();
        let profile = Path::new(sfa_bin()).parent().unwrap();
        let release = profile.ends_with("release");
        run_ok({
            let mut cmd = Command::new("cargo");
            cmd.args(["build", "--locked", "-p", "preload", "--quiet"])
                .current_dir(&workspace);
            if release {
                cmd.arg("--release");
            }
            cmd
        });
        let lib = profile.join("libsfasta_translator.so");
        assert!(lib.is_file(), "preload library missing: {}", lib.display());
        lib
        }).clone()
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
        if !fuse_enabled() { return; }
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

        assert_eq!(output, ">seq1 demo header\nACGTACGTACGT\n");
        let disabled = wrapped(&preload_lib)
            .env("SFASTA_PRELOAD_DISABLE_FALLBACK", "1")
            .arg(&helper)
            .arg(&missing_gz)
            .output()
            .unwrap();
        assert_eq!(disabled.status.code(), Some(65));
        let mut zlib_only = wrapped(&preload_lib);
        zlib_only.env("SFASTA_PRELOAD_DISABLE_PLAIN_HOOKS", "1")
            .arg(&helper).arg(&missing_gz);
        assert_eq!(run_ok(zlib_only), output);
        let mut gzip = flate2::write::GzEncoder::new(
            fs::File::create(&missing_gz).unwrap(), flate2::Compression::fast());
        gzip.write_all(b"existing gzip wins").unwrap();
        gzip.finish().unwrap();
        let mut passthrough = wrapped(&preload_lib);
        passthrough.arg(&helper).arg(&missing_gz);
        assert_eq!(run_ok(passthrough), "existing gzip wins");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sfa_run_preload_serves_direct_sfasta_to_plain_file_consumers()
    {
        if !fuse_enabled() { return; }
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
        if !fuse_enabled() { return; }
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

    fn wrapped(library: &Path) -> Command {
        let mut command = Command::new(sfa_bin());
        command
            .args(["run", "--preload"])
            .arg(library)
            .arg("--")
            .env_remove("SFASTA_PRELOAD_DISABLE_FALLBACK")
            .env_remove("SFASTA_PRELOAD_DISABLE_PLAIN_HOOKS");
        command
    }

    #[test]
    fn sfa_run_rejects_invalid_library_before_launch() {
        let dir = tempfile::tempdir().unwrap();
        let invalid = dir.path().join("invalid.so");
        fs::write(&invalid, b"invalid ELF").unwrap();
        let marker = dir.path().join("ran");
        let mut command = wrapped(&invalid);
        let output = command.args(["touch"]).arg(&marker).output().unwrap();
        assert_eq!(output.status.code(), Some(125));
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("cannot load translator"));
        assert!(!marker.exists());

        let source = dir.path().join("wrong.c");
        let wrong = dir.path().join("wrong.so");
        fs::write(&source, "const int sfasta_translator_abi = 99;").unwrap();
        let mut compile = Command::new("cc");
        compile
            .args(["-shared", "-fPIC", "-o"])
            .arg(&wrong)
            .arg(&source);
        run_ok(compile);
        let output =
            wrapped(&wrong).arg("touch").arg(&marker).output().unwrap();
        assert_eq!(output.status.code(), Some(125));
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("incompatible ABI"));
        assert!(!marker.exists());
    }

    #[test]
    fn sfa_run_requires_acknowledgement_and_unmounts_on_signal() {
        if !fuse_enabled() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("unacknowledged.c");
        let library = dir.path().join("unacknowledged.so");
        fs::write(&source, "const int sfasta_translator_abi = 1;").unwrap();
        let mut compile = Command::new("cc");
        compile
            .args(["-shared", "-fPIC", "-o"])
            .arg(&library)
            .arg(&source);
        run_ok(compile);
        let output = wrapped(&library).arg("/bin/true").output().unwrap();
        assert_eq!(output.status.code(), Some(125));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("without loading")
        );

        let mut command = wrapped(&build_preload_lib());
        let mut child = command
            .args([
                "/bin/sh",
                "-c",
                r#"printf '%s\n' "$SFASTA_RUN_MOUNT"; exec sleep 60"#,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut path = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut path)
            .unwrap();
        let mount = Path::new(path.trim_end());
        assert!(mount.is_dir());
        assert_eq!(
            fs::metadata(mount.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
        assert_eq!(child.wait().unwrap().code(), Some(143));
        assert!(!mount.parent().unwrap().exists());

        let output = wrapped(&build_preload_lib())
            .args(["/bin/sh", "-c", "kill -PIPE $$"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(141));
    }

    fn convert(source: &Path, archive: &Path, extra: &[&str]) {
        let mut cmd = Command::new(sfa_bin());
        cmd.args(["convert", "--threads", "1", "--output"])
            .arg(archive)
            .args(extra)
            .arg(source);
        run_ok(cmd);
    }

    #[test]
    fn sfa_run_native_seek_and_tool_compatibility() {
        if !fuse_enabled() {
            return;
        }
        let library = build_preload_lib();
        let dir = tempfile::tempdir().unwrap();
        let fasta = dir.path().join("reference.fa");
        let archive = dir.path().join("reference.fa.sfasta");
        let fastq = dir.path().join("reads.fastq");
        let reads_archive = dir.path().join("reads.fastq.sfasta");
        let mut state = 31_u64;
        let sequence: Vec<u8> = (0..300_000)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                b"ACGT"[(state >> 62) as usize]
            })
            .collect();
        let mut reference = fs::File::create(&fasta).unwrap();
        reference.write_all(b">reference demo header\n").unwrap();
        reference.write_all(&sequence).unwrap();
        reference.write_all(b"\n>other\nAcNTuRY\n").unwrap();
        let mut reads = fs::File::create(&fastq).unwrap();
        for i in 0..40 {
            writeln!(reads, "@read{i}").unwrap();
            reads
                .write_all(&sequence[4000 * i..4000 * i + 150])
                .unwrap();
            reads.write_all(b"\n+\n").unwrap();
            for j in 0..150 {
                reads.write_all(&[b"FIA#"[(j / 11 + i) % 4]]).unwrap();
            }
            reads.write_all(b"\n").unwrap();
        }
        convert(&fasta, &archive, &[]);
        convert(
            &fastq,
            &reads_archive,
            &["--experimental-quality-rans2-representative"],
        );

        let mut align = Command::new("minimap2");
        align.args(["-x", "sr", "-t", "1"]).arg(&fasta).arg(&fastq);
        let expected = run_ok(align);
        assert!(!expected.is_empty());
        let mut wrapped_align = wrapped(&library);
        wrapped_align
            .args(["minimap2", "-x", "sr", "-t", "1"])
            .arg(&archive)
            .arg(&reads_archive);
        assert_eq!(run_ok(wrapped_align), expected);

        let mut cat = wrapped(&library);
        cat.arg("cat").arg(&reads_archive);
        assert_eq!(run_ok(cat).as_bytes(), fs::read(&fastq).unwrap());

        let intervals = [
            "reference:281001-281073",
            "reference:3-65",
            "other:2-6",
            "reference:177003-177024",
        ];
        let mut expected = Command::new("samtools");
        expected
            .args(["faidx", "-n", "60"])
            .arg(&fasta)
            .args(intervals);
        let expected = run_ok(expected);
        let mut index = wrapped(&library);
        index.args(["samtools", "faidx"]).arg(&archive);
        run_ok(index);
        assert!(dir.path().join("reference.fa.sfasta.fai").is_file());
        assert!(!dir.path().join("reference.fa.sfasta.gzi").exists());
        let mut fetch = wrapped(&library);
        fetch
            .args(["samtools", "faidx", "-n", "60"])
            .arg(&archive)
            .args(intervals);
        assert_eq!(run_ok(fetch), expected);
        let mut native =
            libsfasta::prelude::SfastaParser::open_pread(&archive).unwrap();
        let mut native_text = Vec::new();
        for (name, ordinal, start, end) in [
            (intervals[0], 0, 281000, 281073),
            (intervals[1], 0, 2, 65),
            (intervals[2], 1, 1, 6),
            (intervals[3], 0, 177002, 177024),
        ] {
            writeln!(native_text, ">{name}").unwrap();
            let bases = native
                .get_sequence_window_by_ordinal(ordinal, start, end)
                .unwrap()
                .unwrap();
            for line in bases.chunks(60) {
                native_text.extend_from_slice(line);
                native_text.push(b'\n');
            }
        }
        assert_eq!(native_text, expected.as_bytes());

        let mut metadata = wrapped(&library);
        metadata.args(["stat", "-c", "%s"]).arg(&archive);
        assert_eq!(
            run_ok(metadata).trim().parse::<u64>().unwrap(),
            fs::metadata(&fasta).unwrap().len()
        );

        let mut offsets = wrapped(&library);
        offsets
            .args([
                "python3",
                "-c",
                r#"
import concurrent.futures
import mmap
import os
import sys
root = os.open(sys.argv[1], os.O_RDONLY | os.O_DIRECTORY)
with open(sys.argv[3], 'rb') as source:
    want = source.read()
def verify(offset):
    fd = os.open(sys.argv[2], os.O_RDONLY, dir_fd=root)
    try:
        assert os.fstat(fd).st_size == len(want)
        assert os.lseek(fd, -5, os.SEEK_END) == len(want) - 5
        assert os.read(fd, 10) == want[-5:]
        assert os.pread(fd, 61, offset) == want[offset:offset + 61]
        with mmap.mmap(fd, 0, access=mmap.ACCESS_READ) as contents:
            assert contents[offset:offset + 61] == want[offset:offset + 61]
    finally:
        os.close(fd)
with concurrent.futures.ThreadPoolExecutor(4) as workers:
    list(workers.map(verify, [1, 180001, 15, 270003, 61000, 300000]))
"#,
            ])
            .arg(dir.path())
            .arg(archive.file_name().unwrap())
            .arg(&fasta);
        run_ok(offsets);
    }

    #[test]
    fn sfa_run_archive_errors_survive_a_child_that_ignores_them() {
        if !fuse_enabled() {
            return;
        }
        let library = build_preload_lib();
        let dir = tempfile::tempdir().unwrap();
        let fasta = dir.path().join("source.fa");
        let scoreless = dir.path().join("scoreless.fastq.sfasta");
        let broken = dir.path().join("broken.sfasta");
        fs::write(&fasta, b">one\nACGT\n").unwrap();
        convert(&fasta, &scoreless, &[]);
        fs::write(&broken, b"invalid archive").unwrap();
        for (archive, errno) in [(&scoreless, "22"), (&broken, "5")] {
            let output = wrapped(&library)
                .args([
                    "python3",
                    "-c",
                    r#"
import os, sys
try:
    os.open(sys.argv[1], os.O_RDONLY)
except OSError as error:
    assert error.errno == int(sys.argv[2])
else:
    raise AssertionError('invalid archive opened')
"#,
                ])
                .arg(archive)
                .arg(errno)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(125), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stderr)
                .contains("archive open:"));
        }

        let archive = dir.path().join("source.sfasta");
        convert(&fasta, &archive, &[]);
        let output = wrapped(&library)
            .args([
                "python3",
                "-c",
                r#"
import errno, os, sys
sound = os.open(sys.argv[1], os.O_RDONLY)
with open(sys.argv[1], 'r+b') as source:
    source.truncate(3)
try:
    os.pread(sound, 1, 0)
except OSError as error:
    assert error.errno == errno.EIO
else:
    raise AssertionError('read error disappeared')
os.close(sound)
"#,
            ])
            .arg(&archive)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(125), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("archive read at byte"));
    }
}

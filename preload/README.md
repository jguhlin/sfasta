# preload

Optional runtime compatibility shim for tools that only know how to read gzipped FASTA/FASTQ.

The crate builds `libsfasta_translator.so` and intercepts common zlib entrypoints (`gzopen`,
`gzopen64`, `gzread`, `gzwrite`, `gzseek`, `gztell`, `gzgets`, `gzgetc`,
`gzputc`, `gzungetc`, `gzeof`, `gzerror`, `gzclearerr`, `gzbuffer`,
`gzsetparams`, `gzclose`, `gzclose_r`, `gzclose_w`, `gzdopen`, `gzoffset`,
and common htslib BGZF entrypoints (`bgzf_open`, `bgzf_dopen`, `bgzf_read`,
`bgzf_write`, `bgzf_seek`, `bgzf_close`, `bgzf_flush`).
`uncompress`, `zlibVersion`, `mmap`, `munmap`).

For `.sfasta` / `.sfa` paths opened through `gzopen*`, it converts stream output
on the fly so legacy consumers can process SFASTA files without code changes.
FASTA-like requested names emit FASTA text. FASTQ-like requested names
(`.fastq`, `.fq`, and compressed forms such as `.fastq.gz`) emit FASTQ text
only when the SFASTA file contains quality scores; scoreless FASTQ requests
fail rather than silently emitting FASTA.

With the optional `binseq-backend` cargo feature enabled, the same shim can also
serve `.cbq` / `.vbq` / `.bq` BINSEQ files through the same zlib-facing path.

In addition to the gzip/BGZF path, the shim now exposes direct `.sfasta` / `.sfa`
and `.cbq` / `.vbq` / `.bq` inputs to plain-file libc consumers as a read-only
FASTA or FASTQ stream. Direct names such as `reads.fastq.sfasta` request FASTQ
output when scores are present. The current plain-file hook surface covers
`fopen*`, `open*`, `openat*`, `access*`, `stat`, `lstat`, and `newfstatat`.

This path is intended for sequential libc readers. Random seek, mmap-compatible
emulation, and exact plain-file emulation are still out of scope.

Practical boundary:
- Works for many C/C++ consumers that go through libc file APIs.
- Does not cover Go/raw-syscall-heavy tools like `seqkit`, which still read the
  underlying `.sfasta` bytes directly and reject them as non-FASTA.

It also supports filename substitution for common compressed FASTA/FASTQ suffixes:
`.fa.gz`, `.fna.gz`, `.fasta.gz`, `.fastq.gz`, `.fq.gz`, `.bgz`, `.fgz`, etc.  
If a file is opened read-only and the exact filename is missing, preload will try
`<base>.sfasta` first, then `<base>.cbq` / `<base>.vbq` / `<base>.bq` when the
`binseq-backend` feature is enabled. `<base>` is the requested filename with only
the final compression suffix removed. If the original file exists, it is always preferred.

Read-path behavior for SFASTA is supported; write support continues to passthrough
to the system `zlib`.

## Build

```bash
cargo build -p preload --release
```

Optional BINSEQ backend:

```bash
cargo build -p preload --release --features binseq-backend
```

Shared object is emitted as:

- `target/release/libsfasta_translator.so`

## Quick smoke test

```bash
# Build a tiny sfasta file first with the sfa CLI
printf ">a\nACGT\n" > /tmp/test.fa
cargo run -p sfasta -- convert /tmp/test.fa > /tmp/test.sfasta

# Run a zlib reader against it via LD_PRELOAD
LD_PRELOAD=$PWD/target/release/libsfasta_translator.so \
  <command that uses gzopen/gzread> /tmp/test.sfasta
```

- read-path passthrough for all non-SFASTA inputs
- read of `.sfasta`/`.sfa` (and magic `sfasta` header) inputs through `libsfasta`
- FASTQ virtual output for FASTQ-like requested names when the SFASTA file has quality scores
- mmap and munmap are passthrough to the system `libc`
- read-path substitution from compressed FASTA/FASTQ-like filenames into pre-generated `.sfasta` files
- optional BINSEQ substitution to `.cbq` / `.vbq` / `.bq` when built with `binseq-backend`
- direct `.sfasta` / `.sfa` and `.cbq` / `.vbq` / `.bq` support for many
  plain-file libc consumers, emitted as FASTA or FASTQ text
- write and random-seek behavior on SFASTA inputs is intentionally not supported

## Runtime environment

The preload shim reads its runtime configuration once, at first use. It does not
re-read environment variables on hot paths.

- `SFASTA_PRELOAD_THREADS`
  - Number of decode worker threads used for linear FASTA/FASTQ emission from `.sfasta`
  - Default: `4`
  - Range: `1..64`

- `SFASTA_PRELOAD_PREFETCH_RECORDS`
  - Bounded number of prefetched records buffered between decode workers and the reader
  - Default: `16`
  - Range: `1..1024`

- `SFASTA_PRELOAD_DISABLE_FALLBACK`
  - Disable filename substitution from missing `.fa.gz`/`.fasta.gz`/`.bgz`-like paths to `.sfasta`
  - Default: unset / fallback enabled
  - Set to `1`, `true`, `yes`, or `on` to disable

- `SFASTA_PRELOAD_FADVISE`
  - `random` (default), `sequential`, or `off`
  - Controls the advisory access pattern applied when the shim opens `.sfasta` files directly

- `SFASTA_PRELOAD_DISABLE_PLAIN_HOOKS`
  - Disable direct plain-file interception for `.sfasta` / `.cbq`-style paths
  - Default: unset / plain-file hooks enabled
  - Set to `1`, `true`, `yes`, or `on` to disable

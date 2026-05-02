# Introduction
Sfasta is an indexed replacement for FASTA/Q with three main goals:

- fast random access by sequence ID or ordinal
- strong compression with the index included in the file
- a clean programmatic API for batch retrieval and ML-style random window access

The current format is SFASTA v1:

- fixed file magic + version header
- immutable on-disk layout
- hard-fail on unsupported older experimental layouts

The default codec is ZSTD. Archive-oriented presets, DNA-specific transforms,
and alternative codecs such as XZ and OpenZL are also supported.

# Usage
## Installation
`cargo install sfasta` [Don't have cargo?](https://rustup.rs/)

## Usage

### Compression
To compress a file:
```bash
sfa convert MyFile.fasta

#You can also convert directly from gzipped files:
sfa convert MyFile.fasta.gz
```

For very large FASTA/FASTQ inputs, tune parser throughput with
`--parse-buffer-kb` (buffer size in KiB):

```bash
sfa convert MyFile.fasta --parse-buffer-kb 4096
```

You can benchmark this setting with:

```bash
./bench_scripts/bench_parse_buffer.sh MyFile.fasta
```

Compression profiles are supported. The built-in ones can be accessed with
`--default-dna`, `--fast`, `--small`, `--smallest`, `--archive`, `--archive-dna`, and `--archive-xz`.
```bash
sfa convert --default-dna ref.fna   # DNA-oriented default, random-access friendly
sfa convert --fast reads.fastq
sfa convert --archive reads.fastq   # zstd + large blocks
sfa convert --archive-dna ref.fna   # masked 2-bit DNA transform + zstd
sfa convert --archive-xz reads.fastq # xz + large blocks
```
`--default-dna` keeps the default geometry and zstd levels but applies `pack2_bit_masked` to sequence blocks. It is intended for DNA references where random access still matters.
`--fast` is optimized for faster conversion/read throughput with smaller default blocks.
`--small` and `--smallest` remain older size-focused presets.
`--archive` is a size-first preset using high-level ZSTD with large blocks and a wider on-disk ID index.
`--archive-dna` uses the same archive geometry but applies `pack2_bit_masked` to sequence blocks before compression; it is intended for DNA references with occasional ambiguous bases.
`--archive-xz` is the same geometry but uses XZ (max level) for users who prefer XZ-style ratio over speed.
`--archive` now auto-selects the DNA transform for clearly DNA-like inputs and can also switch selected archive-family metadata stores (currently `ids` and `masking`) to a smaller codec when the sampled payload shows a clear win. `--archive-xz` stays explicit and is not auto-mutated.
The general `default` preset now does the same DNA/RNA detection and promotes to `default-dna` for clearly nucleotide-like input. `--default-dna` remains available as the explicit version of that preset.

Preset geometry summary:

| Preset | Paged metadata geometry | `id_index` geometry |
| --- | --- | --- |
| `fast` | `random` (`128 / 8`) | `256 / 256 / 8` |
| `fastest` | `random` (`128 / 8`) | `256 / 256 / 8` |
| `default` | `balanced` (`256 / 16`) | `256 / 256 / 16` |
| `default-dna` | `balanced` (`256 / 16`) | `256 / 256 / 16` |
| `small` | `archive` (`1024 / 64`) | `1024 / 1024 / 32` |
| `smallest` | `archive` (`1024 / 64`) | `1024 / 1024 / 32` |
| `archive` | `archive` (`1024 / 64`) | `4096 / 4096 / 64` |
| `archive-dna` | `archive` (`1024 / 64`) | `4096 / 4096 / 64` |
| `archive-xz` | `archive` (`1024 / 64`) | `4096 / 4096 / 64` |

You can specify your own profile, using a template from [GitHub](https://github.com/jguhlin/sfasta) as an starting point:
```
sfa convert -p myprofile.yml reads.fastq
```

Advanced tuning: custom profiles can also tune the on-disk ID index:

- `id_index.order`
- `id_index.branch_factor`
- `id_index.front_coded_restart`

The same advanced controls are available directly on the CLI:

```bash
sfa convert \
  --id-index-order 256 \
  --id-index-branch-factor 256 \
  --id-index-front-coded-restart 16 \
  reads.fastq
```

You can use other compression schemes. The software automatically detects which is used and decompresses accordingly.

```bash
sfa convert --snappy MyFile.fasta
sfa convert --xz MyFile.fasta
sfa convert --openzl MyFile.fasta

# Reading the file "just works"
sfa view MyFile.sfasta 
```

You can also change the block size. Smaller blocks will speed up random access, while larger blocks will increase compression ratios. 512 (512kb, 524288 bytes) is default.

```bash
# This will create 8Mb blocks
sfa convert --block-size 8192 MyFile.fasta
```

For uniform-read FASTQ data, conversion can compact repeated fixed-length
sequence/quality locator runs:

```bash
# default threshold is 32 consecutive same-length records
sfa convert --fixed-layout-min-run 32 reads.fastq

# disable fixed-layout SeqLoc compaction entirely
sfa convert --fixed-layout-min-run 0 reads.fastq
```

Inspect space usage after conversion:

```bash
sfa stats reads.sfasta
RUST_LOG=debug sfa convert reads.fastq
```

`sfa stats` now reports fixed-layout coverage in the `seqlocs` section,
including the number of fixed layouts, records covered, stored fixed refs,
and explicit `Loc` bytes avoided.

Paged `seqlocs` and ordinal-ID stores support named geometry modes:

```bash
# balanced is the default
sfa convert --page-geometry balanced reads.fastq

# smaller pages and denser restart points for random lookup
sfa convert --page-geometry random reads.fastq

# larger pages and sparser restart points for smaller metadata
sfa convert --page-geometry archive reads.fastq
```

Explicit numeric overrides take precedence over the named mode:

```bash
sfa convert \
  --page-geometry archive \
  --seqlocs-page-target-records 512 \
  --seqlocs-restart-interval 32 \
  --ordinal-id-page-target-records 512 \
  --ordinal-id-restart-interval 32 \
  reads.fastq
```

For most users, the built-in presets are the intended interface. The raw
geometry and `id_index` flags are for benchmarking, custom profiles, and
programmatic tuning.

View a file:
```bash
sfa view MyFile.sfasta
sfa view --no-wrap MyFile.sfasta
sfa view --fastq reads.sfasta
sfa view --fastq --threads 8 reads.sfasta
```

Query a file by sequence ID:
```bash
sfa faidx MyFile.sfasta Chr1
sfa faidx --no-wrap MyFile.sfasta Chr1
```

For large ID lists, pass a file or stdin:
```bash
sfa faidx MyFile.sfasta --ids-file ids.txt
cat ids.txt | sfa faidx MyFile.sfasta --stdin
```

`sfa faidx` consumes `--ids-file` and `--stdin` in batches so very large
query sets do not get fully buffered in memory before execution.

For large random-sampling batches, enable multiple threads and async index reads:
```bash
sfa faidx MyFile.sfasta --ids-file ids.txt --threads 16 --async
```
For benchmarking, we now focus on thread counts **8, 16, 24** (lower counts provide less signal for this workload).

For help:
```bash
sfa --help
```

### Legacy interoperability

This repository includes a Unix `LD_PRELOAD` shim (`preload`) so tools that use `zlib`/HTSlib APIs can read
`*.sfasta` files via legacy compressed FASTA/FASTQ names (for example `*.fasta.gz`, `*.fa.gz`, `*.fna.gz`, `*.bgz`, `*.fgz`).
FASTQ-like requested names such as `reads.fastq.gz` emit FASTQ when the backing
SFASTA file contains quality scores; scoreless files fail FASTQ requests rather
than being silently exposed as FASTA.

Build the shim:
```bash
cargo build -p preload --release
```

Use it manually (zlib API check):
```bash
cat > /tmp/read_sfasta.c <<'EOF'
#include <stdio.h>
#include <zlib.h>
int main(int argc, char **argv) {
      gzFile f = gzopen(argv[1], "rb");
      if (!f) return 1;
      char b[4096];
      int n;
      while ((n = gzread(f, b, sizeof(b))) > 0) fwrite(b, 1, n, stdout);
      gzclose(f);
      return 0;
  }
  EOF
  cc -O2 -o /tmp/read_sfasta /tmp/read_sfasta.c -lz
  LD_PRELOAD=target/release/libsfasta_translator.so /tmp/read_sfasta genome.fasta.gz
```

For FASTQ, pre-generate `reads.fastq.sfasta` from `reads.fastq`; then tools that
open missing `reads.fastq.gz` through zlib can receive virtual FASTQ output from
the SFASTA file.

Or use the new `sfa run` entrypoint to avoid exporting `LD_PRELOAD` yourself:
```bash
sfa run --preload /path/to/libsfasta_translator.so -- /tmp/read_sfasta genome.fasta.gz
```
Legacy `htslib` callers that use BGZF APIs (`bgzf_open`, `bgzf_read`, `bgzf_seek`, `bgzf_close`, etc.) can use the same path-substitution behavior where
available.

`sfa run` sets `LD_PRELOAD` for the child process only and keeps it isolated to that command. If `--preload` is not
provided, `sfa run` attempts to locate `libsfasta_translator.so` automatically (for example `./target/release/libsfasta_translator.so`).
If your legacy tool opens files through `gzopen*`/`gzread*` family calls, this path substitution is applied;
if a tool uses another decompression path (e.g. `bgzf_*`), behavior depends on that tool’s runtime stack.
Direct `.sfasta` / `.cbq` paths now also work for many plain-file libc consumers via interposed
`fopen*` / `open*` / `stat*` calls, but this is still not universal. Go/raw-syscall-heavy tools such as
`seqkit` are outside the current compatibility boundary.

Note: `cargo install sfasta` installs only the `sfa` binary. The preload library is a separate build artifact and
must be built separately unless you build the workspace from source.

## Requirements
Sfasta is written in Rust and should work anywhere current Rust toolchains and
the supported compression backends work. The main development target has been
Linux. WASM support remains a design constraint for scalar fallback paths, but
is not the primary deployment target yet.

# Details

## Compression Types Supported
| Type | Status | Notes |
|:-----|:------:|:-----:|
| ZSTD | Default | Optimized |
| Brotli | Implemented | Could be more optimized |
| LZ4 | Implemented | Rust implementation does not support levels |
| XZ | Implemented | Slow, high compression |
| Snappy | Implemented | Not recommended |
| GZIP | Implemented | Not recommended |
| BZIP2 | Implemented | Not recommended |
| OpenZL | Enabled by default | Available for conversion/comparison codecs |
| NONE | | No compression, supported |

Compression can be set per store through YAML profiles. IDs are interpreted
from FASTA/Q records as the first token before the first space, for example:

```
>Chr1 This is the chromosome

---BOTTOM---
>Chr1 This is the chromosome
^---^ ^--------------------^
 ID    Header
```

The same rule applies for FASTQ.

## Data Types Supported

| Data | Status |
|:----:|:------:|
| Sequences | Fully supported, nucleotide, amino, and RNA (anything, really) |
| Sequence IDs | Fully Supported |
| Additional Header Information | Fully Supported |
| Quality Scores | Fully Supported |
| Masking | Fully Supported |
| Flags | Planned |
| Nanopore Signals | Planned |
| Base Modifications | Planned |
| Pangenome Graph | Maybe |
| Alignments | Not Planned. CRAM fulfills this role. |
| Variants | Too different, another solution needed. |

## Benchmarks

Current benchmark artifacts live in:

- `perf_baseline_2026-03-03/`
- `perf_baseline_2026-03-11/`
- `perf_baseline_2026-03-12/`

Those directories contain the current markdown/CSV outputs for thread scaling,
archive preset comparisons, metadata-size analysis, and ML random-window
retrieval.

### Current Summary

These are current reference numbers from `perf_baseline_2026-03-12/`.

#### UniProt Size

| Format | Size |
| --- | ---: |
| raw FASTA | `284,812,502` bytes |
| `sfasta` default | `81,704,845` bytes |
| `sfasta --archive` | `69,663,360` bytes |
| `bgzip` | `95,854,091` bytes |
| `bgzip` + `.fai` | `119,070,905` bytes |
| `zstd` | `78,660,457` bytes |

Practical comparison:

- `sfasta` default is smaller than `bgzip`, with the index included in the file.
- `sfasta --archive` is smaller than both `bgzip + .fai` and plain `zstd` on this corpus.

#### UniProt Random Access

200 ID lookups, 5 `hyperfine` runs:

| Command | Mean |
| --- | ---: |
| `sfa faidx ... --ids-file ...` | `355.2 ms` |
| `samtools faidx ...` | `446.5 ms` |

Practical comparison:

- `sfa faidx` was about `1.26x` faster than `samtools faidx` in this run.

#### Conversion Time

Representative conversion timings:

| Command | Real Time |
| --- | ---: |
| `sfa convert` (UniProt, default) | `2.30 s` |
| `sfa convert --archive` (UniProt) | `56.62 s` |
| `sfa convert` (Vgerm, default) | `1.25 s` |
| `sfa convert --default-dna` (Vgerm) | `0.72 s` |
| `sfa convert --archive-dna` (Vgerm) | `11.64 s` |

The full recorded outputs, store breakdowns, and CSVs are in
`perf_baseline_2026-03-12/readme_refresh.md` and
`perf_baseline_2026-03-24/default_dna_benchmarks.md`.

# Fuzzing

The `libsfasta` crate includes `cargo-fuzz` targets under `libsfasta/fuzz/`.
Run these from the `libsfasta/` directory. For target descriptions and replay
instructions, see `libsfasta/fuzz/README.md`.

Common smoke runs:
```
cargo fuzz run parse_fasta -- -runs=1000
cargo fuzz run parse_fastq -- -runs=1000
cargo fuzz run parse_sfasta -- -runs=5000
cargo fuzz run fuzz_seqloc -- -runs=5000
cargo fuzz run fuzz_compression_roundtrip -- -runs=2000
```

# FAQ

## I get a strange symbol near the progress bar
Install a font that supports the symbols used by the progress UI.

## Why so many dependencies?
The project supports multiple codecs and store-specific compression choices.
That flexibility is intentional. The on-disk format has a file-level version
marker and current code hard-fails on unsupported older layouts.

## Why samtools comparison?
`samtools faidx` is the most familiar baseline for indexed FASTA lookup. It is
not a perfect apples-to-apples comparison, but it is a practical one.

# File Format
See:

- `book/src/file_format.md`
- `libsfasta/src/format.md`
- `libsfasta/src/formats/sfasta.rs`

![Genomics Aotearoa](./static/genomics-aotearoa.png)

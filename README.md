# Introduction
Sfasta is an indexed replacement for FASTA/Q with three main goals:

- fast random access by sequence ID or ordinal
- strong compression with the index included in the file
- a clean programmatic API for batch retrieval and ML-style random window access

The writer produces SFASTA container v1 with record-group v6. The reader opens
record-group v4, v5, and v6 archives. See [the format specification](FORMAT.md)
for the layout and limits of legacy stream support.

The default codec is ZSTD. Archive-oriented presets, DNA-specific transforms,
and alternative codecs such as XZ and OpenZL are also supported.

# Usage
## Installation
`cargo install sfasta` [Don't have cargo?](https://rustup.rs/)

To build the current checkout on Linux, install Rust 1.92, a C/C++ compiler,
CMake, libclang, and the zlib development headers. Run
`cargo build --locked -p sfasta` to build `target/debug/sfa`, or add `--release`
to build `target/release/sfa`. Run `cargo test --workspace --locked` to check
the workspace, including the Linux preload tests.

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
`--default-dna`, `--fast`, `--small`, `--smallest`, `--archive`, `--archive-dna`, `--archive-dna-rans`, and `--archive-xz`.
```bash
sfa convert --default-dna ref.fna   # DNA-oriented default, random-access friendly
sfa convert --fast reads.fastq
sfa convert --archive reads.fastq   # zstd + large blocks
sfa convert --archive-dna ref.fna   # masked 2-bit DNA transform + zstd
sfa convert --archive-dna-rans reads.fastq
sfa convert --archive-xz reads.fastq # xz + large blocks
```
`--default-dna` applies lossless masked 2-bit packing before Zstd and is
intended for DNA references where random access still matters. The default
profile also samples the input and automatically chooses masked 2-bit DNA or
RNA packing when the alphabet supports it; case, ambiguity symbols, and T/U
are restored exactly. Protein-like and densely escaped inputs remain
untransformed. `--fast` and `--fastest` favor conversion/read speed,
`--small` and `--smallest` favor size, and the archive family uses larger
whole-group payloads for maximum ratio.

Current record-group policy summary:

| Preset | Sequence codec | Group target | Access policy |
| --- | --- | ---: | --- |
| `default` | Zstd 3 | 512 KiB | balanced 64 KiB chunks |
| `default-dna` | Zstd 3 + masked 2-bit | 512 KiB | balanced 64 KiB chunks |
| `fast` | Zstd 1 | 128 KiB | finer random access |
| `fastest` | Zstd -3 | 256 KiB | conversion speed first |
| `small` | Zstd 9 | 1 MiB | compression first |
| `smallest` | XZ 9 | 2 MiB | size first |
| `archive` | Zstd 22 | 4 MiB | whole-group compression |
| `archive-dna` | Zstd 22 + masked 2-bit | 4 MiB | whole-group compression |
| `archive-dna-rans` | Zstd 22 + masked 2-bit | 512 KiB | 32 KiB sequence chunks, 8 KiB rANS quality chunks |
| `archive-xz` | XZ 9 | 4 MiB | whole-group compression |

The independent `--rg-compact`, `--rg-balanced`, `--rg-random`,
`--rg-adaptive`, and `--rg-fast-random` flags change only
record-group/chunk geometry. They preserve the selected base profile's codecs
and transforms. `--rg-random` uses strict 32 KiB chunks. `--rg-adaptive` uses
48 KiB chunks within records longer than 64 KiB, while adjacent short records
share 64 KiB chunks to recover compression with bounded random-read
amplification.

`--archive-dna-rans` is an opt-in profile for lossless FASTQ compression.
It uses the first-order rANS 4x16 codec from
[HTSCodecs](https://github.com/samtools/htscodecs) for quality scores and
the archival DNA codecs for the other lanes. The smaller quality chunks
limit how much must be decoded for random full-read retrieval. The
`--rg-*` options override the chunk sizes. Reading these archives
requires a SFASTA build with rANS support, enabled by default on Unix.
[HTSCodecs license notices](python/LICENSE-HTSCODECS.md)

`--experimental-quality-rans2` selects previous-two rANS for FASTQ
quality scores. It trains one model from the file prefix and stores it inside
the archive. Quality chunks target 8 KiB and can be read independently.
Sequence settings still come from the selected profile and flags.

```bash
sfa convert --archive-dna --rg-random --experimental-quality-rans2 reads.fastq
```

This experimental codec is written only when requested. Readers need a build
that understands its experimental archive format. It uses an in-tree Rust coder
and adds no library dependencies.

For seekable FASTQ input, `--experimental-quality-rans2-representative`
samples qualities across the input during a separate pass and writes records
in their original order. It stores the same model and chunk representation as
prefix-trained previous-two rANS. Both training modes compose with the
selected sequence compression profile.

```bash
sfa convert --archive-dna-rans --experimental-quality-rans2-representative reads.fastq
```

The [indexed FASTQ benchmark](bench_scripts/cram_windows/PAPER_BENCHMARK.md)
compares the quality choices at matched chunk geometry and includes sequence
windows and full reads.

For transcript collections, `--raw-sequences` keeps the original sequence bytes
as input to the selected compressor. Try it with `--archive --rg-random` for
Zstd-22 and indexed retrieval, or with `--default-dna --rg-random` for the
faster Zstd-3 settings. The flag also overrides packing requested by a profile.
Archives use the existing SFASTA sequence codec and can be read by the same
readers as the selected profile.

```bash
sfa convert --archive --rg-random --raw-sequences transcripts.fa
```

You can specify your own profile, using a template from [GitHub](https://github.com/jguhlin/sfasta) as an starting point:
```
sfa convert -p myprofile.yml reads.fastq
```

You can use other compression schemes. The software automatically detects which is used and decompresses accordingly.

```bash
sfa convert --snappy MyFile.fasta
sfa convert --xz MyFile.fasta
sfa convert --openzl MyFile.fasta

# Reading the file "just works"
sfa view MyFile.sfasta 
```

You can also change the record-group target. Smaller groups generally improve
dispersed random access; larger groups generally improve compression. The
value is in KiB.

```bash
# This selects an 8 MiB group target
sfa convert --blocksize 8192 MyFile.fasta
```

For ML corpora whose sample order is tracked separately, IDs and header
suffixes can be omitted while retaining ordinal, length, batch, and window
access:

```bash
sfa convert --sequence-only training.fasta
```

Inspect space usage after conversion:

```bash
sfa stats reads.sfasta
sfa stats --exact reads.sfasta
RUST_LOG=debug sfa convert reads.fastq
```

Current files persist a 192-byte checksummed accounting summary, so ordinary
`sfa stats` reports record-group space usage at near-open cost, without seeking
into every group payload. `sfa stats --exact` rescans all lane directories and
requires them to match the persisted summary. Older files without the summary
transparently use the exact scan. Both modes report headers, dictionaries,
IDs, metadata, sequence/quality chunk tables and payloads, the group directory,
the ID hash index, and the optional ordinal-length index.

View a file:
```bash
sfa view MyFile.sfasta
sfa view --no-wrap MyFile.sfasta
sfa view --fastq reads.sfasta
sfa view --fastq --threads 8 reads.sfasta
```

For record-group files, FASTA output decodes and writes one sequence frame at
a time. Line wrapping continues correctly across frame boundaries, and a
chromosome-sized record is never assembled in memory; peak export memory is
bounded by group metadata, one compressed/decoded frame, and the output buffer.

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

For large random batches, enable multiple threads:
```bash
sfa faidx MyFile.sfasta --ids-file ids.txt --threads 16
```
Current record-group files also support explicit random-read backends:

```bash
sfa faidx MyFile.sfasta --ids-file ids.txt --threads 16 --io-backend pread
sfa faidx MyFile.sfasta Chr1 --io-backend mmap-random
```

`--io-backend auto` is the default. It uses a persistent positional-read
session for parallel, streamed, or large batches and keeps buffered I/O for a
tiny one-shot query. `buffered`, `pread`, `mmap`, and `mmap-random` can be
selected explicitly. Repeated IDs in a batch are resolved and decoded once,
then scattered back to their original positions.

`--async` is retained only for the legacy paged-index layout. Current
record-group archives already group and parallelize random reads directly.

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
| Type | Random-access role | Notes |
|:-----|:-------------------|:------|
| ZSTD | Recommended default | Best general size/latency balance; dictionaries supported |
| LZ4 | Lowest-latency preset | Reuses decode buffers; no meaningful level setting |
| NONE | Specialized ML/DNA | Useful with a packed-DNA transform when size is secondary |
| Brotli / XZ | Archive | Chunk-compatible, but each frame has high startup cost |
| Snappy / GZIP / BZIP2 | Compatible | Supported, but generally weaker than ZSTD/LZ4 here |
| OpenZL | Experimental | Feature-gated typed-compression backend |
| RLE | Typed/run-heavy lanes | Poor choice for ordinary sequence text |
| DeltaU32 | `u32` lanes only | Must not be selected globally or for byte-sequence lanes |

Every record-group sequence frame is independently compressed, so all byte
codecs support chunk-level random access. Codec backends still decode a whole
intersecting frame; frame/chunk geometry is therefore the minimum random-read
unit. For ML windows, use strict 32 KiB ZSTD random geometry for minimum read
amplification, adaptive 48/64 KiB geometry for a stronger space/latency
compromise, or the LZ4 fast-random preset for latency.

Ordinal window reads use a sequence-only directory path: they do not read or
decode IDs, headers, qualities, the ID hash index, or full record metadata.
Fixed-length groups also need no per-record sequence metadata. Packed-DNA
frames materialize only the requested final bases and retain the most recent
transformed frame for same-chunk reuse; uncompressed, untransformed chunks can
read the requested byte range directly.

Large variable-length archives additionally carry a compact, page-addressed
ordinal-length index. Point/batch length queries and seeded random-window
sampling use it without reading record groups, IDs, headers, qualities, or
sequence payloads. Shuffled length batches are served in physical page order
and scattered back to caller order. The most recent eligible-length rank plan
is retained, so repeated ML batches using the same minimum length do not rescan
the length payload. Archives with at most 65,536 records and archives whose
groups are all fixed-length omit this index automatically, so tiny files,
single chromosomes, and ordinary fixed-length read sets pay no space cost.

Fixed-width batches account for the exact union of already-hot and newly
touched frames. Batches that exceed the persistent cache budget use a transient
one-frame epoch, so nearby windows within one frame are decoded once while the
previous hot cache is restored afterward (including error paths). Raw
uncompressed ranges bypass this planning because they can read directly into
their output rows.

Rust callers can use `SfastaParser::open_mmap` for a persistent read-only map
with the operating system's normal access policy,
`SfastaParser::open_mmap_random` to request `MADV_RANDOM` for sparse access on
Unix, or `SfastaParser::open_pread` for persistent positional reads; ordinary
`open` remains buffered. `SfastaReadSession` adds reusable parallel batches
whose workers share one already-open file identity and immutable record-group
metadata while keeping decode caches local. Python exposes the same choices as
`Sfasta(path, io_backend="buffered"|"mmap"|"mmap_random"|"pread")`. Use
`mmap_random` when bounding page-cache overfetch and resident memory matters for
sparse access to an immutable local file. The reduced read-ahead can cost
throughput, so benchmark normal `mmap` and `pread` for cold random sequence
windows; normal `mmap` also remains appropriate for linear, mixed, or
already-warm access. Both mmap openers transparently fall back to positional
reads if mapping, or the requested advice, is unavailable; on non-Unix
platforms, `mmap_random` retains the normal mapping policy. Atomic pathname
replacement is safe for an already-open mapping or positional session: it
continues reading the original file identity. In-place mutation or truncation
is not safe; truncating an active mapping can terminate a Unix process with
`SIGBUS`. Prefer `pread` where in-place changes cannot be ruled out. Ordinary
POSIX random/sequential file advice is also best-effort: a filesystem that does
not implement the hint continues through the same correct I/O path.

Model-facing fixed-window APIs can return canonical DNA5 bytes directly, with
optional per-row reverse complements, or semantic packed DNA with four A/C/G/T
bases per byte plus a separate ambiguity bitmap. Both input-order and
physical-order variants keep row validity explicit, avoid loading sequence IDs,
and work independently of the underlying byte codec.

The optional `pack2_bit_masked`, `pack2_bit_masked_rna`, `pack2_bit_npos`, and
`pack3_bit` transforms run before the byte codec. Both masked 2-bit variants
preserve ambiguity bytes, mixed `T/U`, and lowercase soft-masking exactly; the
RNA variant packs uppercase `U` directly instead of storing it as an escape.
Automatic nucleotide detection selects the RNA variant for U-dominant input.
Plain 2-bit and N-position 2-bit reject alphabets they cannot represent
losslessly.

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

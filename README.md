# SFASTA

SFASTA stores FASTA and FASTQ records in compressed, indexed archives.

- Look up a sequence by exact ID or input ordinal.
- Store sequences, labels and qualities with independently configurable compression.
- Fetch batches of records or sequence windows through the Rust and Python APIs.

Version 0.4.0-rc.1 establishes the public archive baseline with container v1 and record-group v6. The optimized writer supports compact ID indexes, two-bit nucleotide sequences and optional rANS FASTQ qualities. [Format specification](https://jguhlin.github.io/sfasta/book/file_format.html)

The default codec is ZSTD. Archive-oriented presets, DNA-specific transforms,
and alternative codecs such as XZ and OpenZL are also supported.

The quickstart converts two FASTQ reads, retrieves them by ID and exports
their quality scores. The Python and Rust guides use the same records for
subsequence and batch queries. [CLI quickstart](https://jguhlin.github.io/sfasta/book/cli.html) ·
[Python queries](https://jguhlin.github.io/sfasta/book/python.html) ·
[Rust queries](https://jguhlin.github.io/sfasta/book/rust.html)

## Installation

For the release candidate, check out tag `v0.4.0-rc.1` and run `cargo install --locked --path sfa`. This installs the `sfa` CLI. The Linux binary bundle also includes the translator used by `sfa run`.

To build the current checkout on Linux, install Rust 1.92, a C/C++ compiler,
CMake, libclang, and the zlib development headers. Run
`cargo build --locked -p sfasta` to build `target/debug/sfa`, or add `--release`
to build `target/release/sfa`. Run `cargo test --workspace --locked` to check
the workspace. The Linux FUSE compatibility suite runs separately.

To reproduce the release artifacts, install Maturin 1.16.0 and run
`scripts/build-linux-release.sh`. It builds the CLI bundle, both Rust crates,
the Python source distribution, a wheel built from that source, and SHA-256 checksums.

## Usage

### Compression

Convert FASTA or gzipped FASTA with the same command.

```bash
sfa convert MyFile.fasta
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
`--default-dna`, `--fast`, `--fastest`, `--small`, `--smallest`, `--archive`, `--archive-dna`, `--archive-dna-rans`, and `--archive-xz`.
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
profile samples the input to select a lossless DNA or RNA transform when
the alphabet supports it. Case, ambiguity symbols and T/U are restored exactly.
Protein-like inputs use the byte codec directly. `--fast` and `--fastest`
favor conversion speed. `--small` and `--smallest` favor size.

The group target controls how much data is collected together. Chunk size
controls the independently compressed unit read for a window. The table
gives targets for nucleotide sequence and FASTQ quality data. Short protein
records can use different chunk targets.

| Preset | Sequence codec | Group target | Sequence / quality chunk target |
| --- | --- | ---: | --- |
| `default` | Zstd 3 | 512 KiB | 64 KiB / 64 KiB |
| `default-dna` | Zstd 3 + masked 2-bit | 512 KiB | 64 KiB / 64 KiB |
| `fast` | Zstd 1 | 512 KiB | 128 KiB / 128 KiB |
| `fastest` | Zstd -3 | 512 KiB | 256 KiB / 256 KiB |
| `small` | Zstd 9 | 1 MiB | 128 KiB / 128 KiB |
| `smallest` | XZ 9 | 2 MiB | 512 KiB / 512 KiB |
| `archive` | Zstd 22 | 4 MiB | whole lane within each group |
| `archive-dna` | Zstd 22 + masked 2-bit | 4 MiB | whole lane within each group |
| `archive-dna-rans` | Zstd 22 + masked 2-bit | 512 KiB | 32 KiB / 8 KiB (rANS) |
| `archive-xz` | XZ 9 | 4 MiB | whole lane within each group |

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
[HTSCodecs license notices](https://github.com/jguhlin/sfasta/blob/main/python/LICENSE-HTSCODECS.md)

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

The [indexed FASTQ benchmark](https://github.com/jguhlin/sfasta/blob/main/bench_scripts/cram_windows/PAPER_BENCHMARK.md)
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

To customize compression, copy a preset and pass the edited YAML to `sfa convert`. [Bundled profiles](https://github.com/jguhlin/sfasta/tree/main/libsfasta/compression_profiles)

```bash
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

Use `--noindex` to keep the record labels for listing and export while
omitting the ID hash index. Use `--sequence-only` when sample identity is
tracked by input order. It omits IDs, header suffixes and the ID index,
while retaining ordinal windows and FASTQ qualities.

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

The single-thread FASTA exporter streams chromosome-sized records a frame
at a time. Parallel export keeps output in input order and uses additional
buffers for its workers. FASTQ export writes the stored quality characters
and a bare `+` separator.

### Exact IDs and subsequences

`sfa faidx` takes exact record IDs and writes the matching sequences as FASTA.
The ID is case-sensitive and ends at the first ASCII space in the input label.

```bash
sfa faidx MyFile.sfasta Chr1
sfa faidx --no-wrap MyFile.sfasta Chr1
```

For a subsequence, the Python bindings accept zero-based, half-open
coordinates. These calls retrieve bases 100 through 199 by ID or from the
first record by ordinal, including when the window crosses compressed frames.
[Python query API](https://github.com/jguhlin/sfasta/blob/main/python/README.md)

```python
import sfasta

archive = sfasta.Sfasta("MyFile.sfasta")
by_id = archive.get_sequence_slice("Chr1", 100, 200)
by_ordinal = archive.get_sequence_window_by_index(0, 100, 200)
```

For large ID lists, pass a file or stdin.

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

On Linux/glibc, `sfa run` presents SFASTA as seekable FASTA or FASTQ to
compatible tools. It mounts a private read-only FUSE filesystem for the command.

```bash
cargo build --release --locked -p sfasta -p preload
target/release/sfa run -- minimap2 -x sr reference.fa.sfasta reads.fastq.sfasta
target/release/sfa run -- samtools faidx reference.fa.sfasta
target/release/sfa run -- samtools faidx reference.fa.sfasta chr1:200001-201000
```

Keep `sfa` and `libsfasta_translator.so` from the same build side by side.
Use `sfa run --preload PATH -- COMMAND …` for a separately installed shim.
The host needs FUSE, access to `/dev/fuse`, and permission to mount with
`fusermount3`. See the [compatibility suite and runtime options](https://github.com/jguhlin/sfasta/blob/main/preload/README.md).

## Requirements

SFASTA is written in Rust and should work anywhere current Rust toolchains and
the supported compression backends work. The main development target has been
Linux. WASM support remains a design constraint for scalar fallback paths, but
is not the primary deployment target yet.

## Compression and random access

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
unit. For ML windows, use `--rg-random` for 32 KiB chunks or
`--rg-adaptive` for the mixed 48/64 KiB layout. Use `--rg-fast-random --lz4` to combine
fast-random geometry with an explicit LZ4 codec override.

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

Nucleotide transforms run before the byte codec. The writer can select
`pack2_bit_runs` for DNA with long lowercase stretches or repeated ambiguity
symbols. [Two-bit DNA with edit runs](https://jguhlin.github.io/sfasta/book/file_format.html#two-bit-dna-with-edit-runs)

The `pack2_bit_masked` and `pack2_bit_masked_rna` transforms
preserve ambiguity bytes, mixed `T/U` and lowercase soft-masking exactly.
The RNA variant packs uppercase `U` directly.
Automatic nucleotide detection selects the RNA variant for U-dominant input.
Plain 2-bit and N-position 2-bit reject alphabets they cannot represent
losslessly.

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

The December 2026 optimization reports give the measured revisions, datasets
and replay commands. Use the report that matches the operation of interest.

| Workload | Measurements |
| --- | --- |
| Cold first ID, batches of hits and misses, opening cost | [Cold ID lookups and subsequences](https://github.com/jguhlin/sfasta/blob/main/perf_hot_loops_20261214/cold/README.md) |
| Sequential FASTA/FASTQ export and random slices by ID or ordinal | [Random access and sequential export](https://github.com/jguhlin/sfasta/blob/main/perf_hot_loops_20261214/access/README.md) |
| DNA/RNA decoding, genomes, Swiss-Prot, NovaSeq and Nanopore | [SIMD and end-to-end measurements](https://github.com/jguhlin/sfasta/blob/main/perf_hot_loops_20261214/simd/README.md) |
| FASTQ quality compression and indexed retrieval against uCRAM | [Paper benchmark inputs and replay](https://github.com/jguhlin/sfasta/blob/main/bench_scripts/cram_windows/PAPER_BENCHMARK.md) |

### March 2026 baseline

The numbers below were recorded during development in March. The UniProt
ID comparison includes command-line startup. [Original run and commands](https://github.com/jguhlin/sfasta/blob/main/perf_baseline_2026-03-12/readme_refresh.md)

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

| Command | Wall time | Run |
| --- | ---: | --- |
| `sfa convert` (UniProt, default) | 2.30 s | March 12 |
| `sfa convert --archive` (UniProt) | 56.62 s | March 12 |
| `sfa convert --archive-dna` (Vgerm) | 3.87 s | March 12 |
| `sfa convert` (Vgerm, default) | 1.25 s | March 24 |
| `sfa convert --default-dna` (Vgerm) | 0.72 s | March 24 |

The March 12 report records 16 conversion threads. The March 24 report
records a separate comparison of the default and default-DNA profiles.
[March 12 timings](https://github.com/jguhlin/sfasta/blob/main/perf_baseline_2026-03-12/readme_refresh.md#conversion-times) ·
[March 24 timings](https://github.com/jguhlin/sfasta/blob/main/perf_baseline_2026-03-24/default_dna_benchmarks.md#conversion)

## Fuzzing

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

## FAQ

### I get a strange symbol near the progress bar

Install a font that supports the symbols used by the progress UI.

### Why so many dependencies?

The project supports multiple codecs and store-specific compression choices.
That flexibility is intentional. The on-disk format has a file-level version
marker and current code hard-fails on unsupported older layouts.

### Why compare with samtools?

`samtools faidx` provides an indexed FASTA lookup that can be timed with the
same IDs as `sfa faidx`. The March comparison times a 200-ID request list
with both programs.

## File format

The repository’s `FORMAT.md` gives byte offsets for the container, record groups and
indexes, plus a worked subsequence lookup. The reader guide explains which
tables each query needs. [File format specification](https://jguhlin.github.io/sfasta/book/file_format.html) ·
[How readers locate records](https://jguhlin.github.io/sfasta/book/structs.html)

![Genomics Aotearoa](./static/genomics-aotearoa.png)

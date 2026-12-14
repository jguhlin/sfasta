# Targeted SFASTA performance measurements, 14 December 2026

On the 178.3 Mbp wasp assembly, indexed conversion took 1.19 s before and 1.03 s after the changes. Single-thread FASTA export fell from 369 to 285 ms and retrieval of 128 complete records from 543 to 393 ms. Export of uppercase coding DNA and RNA gained 1.43× and 1.45× respectively. Swiss-Prot remained codec-bound.

The [second pass](masked/README.md) profiles masked genome decoding and measures whole records, index lookups and subsequence queries by ID and ordinal.

The [third pass](access/README.md) adds the full GRCh38 reference, random one-at-a-time ID lookups and parallel chromosome export.

The [file format pass](format/README.md) compares a two-bit encoding for masked DNA with the previous default and measures how much space a more compact ID index could save.

The [ID index pass](index/README.md) measures compact ordinal gaps on short reads and proteins, including a two-million-read file, and tests lossless FASTQ quality-score prediction.

Cold ID lookups and subsequences were measured again on the same archives across positional, buffered and memory-mapped readers. [Cold lookup pass](cold/README.md)

The [SIMD and dependency refresh](simd/README.md) measures two-bit DNA and RNA decoding, genome conversion, subsequences and cold ID lookups.

## End-to-end timings

Each cell gives baseline → optimized median milliseconds and the baseline/optimized speed ratio. The thread count is the CLI setting. Export preserves FASTQ qualities for reads and uses the CLI’s default 80-column wrapping for FASTA. All timing runs used native release binaries.

| Input | Convert, 1 thread | Convert, 4 threads | Export, 1 thread | Export, 4 threads | Fetch 128 IDs, 1 thread |
|---|---:|---:|---:|---:|---:|
| Swiss-Prot | 346.1 → 351.0 (0.99×) | 149.1 → 151.9 (0.98×) | 90.5 → 91.1 (0.99×) | 49.1 → 45.6 (1.08×) | 38.4 → 42.5 (0.90×) |
| Coding DNA | 104.1 → 87.8 (1.19×) | 65.9 → 59.5 (1.11×) | 36.8 → 25.8 (1.43×) | 34.2 → 26.6 (1.28×) | 12.6 → 9.8 (1.29×) |
| Coding RNA | 92.6 → 88.7 (1.04×) | 70.3 → 61.4 (1.15×) | 34.8 → 23.9 (1.45×) | 32.9 → 23.1 (1.42×) | 12.2 → 8.8 (1.39×) |
| Lowercase coding DNA | 186.1 → 175.2 (1.06×) | 90.4 → 77.2 (1.17×) | 51.6 → 49.9 (1.03×) | 43.4 → 40.3 (1.08×) | 20.9 → 27.6 (0.76×) |
| Genome assembly | 1187.9 → 1034.3 (1.15×) | 590.5 → 511.3 (1.15×) | 368.8 → 285.0 (1.29×) | 370.2 → 283.7 (1.31×) | 543.1 → 392.5 (1.38×) |
| NovaSeq short reads | 254.1 → 241.4 (1.05×) | 134.5 → 129.3 (1.04×) | 124.9 → 108.4 (1.15×) | 53.2 → 51.4 (1.03×) | 28.7 → 28.0 (1.03×) |
| Nanopore long reads | 251.0 → 215.8 (1.16×) | 148.4 → 120.2 (1.23×) | 85.8 → 74.7 (1.15×) | 89.0 → 66.1 (1.35×) | 33.7 → 32.5 (1.04×) |

The genome has 138 records, so fetching 128 complete records reads much of the assembly. On the NovaSeq sample, the same request count returns 19,328 bases. Compare timings within each row.

### Short-operation confirmation

The five-run matrix suggested both double-digit speedups and regressions on small ID batches. A second pass pinned each process to CPU 8, warmed each workload once per binary, then ran 15 adjacent pairs in alternating order. Most of those differences shrank to 0–2%. The Nanopore query improvement persisted.

| Input | Fetch 128 IDs | Single-thread export |
|---|---:|---:|
| Swiss-Prot | 34.0 → 34.0 (1.00×) | 82.7 → 82.6 (1.00×) |
| Coding DNA | 7.5 → 7.3 (1.02×) | — |
| Coding RNA | 7.4 → 7.2 (1.02×) | — |
| Lowercase coding DNA | 19.9 → 19.8 (1.01×) | 43.3 → 43.4 (1.00×) |
| NovaSeq short reads | 27.0 → 26.8 (1.01×) | 115.6 → 101.8 (1.14×) |
| Nanopore long reads | 27.1 → 24.0 (1.13×) | 79.1 → 64.2 (1.23×) |

## Where instructions went

Callgrind 3.22.0 counted instructions for single-thread indexed conversion, export and ID retrieval on all seven full benchmark fixtures. Percentages below are exclusive instruction shares. Native wall-clock speedups are measured separately. The top 12 functions per profile and total instruction counts are in [hot-functions.csv](hot-functions.csv).

| Profile | Baseline hot loop | Change and effect |
|---|---|---|
| DNA and RNA conversion | Masked two-bit packing took 52.6% and 52.1% respectively. | One lookup per base supplies its code and escape flag. The common path handles four canonical bases together. The escape path emits deltas directly. Sampling counts input bytes before calculating composition. Total conversion instructions fell 19.9% for DNA and 17.7% for RNA. |
| DNA and RNA export | Two-bit expansion took 58.1% on both alphabets. | Reused the fixed-size expansion loop from the local production worktree. It writes quads into the sized output slice and handles partial quads at each end. Total export instructions fell 33.9% on both inputs. |
| Genome lookup | UTF-8 lossy iteration took 22.3% on the 128 requested records. | Buffered FASTA output streams ASCII directly and preserves the original per-line handling for non-ASCII input. With the decoder change, total lookup instructions fell 27.8%. |
| Swiss-Prot and lowercase coding DNA | Zstd double-fast match finding took 47.4% and 42.5% on conversion. Zstd sequence decoding took 52.8% and 86.2% on export. | These inputs use the raw sequence transform. Their export instruction counts changed by less than 0.1%, consistent with the pinned export timings. |
| Short and long FASTQ reads | Two-bit packing took 27.2% and 31.4% on conversion. On export the share in two-bit expansion was 22.6% and 26.3%. | The shared nucleotide changes reduced total export instructions by 13.2% and 15.4%. |

### Remaining targets

- **Genome export and retrieval.** The masked range decoder that reads and validates escape positions accounts for 47.7% of optimized export instructions and 45.0% of lookup instructions. The assembly is 18.9% lowercase. Benchmark a fast path for the common single-byte position delta against clustered lowercase, sparse ambiguity, out-of-range slices and malformed streams.
- **Long-read FASTQ export.** Huffman’s four-stream X2 decode loop accounts for 33.7% and memory copies for 30.2% of optimized instructions. Attribute the copies to lane assembly versus output buffering before changing the FASTQ writer.
- **Protein conversion.** Zstd match finding still accounts for 47.7% of optimized instructions. Compare existing compression presets on Swiss-Prot and measure archive size alongside throughput before changing codec defaults.

## Reproduction

The baseline used the existing library and CLI edits on `new-architecture` at `483e696418b8`. Commit `f00ad55` checkpoints that source. The commit introducing this report contains the optimized source. The build used `cargo +1.92 build --locked --release -p sfasta` with default features, fat LTO and release debug symbols. The host was a shared AMD Threadripper 2990WX running Linux. Inputs, output archives and Cargo builds were staged on local NVMe under `/tmp`.

- The matrix pinned both executables to the same four physical cores, logical CPUs 8, 10, 12 and 14. It shuffled workload order using seed 42 plus the round number and alternated binary order. Round 0 warmed each case for both binaries. Medians use rounds 1–5. Timings include process startup and atomic archive writes. Export and lookup output went to `/dev/null`. These are warm-cache measurements.
- All conversions used the default profile and retained the ID index. Timed export and lookup used the same baseline archive for both executables. The lookup command was `sfa faidx --ids-file DATASET.ids --no-wrap DATASET.sfasta`. Request order used Python’s `random.Random(142).sample(ids, 128)` independently per fixture.
- Swiss-Prot, normalized NovaSeq and normalized HG002 Nanopore inputs use complete-record prefixes ending at 64 MiB. Genome uses the entire local assembly. Coding DNA and RNA use the same 17,785 wasp coding records with uppercase T or U. The lowercase control preserves the source bytes. Sequence case and alphabet changes apply only to sequence lines. Exact source paths, record counts, lengths and SHA-256 digests are in [fixtures.csv](fixtures.csv).
- The profiles used `valgrind --tool=callgrind --callgrind-out-file=PROFILE BINARY ARGS` with the matrix arguments at one thread. Function shares sum exclusive instruction counts across source annotations. ELF symbols identify the Huffman assembly entry points. Instrumentation and timing ran separately.

To replay on this host, use Python 3.11 or newer and Linux `taskset`. Edit the source paths in a copy of the fixture manifest if the inputs have moved.

```sh
python3 perf_hot_loops_20261214/prepare.py /tmp/sfasta-hot-inputs
python3 perf_hot_loops_20261214/replay.py /tmp/sfasta-loops-dec14/baseline \
    /tmp/sfasta-loops-dec14/optimized /tmp/sfasta-hot-inputs /tmp/sfasta-hot-replay
```

[Matrix samples](timings.csv) and [confirmation samples](confirmation.csv) include the warmups as round 0. SHA-256 fingerprints of the tested binaries are `e029167fc3c0a7beea544a8d451f57897be295cc503c59b6ce2ccf48c3bf6ceb` (baseline) and `77e1799e8c9a92b51240376dcb8c176a35ceee6d351803919ea9d3337595d76a` (optimized).

## Verification

For every fixture, the before and after binaries produced identical archive bytes at one and four conversion threads after zeroing the eight-byte creation timestamp. Their unwrapped FASTA or full FASTQ exports matched the source, including IDs, header suffixes, sequence case and quality bytes. All 128-ID query outputs matched byte for byte. Additional checks compared empty records, partial and exact wrap lengths, invalid UTF-8 and a multibyte character split across lines. Library and CLI tests passed, including regressions for exact masked wire bytes and lossy FASTA wrapping.

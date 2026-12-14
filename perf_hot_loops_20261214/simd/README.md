# SIMD decoding and dependency refresh

The two-bit decoder is shared by full DNA and RNA exports, masked genome decoding and sequence windows. It expands 16 packed bytes into 64 bases per block. Two 16-entry tables translate each nibble into its first and second base. Byte shuffles and interleaves put those bases in record order. The existing scalar table handles short windows, partial quads and CPUs without a supported SIMD backend.

The optional `simd` feature uses Pulp’s runtime-checked x86 V2 or AArch64 NEON backend. The implementation builds on stable Rust 1.92. The standard library’s `std::simd` API is still nightly-only. [Rust SIMD documentation](https://doc.rust-lang.org/std/simd/) · [Pulp documentation](https://docs.rs/pulp/0.22.3/pulp/)

## Read timings

Median single-thread export times in milliseconds on the same existing archives. The first pair compares the original reader at `2ba04f9` with the optimized reader. The second pair changes only the decoding code, using the refreshed dependencies from `09460c5` for both readers. Each pair comes from a separate run. [Original versus final](end-to-end-reads.csv) · [Dependency-controlled comparison](simd-reads.csv)

| Dataset | Original → final | Updated dependencies, before → after SIMD |
|---|---:|---:|
| Coding DNA | 17.89 → 17.02 | 19.05 → 18.18 |
| Coding RNA | 18.53 → 17.45 | 19.33 → 18.63 |
| Masked DNA | 19.03 → 18.01 | 19.87 → 18.84 |
| Wasp genome | 101.82 → 94.21 | 106.43 → 97.75 |
| GRCh38 | 1,838.95 → 1,714.54 | 1,876.22 → 1,751.60 |
| NovaSeq | 106.04 → 104.43 | 110.40 → 108.28 |
| Nanopore | 67.60 → 66.49 | 72.19 → 71.02 |
| Swiss-Prot | 81.20 → 83.58 | 85.71 → 84.77 |

The block benchmark uses the updated dependencies and the public block decoder with `CompressionType::NONE`. Times include allocation. For a 1,024-base masked DNA block the median was 257 → 120 ns. For 131,072 bases it was 50.23 → 29.85 µs for masked DNA, 26.73 → 7.42 µs for masked RNA, and 35.41 → 29.61 µs for DNA with edit intervals. [Block timings](blocks.csv)

An isolated four-thread export check used eleven measured trials per binary after warmup. NovaSeq took 50.01 ms originally, 50.21 ms with refreshed dependencies, and 49.78 ms with SIMD. The equivalent Swiss-Prot times were 41.91, 42.75 and 42.52 ms. The Swiss-Prot archive stores raw protein sequences and bypasses the nucleotide decoder. [Four-thread measurements](export-confirm.csv)

## Queries and cold lookups

Warm mixed subsequences by ID took 10.65 → 10.62 ms on GRCh38 and 4.13 → 4.10 ms on Nanopore. A batch of 512 dispersed 1,000-base subsequences on the wasp genome took 11.25 → 11.19 ms. These tests time the whole query, including retrieval and decompression of the required blocks. The read matrix includes ordinal queries, ID queries and index-only requests. [Query timings](end-to-end-reads.csv)

Index lookups were also tested with zero archive pages resident before each process. Five measured pairs produced the following medians in milliseconds. [Cold lookup measurements](cold-lookups.csv)

| Lookup batch | NovaSeq, 2 million reads | Swiss-Prot, 571k proteins |
|---|---:|---:|
| Single ID | 0.46 → 0.46 | 0.47 → 0.47 |
| 256 mixed IDs | 39.68 → 39.76 | 51.26 → 51.80 |
| 4,096 dense IDs | 92.32 → 92.25 | 110.84 → 111.07 |

## Conversion

The DNA edit-run writer scans long canonical uppercase, lowercase and repeated literal regions in 32-byte blocks. It checks the first eight bytes individually so short runs can exit early. With updated dependencies and the SIMD reader common to both binaries, the scan reduced four-thread median conversion time from 10.64 to 9.81 s on GRCh38 and from 478 to 456 ms on the wasp genome over three measured pairs after warmup. The dependency refresh alone had increased GRCh38 conversion time from 9.88 to 10.48 s in an earlier trial. [Writer-only comparison](run-scan.csv) · [Before the block scan](writers-before-scan.csv)

Median four-thread conversion times in milliseconds compare the original and final binaries. The full matrix used five measured pairs per dataset. The short conversion confirmation used fifteen pairs after warmup. Archive size matched exactly across writers for all eight fixtures, and both readers reproduced the source-derived export checksums for each writer. [Full matrix](writers.csv) · [Short conversion confirmation](writers-short.csv)

| Dataset | Full matrix | Short conversion confirmation |
|---|---:|---:|
| Coding DNA | 55.42 → 57.35 | 53.46 → 52.66 |
| Coding RNA | 55.97 → 59.94 | 52.04 → 53.42 |
| Masked DNA | 63.45 → 60.81 | 56.55 → 57.64 |
| Wasp genome | 449.30 → 440.17 | — |
| GRCh38 | 11,112.73 → 10,602.37 | — |
| NovaSeq | 127.34 → 121.02 | 127.46 → 120.78 |
| Nanopore | 111.50 → 114.42 | 103.65 → 104.26 |
| Swiss-Prot | 142.32 → 143.79 | 138.33 → 137.85 |

## Dependencies and verification

The Rust workspace and companion manifests were refreshed in `09460c5`. Selected direct upgrades include Pulp 0.22.3, Needletail 0.7.4, LZ4 Flex 0.14.2, Brotli 9.1.5, Zstd 0.14.5, Rayon 1.12.0 and PyO3 0.29.3. SeqKit in the Pixi benchmark environment was updated to 2.14.0 and verified with a FASTA stats smoke test. Profile parsing uses `yaml_serde` 0.10.7. The previous YAML crate is deprecated. The workspace uses its local Bincode 2.0.1 patch. The standalone binseq benchmark uses zstd-safe 7.4.2 to match its backend’s decoder context. Cargo resolved the workspace from fresh manifests on Rust 1.92. [YAML deprecation notice](https://docs.rs/serde_yml/0.0.13/serde_yml/)

All 301 Rust workspace tests and doctests passed. The library also passed 267 tests and doctests with default features disabled. The decoder regression covers all 256 packed byte values, both alphabets, all four start alignments and widths around the SIMD threshold. The NEON kernel produced the expected bytes under QEMU AArch64 for input lengths 0 through 512, including the scalar remainder contract. All three standalone benchmark helpers and every fuzz target compiled.

The Python module is a Rust extension. Removing an obsolete Maturin source-path setting allowed the normal wheel build to produce a cp38-abi3 wheel. A wheel built from the committed binding source passed all five binding tests on CPython 3.8.20 and 3.12.3. A separate wheel including the pending binding changes passed all eleven working-tree tests on both interpreters. CLI profiles using Zstd, LZ4, Brotli, Gzip, Bzip2, Snappy, XZ and uncompressed record groups also passed FASTQ byte comparisons across all four old/new writer-reader combinations.

## Replay

Use the archives and source manifests from the [cold lookup pass](../cold/README.md#measurement-and-replay). Build the release CLI and standalone release library with Rust 1.92 at `2ba04f9`, `09460c5` and the revision containing this report. Use the query driver from the final revision with each library. Tests ran on a Threadripper 2990WX under Linux. The warm read matrices used five measured pairs after a warmup on CPU 8 or CPUs 8, 10, 12 and 14. Each exported FASTA/Q and each framed query result was checked against its source-derived digest.

```bash
pass=perf_hot_loops_20261214
for build in old deps final; do
    bash "$pass/masked/build_query_probe.sh" "$builds/$build" "$work/$build-probe"
done
for prior in deps old; do
    python3 "$pass/format/bench_format.py" "$archives" "$archives" "$queries" "$human_manifest" \
        "$builds/final/sfa" "$work/final-probe" "$work/$prior-reads.csv" --runs 5 \
        --previous-cli "$builds/$prior/sfa" --previous-probe "$work/$prior-probe"
done
python3 "$pass/index/bench_lookup.py" "$full_inputs" "$full_archives" "$full_archives" \
    "$work/old-probe" "$work/final-probe" "$work/manifests" "$work/cold.csv" --cold --cpu 26 --runs 5
python3 "$pass/simd/bench_writers.py" "$builds/old/sfa" "$builds/final/sfa" "$inputs" \
    "$human_fasta" "$work" "$work/write.csv" --runs 5
for build in deps final; do
    bash "$pass/masked/build_query_probe.sh" "$builds/$build" "$work/blocks-$build" \
        "$pass/simd/bench_decode.rs"
    taskset -c 26 "$work/blocks-$build"
done
```

The block comparison alternated the two executables over seven pairs. Each executable reported eight rounds per case. Medians exclude round zero.

To isolate the writer's block scan, use the final reader and dependencies for both binaries and build the comparison writer with `libsfasta/src/index/compression/dna_runs.rs` from `09460c5`. Use `bench_writers.py --datasets genome human` to time this pair. For the short conversion confirmation, compare the original and final release binaries with `--runs 15 --datasets dna rna short long masked protein` on the same four CPUs.

# Matched-size indexed FASTQ retrieval on v0.4.0-rc.1

For a batch of 128 random named 50-base windows, SFASTA took 3.55 ms on
NovaSeq and 1.22 ms on Nanopore with a warm reader. The corresponding uCRAM
medians were 15.02 ms and 14.85 ms. With a fresh reader and cold filesystem
cache, the same comparison favored SFASTA by factors of 1.63 and 3.31. The
SFASTA archives used 2.05% and 0.78% fewer indexed bytes, respectively.

## Retrieval

Times are milliseconds per request or batch. Warm columns give the median.
Cold columns give the median with the maximum in parentheses. A full-record
batch returns identifiers, sequences and qualities by ordinal in request order.

| Input | Query | Warm SFASTA | Warm uCRAM | Cold SFASTA | Cold uCRAM |
| --- | --- | ---: | ---: | ---: | ---: |
| NovaSeq | 1 named window | 0.055 | 0.421 | 7.53 (46.28) | 15.70 (67.92) |
| NovaSeq | 128 named windows | 3.55 | 15.02 | 485.93 (565.35) | 793.27 (902.20) |
| NovaSeq | 128 full records | 20.38 | 57.36 | 409.98 (485.26) | 429.72 (451.44) |
| Nanopore | 1 named window | 0.024 | 0.373 | 33.19 (38.63) | 29.29 (77.50) |
| Nanopore | 128 named windows | 1.22 | 14.85 | 652.46 (912.71) | 2,159.13 (2,470.81) |
| Nanopore | 32 full records | 24.52 | 37.03 | 427.63 (491.03) | 408.90 (471.30) |

The warm 128-window speed ratios here were 4.23× and 12.22×, compared with
4.31× and 11.57× in the archived run. Both runs favored SFASTA for cold
128-window batches. The cold single-window result was less consistent. The
archived run favored uCRAM on both inputs, while the RC run favored SFASTA on
NovaSeq and uCRAM on Nanopore. Each cold median covers five trials on one
rotating disk. Comparisons between revisions also include run-to-run variation.

## Storage and sequential I/O

Indexed bytes include the SFASTA internal index or both uCRAM sidecars.
Creation time includes building those sidecars. Export time measures a full
normalized FASTQ stream written to the null device. Each time is one run.

| Input | Format | Indexed bytes | Create and index (s) | Export (s) |
| --- | --- | ---: | ---: | ---: |
| NovaSeq, 2,000,000 first mates | SFASTA | 103,586,231 | 5.06 | 1.20 |
| NovaSeq, 2,000,000 first mates | uCRAM | 105,752,859 | 2.99 | 1.78 |
| Nanopore, 40,000 reads | SFASTA | 884,637,644 | 14.46 | 11.09 |
| Nanopore, 40,000 reads | uCRAM | 891,598,148 | 11.58 | 5.45 |

## Verification and replay

The measured Linux CLI and Python wheel came from the original RC1 commit
`f24acf6b2db4f5f41f0f72200d253d86bd9a9b25`. The cleaned
`v0.4.0-rc.1` tag preserves the runtime source. The CLI rebuilt both SFASTA
archives with the paper profile and representative quality training. Samtools
1.19.2 rebuilt both uCRAM 3.1 archives with 1,000 records per slice and one
slice per container. The benchmark used HTSlib 1.19 and the C helper source
from `paper-benchmark-v6` for both uCRAM indexing and retrieval.

The run verified the paper bundle and RC distribution checksums, then checked
each of the four full FASTQ exports against the SHA-256 of its normalized
input. Both readers replayed the 150 saved NovaSeq traces and 122 saved
Nanopore traces, including warmups. All 544 outputs matched their archived
expected digests. Of those executions, 484 contributed to the timing summaries.

The processes ran on four physical cores of a Threadripper 2990WX, CPUs
8, 10, 12 and 14, with ext4 on a Seagate ST16000NM001G HDD. Window requests
used the four-worker APIs. Full-record batches used one calling thread per
format. Each warm shape used a persistent reader and five warmups followed
by 40 timed batches, or 12 for Nanopore full records. Before each cold trial,
`fincore` verified zero resident bytes for the archive and its sidecars.
Cold timing includes open and fetch. Output validation and reader close occur
outside the timer. Drive firmware cache state was uncontrolled.

The private copy of the historical input and trace bundle was `sfasta-paper-benchmark-v6.tar` (SHA-256
`9c08a687fcc38093898ee3ad9a6976cae89923c7ca943b2efe668ad7d8a8fc70`).
The benchmark methods identify the source reads and normalization rules.
[Public inputs and methods](../../PAPER_BENCHMARK.md#public-inputs)

The deposit package contains the binaries and the scripts to reconstruct both
normalized inputs and the queries locally. [Replay package](../../../../paper/archive-readme.md) · [Reconstruct the RC1 inputs](../../PAPER_BENCHMARK.md#reconstruct-the-rc1-inputs)

From this checkout, supply the extracted or reconstructed paper bundle, the RC distribution
directory, a new output directory, and four CPU IDs on distinct physical
cores. The replay uses Linux, `uv`, Python 3.12, zstd, GNU time, samtools,
the HTSlib development files, libxxhash and util-linux.

```sh
bench_scripts/cram_windows/run-matched-rc1.sh paper-bundle \
  target/dist/v0.4.0-rc.1 rc1-run 8,10,12,14
```

The output directory contains the rebuilt archives, build commands, exact
archive statistics and per-dataset verification logs.

- [Individual trials, including warmups](timings.tsv)
- [Retrieval medians, maxima and warm p95 where at least 20 trials were timed](retrieval.tsv)
- [Archive and sidecar sizes, encode, index and export measurements](storage.tsv)
- [Checksums of measured artifacts, normalized inputs, saved traces and result tables](files.sha256)
- [Runtime versions, CPU affinity and filesystem](environment.txt)

## Replay from reconstructed inputs

A second run on the same host started with local copies of the public SRA and
Nanopore FASTQ sources. Reconstructing the normalized FASTQ and traces
reproduced all four recorded SHA-256 digests. The replay rebuilt all four
archives and verified each full export and all 544 query outputs. The primary
run supplies the tables above and the raw observations in Figure 1.

| Input | Warm 128-window median, SFASTA / uCRAM (ms) | Cold 128-window median, SFASTA / uCRAM (ms) |
| --- | ---: | ---: |
| NovaSeq | 3.61 / 14.23 | 532 / 733 |
| Nanopore | 1.24 / 15.71 | 608 / 1,475 |

The 128-window batches favored SFASTA on both inputs in both runs. On Nanopore,
the cold single-window median favored uCRAM in the primary run and SFASTA in
the repeat (19.30 vs 34.34 ms, SFASTA vs uCRAM). The cold full-read medians
also changed order (363 vs 374 ms in the repeat). Each run has five cold
observations per format and workload.
[Repeat summaries](reconstructed/retrieval.tsv) · [Individual trials](reconstructed/timings.tsv) ·
[Storage and sequential I/O](reconstructed/storage.tsv) · [Checksums](reconstructed/files.sha256) ·
[Environment](reconstructed/environment.txt)

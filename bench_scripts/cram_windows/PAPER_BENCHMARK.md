# Indexed FASTQ benchmark

This benchmark compares complete indexed SFASTA and uCRAM 3.1 archives.
Sequence compression is identical across the SFASTA settings. The three
quality policies are first-order rANS, prefix-trained previous-two rANS, and
representative previous-two rANS. The profile uses 32 KiB sequence chunks
and 8 KiB quality chunks. The representative setting samples up to 4 MiB
of qualities during an extra sequential pass, then writes source order.

The archived Git bundle contains the measured commit `f457103`. In the
release repository, the `paper-benchmark-v6` tag points to `dac3049`
after removal of a temporary FASTA file from Git history. Both revisions
have the same source tree, `2bc113cdad31032d574387e9006d32de729c43c6`.

The release-candidate run rebuilt the representative SFASTA and 1,000-read
uCRAM configurations on both inputs and replayed the archived queries.
[Release-candidate timings, indexed sizes and replay instructions](results/v0.4.0-rc.1/README.md)

## Public inputs

- NovaSeq HG002 first mates from [SRR22476789](https://www.ncbi.nlm.nih.gov/sra/SRR22476789).
  Run SRA Toolkit 3.4.1 `fastq-dump --split-files -N 1 -X 2000000 SRR22476789`
  and use `SRR22476789_1.fastq`.
- Oxford Nanopore HG002 pass reads from [ONT Open Data](https://registry.opendata.aws/ont-open-data/).
  Use FASTQ parts 10 through 20 in numeric order from
  `gm24385_2020.09/flowcells/20200914_1354_6B_PAF27096_e7c9eae6/fastq_pass`,
  with keys `PAF27096_pass_d9de0dac_<part>.fastq.gz`. Take the first 40,000
  eligible reads.

The normalizer retains the first whitespace-delimited identifier, the
sequence, and every quality score in source order. It uses a bare plus line
and skips reads shorter than 50 bases and repeated identifiers. The input
manifest reports counts and SHA-256. These are deterministic public subsets.
Both formats must export identical normalized FASTQ before timed retrieval.

## Replay

The archive bundle includes the normalized FASTQ inputs compressed with zstd.
Use a Linux checkout of the tagged revision, the pinned Rust toolchain,
Python 3.12, maturin, samtools 1.19.2 with HTSlib 1.19, the HTSlib development
headers, libxxhash, and `fincore`. Supply four logical CPUs on distinct physical
cores. The run directory holds archives, input hashes, traces, timing rows,
and recorded encode/index/export commands.

```sh
bench_scripts/cram_windows/run-paper.sh run inputs/novaseq.fastq.zst \
  inputs/ont-hg002.fastq.zst 8,10,12,14
```

The uCRAM configurations use one slice per container with 256 and 1,000 reads
per slice, plus a 10,000-read setting for NovaSeq. Count both the ordinal and
name sidecars in indexed totals. The helper uses selective HTSlib decoding
for windows and requests names, bases, and qualities for full reads. It opens
CRAM handles as needed for noncontiguous container runs.

Warm trials reuse open readers after priming the archive and index pages.
Run 40 warm trials per setting and window shape after five warmups. The
full-read benchmark uses batches of 128 for NovaSeq and batches of 32 for the
larger ONT reads, with 40 and 12 timed warm trials respectively. Report p95
only when at least 20 timings are available. Cold trials
measure opening plus fetching after verified eviction of archive and index
pages, independently for each setting and batch. Use five cold trials and
report median and maximum. Requests are identical across settings and their
outputs are checked against the normalized input. Window queries use four
available workers. Full-read batches use the ordinal API and a single calling
thread for each format. Report the timing of the actual Python/SFASTA and
Python/HTSlib helper paths.

The original `run.sh` reproduces the earlier pilot on its pinned baseline.

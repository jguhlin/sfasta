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

Joseph Guhlin is preparing a *Bioinformatics* Application Note using these
measurements. [Application Note authoring file](../../paper/manuscript.md)

The local deposit candidate, `target/publication/sfasta-0.4.0-rc.1-evidence.tar`,
includes the tagged source snapshots, release distributions, normalized test
data, saved requests, replay code, and raw observations from both recorded runs.
A replay from a fresh extraction verified all four FASTQ exports and all
544 query outputs. The two rebuilt SFASTA files differed from the primary
files only in the header’s creation timestamp.
[Archive contents and replay command](../../paper/archive-readme.md) · [Archive SHA-256](../../paper/sfasta-0.4.0-rc.1-evidence.tar.sha256)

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

## Reconstruct the RC1 inputs

The RC1 replay accepts either the original paper bundle or a small directory
layout reconstructed from the public source files. To obtain the source files
in Bash, use SRA Toolkit 3.4.1 and the public Nanopore object URLs.

```sh
fastq-dump --split-files -N 1 -X 2000000 SRR22476789
mkdir -p ont
flowcell=gm24385_2020.09/flowcells/20200914_1354_6B_PAF27096_e7c9eae6/fastq_pass
for part in {10..20}; do
  name="PAF27096_pass_d9de0dac_${part}.fastq.gz"
  curl --fail --location --retry 3 --output "ont/$name" \
    "https://ont-open-data.s3.amazonaws.com/$flowcell/$name"
done
```

From the repository root, use Python 3.12 and zstd to reproduce both normalized
FASTQ streams and their 272 query traces. The preparation script verifies all
four SHA-256 digests against the measured RC1 manifest before writing the
bundle. Supply new directory names for `paper-bundle` and `rc1-run`.

```sh
python3.12 -B bench_scripts/cram_windows/prepare_rc1_inputs.py \
  SRR22476789_1.fastq ont paper-bundle
bench_scripts/cram_windows/run-matched-rc1.sh \
  paper-bundle target/dist/v0.4.0-rc.1 rc1-run 8,10,12,14
```

The second command uses the RC1 Linux artifacts and compiles the uCRAM helper
from the local `paper-benchmark-v6` Git tag. To build the artifacts yourself,
run `scripts/build-linux-release.sh` in a checkout of `v0.4.0-rc.1` and pass
its output directory to the replay script in this checkout. Supply four CPUs
on distinct physical cores. The recorded runs used CPUs 8, 10, 12 and 14.
[Build prerequisites](../../README.md#installation) · [RC1 replay environment](results/v0.4.0-rc.1/README.md#verification-and-replay)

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

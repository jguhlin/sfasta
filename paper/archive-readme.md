# SFASTA 0.4.0-rc.1 software and indexed FASTQ benchmark data

Joseph Guhlin, Genomics Aotearoa, Department of Biochemistry, University of Otago.

The Linux CLI and Python wheel in `dist/` are the binaries used in the
benchmark. The bare Git repository in `source.git/` contains the tagged
source snapshots for SFASTA and the original uCRAM helper. It can be read
locally with Git. The directory `bench_scripts/cram_windows/` holds the
benchmark driver and measurements from commit `5b575f21c0abab5b73ce32d11aca0f9886c20e7f`. Its `results/`
directory contains the primary and reconstructed-input timing tables. Both
include individual observations and flags for the warmups.

| Component | Revision |
| --- | --- |
| Measured SFASTA writer and reader, `v0.4.0-rc.1` | `f24acf6b2db4f5f41f0f72200d253d86bd9a9b25` |
| uCRAM helper, `paper-benchmark-v6` | `dac3049afe1770c6d751af6b0fb14db571694b80` |

`paper-bundle/inputs/` contains two zstd-compressed, normalized FASTQ files.
The NovaSeq input contains the first 2,000,000 first mates from SRR22476789.
The Nanopore input contains the first 40,000 eligible reads from flowcell
PAF27096, FASTQ pass parts 10–20 of the GM24385 September 2020 release.
The per-dataset manifests and saved requests are in `paper-bundle/results/`.
[NovaSeq run record](https://www.ncbi.nlm.nih.gov/sra/SRR22476789) · [Nanopore data release](https://epi2me.nanoporetech.com/gm24385_2020.09/)

Oxford Nanopore Technologies supplies the GM24385 reads used in
`paper-bundle/inputs/ont-hg002.fastq.zst` under the Creative Commons
Attribution–NonCommercial 4.0 International license (CC BY-NC 4.0).
For this benchmark, the reads were subsetted in source order, the headers
were shortened to the first identifier, the FASTQ separator lines were
normalized to `+`, and the output was compressed with zstd. The selected
sequences and quality characters were preserved.
[Oxford Nanopore Technologies Benchmark Datasets](https://registry.opendata.aws/ont-open-data/) · [CC BY-NC 4.0](https://creativecommons.org/licenses/by-nc/4.0/)

## Inspect and replay

Run these commands from the extracted archive directory on Linux. The replay
uses Python 3.12, uv, a C compiler, pkg-config, samtools 1.19.2, HTSlib 1.19
and its development headers, libxxhash, zstd, GNU time, and util-linux.
Replace the CPU list with four logical CPUs on distinct physical cores
on the benchmark machine. The run directory must be new.

```sh
sha256sum -c SHA256SUMS
git --git-dir=source.git fsck --full
git --git-dir=source.git show v0.4.0-rc.1:CITATION.cff
GIT_DIR="$PWD/source.git" bash bench_scripts/cram_windows/run-matched-rc1.sh \
    paper-bundle dist rc1-run 8,10,12,14
```

The runner checks the input and release manifests, builds the four indexed
archives, compares complete FASTQ exports with the input digests, and checks
each query output. It writes `rc1-run/storage.tsv`, `rc1-run/timings.tsv` and
`rc1-run/retrieval.tsv`. Latencies depend on the host and cache state.

To extract the release source and read its format specification, run
`git --git-dir=source.git archive v0.4.0-rc.1 | tar -xf - -C DIRECTORY`
with an existing empty directory. Software license texts are included in
that source tree and in the packaged distributions.

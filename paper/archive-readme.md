# SFASTA 0.4.0-rc.1 indexed FASTQ benchmark replay

Joseph Guhlin, Genomics Aotearoa, Department of Biochemistry, University of Otago.

The replay package contains the measured Linux x86-64 CLI and Python wheel,
a source export for building the software, the original uCRAM control, and
the primary and repeat measurements. The timing tables include individual
observations and identify the warmups. Sequence data and query lists are
reconstructed locally from the providers' files. The package omits Git
history, test data, archive indexes, and individual read identifiers.

| Component | Provenance |
| --- | --- |
| Measured CLI and wheel in `dist/` | Built from the original RC1 commit `f24acf6b2db4f5f41f0f72200d253d86bd9a9b25` |
| Build sources in `source/` | Cleaned `v0.4.0-rc.1`, commit `d9932692723946634bc24dd71a7c07009cf0628c`. The history cleanup preserved the runtime source. |
| uCRAM control in `bench_scripts/cram_windows/archived-control/` | Cleaned `paper-benchmark-v6`, commit `f727f8ef5ff20ca54a84a56cf5ae466c392b9b96`. The runner verifies the C source against its measured digest. |
| Measurements | `bench_scripts/cram_windows/results/v0.4.0-rc.1/` and its `reconstructed/` subdirectory. Their manifests preserve the original run digests. |

## Acquire and reconstruct the inputs

Run the following in Bash on Linux, starting in the extracted archive.
Use a private working directory for the provider reads, generated queries
and rebuilt archives. Acquisition uses SRA Toolkit 3.4.1 and curl. Input
preparation uses Python 3.12 and zstd.

The NovaSeq subset uses the first 2,000,000 first mates from SRR22476789.
The Nanopore subset uses the first 40,000 eligible pass reads in parts 10–20
of flowcell PAF27096, GM24385 September 2020. Oxford Nanopore Technologies
provides these source files under CC BY-NC 4.0. [NovaSeq run](https://www.ncbi.nlm.nih.gov/sra/SRR22476789) · [Nanopore release](https://epi2me.nanoporetech.com/gm24385_2020.09/) · [ONT dataset terms](https://registry.opendata.aws/ont-open-data/) · [License](https://creativecommons.org/licenses/by-nc/4.0/)

```bash
set -euo pipefail
sha256sum -c SHA256SUMS
package=$PWD
umask 077
work=$(mktemp -d "${TMPDIR:-/tmp}/sfasta-replay.XXXXXXXX")
cd "$work"
fastq-dump --split-files -N 1 -X 2000000 SRR22476789
mkdir ont
flowcell=gm24385_2020.09/flowcells/20200914_1354_6B_PAF27096_e7c9eae6/fastq_pass
for part in {10..20}; do
    name="PAF27096_pass_d9de0dac_${part}.fastq.gz"
    curl --fail --location --retry 3 --output "ont/$name" \
        "https://ont-open-data.s3.amazonaws.com/$flowcell/$name"
done
python3.12 -B "$package/bench_scripts/cram_windows/prepare_rc1_inputs.py" \
    SRR22476789_1.fastq ont paper-bundle
```

Preparation verifies the SHA-256 digests of both normalized FASTQ streams
and both sets of query traces against the recorded measurements.

## Replay the comparison

Use the same shell. The replay requires uv, a C compiler, pkg-config,
samtools 1.19.2, HTSlib 1.19 and its development headers, libxxhash,
GNU time and util-linux. Substitute four available CPUs on distinct
physical cores for the CPU list below.

```bash
bash "$package/bench_scripts/cram_windows/run-matched-rc1.sh" \
    paper-bundle "$package/dist" rc1-run 8,10,12,14
```

The runner checks four complete FASTQ exports and 544 query outputs,
including warmups. It writes `rc1-run/storage.tsv`, `timings.tsv`
and `retrieval.tsv`. Compare these with the packaged tables. Latencies
depend on the host and cache state.

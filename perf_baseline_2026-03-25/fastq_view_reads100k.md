# FASTQ view throughput on reads_100k

Fixture:
- `perf_baseline_2026-03-25/compare_reads100k/work/reads100k.sfasta`

Commands:
- `sfa view ... >/dev/null` (FASTA text output)
- `sfa view --fastq ... >/dev/null` (FASTQ text output)

## Results

| Path | Mean |
| --- | ---: |
| `sfa view` | `63.9 ms` |
| `sfa view --fastq` | `81.7 ms` |

Interpretation:
- FASTQ output is slower because it emits both sequence and quality text.
- The new `write_fastq(...)` path is functional and uses direct full-record score decode.
- This benchmark is not directly comparable to FASTA view because the output volume is larger.

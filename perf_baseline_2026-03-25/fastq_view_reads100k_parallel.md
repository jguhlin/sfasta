# FASTQ view throughput on reads_100k with parallel export

Fixture:
- `perf_baseline_2026-03-25/compare_reads100k/work/reads100k.sfasta`

Commands:
- `sfa view --fastq ... >/dev/null`
- `sfa view --fastq --threads 8 ... >/dev/null`

## Results

| Path | Mean |
| --- | ---: |
| `sfa view --fastq` | `83.2 ms` |
| `sfa view --fastq --threads 8` | `70.8 ms` |

Interpretation:
- chunked parallel FASTQ export is a real win on the fixed-read FASTQ fixture
- gain is about `14.9%` versus the single-thread `--fastq` path
- this is still far from the earlier `binseq` linear dump result (`10.9 ms`), but it closes part of the gap with a format-preserving change

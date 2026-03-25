| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `minimap2 -x sr 'perf_baseline_2026-03-25/preload_tool_matrix_v2/work/ref.fa' 'perf_baseline_2026-03-25/preload_tool_matrix_v2/work/reads_100k.fastq' >/dev/null` | 4.437 ± 0.047 | 4.404 | 4.470 | 1.00 |
| `minimap2 -x sr 'perf_baseline_2026-03-25/preload_tool_matrix_v2/work/ref.fa.gz' 'perf_baseline_2026-03-25/preload_tool_matrix_v2/work/reads_100k.fastq' >/dev/null` | 4.526 ± 0.010 | 4.519 | 4.533 | 1.02 ± 0.01 |

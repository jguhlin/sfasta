| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `minimap2 -x sr 'perf_baseline_2026-03-25/preload_tool_matrix/work/ref.fa' 'perf_baseline_2026-03-25/preload_tool_matrix/work/reads_100k.fastq' >/dev/null` | 4.300 ± 0.033 | 4.251 | 4.339 | 1.00 |
| `minimap2 -x sr 'perf_baseline_2026-03-25/preload_tool_matrix/work/ref.fa.gz' 'perf_baseline_2026-03-25/preload_tool_matrix/work/reads_100k.fastq' >/dev/null` | 4.444 ± 0.008 | 4.433 | 4.456 | 1.03 ± 0.01 |

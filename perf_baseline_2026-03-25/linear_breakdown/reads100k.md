| Command | Mean [ms] | Min [ms] | Max [ms] | Relative |
|:---|---:|---:|---:|---:|
| `./bench_helpers/sfasta_linear_decode/target/release/sfasta_linear_decode perf_baseline_2026-03-25/compare_reads100k/work/reads100k.sfasta` | 38.7 ± 3.6 | 36.7 | 45.2 | 1.00 |
| `./target/release/sfa view perf_baseline_2026-03-25/compare_reads100k/work/reads100k.sfasta >/dev/null` | 74.5 ± 4.4 | 69.5 | 78.6 | 1.92 ± 0.21 |
| `./target/release/sfa view --line-length 1000000000 perf_baseline_2026-03-25/compare_reads100k/work/reads100k.sfasta >/dev/null` | 69.1 ± 1.1 | 68.1 | 70.9 | 1.78 ± 0.17 |

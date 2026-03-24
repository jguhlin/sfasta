| Command | Mean [ms] | Min [ms] | Max [ms] | Relative |
|:---|---:|---:|---:|---:|
| `./bench_helpers/sfasta_linear_decode/target/release/sfasta_linear_decode perf_baseline_2026-03-25/compare_vgerm/work/vgerm.sfasta` | 193.0 ± 3.9 | 190.7 | 199.9 | 1.00 |
| `./target/release/sfa view perf_baseline_2026-03-25/compare_vgerm/work/vgerm.sfasta >/dev/null` | 237.5 ± 5.1 | 232.6 | 243.5 | 1.23 ± 0.04 |
| `./target/release/sfa view --no-wrap perf_baseline_2026-03-25/compare_vgerm/work/vgerm.sfasta >/dev/null` | 226.7 ± 0.3 | 226.2 | 227.0 | 1.17 ± 0.02 |

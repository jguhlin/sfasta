| Command | Mean [ms] | Min [ms] | Max [ms] | Relative |
|:---|---:|---:|---:|---:|
| `./bench_helpers/sfasta_linear_decode/target/release/sfasta_linear_decode perf_baseline_2026-03-25/compare_vgerm/work/vgerm.sfasta` | 256.6 ± 147.7 | 185.4 | 520.7 | 1.18 ± 0.68 |
| `./target/release/sfa view perf_baseline_2026-03-25/compare_vgerm/work/vgerm.sfasta >/dev/null` | 222.1 ± 2.4 | 219.6 | 225.8 | 1.02 ± 0.03 |
| `./target/release/sfa view --line-length 1000000000 perf_baseline_2026-03-25/compare_vgerm/work/vgerm.sfasta >/dev/null` | 217.1 ± 5.0 | 211.0 | 221.7 | 1.00 |

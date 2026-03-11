| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode serial_windows --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 11.178 ± 0.051 | 11.105 | 11.239 | 6.05 ± 0.08 |
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode parallel_windows --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 1.846 ± 0.022 | 1.823 | 1.872 | 1.00 |

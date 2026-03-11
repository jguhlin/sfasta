| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode serial_windows --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 11.312 ± 0.085 | 11.228 | 11.455 | 6.06 ± 1.10 |
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode parallel_windows --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 1.948 ± 0.223 | 1.811 | 2.344 | 1.04 ± 0.22 |
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode parallel_sample_fetch --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 1.866 ± 0.339 | 1.376 | 2.333 | 1.00 |

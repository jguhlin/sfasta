| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode full_slice --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 14.916 ± 0.175 | 14.714 | 15.023 | 4.71 ± 0.11 |
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode serial_windows --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 11.791 ± 0.026 | 11.771 | 11.820 | 3.72 ± 0.07 |
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode parallel_windows --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 3.166 ± 0.062 | 3.094 | 3.205 | 1.00 |
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode parallel_sample_fetch --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 3.167 ± 0.023 | 3.149 | 3.193 | 1.00 ± 0.02 |

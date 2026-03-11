| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode full_slice --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 14.203 ± 0.109 | 14.077 | 14.271 | 9.49 ± 0.24 |
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode serial_windows --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 11.083 ± 0.023 | 11.065 | 11.109 | 7.40 ± 0.18 |
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode parallel_windows --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 1.858 ± 0.307 | 1.504 | 2.052 | 1.24 ± 0.21 |
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode parallel_sample_fetch --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 1.497 ± 0.036 | 1.468 | 1.538 | 1.00 |
| `python /tmp/bench_ml_sampling.py --file /tmp/Vgerm_hdrfix.sfasta --mode parallel_sample_fetch_pool --pool-file /tmp/vgerm_ml_pool_256.json --count 100 --window-len 256 --min-len 256 --seed 7 --threads 8` | 1.987 ± 0.010 | 1.976 | 1.995 | 1.33 ± 0.03 |

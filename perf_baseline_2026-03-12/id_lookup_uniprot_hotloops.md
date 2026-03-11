| Command | Mean [ms] | Min [ms] | Max [ms] | Relative |
|:---|---:|---:|---:|---:|
| `python /tmp/bench_id_lookup.py /tmp/store_auto_cmp/uniprot_new.sfasta /tmp/store_auto_cmp/uniprot_ids.txt 1000 4 serial` | 28.0 ± 2.3 | 26.9 | 32.2 | 1.00 |
| `python /tmp/bench_id_lookup.py /tmp/store_auto_cmp/uniprot_new.sfasta /tmp/store_auto_cmp/uniprot_ids.txt 1000 4 parallel` | 29.2 ± 0.1 | 29.0 | 29.3 | 1.04 ± 0.09 |

# Archive ID Index FASTA Benchmark (2026-03-11)

Goal:

- benchmark wider archive-style `id_index` settings on FASTA-heavy corpora
- compare current archive-like `1024 / 1024 / 32` against `4096 / 4096 / 64`

## Uniprot Swiss-Prot

Dataset:

- `/mnt/data/data/sfasta_testing/uniprot_sprot.fasta`

Results:

| variant | file size | id_index | id_index pages | id_index metadata | entries | pages | faidx 10 random IDs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `1024 / 1024 / 32` | 70,937,251 | 5,185,764 | 5,161,092 | 24,672 | 571,282 | 559 | 0.935 s |
| `4096 / 4096 / 64` | 70,563,738 | 4,812,251 | 4,805,971 | 6,280 | 571,282 | 141 | 0.939 s |

Delta:

- total file size: `-373,513` bytes
- `id_index`: `-373,513` bytes (`-7.20%`)
- faidx latency: effectively unchanged on this small random-ID sample

## Aves Reference Proteins

Dataset:

- `/mnt/data/development/AnnoQC/share/refprot/aves/aves_refprot.fasta.gz`

Results:

| variant | file size | id_index | id_index pages | id_index metadata | entries | pages |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `1024 / 1024 / 32` | 623,000,179 | 24,889,340 | 24,671,596 | 217,744 | 5,059,383 | 4,947 |
| `4096 / 4096 / 64` | 621,561,879 | 23,451,040 | 23,396,536 | 54,504 | 5,059,383 | 1,237 |

Delta:

- total file size: `-1,438,300` bytes
- `id_index`: `-1,438,300` bytes (`-5.78%`)

Conclusion:

- for archive-style FASTA corpora, wider `id_index` leaves are a consistent size win
- `4096 / 4096 / 64` reduces page count sharply and lowers metadata overhead further
- measured random-ID faidx on the Uniprot archive sample stayed effectively flat

Decision:

- use `order=4096`, `branch_factor=4096`, `front_coded_restart=64` for the built-in `archive` and `archive_xz` presets

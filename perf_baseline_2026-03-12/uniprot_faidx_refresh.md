| Command | Mean [ms] | Min [ms] | Max [ms] | Relative |
|:---|---:|---:|---:|---:|
| `./target/release/sfa faidx /tmp/readme_refresh/uniprot_sprot.sfasta --ids-file /tmp/readme_refresh/uniprot_ids_200.txt >/dev/null` | 355.2 ± 5.2 | 350.8 | 361.9 | 1.00 |
| `samtools faidx /tmp/readme_refresh/uniprot_sprot.fasta.gz $(tr "\n" " " </tmp/readme_refresh/uniprot_ids_200.txt) >/dev/null` | 446.5 ± 2.3 | 444.5 | 450.4 | 1.26 ± 0.02 |

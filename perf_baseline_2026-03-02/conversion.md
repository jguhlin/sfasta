| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `rm -f /tmp/aves_refprot_default.sfasta && ./target/release/sfa convert --threads 14 --blocksize 16384 /tmp/aves_refprot_default.fasta` | 29.012 ± 0.150 | 28.841 | 29.118 | 1.08 ± 0.01 |
| `rm -f /tmp/aves_refprot_fastest.sfasta && ./target/release/sfa convert --threads 14 --blocksize 16384 --fastest /tmp/aves_refprot_fastest.fasta` | 26.823 ± 0.170 | 26.667 | 27.004 | 1.00 |

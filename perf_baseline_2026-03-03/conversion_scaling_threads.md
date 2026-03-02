| Command | Mean [s] | Min [s] | Max [s] | Relative |
|:---|---:|---:|---:|---:|
| `rm -f /tmp/aves_refprot_threads_8.sfasta && ./target/release/sfa convert --threads 8 --blocksize 16384 /tmp/aves_refprot.fasta` | 29.854 ± 0.300 | 29.525 | 30.113 | 1.01 ± 0.01 |
| `rm -f /tmp/aves_refprot_threads_16.sfasta && ./target/release/sfa convert --threads 16 --blocksize 16384 /tmp/aves_refprot.fasta` | 29.872 ± 0.409 | 29.409 | 30.183 | 1.01 ± 0.02 |
| `rm -f /tmp/aves_refprot_threads_24.sfasta && ./target/release/sfa convert --threads 24 --blocksize 16384 /tmp/aves_refprot.fasta` | 29.492 ± 0.292 | 29.288 | 29.827 | 1.00 |

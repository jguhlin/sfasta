# sfasta vs binseq summary

Method:
- `hyperfine` benchmarks on release builds
- default conversion parameters for each tool
- random retrieval uses full-record ordinal fetches with `8` threads
- `binseq` is only compared on DNA/FASTQ corpora
- `binseq` CBQ is not a valid protein-preserving comparison target for UniProt Swiss-Prot

Artifacts:
- `perf_baseline_2026-03-25/compare_vgerm/`
- `perf_baseline_2026-03-25/compare_reads100k/`
- `perf_baseline_2026-03-25/compare_uniprot/`
- driver script: `bench_scripts/bench_sfasta_vs_binseq.sh`

## Vgerm.assembly.fna

Input size: `181,885,944`

| Tool | Mode | Output size | Convert time | Convert RSS | Linear dump | Linear RSS | Random full records, 8 threads | Random RSS |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| sfasta | default | `42,590,973` | `1.008 s` | `108,160 KB` | `239.3 ms` | `45,568 KB` | `338.2 ms` | `55,808 KB` |
| binseq | cbq, `--blocksize 8192` | `41,914,337` | `806.6 ms` | `309,628 KB` | `158.5 ms` | `565,304 KB` | `213.6 ms` | `274,944 KB` |

Notes:
- `binseq` needed `--blocksize 8192`; the smaller stock block size was not viable on this corpus.
- `sfasta` is close on output size while still carrying IDs and the integrated ID index.

## reads_100k.fastq

Input size: `27,210,389`

| Tool | Mode | Output size | Convert time | Convert RSS | Linear dump | Linear RSS | Random full records, 8 threads | Random RSS |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| sfasta | default | `5,876,597` | `244.5 ms` | `71,844 KB` | `67.5 ms` | `8,704 KB` | `209.2 ms` | `55,808 KB` |
| binseq | cbq default | `5,268,172` | `99.1 ms` | `90,088 KB` | `10.9 ms` | `10,240 KB` | `135.8 ms` | `40,960 KB` |

Notes:
- This is the workload where `binseq` is strongest.
- `sfasta` remains materially slower on conversion, linear dump, and full-record fetch.

## uniprot_sprot.fasta

Input size: `284,812,502`

| Tool | Mode | Output size | Convert time | Convert RSS | Linear dump | Linear RSS | Random full records, 8 threads | Random RSS |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| sfasta | default | `81,303,460` | `2.261 s` | `92,040 KB` | `560.1 ms` | `7,680 KB` | `202.3 ms` | `56,320 KB` |
| binseq | cbq | not valid | not valid | not valid | not valid | not valid | not valid | not valid |

Notes:
- `binseq` CBQ is DNA-oriented and does not preserve protein sequence bytes on UniProt.
- `sfasta` is the only valid result here.

## Conclusions

- On DNA references, `sfasta` is close on compressed size but still slower than `binseq`.
- On fixed-read FASTQ, `binseq` remains clearly ahead.
- On protein FASTA, `sfasta` is the only valid comparison target in this pairwise setup.
- The remaining obvious gap for `sfasta` is linear dump throughput on DNA/FASTQ.

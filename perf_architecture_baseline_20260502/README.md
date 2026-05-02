# Architecture Baseline 2026-05-02

Baseline taken before the experimental record-group architecture work on branch
`new-architecture`.

The current development format is still `sfasta` version `1`; these numbers are
for the existing block-store + SeqLoc layout at commit `3c0704a`.

## Linear Output

Commands were run with release binaries and output redirected to `/dev/null`
where applicable.

| Corpus | Command | Mean |
| --- | --- | ---: |
| Uniprot | `sfasta_linear_decode uniprot.sfasta` | `347.6 ms` |
| Uniprot | `sfa view uniprot.sfasta` | `485.6 ms` |
| Uniprot | `sfa view --no-wrap uniprot.sfasta` | `486.7 ms` |
| Vgerm | `sfasta_linear_decode vgerm.sfasta` | `198.3 ms` |
| Vgerm | `sfa view vgerm.sfasta` | `233.8 ms` |
| Vgerm | `sfa view --no-wrap vgerm.sfasta` | `229.5 ms` |
| reads100k | `sfasta_linear_decode reads100k.sfasta` | `35.3 ms` |
| reads100k | `sfa view --fastq --threads 1 reads100k.sfasta` | `66.1 ms` |
| reads100k | `sfa view --fastq --threads 4 reads100k.sfasta` | `58.3 ms` |
| reads100k | `sfa view --fastq --threads 8 reads100k.sfasta` | `69.7 ms` |

## Random Access

Random access used 200-record query sets from the existing performance fixtures.

| Corpus | Command | Mean |
| --- | --- | ---: |
| Uniprot | `sfasta_random_fetch uniprot.sfasta uniprot_ordinals_200.txt 1` | `82.3 ms` |
| Uniprot | `sfasta_random_fetch uniprot.sfasta uniprot_ordinals_200.txt 8` | `24.8 ms` |
| Uniprot | `sfa faidx uniprot.sfasta --ids-file sfasta_uniprot_ids_200.txt --threads 1 --no-wrap` | `124.4 ms` |
| Uniprot | `sfa faidx uniprot.sfasta --ids-file sfasta_uniprot_ids_200.txt --threads 8 --no-wrap` | `58.6 ms` |
| Uniprot | `sfa faidx uniprot.sfasta --ids-file sfasta_uniprot_ids_200.txt --threads 8 --async --no-wrap` | `58.5 ms` |
| reads100k | `sfasta_random_fetch reads100k.sfasta reads100k_ordinals_200.txt 1` | `18.4 ms` |
| reads100k | `sfasta_random_fetch reads100k.sfasta reads100k_ordinals_200.txt 8` | `16.1 ms` |
| reads100k | `sfa faidx reads100k.sfasta --ids-file sfasta_reads100k_ids_200.txt --threads 1 --no-wrap` | `31.9 ms` |
| reads100k | `sfa faidx reads100k.sfasta --ids-file sfasta_reads100k_ids_200.txt --threads 8 --no-wrap` | `49.2 ms` |
| reads100k | `sfa faidx reads100k.sfasta --ids-file sfasta_reads100k_ids_200.txt --threads 8 --async --no-wrap` | `49.8 ms` |

## Size Matrix

Sizes are bytes from `perf_format_matrix_20260501_185257`.

| Corpus | Format | Bytes |
| --- | --- | ---: |
| proteins | input | `284,812,502` |
| proteins | sfasta | `81,303,460` |
| proteins | bgzip FASTA | `95,854,091` |
| proteins | NAF | `69,142,806` |
| fragmented genome | input | `181,885,944` |
| fragmented genome | sfasta | `42,590,973` |
| fragmented genome | bgzip FASTA | `57,096,902` |
| fragmented genome | NAF | `43,154,140` |
| fragmented genome | binseq CBQ | `41,914,337` |
| illumina small | input | `542,997` |
| illumina small | sfasta | `119,497` |
| illumina small | bgzip FASTQ | `130,818` |
| illumina small | uBAM | `121,037` |
| illumina small | uCRAM | `86,950` |
| illumina small | NAF | `101,750` |
| illumina small | binseq CBQ | `104,598` |

## Architecture Targets

- Keep default output size within roughly `0-3%` of current `sfasta`.
- Improve `sfa view` by at least `1.25x` on proteins and Vgerm.
- Improve many-ID `sfa faidx --threads 8` by at least `2x` on Uniprot and reads100k.
- Preserve byte-for-byte FASTA/FASTQ round-trip behavior.

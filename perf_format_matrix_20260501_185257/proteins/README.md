# Sequence archive format benchmark: proteins

Input: `/mnt/data/data/sfasta_testing/uniprot_sprot.fasta`
Kind: `protein`

Artifacts:
- `proteins_sizes.tsv`: compressed output sizes
- `proteins_convert.md`: conversion wall-time benchmark
- `proteins_linear_fasta.md`: decode-to-FASTA wall-time benchmark
- `proteins_convert_resources.tsv`: one-shot conversion resource usage
- `proteins_linear_resources.tsv`: one-shot decode resource usage

Skipped optional tools:
- NAF: available
- binseq: missing ../binseq or non-DNA kind

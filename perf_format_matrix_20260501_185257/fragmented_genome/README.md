# Sequence archive format benchmark: fragmented_genome

Input: `/mnt/data/data/sfasta_testing/Vgerm.assembly.fna`
Kind: `dna`

Artifacts:
- `fragmented_genome_sizes.tsv`: compressed output sizes
- `fragmented_genome_convert.md`: conversion wall-time benchmark
- `fragmented_genome_linear_fasta.md`: decode-to-FASTA wall-time benchmark
- `fragmented_genome_convert_resources.tsv`: one-shot conversion resource usage
- `fragmented_genome_linear_resources.tsv`: one-shot decode resource usage

Skipped optional tools:
- NAF: available
- binseq: available

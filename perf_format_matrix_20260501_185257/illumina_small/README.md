# FASTQ archive format benchmark: illumina_small

Input: `/mnt/data/data/sfasta_testing/8000.fastq`

Artifacts:
- `illumina_small_sizes.tsv`: compressed output sizes
- `illumina_small_convert.md`: conversion wall-time benchmark
- `illumina_small_linear_fastq.md`: decode-to-FASTQ wall-time benchmark
- `illumina_small_convert_resources.tsv`: one-shot conversion resource usage
- `illumina_small_linear_resources.tsv`: one-shot decode resource usage

Skipped optional tools:
- NAF: available
- binseq: available

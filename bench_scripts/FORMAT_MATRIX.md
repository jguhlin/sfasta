# Format benchmark matrix

Use `bench_format_matrix.sh` to run comparable benchmarks across multiple
biological data shapes instead of relying on a single FASTQ or genome example.

## Required dataset classes

- `nanopore-fastq`: long-read FASTQ with variable read lengths and qualities.
- `illumina-pe-fastq`: paired-end short reads, supplied as `R1,R2`.
- `assembly-fasta`: representative assembled FASTA.
- `transcriptome-fasta`: RNA-seq assembly or transcript FASTA.
- `fragmented-genome`: many-contig genome FASTA.
- `genome-fasta`: chromosome-scale or otherwise non-fragmented genome FASTA.

Optional but useful:

- `protein-fasta`: protein sequence FASTA, because DNA-only transforms are not valid.

## Run

```bash
bash bench_scripts/bench_format_matrix.sh bench_scripts/format_matrix.example.tsv perf_format_matrix 5 8
```

Copy `format_matrix.example.tsv`, replace paths, and keep the tab-separated
`name`, `kind`, `path` columns.

## Format coverage

- FASTQ rows compare SFASTA, bgzip FASTQ, uBAM, uCRAM, optional NAF, and optional binseq.
- FASTA rows compare SFASTA, bgzip FASTA, optional NAF, and optional binseq for DNA.
- uBAM/uCRAM are intentionally omitted for FASTA rows because they are read containers,
  not sequence archive formats.

## Outputs

Each dataset gets its own subdirectory with:

- size table
- conversion benchmark
- linear decode-to-FASTA or decode-to-FASTQ benchmark
- one-shot conversion resource usage
- one-shot decode resource usage

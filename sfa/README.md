# SFASTA CLI

SFASTA stores FASTA and FASTQ records in indexed, compressed archives. The `sfa` binary supports conversion, sequential export and ID lookup.

```sh
sfa convert reads.fastq -o reads.sfasta
sfa faidx reads.sfasta read_id
sfa view --fastq reads.sfasta
sfa stats reads.sfasta
sfa stats --exact reads.sfasta
```

`sfa faidx` takes exact IDs and writes FASTA. Use `sfa view --fastq` for
sequential export with quality scores. `sfa stats` reads the archive's space
accounting summary. `--exact` scans the layout and checks the summary.
[File format specification](https://github.com/jguhlin/sfasta/blob/main/FORMAT.md)

The release candidate supports building on Linux with Rust 1.92. The Linux binary bundle includes the companion translator for `sfa run`. [Project documentation](https://github.com/jguhlin/sfasta)

# SFASTA CLI

SFASTA stores FASTA and FASTQ records in indexed, compressed archives. The `sfa` binary supports conversion, sequential export and ID lookup.

```sh
sfa convert reads.fastq -o reads.sfasta
sfa faidx reads.sfasta read_id
sfa view --fastq reads.sfasta
```

The release candidate supports building on Linux with Rust 1.92. The Linux binary bundle includes the companion translator for `sfa run`. [Project documentation](https://github.com/jguhlin/sfasta)

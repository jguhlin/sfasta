# SFASTA CLI quickstart

The `sfa` command converts FASTA or FASTQ to an indexed archive. Install it
from the release candidate checkout with Rust 1.92 and
`cargo install --locked --path sfa`. [Linux build requirements](https://github.com/jguhlin/sfasta#installation)

## Convert and look up two reads

Run this example in an empty directory. It creates two reads with different
lengths, one header suffix and distinct quality scores. The converter
accepts wrapped FASTA sequences. FASTQ input uses four lines per record,
with one sequence line and one quality line.

```sh
cat > reads.fastq <<'FASTQ'
@alpha note
ACGT
+
!I!I
@beta
NNuacg
+
123456
FASTQ

sfa convert reads.fastq -o reads.sfasta
sfa list reads.sfasta
```

`list` prints `alpha` and `beta`, one ID per line in input order. Retrieve
records in a different order by supplying their exact, case-sensitive IDs.

```sh
sfa faidx reads.sfasta beta alpha beta
```

```text
>beta
NNuacg
>alpha note
ACGT
>beta
NNuacg
```

For a large query set, pass whitespace-separated IDs with `--ids-file` or
`--stdin`. Output follows request order, including repetitions. Missing IDs
produce warnings on stderr and no FASTA entry. A completed query with missing
IDs still exits successfully. With duplicate IDs in the archive, the first
matching input record is returned.

```sh
printf '%s\n' beta alpha beta | sfa faidx reads.sfasta --stdin --threads 2
```

## Export sequences and qualities

`sfa view` writes FASTA by default. Use `--fastq` on an archive with
qualities to export one sequence line, a bare `+` line and one quality line
per record. Sequence case, header suffixes, quality bytes and record order
are preserved. Text repeated on the input FASTQ separator line is discarded.
For FASTA export, `--line-length` and `--no-wrap` control sequence wrapping.

```sh
sfa view --fastq reads.sfasta > restored.fastq
cmp reads.fastq restored.fastq
sfa stats reads.sfasta
sfa stats --exact reads.sfasta
```

For this input, `cmp` succeeds. `stats` reports the bytes used by sequences,
qualities and indexes. `--exact` scans the lane directories and compares the
result with the stored accounting summary.

## Choose which identifiers to keep

| Conversion option | Stored IDs and suffixes | Exact ID lookup | Ordinal windows | FASTQ qualities |
| --- | --- | --- | --- | --- |
| Default | Retained | Available | Available | Retained |
| `--noindex` | Retained for listing and export | Unavailable | Available | Retained |
| `--sequence-only` | Omitted | Unavailable | Available | Retained |

The default output name replaces the input's last extension with `.sfasta`.
For example, `reads.fastq.gz` becomes `reads.fastq.sfasta`. Use `-o` to
choose the name. Conversion stages the archive on the output filesystem and
replaces the destination after a successful write.

For base ranges, use the Rust or Python API with a zero-based start and
exclusive end. The window `[1, 5)` of `beta` above is `Nuac`.
[Python queries](https://jguhlin.github.io/sfasta/book/python.html) ·
[Rust queries](https://jguhlin.github.io/sfasta/book/rust.html)

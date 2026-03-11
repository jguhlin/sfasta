# SeqLoc Restart-only Page Indexing: Before/After

This compares the previous SeqLoc page format against the new restart-only page indexing format.

## Change

Old page layout:
- full page-local offset table for every record
- plus restart metadata

New page layout:
- restart offsets only
- records stored sequentially with a small length prefix
- single-record lookup decodes from the nearest restart point
- full prefetch decodes the page sequentially

## Datasets

- `uniprot_sprot.fasta` with `--archive`
- `reads_100k.fastq` sample with `--archive`

## Size Results

| Corpus | Before | After | Delta | `seqlocs` before | `seqlocs` after | `seqlocs` delta |
|---|---:|---:|---:|---:|---:|---:|
| `uniprot_sprot` | `65,975,589` | `64,972,185` | `-1,003,404` (`-1.52%`) | `4,354,614` | `3,351,210` | `-1,003,404` (`-23.04%`) |
| `reads_100k.fastq` | `4,462,109` | `4,172,387` | `-289,722` (`-6.49%`) | `529,907` | `240,185` | `-289,722` (`-54.67%`) |

Interpretation:
- the entire file-size reduction came from shrinking `seqlocs`
- benefit is larger on the FASTQ-like corpus because `seqlocs` were a larger share of the file

## Random Access Results

`hyperfine --warmup 1 -r 5`

| Corpus | Before mean | After mean | Change |
|---|---:|---:|---:|
| `uniprot_sprot` | `19.718 s` | `19.619 s` | `-0.50%` |
| `reads_100k.fastq` | `8.049 s` | `8.172 s` | `+1.52%` |

Interpretation:
- ragged FASTA random access was effectively unchanged and slightly faster in this run
- FASTQ sample random access regressed slightly
- the measured lookup penalty is small relative to the size reduction

## Conversion Time

| Corpus | Before | After | Change |
|---|---:|---:|---:|
| `uniprot_sprot` | `86.90 s` | `61.95 s` | `-28.71%` |
| `reads_100k.fastq` | `24.42 s` | `23.15 s` | `-5.20%` |

Interpretation:
- the new layout writes less page-index metadata and no longer builds a full per-record page offset table
- conversion improved in both runs
- the `uniprot` conversion delta is large enough that it should be treated as encouraging rather than definitive until repeated on a quieter machine

## Conclusion

Restart-only SeqLoc page indexing is worth keeping:
- materially smaller `seqlocs`
- no meaningful regression on ragged FASTA random access
- only a small regression on FASTQ random access in this run
- conversion is not harmed and appears improved

This is a real structural win, unlike the later archive-geometry tweaks which only gave marginal file-size gains.

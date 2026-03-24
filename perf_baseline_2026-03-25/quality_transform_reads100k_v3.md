# Quality transform experiment on reads_100k.fastq (delta PHRED)

Experiment: reversible delta coding of adjacent FASTQ PHRED ASCII qualities before ZSTD.

Input qualities: `10,100,000` bytes from `/tmp/reads_100k.fastq`.

Sequence-independent quality-only compression result (ZSTD level 9):

| transform | compressed bytes |
|---|---:|
| `none` | `1,915,907` |
| `delta_phred` | `2,123,707` |

Conclusion:
- delta coding of adjacent PHRED bytes is worse than plain ZSTD on the representative FASTQ subset
- the transform was not kept in the codebase
- current evidence says quality-score transforms should not be added unless they beat plain ZSTD on real data

# Quality transform experiment on reads_100k.fastq

Experiment: reversible 6-bit PHRED packing before ZSTD.

Input qualities: `10,100,000` bytes from `/tmp/reads_100k.fastq`.

Sequence-independent quality-only compression result (ZSTD level 9):

| transform | compressed bytes |
|---|---:|
| `none` | `1,915,907` |
| `phred_6_bit` | `2,104,221` |

Conclusion:
- the 6-bit PHRED transform is worse than plain ZSTD on the representative FASTQ subset
- the transform was not kept in the codebase
- next quality work should focus on a different model, not naive fixed-width bit packing

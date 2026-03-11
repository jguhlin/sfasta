# ID Index Tuning Baseline (2026-03-11)

Dataset:

- source: `/mnt/data/data/sfasta_testing/reads.fastq`
- sample: first `1,000,000` reads (`/tmp/reads_1m.fastq`)

Command variants:

- old:
  - `sfa convert --id-index-order 256 --id-index-branch-factor 256 --id-index-front-coded-restart 2 /tmp/reads_1m.fastq`
- tuned default:
  - `sfa convert /tmp/reads_1m.fastq`

Results:

| variant | file size | id_index | id_index pages | id_index metadata | entries | pages | faidx 1000 random IDs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| old `256/256/2` | 77,972,046 | 11,870,600 | 11,697,868 | 172,732 | 1,000,000 | 3,924 | 1.699 s |
| tuned `256/256/16` | 73,880,507 | 7,779,061 | 7,606,329 | 172,732 | 1,000,000 | 3,924 | 1.466 s |

Key deltas:

- total file size: `-4,091,539` bytes (`-5.25%`)
- id_index: `-4,091,539` bytes (`-34.47%`)
- faidx 1000 random IDs: about `1.16x` faster

Notes:

- This isolates the effect of the ID-index tuning. SeqLoc and ordinal-ID paged-store defaults were unchanged between the two variants.
- The largest low-risk win came from increasing `id_index.front_coded_restart` from `2` to `16`.

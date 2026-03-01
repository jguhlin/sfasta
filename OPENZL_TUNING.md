# OpenZL Parameter Sweep (Aves RefProt)

I ran a level-sweep over the 2.8G test FASTA at `/mnt/data/development/AnnoQC/share/refprot/aves/aves_refprot.fasta`
using release `sfa` (`target/release/sfa`) and compared against `bgzip`.

## Commands Used

All runs were done with indexing enabled unless noted, with default conversion block layout and one file input copy.

```bash
for lvl in 0 4 8 12 16 20 22; do
  sfa convert --openzl --level "$lvl" /tmp/ave_openzl_tune/aves_refprot_work.fasta
done

for lvl in 3 9 19 22; do
  sfa convert --zstd --level "$lvl" /tmp/ave_openzl_tune/aves_refprot_work.fasta
done
```

`/tmp/ave_openzl_tune/aves_refprot_work.fasta` was a reflink to the source FASTA so conversion output path stayed deterministic.

## Compression Results (with index)

| Codec | Level | Size (bytes) | Size (GiB) | Convert Time (s) |
|---|---:|---:|---:|---:|
| OpenZL | 0  | 1,766,819,230 | 1.645 | 114.55 |
| OpenZL | 4  | 1,769,620,553 | 1.647 | 108.69 |
| OpenZL | 8  | 1,762,852,689 | 1.642 | 123.56 |
| OpenZL | 12 | 1,736,629,099 | 1.617 | 164.72 |
| OpenZL | 16 | 1,669,477,041 | 1.554 | 283.05 |
| OpenZL | 20 | 1,674,006,199 | 1.559 | 311.10 |
| OpenZL | 22 | 1,674,001,791 | 1.558 | 311.45 |
| ZSTD  | 3  | 1,620,854,686 | 1.510 | 30.16 |
| ZSTD  | 9  | 1,628,452,841 | 1.517 | 42.18 |
| ZSTD  | 19 | 1,536,647,663 | 1.431 | 235.93 |
| ZSTD  | 22 | 1,536,644,091 | 1.431 | 236.31 |

## Raw bgzip baseline

`bgzip -kf -@8 aves_refprot.fasta` produced:

- `1,568,277,619` bytes (1.461 GiB)
- 27.17 s (measured with `/usr/bin/time`)

## Index impact check (`--noindex`)

| Codec | Level | Size (bytes) | Size (GiB) |
|---|---:|---:|---:|
| ZSTD  | 22 | 1,492,155,424 | 1.389 |
| OpenZL| 20 | 1,628,915,951 | 1.517 |
| OpenZL| 22 | 1,628,917,834 | 1.517 |

Estimated index overhead on this file is roughly ~40–45 MB (about 2.6–2.9% of total sfasta payload size depending on codec).

## Recommendations

1. OpenZL as configured today is still behind high-level ZSTD on this dataset.
2. For smallest-on-disk behavior on this FASTA, `--zstd --level 19/22` is best among tested options.
3. OpenZL may still be useful in "type-aware" contexts, but for this data family you get best size with ZSTD and the cost is higher conversion time at high levels.
4. If you want OpenZL exploration on top, next likely lever is additional OpenZL-specific C params (for example `minStreamSize` / checksum policy), not just `compressionLevel`.

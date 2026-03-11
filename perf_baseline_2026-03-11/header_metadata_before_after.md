# Header Metadata Before/After

This compares older archive-format outputs against current outputs after removing the unused per-record header ordinal index. The `aves_refprot` comparison also includes the later archive `id_index` tuning (`4096/4096/64`), so its total-file delta is not purely header-only.

## Datasets

- `uniprot_sprot.fasta`
- `aves_refprot.fasta.gz`

## Query workload

- `200` random IDs per corpus
- command form: `xargs -a ids.txt ./target/release/sfa faidx <file.sfasta> >/dev/null`
- tool: `hyperfine --warmup 1 -r 5`
- binary: `./target/release/sfa`

## Size Summary

| Corpus | Before | After | Delta | Change |
|---|---:|---:|---:|---:|
| `uniprot_sprot` | `70,563,738` | `65,975,589` | `-4,588,149` | `-6.50%` |
| `aves_refprot` | `623,000,179` | `580,928,666` | `-42,071,513` | `-6.75%` |

## Section Breakdown

### `uniprot_sprot`

| Section | Before | After | Delta |
|---|---:|---:|---:|
| `headers total` | `4,867,841` | `279,692` | `-4,588,149` |
| `headers payload` | `279,594` | `279,594` | `0` |
| `headers rec_index` | `4,588,149` | `0` | `-4,588,149` |
| `id_index` | `4,812,251` | `4,812,251` | `0` |

Interpretation: the full size reduction came from dropping the dead header ordinal index. Header payload bytes stayed unchanged.

### `aves_refprot`

| Section | Before | After | Delta |
|---|---:|---:|---:|
| `headers total` | `52,653,875` | `12,020,662` | `-40,633,213` |
| `headers payload` | `12,020,556` | `12,020,556` | `0` |
| `headers rec_index` | `40,633,213` | `0` | `-40,633,213` |
| `id_index` | `24,889,340` | `23,451,040` | `-1,438,300` |

Interpretation: most of the reduction came from dropping the dead header ordinal index. A smaller secondary reduction came from the tuned archive `id_index` layout.

## Query Speed

| Corpus | Before mean | After mean | Change |
|---|---:|---:|---:|
| `uniprot_sprot` | `20.300 s` | `20.323 s` | `+0.12%` |
| `aves_refprot` | `10.497 s` | `10.320 s` | `-1.69%` |

Interpretation:

- `uniprot_sprot`: no material change in `faidx` speed.
- `aves_refprot`: small improvement.
- Removing the header ordinal index did not harm the random-access path because headers are fetched through `SeqLoc` locs, not via ordinal header lookup.

## Conclusion

- The header ordinal index was pure overhead for current read paths.
- Removing it cut archive file size by about `6.5-6.8%` on these two large ragged FASTA corpora.
- Random-access speed did not regress.
- Remaining file size is now mostly sequence payload, legitimate `SeqLoc` metadata, IDs, and the ID index.

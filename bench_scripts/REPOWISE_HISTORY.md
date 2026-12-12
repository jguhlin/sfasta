# RepoWise score history

Scores use RepoWise's production scope. Overall includes Git-derived signals.
Code shape measures the source structure. Deltas compare the scores with the
listed baseline. Earlier reports recorded the analyzer version only.
A revision identifies the code measured before any ledger update.
A held row records an isolated candidate. Raw reports and benchmark tables are
under `target/repowise-audit/` in the local workspace.

| Pass or candidate | Measured revision | Baseline | Status | RepoWise / analyzer | Overall | Δ overall | Code shape | Δ code shape |
|---|---|---|---|---|---:|---:|---:|---:|
| 13 | `a5e9503` | — | Landed | — / 48 | 5.80 | — | 7.20 | — |
| 14 | `b42b8c4` | `a5e9503` | Landed | — / 48 | 5.83 | +0.03 | 7.22 | +0.02 |
| 15 | `3ab61be` | `b42b8c4` | Landed | — / 48 | 5.91 | +0.08 | 7.28 | +0.06 |
| 16 | `90119bf` | `3ab61be` | Landed | 0.64.0 / 48 | 5.92 | +0.01 | 7.42 | +0.14 |
| 17 | `4f9ddf1` | `90119bf` | Landed | 0.64.0 / 48 | 5.96 | +0.04 | 7.58 | +0.16 |
| 18 conversion | `d7e13a7` | `4f9ddf1` | Held | 0.64.0 / 48 | 6.03 | +0.07 | 7.61 | +0.03 |
| 19 model allocation | `419e73b` | `4f9ddf1` | Landed | 0.64.0 / 48 | 5.97 | +0.01 | 7.59 | +0.01 |
| 19 metadata blocks | `926c6df` | `4f9ddf1` | Held | 0.64.0 / 48 | 5.96 | +0.00 | 7.58 | +0.00 |
| 19 reader pair | `3d1ed7d` | `4f9ddf1` | Landed | 0.64.0 / 48 | 5.97 | +0.01 | 7.59 | +0.01 |
| 19 reader and sampling | `9be66a0` | `4f9ddf1` | Landed | 0.64.0 / 48 | 6.02 | +0.06 | 7.61 | +0.03 |
| 19 reader and both FASTA changes | `ef5f415` | `4f9ddf1` | Held | 0.64.0 / 48 | 6.05 | +0.09 | 7.62 | +0.04 |

Pass 19 landed the reader changes and skipped unused FASTA sampling. The
candidate that also reused singleton buffers stayed on hold after repeated
slower four-thread NovaSeq batches.

# view streaming benchmark

Dataset: `uniprot_sprot.fasta` converted with the current default preset.

| implementation | elapsed | max_rss_kb |
| --- | --- | ---: |
| legacy cli view path | 0:33.86 | 71168 |
| `write_fasta` streaming writer (initial refactor) | 0:33.95 | 70656 |
| `write_fasta` + ordinal ID page cache | 0:00.63 | 70656 |

Notes:
- The dominant cost in the old path was repeated ordinal-ID page decode in `OrdinalIdStore::get_by_ordinal`.
- Caching the last decoded ordinal-ID page collapses linear FASTA export time on this corpus.
- The same cache also benefits any other sequential ordinal-ID access pattern.

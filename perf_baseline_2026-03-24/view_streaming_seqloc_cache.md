# FASTA view after SeqLoc page caching

`write_fasta()` now streams through cached ordinal-ID pages, cached SeqLoc pages, and direct byte append paths for IDs/headers.

Current local timings:

| dataset | command | wall | max rss (KB) | note |
|---|---|---:|---:|---|
| UniProt current-format | `sfa view /tmp/readme_refresh/uniprot_sprot.sfasta >/dev/null` | `0:00.80` | `137648` | down from ~`0:00.83`, RSS down from ~`200592` |
| Vgerm current-format | `sfa view /tmp/Vgerm_current.sfasta >/dev/null` | `0:00.37` | `119876` | down from ~`0:00.40` |

Main change:
- `SeqLocsStore::get_seqloc()` now caches the last decoded page and uses partition-based page lookup.
- `write_fasta()` no longer preloads every `SeqLoc` record up front.

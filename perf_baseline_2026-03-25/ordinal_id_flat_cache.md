# Flat ordinal ID page cache

Change:
- decode ordinal ID pages into one flat byte slab plus `(start, len)` ranges
- stop materializing `Vec<Vec<u8>>` for cached ordinal-ID pages

## Export results

### `reads_100k.fastq`
- previous `sfa view --fastq`: `68.9 ms`
- current `sfa view --fastq`: `63.9 ms`
- delta: about `-7.3%`

- previous `sfa view --fastq --threads 8`: `72.7 ms`
- current `sfa view --fastq --threads 8`: `74.0 ms`
- delta: slight regression / within noise for the threaded path

### `uniprot_sprot.fasta`
- previous `sfa view`: `476.7 ms`
- current `sfa view`: `476.7 ms`
- effectively unchanged in this run

## Profile takeaway

Single-thread FASTQ export:
- `ordinal_id_store::decode_page` dropped materially from the previous profile
- the remaining dominant costs are now:
  - zstd decompression
  - score extraction / block append
  - sequence extraction / block append

Interpretation:
- flattening ordinal-ID page decode was worth keeping
- the next serious target is not metadata anymore
- it is block-backed sequence/score extraction, especially scores

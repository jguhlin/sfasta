# Sequential page-iteration export

Goal:
- move `write_fasta` and `write_fastq` off per-record `get_seqloc` / `append_by_ordinal`
- iterate cached `SeqLoc` and ordinal-ID pages directly in ordinal order

## Results

### `reads_100k.fastq`
- previous `sfa view --fastq`: `83.2 ms`
- current `sfa view --fastq`: `68.9 ms`
- delta: about `-17.2%`

- previous `sfa view --fastq --threads 8`: `72.9 ms`
- current `sfa view --fastq --threads 8`: `72.7 ms`
- delta: effectively none

Interpretation:
- page-native iteration helps the single-thread FASTQ export path materially
- once the export path is already parallelized, decode dominates and the gain mostly disappears

### `uniprot_sprot.fasta`
- previous `sfa view`: `560.1 ms`
- current `sfa view`: `545.3 ms`
- delta: about `-2.6%`

Interpretation:
- the same structural change helps FASTA export a little, but not dramatically
- protein/FASTA linear export is still more decode and formatting bound than metadata-page bound

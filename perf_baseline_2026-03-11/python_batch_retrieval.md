# Python Batch Retrieval Benchmarks

Benchmarked the new Python batch/slice APIs against repeated single-call patterns using the compiled local PyO3 module.

## Dataset

- `/tmp/store_auto_cmp/uniprot_new.sfasta`
- 64 random IDs from `/tmp/store_auto_cmp/uniprot_ids.txt`
- 16 random `(ordinal, start, end)` windows sampled from the first 16 records

## Results

| Workload | Old pattern | New API | Old mean | New mean | Relative |
|---|---|---|---:|---:|---:|
| Batch ID retrieval | Python loop over `get_sequence(id)` | `get_sequences(ids)` | 5.929 s | 4.635 s | 1.28x faster |
| Random window extraction | Python loop over `get_sequence_record_by_index(i)[2][start:end]` | `get_sequence_slices_by_index(requests)` | 0.646 s | 0.323 s | 2.00x faster |

## Notes

- `get_sequences` avoids repeated Python/Rust crossings and reuses one Rust-side batch lookup pass.
- `get_sequence_slices_by_index` avoids materializing full `Sequence` records for Python when only a subsequence window is needed.
- The PyO3 methods now detach from the GIL while Rust performs lookup/decode work.

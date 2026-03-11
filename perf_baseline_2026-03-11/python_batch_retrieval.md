# Python Batch Retrieval Benchmarks

Benchmarked the new Python batch/slice APIs against repeated single-call patterns and the new parallel variants using the compiled local PyO3 module.

## Dataset

- `/tmp/store_auto_cmp/uniprot_new.sfasta`
- 64 random IDs from `/tmp/store_auto_cmp/uniprot_ids.txt` for the first comparison
- 128 random IDs from the same file for the parallel comparison
- 16 and 64 random `(ordinal, start, end)` windows sampled from early records

## Results

| Workload | Old pattern | New API | Old mean | New mean | Relative |
|---|---|---|---:|---:|---:|
| Batch ID retrieval | Python loop over `get_sequence(id)` | `get_sequences(ids)` | 5.929 s | 4.635 s | 1.28x faster |
| Random window extraction | Python loop over `get_sequence_record_by_index(i)[2][start:end]` | `get_sequence_slices_by_index(requests)` | 0.646 s | 0.323 s | 2.00x faster |
| Parallel batch ID retrieval | `get_sequences(ids)` | `get_sequences_parallel(ids, threads=4, async_mode=True)` | 9.717 s | 3.412 s | 2.85x faster |
| Parallel random window extraction | `get_sequence_slices_by_index(requests)` | `get_sequence_slices_by_index_parallel(requests, threads=4)` | 1.274 s | 0.575 s | 2.22x faster |
| Parallel ID-window extraction | `get_sequence_slices(requests)` | `get_sequence_slices_parallel(requests, threads=4, async_mode=True)` | 4.679 s | 1.756 s | 2.66x faster |
| Grouped k-mer extraction (single sequence) | `get_sequence_slices_by_index(requests)` | `get_kmers_by_index(ordinal, starts, k)` | 1.307 s | 0.020 s | 63.83x faster |
| Grouped k-mer extraction (many sequences) | Python loop over `get_kmers_by_index(...)` | `get_kmers_by_index_parallel(requests, threads=4)` | 0.324 s | 0.233 s | 1.39x faster |

## Notes

- `get_sequences` avoids repeated Python/Rust crossings and reuses one Rust-side batch lookup pass.
- `get_sequence_slices_by_index` avoids materializing full `Sequence` records for Python when only a subsequence window is needed.
- `get_sequences_parallel` uses per-thread readers and the existing sync/async random lookup machinery in Rust.
- `get_sequence_slices_by_index_parallel` is ordinal-based and avoids repeated ID-index traversals, which is the right shape for ML window sampling.
- `get_sequence_slices_parallel` is available when the caller only has IDs; it is still materially faster than the serial path, but ordinal-based requests remain the better ML primitive.
- `get_kmers_by_index` now fetches one sequence once and slices in memory, which is the right fast path when sampling many fixed-width windows from the same record.
- The PyO3 methods detach from the GIL while Rust performs lookup/decode work.

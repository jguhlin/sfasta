# Speed TODO

Focus: random retrieval through `libsfasta` and the Python bindings, while preserving sync + async support.

## Landed

- [x] Add sequence-only batch retrieval API in `libsfasta`
- [x] Add batched subsequence/window retrieval API in `libsfasta`
- [x] Export those APIs through PyO3
- [x] Release the Python GIL during Rust retrieval work
- [x] Add Python binding tests for batch/slice APIs
- [x] Record first Python batch/window benchmarks

## Next

- [x] Add direct Rust batch APIs for `Sequence`-less retrieval in parallel mode, not just CLI faidx threading.
- [ ] Add async batch sequence-bytes API coverage and benchmarks comparable to sync path.
- [ ] Add `faidx` subsequence CLI syntax and batch-range input mode.
- [x] Add `get_sequence_slices_by_ordinals_parallel(...)` for ML samplers.
- [x] Add `get_sequence_slices_by_ids_parallel(...)` for ML samplers when ordinal lookup cannot be cached upstream.
- [ ] Add `kmer` / fixed-window sampling helpers that avoid redoing ID lookup when sampling many windows from the same sequence.
- [ ] Investigate block-prefetch / grouped-by-block scheduling for large random batches.
- [ ] Benchmark Python multithreaded callers now that the GIL is detached.
- [ ] Add criterion benches for sequence-only batch retrieval and slice extraction in `libsfasta/benches/`.

## Design Notes

- Prefer sequence-only APIs when headers/scores are not needed.
- Prefer ordinal-based window requests for ML workloads to avoid repeated ID-index traversals.
- Keep async logic I/O-runtime agnostic; avoid duplicating decode logic.
- Use Rust-side batching to amortize Python/Rust FFI overhead.
- Use const-friendly request structs and slice-oriented APIs so future SIMD / `pulp` work can slot into the decode path cleanly.

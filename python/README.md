# sfasta Python bindings

The module exposes a small API for loading `.sfasta` files and fetching sequences.

## Build (editable install)

```bash
maturin develop --manifest-path python/pyproject.toml
```

or:

```bash
python -m pip install -e python
```

## API

```python
import sfasta

f = sfasta.Sfasta("/path/to/genome.sfasta")
len(f)               # number of sequences
f.sequence_count()   # same, explicit name for data-loader code
f.sequence_len_by_index(0)  # int | None
f.sequence_lens_by_index([0, 1, 2])  # list[int|None]
f.eligible_indices_by_min_len(1000)  # list[int]
f.eligible_index_lengths_by_min_len(1000)  # list[(ordinal, len)]
f.sample_windows_by_length(1024, 512, min_len=512, seed=7)  # list[(ordinal, start, end)]
f.sample_sequence_windows_by_length_parallel(1024, 512, min_len=512, seed=7, threads=8)
f.sample_sequence_windows_from_length_pool_parallel(
    f.eligible_index_lengths_by_min_len(512),
    1024,
    512,
    seed=7,
    threads=8,
)
f.get_sequence("chr1")  # bytes
f.get_sequences(["chr1", "chr2"])  # list[bytes|None]
f.get_sequences_parallel(["chr1", "chr2"], threads=8, async_mode=True)
f.get_sequence_slice("chr1", 100, 200)  # bytes
f.get_sequence_slices([("chr1", 100, 200), ("chr2", 0, 31)])  # list[bytes|None]
f.get_sequence_slices_parallel([("chr1", 100, 200)], threads=8, async_mode=True)
f.get_sequence_window_by_index(0, 100, 200)  # bytes|None
f.get_sequence_slices_by_index([(0, 100, 200)])  # list[bytes|None]
f.get_sequence_slices_by_index_parallel([(0, 100, 200)], threads=8)
f.get_kmers_by_index(0, [0, 4, 8], 31)  # list[bytes|None]
f.get_kmers_by_index_parallel([(0, [0, 4, 8], 31)], threads=8)
f.get_sequence_record("chr1")  # (id, header, sequence, scores)
f.get_sequence_record_by_index(0)  # (id, header, sequence, scores)
f.list_ids()         # list of string IDs
f.get_ids_by_index([0, 1, 2])  # list[str|None]
```

The bindings release the Python GIL while Rust performs lookup and decode work.
Use the batch and slice APIs for ML/random-window workloads; they avoid repeated
Python/Rust crossings and avoid fetching whole sequences when only a window is
needed. Use the `*_parallel(...)` variants when one Python process needs to
drive multi-reader random retrieval directly. The grouped k-mer/window helpers
avoid re-fetching the same sequence metadata when sampling many fixed-width
windows from one record.

## Run binding smoke tests

```bash
cargo build -p sfasta-python
python3 -m unittest python/tests/test_sfasta_bindings.py
```

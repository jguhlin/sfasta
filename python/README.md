# sfasta Python bindings

The module exposes a small API for loading `.sfasta` files and fetching sequences.

## Build (editable install)

```bash
cd python
maturin develop --locked
```

or:

```bash
python -m pip install -e python
```

## Looking up a sequence or subsequence

Create `example.sfasta` from the two-record FASTA in the specification.
These queries all refer to the second record, `beta`. [Example archive](https://github.com/jguhlin/sfasta/blob/main/FORMAT.md#reading-a-subsequence)

```python
import sfasta

f = sfasta.Sfasta("example.sfasta")
assert f.get_sequence("beta") == b"NNuacg"
assert f.get_sequence_slice("beta", 1, 5) == b"Nuac"
assert f.get_sequence_window_by_index(1, 1, 5) == b"Nuac"
```

Ordinals and coordinates start at zero. Both window methods include the start
and exclude the end. A window extending beyond the sequence is clipped. An
empty window on an existing record returns `b""`. A missing ID or ordinal
returns `None`. Windows can span compressed frames.

## Batch queries and reader settings

```python
import numpy as np
import sfasta

f = sfasta.Sfasta("/path/to/genome.sfasta")
# Persistent readers are selectable without changing the query APIs:
ml_f = sfasta.Sfasta("/path/to/genome.sfasta", io_backend="mmap_random")
len(f)               # number of sequences
f.sequence_count()   # same, explicit name for data-loader code
f.set_decoded_lane_cache_max_bytes(16 * 1024 * 1024)
f.decoded_lane_cache_max_bytes()  # per-lane bytes, or None for legacy
f.set_ordinal_length_cache_max_bytes(8 * 1024 * 1024)
f.ordinal_length_cache_max_bytes()  # None when the embedded length index was omitted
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
f.get_sequence("chr1")  # bytes | None
f.get_sequences(["chr1", "chr2"])  # list[bytes|None]
f.get_sequences_parallel(["chr1", "chr2"], threads=8, async_mode=True)
f.get_sequence_slice("chr1", 100, 200)  # bytes | None
f.get_sequence_slices([("chr1", 100, 200), ("chr2", 0, 31)])  # list[bytes|None]
f.get_sequence_slices_parallel([("chr1", 100, 200)], threads=8, async_mode=True)
f.get_sequence_window_by_index(0, 100, 200)  # bytes|None
f.get_sequence_slices_by_index([(0, 100, 200)])  # list[bytes|None]
f.get_sequence_slices_by_index_parallel([(0, 100, 200)], threads=8)
packed, valid = f.get_fixed_sequence_windows_by_index([(0, 100), (1, 200)], 512)
windows = np.frombuffer(packed, dtype=np.uint8).reshape(-1, 512)
valid = np.frombuffer(valid, dtype=np.uint8).astype(bool, copy=False)
packed, valid, physical_to_input = f.get_fixed_sequence_windows_by_index_physical(
    [(7, 100), (0, 200), (7, 300)], 512
)
windows = np.frombuffer(packed, dtype=np.uint8).reshape(-1, 512)
valid = np.frombuffer(valid, dtype=np.uint8).astype(bool, copy=False)
physical_to_input = np.frombuffer(physical_to_input, dtype="<u8")
# Restore caller order only when needed; otherwise train directly in physical order.
input_order_windows = np.empty_like(windows)
input_order_windows[physical_to_input] = windows
# Model-ready canonical DNA5 bytes. True strand flags reverse-complement
# the corresponding input request before output.
dna5, valid = f.get_dna5_sequence_windows_by_index(
    [(0, 100), (1, 200)], 512, reverse_complement=[False, True]
)
dna5 = np.frombuffer(dna5, dtype=np.uint8).reshape(-1, 512)
# Compact semantic DNA: four A/C/G/T bases per byte plus one ambiguity
# bit per base. Each row is independently byte-aligned.
bases2, ambiguity, valid = f.get_packed_dna_sequence_windows_by_index(
    [(0, 100), (1, 200)], 513, reverse_complement=[False, True]
)
bases2 = np.frombuffer(bases2, dtype=np.uint8).reshape(-1, (513 + 3) // 4)
ambiguity = np.frombuffer(ambiguity, dtype=np.uint8).reshape(-1, (513 + 7) // 8)
f.get_kmers_by_index(0, [0, 4, 8], 31)  # list[bytes|None]
f.get_kmers_by_index_parallel([(0, [0, 4, 8], 31)], threads=8)
f.get_sequence_record("chr1")  # (id, header, sequence, scores)
f.get_sequence_record_by_index(0)  # (id, header, sequence, scores)
f.get_sequence_records_by_index([7, 0, 7])  # list[record|None], input order preserved
f.list_ids()         # list of string IDs
f.get_ids_by_index([0, 1, 2])  # list[str|None]
```

### I/O backends

`io_backend="buffered"` remains the portable default. For memory-bounded sparse
access to a local, immutable dataset, use `io_backend="mmap_random"`: it retains
one read-only mapping and requests `MADV_RANDOM` on Unix so sparse page faults
do not trigger sequential read-ahead. Suppressing read-ahead can trade
throughput for a substantially smaller resident and page-cache footprint, so
benchmark normal `mmap` and `pread` for cold random sequence windows. Normal
`mmap` retains the operating system's access policy and remains appropriate for
linear, mixed, or already-warm access. Both mapping backends avoid shared seek
state and let the OS page cache load compressed file pages on demand rather than
reading the whole genome up front. If mapping or random advice is unavailable,
sfasta transparently falls back to persistent positional reads. On non-Unix
platforms, `mmap_random` retains normal mmap behavior.

For current record-group files, `pread`, `mmap`, and `mmap_random` also retain a
reusable parallel read session. Parallel ID, slice, ordinal-window, sampling,
and grouped-k-mer calls reuse the selected open file or mapping across calls;
they do not reopen the pathname for each worker batch. The parser and session
also share one parsed immutable record-group directory, which matters for very
large archives. Cache-budget changes are applied to both views.

A memory-mapped file must not be modified in place or truncated while any
reader is alive. Truncating a mapped file can terminate a Unix process with
`SIGBUS`, which Python cannot catch. Atomic pathname replacement is safe: an
existing reader remains on the old file and a new reader opens the replacement.
Use `io_backend="pread"` when in-place mutation or truncation is possible; it
retains one file handle and uses positional reads without exposing mapped-memory
faults. This is a safer failure mode, not a consistency guarantee for
concurrently modified sfasta data.

The selector controls the persistent reader used by ordinary instance methods
and, for current record-group files, the reusable parallel session. Buffered
and legacy-layout fallbacks continue to manage parallel worker readers through
the compatibility path.

The bindings release the Python GIL while Rust performs lookup and decode work.
Use the batch and slice APIs for ML/random-window workloads; they avoid repeated
Python/Rust crossings and avoid fetching whole sequences when only a window is
needed. Use the `*_parallel(...)` variants when one Python process needs to
drive multi-reader random retrieval directly. The grouped k-mer/window helpers
avoid re-fetching the same sequence metadata when sampling many fixed-width
windows from one record.

DNA5 encoding is deliberately conservative: A/a, C/c, G/g, and T/t map to
0, 1, 2, and 3; every other byte, including U/u, N/n, IUPAC symbols, gaps, and
non-letter bytes, maps to 4. Reverse complement maps 0<->3 and 1<->2 while
leaving 4 unchanged. Packed DNA uses the same case-folding but represents every
non-ACGT byte with a set ambiguity bit rather than silently coercing it. Base
and ambiguity bits are MSB-first, unused row-tail bits are zero, and invalid
rows are distinguished by the validity buffer.

## Run binding smoke tests

```bash
cargo build -p sfasta-python
python3 -m unittest python/tests/test_sfasta_bindings.py
```

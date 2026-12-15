# SFASTA in Python

The `sfasta` module opens an archive and retrieves sequences, FASTQ records,
lengths and subsequences. The examples below use `reads.sfasta` from the
two-read CLI quickstart and can be run in order. [Create the example archive](https://jguhlin.github.io/sfasta/book/cli.html#convert-and-look-up-two-reads)

## Install from the checkout

Use Python 3.8 or later. From the repository root, run the following in a
virtual environment with the Rust build prerequisites installed. The package
build uses Maturin. [Build requirements](https://github.com/jguhlin/sfasta#installation)

```sh
python -m pip install -e ./python
```

If you already use Maturin for development, `maturin develop --locked` from
the `python/` directory installs the extension into the active environment.

## Look up a record or a slice

```python
import sfasta

f = sfasta.Sfasta("reads.sfasta")
assert len(f) == 2
assert f.list_ids() == ["alpha", "beta"]
assert f.get_sequence_record("alpha") == (b"alpha", b"note", b"ACGT", b"!I!I")
assert f.get_sequence_record_by_index(1) == (b"beta", None, b"NNuacg", b"123456")
assert f.get_sequence("beta") == b"NNuacg"
assert f.get_sequence_slice("beta", 1, 5) == b"Nuac"
assert f.get_sequence_window_by_index(1, 1, 5) == b"Nuac"
```

IDs are case-sensitive. Ordinals and coordinates start at zero. Each
slice includes the start and excludes the end, even across compressed
frames. A full record contains the ID, header suffix, sequence and
quality scores as bytes. An absent suffix or FASTA quality lane gives
`None` in that field. Quality scores are the original FASTQ characters.

## Batch requests and missing data

Regular batches preserve the request order and repetitions. A missing ID
or ordinal returns `None` in its slot. Slices on an existing record clip at
the end and can return `b""`. The grouped k-mer API requires a complete k-mer
at each requested start.

```python
assert f.get_sequences(["beta", "absent", "alpha", "beta"]) == [
    b"NNuacg", None, b"ACGT", b"NNuacg",
]
windows = [(1, 1, 5), (0, 2, 8), (1, 6, 6), (9, 0, 4)]
assert f.get_sequence_slices_by_index(windows) == [b"Nuac", b"GT", b"", None]
assert f.get_kmers_by_index(1, [0, 1, 4], 3) == [b"NNu", b"Nua", None]
```

Use `get_sequence_slices` for a batch of `(id, start, end)` triples or
`get_sequence_records_by_index` to fetch several complete records. ID and
ordinal slice batches also have `_parallel` variants with a `threads`
argument. `get_kmers_by_index_parallel` takes groups of
`(ordinal, starts, k)`.

## Fixed-width rows for model input

A fixed-width request is an `(ordinal, start)` pair plus a common width for
the batch. The result contains a row-major byte buffer and one validity byte
per row. A complete window gets validity 1. A missing record or a window
extending past the end gets validity 0 and an entire row of padding, even
when part of the slice would have fit. The default padding byte is `N`.

```python
requests = [(1, 1), (0, 2), (9, 0)]
rows, valid = f.get_fixed_sequence_windows_by_index(requests, 4)
assert [rows[i:i + 4] for i in range(0, len(rows), 4)] == [b"Nuac", b"NNNN", b"NNNN"]
assert list(valid) == [1, 0, 0]
```

The physical-order variant groups nearby requests for reading. It returns
a third buffer of little-endian u64 values mapping each output row to its
original request index. Apply that mapping to **both the data and the validity
mask** when restoring input order. This example uses NumPy.

```python
import numpy as np

rows, mask, permutation = f.get_fixed_sequence_windows_by_index_physical(requests, 4)
physical = np.frombuffer(rows, dtype=np.uint8).reshape(-1, 4)
physical_valid = np.frombuffer(mask, dtype=np.uint8)
to_input = np.frombuffer(permutation, dtype="<u8")
in_order = np.empty_like(physical)
in_order_valid = np.empty_like(physical_valid)
in_order[to_input] = physical
in_order_valid[to_input] = physical_valid
assert in_order[0].tobytes() == b"Nuac"
assert in_order_valid.tolist() == [1, 0, 0]
```

Two encodings for models are available with the same row coordinates.
Both accept one optional `reverse_complement` flag per input row and
have physical-order variants.

| Method | Result |
| --- | --- |
| `get_dna5_sequence_windows_by_index` | One token per base and a validity buffer. A/C/G/T map to 0/1/2/3 in either case. All other bytes, including U, map to 4. Reverse complement swaps 0 with 3 and 1 with 2. |
| `get_packed_dna_sequence_windows_by_index` | Two-bit A/C/G/T codes, a separate ambiguity bitmap and a validity buffer. Each row uses `(width + 3) // 4` base bytes and `(width + 7) // 8` bitmap bytes. Both are MSB-first with zero tail padding. |

## Sample windows by length

Length queries work by ordinal, including on archives created with
`--sequence-only`. Sampling first produces coordinates. Pass them to a
slice method to fetch bases, or use `sample_sequence_windows_by_length_parallel`
to sample and fetch in one call.

```python
assert f.sequence_lens_by_index([1, 0, 9]) == [6, 4, None]
windows = f.sample_windows_by_length(3, 3, min_len=5, seed=7)
assert len(windows) == 3
assert all(i == 1 and 0 <= start < end <= 6 and end - start == 3
           for i, start, end in windows)
assert f.get_sequence_slices_by_index(windows) == [
    b"NNuacg"[start:end] for _, start, end in windows
]
```

For repeated batches from an explicit pool, obtain `(ordinal, length)`
pairs with `eligible_index_lengths_by_min_len` and pass them to
`sample_sequence_windows_from_length_pool_parallel`. For IDs or lengths
alone, use `get_ids_by_index`, `sequence_len_by_index` or
`eligible_indices_by_min_len`. `sequence_count()` gives the same count
as `len(f)`.

## I/O backends and caches

| Python `io_backend` | Access pattern |
| --- | --- |
| `"buffered"` (default) | Ordinary buffered reads. |
| `"pread"` | Positional reads through a persistent file handle. |
| `"mmap"` | Read-only mapping with the operating system's usual read-ahead. |
| `"mmap_random"` | Read-only mapping with random-access advice on Unix to limit read-ahead for sparse windows. |

For repeated parallel queries on record-group archives, open the file once.
The positional and mapped backends reuse the open file and parsed group
directory across batches. Rust releases the Python GIL during lookup and
decoding.

```python
reader = sfasta.Sfasta("reads.sfasta", io_backend="pread")
assert reader.get_sequences_parallel(["beta", "alpha"], threads=2) == [b"NNuacg", b"ACGT"]
```

Mapped readers require the file contents to stay immutable. Truncating a
mapped file can terminate the process. Atomic replacement of the path leaves
an existing reader on the original file. If mapping or the requested
advice is unavailable, the reader falls back to positional reads. On
non-Unix systems, `mmap_random` uses normal mapping behavior.

`set_decoded_lane_cache_max_bytes` sets the per-lane decode budget.
`set_ordinal_length_cache_max_bytes` controls pages from the optional
embedded length index. The corresponding getters, `decoded_lane_cache_max_bytes`
and `ordinal_length_cache_max_bytes`, return `None` when the cache is
unavailable.

## Run binding smoke tests

From the repository root, build the extension and CLI and run the binding
tests against the workspace binaries.

```sh
cargo build --locked -p sfasta-python -p sfasta
python -m unittest python/tests/test_sfasta_bindings.py
```

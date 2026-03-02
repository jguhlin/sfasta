# File Format

SFASTA is a compact WORM-oriented container for FASTA/Q data and random lookup
metadata.

## File Header

At byte zero, files start with:

1. `b"sfasta"` (`[u8; 6]`)
2. `u64` format version (`1`)
3. `u8` compression profile kind
4. `DirectoryOnDisk` (10 × `u64` offsets)
5. `Parameters` (`block_size`)
6. `Metadata`

Directory offset value `0` means the component is absent.

## Directory

Located in `libsfasta/src/datatypes/simple/directory.rs`.

| Field | Meaning |
| --- | --- |
| `index_loc` | ID index root structure (`IdIndex` / B+ tree) |
| `ids_loc` | ID string store header |
| `seqlocs_loc` | Sequence-location store header |
| `scores_loc` | Optional score stream header |
| `masking_loc` | Optional masking stream header |
| `headers_loc` | Header string store header |
| `sequences_loc` | Sequence byte stream header |
| `flags_loc` | Reserved / optional |
| `modifications_loc` | Reserved / optional |
| `signals_loc` | Reserved / optional |

## Stream Stores

Sequences, IDs, headers, and masking all use `BytesBlockStore`:

- stream header with compression config + block size + index offset
- fixed blocks encoded as:
  - `u32` compressed size
  - compressed bytes
- location lookup index as `PagedArray<OffsetOnly>`

Compression is codec-driven and can vary by profile.

## ID Index

The ID index is stored as an on-disk B+ tree.

- ordered ID insertion and immutable bottom-up build
- optional front-coded string leaf pages for compact storage
- page payloads may be compressed as a single stream policy
- random lookup is I/O-free at logic level via state machine (`SearchCursor`)

`IdIndex` is located by `index_loc` and parsed through `formats/sfasta.rs`.

## SeqLocs

`SeqLocsStore` stores the per-sequence `SeqLoc` payload and an index.

- payload length + optional compression metadata
- concatenated encoded `SeqLoc` bytes
- boundary index `PagedArray<OffsetOnly>` for O(1) ordinal lookup

Each lookup maps sequence ordinal -> boundary pair -> payload slice -> `SeqLoc`.

## References

- `FORMAT.md` (full crate format reference)
- `libsfasta/src/index/paged_array.rs`
- `libsfasta/src/index/build.rs`
- `libsfasta/src/index/search.rs`
- `libsfasta/src/datatypes/stores/bytes_block_store.rs`
- `libsfasta/src/datatypes/seq_loc.rs`

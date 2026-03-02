# SFASTA File Format Definition
Version 1

Note: format compatibility is intentionally scoped to the active development line.
Backwards compatibility for historical versions is not guaranteed; when behavior
changes, users should convert legacy files before moving to newer builds.

## Overview
SFASTA is WORM-oriented and optimized for random sequence lookups.

This file format is intentionally compact and explicit: fixed little-endian
primitive fields, small fixed-size headers, and index structures designed for
small random reads.

## On-Disk Layout
At file start, the format is fixed:

1. `magic` (`[u8; 6]`) = `b"sfasta"`
2. `version` (`u64`) = `1`
3. `compression_profile` (`u8`) = `CompressionProfileKind`
4. `directory` (`DirectoryOnDisk`, 10 × `u64`)
5. `parameters` (`Parameters`)
6. `metadata` (`Metadata`)

The next bytes are stream-specific sections in this order:

- sequence store
- id store
- header store
- masking store
- optional scores store
- optional flags / signal / modification stores
- seqlocs store
- id index

All directory fields are offsets into the file. A value of `0` means
`None` / not present.

## Directory Layout
Defined in `libsfasta/src/datatypes/simple/directory.rs`.

| Field | Offset Meaning |
|---|---|
| `index_loc` | Location of B+ tree index bytes |
| `ids_loc` | Location of ID `StringBlockStore` header |
| `seqlocs_loc` | Location of `SeqLocsStore` header |
| `scores_loc` | Location of scores stream header (optional) |
| `masking_loc` | Location of masking stream header (optional) |
| `headers_loc` | Location of header string stream header |
| `sequences_loc` | Location of sequence block store header |
| `flags_loc` | Reserved / optional |
| `modifications_loc` | Reserved / optional |
| `signals_loc` | Reserved / optional |

## Parameters & Metadata
`Parameters` is currently a single `u32` block-size field (bytes).

`Metadata` is versioned (`u8` internal marker) and stores optional UTF-8 fields and
`date_created` as `u64` epoch seconds.

## Stream Stores (Sequences / IDs / Headers / Masking / Scores)
Each stream uses a `BytesBlockStore` with:

- a stream header
  - compression config (`type`, `level`, transform, optional dictionary)
  - `block_locations_pos` (`u64`) and block size (`u32`)
- compressed stream blocks written at runtime
- a block-location index written as a `PagedArray<OffsetOnly>`

Each stream block is stored as:

- compressed length (`u32`, little-endian)
- compressed bytes

## ID Index
`directory.index_loc` points at a serialized on-disk B+ tree built by
`BPlusTreeBuilder`.

Current behavior:

- immutable, append-only build path
- ordered insertion (`append_sorted`)
- configurable front-coded leaf pages for IDs (`front_coded_leaf`)
- default key type: UTF-8 bytes (`Vec<u8>`)
- default value type: `u32` sequence ordinal to seqloc

Lookup can run via sync or async state-machine path in
`libsfasta/src/index/search.rs`.

## SeqLocs Store
`directory.seqlocs_loc` points to `SeqLocsStore` layout:

1. payload length (`u64`)
2. optional compression marker + payload bytes
3. `PagedArray<OffsetOnly>` index of payload boundaries (key 0..N-1)

`SeqLocsStore` stores location vectors for each sequence.
Each `SeqLoc` is encoded as `u32` block references + spans, and looked up by
ordinal via the index.

## References
- `libsfasta/src/formats/sfasta.rs` (file header + open/write path)
- `libsfasta/src/datatypes/simple/` (directory / parameters / metadata)
- `libsfasta/src/datatypes/seq_loc.rs` (seqloc payload + index)
- `libsfasta/src/datatypes/stores/bytes_block_store.rs` (stream headers + block layout)
- `libsfasta/src/index/` (PagedArray, B+ tree, async/sync search state machine)

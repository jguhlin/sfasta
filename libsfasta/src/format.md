# SFASTA File Format

The canonical format reference for this crate is `FORMAT.md`.
This file captures the same structure with crate-path-level pointers.

## Layout
At file start:

1. `b"sfasta"` (6 bytes)
2. `u64` format version (`1` for v1/current code)
3. `u8` compression-profile kind
4. `DirectoryOnDisk` (10 × `u64`)
5. `Parameters` (`block_size`)
6. `Metadata`

After the header, sections are laid out by directory offsets:

- `index_loc`: ID B+ tree index (`IdIndex`)
- `seqlocs_loc`: `SeqLocsStore` (location index + payload)
- `sequences_loc`: `BytesBlockStore` (sequence payload blocks)
- `ids_loc`: `StringBlockStore` for sequence IDs
- `headers_loc`: `StringBlockStore` for FASTA headers
- `masking_loc`: `Masking` stream blocks
- optional `scores_loc`, `flags_loc`, `signals_loc`, `modifications_loc` (often `0`)

All stream stores use shared patterns:

- stream header: compression config + `block_locations_pos` + block size
- compressed stream blocks
- `PagedArray` of fixed-width block offsets for stream lookup

## ID Index

`IdIndex` is serialized as an on-disk B+ tree (`libsfasta/src/index/build.rs`) and
loaded through `formats/sfasta.rs`. IDs are stored in key order and support front-
coded string leaves for dense FASTA IDs.

## SeqLocs

`SeqLocsStore` stores per-sequence location vectors in one payload section plus a
`PagedArray<OffsetOnly>` index for O(1) ordinal-to-boundary lookup.

## Async and Sync Lookup

Search is implemented via the I/O-free state machine in
`libsfasta/src/index/search.rs`:

- sync readers call `SearchCursor` + manual page loading
- async readers call `search_with_loader` for runtime-agnostic async traversal

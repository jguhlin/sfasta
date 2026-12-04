# SFASTA File Format Definition
The current writer produces container version 1 with record-group version 6.
The record-group reader supports versions 4, 5, and 6.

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
7. The versioned compression profile table, with zero entries in current output

Directory entries are absolute file offsets. A value of `0` denotes an absent
section. In current files, only `directory.sequences_loc` is set. It points to
an `SFRG` header near the end of the file, after the group payloads and indexes.

## Record groups

The record-group header starts with magic `SFRG`, a `u32` version, the `u64`
record count, the `u32` group count, and a `u8` flags field indicating whether
quality scores are present. Five codec configurations follow in ID, header,
sequence, quality, and record-metadata order. These configurations carry the
codec identifiers, transforms and dictionaries used to decode the respective
lanes. A writer selects a profile. A reader dispatches each lane using the
stored configuration and requires support for its codec and transform.
Prefix and representative previous-two rANS training write the same model
and chunk format.

The header ends with absolute `u64` offsets to the group table and the optional
`SFHI` ID hash index. Versions 5 and 6 add the optional `SFLI` ordinal-length
index footer offset. Version 6 also stores the `SFRS` size-accounting footer
offset. An unused optional offset is zero.

Groups cover contiguous record ordinals and store lane data separately. The
52-byte group table rows identify the ordinal range and payload location and
carry the sequence metadata location, frame count, and fixed sequence length
when applicable. The configured sequence layout controls independent frame
boundaries. The `SFHI` index uses hash fingerprints to find candidate ordinals,
then verifies the candidate IDs for exact lookup. Version 4 uses eight-byte
hash entries. Versions 5 and 6 use six-byte entries. The optional `SFLI` stores
lengths in pages without loading sequence payloads. The v6 writer adds a
192-byte, XXH3-checksummed `SFRS` footer for fast section size accounting.

## Legacy stream layout

Earlier experimental files used separate stores for each stream. The legacy
reader can parse the header of the bundled `test_sequence_conversion.sfasta`
fixture. Full FASTA export of that fixture currently fails with `Unable to
decode seqloc page`. Keep the writer version or original FASTA/FASTQ when
preserving an archive from the legacy stream layout.

The legacy layout uses separate directory offsets for these sections:

- sequence store
- id store
- header store
- masking store
- optional scores store
- optional flags / signal / modification stores
- seqlocs store
- id index

### Legacy directory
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

### Parameters & metadata
`Parameters` is currently a single `u32` block-size field (bytes).

`Metadata` is versioned (`u8` internal marker) and stores optional UTF-8 fields and
`date_created` as `u64` epoch seconds.

### Stream Stores (Sequences / IDs / Headers / Masking / Scores)
Each stream uses a `BytesBlockStore` with:

- a stream header
  - compression config (`type`, `level`, transform, optional dictionary)
  - `block_locations_pos` (`u64`) and block size (`u32`)
- compressed stream blocks written at runtime
- a block-location index written as a `PagedArray<OffsetOnly>`

Each stream block is stored as:

- compressed length (`u32`, little-endian)
- compressed bytes

### ID Index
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

### SeqLocs Store
`directory.seqlocs_loc` points to `SeqLocsStore` layout:

1. payload length (`u64`)
2. optional compression marker + payload bytes
3. `PagedArray<OffsetOnly>` index of payload boundaries (key 0..N-1)

`SeqLocsStore` stores location vectors for each sequence.
Each `SeqLoc` is encoded as `u32` block references + spans, and looked up by
ordinal via the index.

## References
- `libsfasta/src/record_group.rs` and `libsfasta/src/record_group/` (record-group layout and indexes)
- `libsfasta/src/formats/sfasta.rs` (file header + open/write path)
- `libsfasta/src/datatypes/simple/` (directory / parameters / metadata)
- `libsfasta/src/datatypes/seq_loc.rs` (seqloc payload + index)
- `libsfasta/src/datatypes/stores/bytes_block_store.rs` (stream headers + block layout)
- `libsfasta/src/index/` (PagedArray, B+ tree, async/sync search state machine)

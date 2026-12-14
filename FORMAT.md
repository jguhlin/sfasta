# SFASTA File Format Definition
The 0.4.0-rc.1 writer establishes the public format baseline with container version 1 and record-group version 6.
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
ID hash index. Versions 5 and 6 add the optional `SFLI` ordinal-length
index footer offset. Version 6 also stores the `SFRS` size-accounting footer
offset. An unused optional offset is zero.

Groups cover contiguous record ordinals and store lane data separately. The
52-byte group table rows identify the ordinal range and payload location and
carry the sequence metadata location, frame count, and fixed sequence length
when applicable. The configured sequence layout controls independent frame
boundaries. The ID index uses hash fingerprints to find candidate ordinals,
then verifies the candidate IDs for exact lookup. Version 4 uses eight-byte
hash entries and version 5 uses six. In version 6 the index identifier selects
a three-, four-, five- or six-byte entry. [Record-group ID hash index](#record-group-id-hash-index)

The optional `SFLI` stores lengths in pages without loading sequence payloads.
The v6 writer adds a 192-byte, XXH3-checksummed `SFRS` footer for fast section
size accounting.

## Legacy stream layout

Earlier experimental files used separate stores for each stream. The reader
exports all ten records in the bundled `test_sequence_conversion.sfasta`
fixture. The headers, record order and 504,560 sequence bases match the
reference FASTA. Keep the writer version or original FASTA/FASTQ when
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

## Two-bit DNA with edit runs

The sequence compression config identifies `pack2_bit_runs` with transform code
`6`. The writer can select it for DNA with long stretches of lowercase bases
or repeated ambiguity symbols. Each sequence chunk can be decoded independently.
Readers that recognize codes 0–5 reject archives using code 6.

After decompressing the outer codec, read two little-endian `u32` fields,
the decoded length in bytes and the run count. If the count is `0xffffffff`,
the rest of the frame contains exactly `decoded_length` bytes of verbatim
sequence. For any other count, the payload has two parts.

1. `ceil(decoded_length / 4)` bytes of packed DNA. Each byte contains four
   bases, most significant pair first, with A=0, C=1, G=2 and T=3. The
   writer pads the last byte with zero bits.
2. The declared number of nonoverlapping runs, in sequence order. Each run
   starts with two unsigned LEB128 values, a gap and a tag. The gap counts
   bases from the previous run's exclusive end. The first gap starts at
   position zero. The run length is `1 + (tag >> 1)`. An even tag lowercases the packed
   bases in the interval. An odd tag is followed by one literal byte that
   fills the interval.

Runs must fit within the decoded sequence. The run list ends exactly at
the frame boundary. A slice decoder can expand just the requested
packed bases and apply intersecting runs while validating the whole run list.
The writer uses a verbatim frame when encoding runs would cost as much as
the input sequence. Both representations fit within `decoded_length + 8`
bytes before outer compression.

## Record-group ID hash index

The record-group footer points to a bucketed ID index. Its header contains a
four-byte identifier, a little-endian `u32` bucket count and a little-endian
`u64` entry count. Each eight-byte directory row holds the first entry
number and the entry count for that bucket, both `u32`. The entry area follows
the directory. A reader can compute the byte range for a single bucket from
its directory row and the row width below.

| Index identifier | Fingerprint | Ordinal field |
|---|---:|---|
| `SFHI`, record-group version 4 | 32 bits | Absolute `u32` |
| `SFHI`, record-group versions 5 and 6 | 16 bits | Absolute `u32` |
| `SFH1`, `SFH2`, `SFH3`, record-group version 6 | 16 bits | Unsigned gap of 1, 2 or 3 bytes respectively |

Each row stores the fingerprint first, then the ordinal field, both
little-endian. The first gap in a bucket is its first absolute ordinal.
Subsequent gaps must be positive and are added to the preceding ordinal.
All reconstructed ordinals must be within the file's record count. Lookup
verifies candidate fingerprints against the stored ID bytes.

The writer chooses one width for the whole entry area from the largest gap,
including the first ordinal in every bucket. It writes `SFHI` for a single
bucket or when the gaps require four bytes. Readers predating the new index
identifiers reject archives that use them.

## Stream-store ID index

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

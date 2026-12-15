# SFASTA file format

SFASTA `0.4.0-rc.1` writes container version **1** with record-group
version **6**. To locate a record, read the directory at the front of the
file, follow its pointer to the record-group section header, then use the
group and frame tables to find the compressed bytes. The RC also reads record-group versions 4 and 5.

All fixed-width SFASTA fields are little-endian. Structures have no implicit
padding. File offsets are absolute byte positions unless a field explicitly
uses lane coordinates or entry numbers. Record ordinals start at zero.
A **lane** concatenates one kind of data, such as sequences or qualities,
for the records in one group. A **frame** is independently decodable given
its lane configuration and any shared dictionary.

## Container header

| Byte offset | Type | Field |
| ---: | --- | --- |
| 0 | 6 bytes | ASCII `sfasta` |
| 6 | u64 | Container version, 1 |
| 14 | u8 | Compression profile kind |
| 15 | 10 × u64 | Directory, in the order given below |
| 95 | u32 | Profile block size in KiB, e.g. 512. Actual group and frame sizes are recorded separately. |
| 99 | variable | File metadata |
| After metadata | u16 followed by that many profile entries | The RC writer emits a count of zero. Lane configurations are in `SFRG`. |

The directory fields, in order, are `index_loc`, `ids_loc`, `seqlocs_loc`,
`scores_loc`, `masking_loc`, `headers_loc`, `sequences_loc`, `flags_loc`,
`modifications_loc` and `signals_loc`. A reader treats both zero and
`0xffffffffffffffff` as absent **in this directory**. The RC converter
writes the all-ones value for the first two slots. When `seqlocs_loc` is
absent and `sequences_loc` is present, read the u64 at byte **63** and
seek there for `SFRG`. The ID index of a record-group archive is reached
through `SFRG`.

Profile kinds 0 through 9 are, in order, default, default DNA, fast,
fastest, small, smallest, archive, archive XZ, archive DNA and archive
DNA rANS. Custom is 255. Values 10 through 254 are unassigned. The
profile names describe writer presets. Read the stored codec and
transform for each lane, even for a known preset.

Metadata begins with a u8 format marker of 1. Fields appear in the following order.

1. Four optional strings, `created_by`, `citation_doi`, `citation_url`, `citation_authors`.
2. `date_created`, a u64 count of seconds since the Unix epoch.
3. Five optional strings, `title`, `description`, `notes`, `download_url`, `homepage_url`.
4. Optional dataset `version`, a u8 presence marker followed by a u64 when present.

Each optional string starts with a u8 presence marker. Zero ends the
field. One is followed by a u32 byte length and that many UTF-8 bytes.
The same presence values apply to the dataset version. With all options
absent and the profile table empty, the next byte is at offset 120.

## Record groups

The v6 writer emits the following sections in physical order.

```text
container header
SFGP group payloads in ordinal order
optional length pages, page directory and SFLI footer
group table
optional ID hash index
SFRS size-accounting footer
SFRG section header                 ← sequences_loc
```

### Section header and group table

At `sequences_loc`, read `SFRG` (4 ASCII bytes), the record-group version
(u32), total record count (u64), group count (u32) and a u8 quality flag
(0 for FASTA, 1 for records with qualities). Next come **five** variable-size
codec configurations in ID, header suffix, sequence, quality and metadata
order. In v6, four u64 offsets locate the group table, ID hash index,
ordinal-length footer and size-accounting footer, in that order. In a v6
archive the group table and accounting footer are required. A zero ID
index or ordinal-length offset means that index is absent. Version 4 ends
after the ID index offset. Version 5 adds the ordinal-length offset.

The group table has one 52-byte row per group, with no count prefix. Groups
cover consecutive ordinals from zero and their record counts sum to the
section record count. Every group payload must fit in the file. The row
for an ordinal satisfies `first_ordinal <= ordinal < first_ordinal + record_count`.

| Row offset | Type | Field |
| ---: | --- | --- |
| 0 | u32 | First ordinal |
| 4 | u32 | Number of records in the group |
| 8 | u64 | File offset of the group's `SFGP` |
| 16 | u64 | Group payload length, including its header and tables |
| 24 | u32 | Decoded sequence lane length |
| 28 | u32 | Decoded sequence-length metadata size in bytes |
| 32 | u64 | File offset of the compressed sequence-length metadata, immediately after its length prefix |
| 40 | u32 | Compressed size of that metadata |
| 44 | u32 | Number of sequence chunks |
| 48 | u32 | Common sequence length in the group, or `0xffffffff` for variable lengths |

### Group payload and frame boundaries

Each group has a 64-byte header. At offset 0 read `SFGP`, then the record
count (u32). At offset 8 read six u64 decoded byte lengths for IDs, header
suffixes, sequences, qualities, record metadata and sequence-length metadata,
in that order. At offsets 56 and 60 read the sequence and quality chunk
counts (u32 each).

The next components appear in this order.

| Component | Wire representation |
| --- | --- |
| IDs, header suffixes, record metadata, sequence-length metadata | Four frames, each prefixed with its **compressed** length (u64). A fixed-length group has an empty sequence-length frame with a zero prefix. Both metadata frames use the fifth codec configuration. |
| Sequence chunk table | One `(decoded_bytes: u32, compressed_bytes: u32)` pair per sequence chunk |
| Sequence frames | The compressed bytes of all sequence chunks, in table order |
| Quality chunk table | The same pair per quality chunk, starting **after the sequence frames** |
| Quality frames | The compressed bytes of all quality chunks, in table order |

A chunk's start in the decoded lane is the sum of preceding decoded sizes.
Its file offset is the first frame's offset plus the sum of preceding
compressed sizes. Sequence and quality chunk boundaries can differ. A
single sequence may span chunks, and a chunk may span records. FASTA
groups have zero quality bytes and zero quality chunks. In FASTQ, each
record has one quality byte per sequence byte.

The decoded IDs and header suffixes are concatenated bytes without separators.
On conversion, the first ASCII space in a FASTA or FASTQ label separates the
ID from its suffix. The separator itself is omitted. Record metadata supplies
four unsigned LEB128 u32 lengths per record in the order ID, suffix, sequence,
quality. Each lane start is the sum of its own preceding record lengths. Variable-length groups also store
one unsigned LEB128 u32 sequence length per record in the sequence-length
frame. In a fixed-length group, local record `i` starts at `i × fixed_sequence_len`.

### Reading a subsequence

For a zero-based, half-open window `[start, end)`, first locate the group
by ordinal. Use its common length or its sequence-length frame to find
the record's start in the decoded sequence lane. Clamp the window to the
record length, add the record start, and read the intersecting sequence
frames in order. Copy the overlap from each. The sequence chunk table
starts immediately after the sequence-length metadata. Add its compressed
size (at byte 40 of the group row) to its file offset (at byte 32). The
first frame starts another `8 × sequence_chunk_count` bytes later. Ordinal
windows need only the group row, sequence metadata, chunk table and
intersecting sequence frames.

For example, save these two records as `example.fa`.

```text
>alpha note
ACGT
>beta
NNuacg
```

Run `sfa convert --raw-sequences example.fa -o example.sfasta`. With the
default profile the two records share one variable-length group. The decoded
ID lane is `alphabeta`, the header lane is `note`, and the sequence lane is
`ACGTNNuacg`. The record metadata in hex is `05 04 04 00 04 00 06 00`.
The sequence-length frame decodes to `04 06`. Ordinal 1 starts at lane
offset 4, so its window `[1, 5)` selects lane bytes `[5, 9)`, or `Nuac`.

## Record-group ID hash index

At the ID index offset, read a four-byte identifier, bucket count (u32)
and entry count (u64). Each eight-byte directory row gives the first
entry number (u32) and entry count (u32) for one bucket. The entries start
at `index_offset + 16 + 8 × bucket_count`. Multiply the first entry number
by the row width below and add the entry area's starting offset to locate
the bucket's first fingerprint.

| Identifier | Version | Row width | Fingerprint | Ordinal field |
| --- | --- | ---: | --- | --- |
| `SFHI` | 4 | 8 | High 32 hash bits | Absolute u32 |
| `SFHI` | 5, 6 | 6 | High 16 hash bits | Absolute u32 |
| `SFH1`, `SFH2`, `SFH3` | 6 | 3, 4, 5 respectively | High 16 hash bits | Unsigned little-endian ordinal gap in 1, 2 or 3 bytes |

IDs are case-sensitive. Compute unseeded XXH3-64 on the original ID bytes
and select `hash % bucket_count`. The bucket count is a power of two.
Each entry stores the fingerprint first, then the ordinal field. In compact
buckets, initialize the previous ordinal to zero. The first gap gives the
absolute ordinal and can be zero. Subsequent gaps are positive. Every
reconstructed ordinal must be less than the record count. Verify matching
fingerprints by reading the candidate's group. The per-record ID lengths
locate its full ID in the decoded ID lane. Return a record only when those
bytes equal the query. For duplicate IDs, return the first match in input order.

The writer selects one entry width for the entire index from the largest
gap in any bucket, including each bucket's first ordinal. A single-bucket
index or a gap requiring four bytes uses `SFHI`. With `--noindex`, the
converter writes a zero ID-index offset and retains IDs and header suffixes
in their group lanes. With `--sequence-only`, their per-record lengths are
also zero. Both layouts support ordinal lookups, sequence windows and FASTQ
qualities.

## Codec configurations and sequence transforms

Each configuration starts with a codec (u8), level (i8), transform (u8)
and dictionary length (u32), followed by that many dictionary or model
bytes. The writer applies the transform before compression. On read, decompress the
frame, undo the transform, and check the decoded length against the lane
or chunk metadata. A transformed frame's intermediate length may differ
from the final sequence length.

| Codec code | Stored representation |
| ---: | --- |
| 0 | Uncompressed transformed bytes |
| 1 | Zstandard **magicless** frame, with content size, dictionary ID and frame checksum omitted. Use the dictionary from the lane configuration when present. |
| 2 | LZ4 block with prepended four-byte decoded block size |
| 3 | Framed Snappy stream |
| 4, 5, 6, 7 | Gzip, XZ, Brotli, bzip2 respectively |
| 8 | RLE packets. The low seven control bits give length minus one. A set high bit repeats the next byte, otherwise the next bytes are literals. |
| 9 | DeltaU32. The first little-endian u32 input value is stored as an unsigned varint, followed by ZigZag varints of signed differences. |
| 10 | OpenZL frame |
| 11 | HTSCodecs first-order rANS 4x16. The flags byte permits ORDER (0x01) and CAT (0x20). A base-128 size follows, most significant group first. For CAT the remaining bytes are the literal payload. |
| 253 | Previous-two rANS for the quality lane. See below. |

Sequence transform 0 passes bytes through. Transforms 1–5 start with the
decoded byte count (u32). Packed groups put the first base in the most
significant bits and zero-pad the last byte.

| Code | Transform | Bytes after the decoded count |
| ---: | --- | --- |
| 1 | `pack2_bit` | Two bits per uppercase A/C/G/T, codes 0/1/2/3 |
| 2 | `pack3_bit` | Three bits per uppercase A/C/G/T/N/U, codes 0–5 |
| 3 | `pack2_bit_masked` | Packed DNA, then a u32 escape count and escape entries |
| 4 | `pack2_bit_npos` | Packed DNA, then a u32 count and delta-coded positions to replace with N |
| 5 | `pack2_bit_masked_rna` | As code 3, with U as the fourth packed base |

For codes 3 and 5 an escape is an unsigned LEB128 position delta followed
by the original byte. For code 4 it is just the delta. Positions start at
zero for the first delta and are relative to the previous escaped position
thereafter. The masked encodings preserve case, ambiguity and mixed T/U.

### Two-bit DNA with edit runs

Transform 6 (`pack2_bit_runs`) starts with decoded length and run count,
both u32. A run count of `0xffffffff` selects a verbatim payload of exactly
`decoded_length` bytes. Otherwise read `ceil(decoded_length / 4)` packed DNA
bytes as in transform 1, followed by the declared number of runs in order.
Each run starts with two unsigned LEB128 numbers, a gap and a tag. The gap
counts bases from the previous run's exclusive end, initially zero. Run
length is `1 + (tag >> 1)`. An even tag lowercases the packed bases in the
interval. An odd tag is followed by one literal byte that fills the interval.
Runs must fit the decoded sequence and consume the frame exactly. A reader
can expand only the requested bases and apply the overlapping runs. The
writer switches to verbatim storage when the packed bases and runs would
take at least as much space as the original bytes. Both representations
fit within `decoded_length + 8` bytes before outer compression.

### FASTQ previous-two rANS

Codec 253 uses level 1, transform 0 and a shared model in the dictionary
field. The model starts with version byte 1 followed by a magicless Zstd
frame. The decompressed model holds an alphabet (u8 size, then 1–64 sorted
quality bytes), a global frequency table and zero or more context tables.
Each frequency table has one u16 per alphabet symbol plus an escape symbol,
with positive frequencies summing to 4,096. Each context table is preceded by a u16
key, `older × (alphabet_size + 2) + previous`. Missing contexts use the
global table.

Each quality frame starts with a mode byte. Mode 0 is followed by raw
quality bytes. In mode 1, read unsigned LEB128 pairs of run count and
fragment length until they describe the chunk's decoded length. Then read
the unsigned LEB128 literal count, the literal bytes, a u32 initial rANS
state and the renormalization bytes. Each fragment starts with both context
symbols set to `alphabet_size + 1`. The initial state is in the half-open interval
`[2²³, 2³¹)`.

For state `x`, find the symbol whose cumulative frequency interval contains
`r = x & 4095`. With interval start `low` and width `freq`, set
`x = freq × (x >> 12) + r − low`. While `x < 2²³`, shift it left eight bits
and append the next renormalization byte. Emit the alphabet byte, or consume
one literal for the escape symbol (index `alphabet_size`). Advance the
context by one symbol, keeping the escape index for an escaped byte. At the
end of the chunk, the state must equal 2²³ and both byte streams must be
exhausted. A literal represents a byte outside the model alphabet.
Prefix and representative training use the same representation.

## Ordinal-length index

The optional `SFLI` indexes record lengths without reading sequence frames.
The RC writer emits it for more than 65,536 records when at least one group
has variable lengths. Readers should follow the offset in `SFRG`. Each
page covers up to 1,024 consecutive ordinals. For ordinal `i`, read directory
row `i // 1024`. Its slot in the page is `i % 1024`.

The 64-byte footer contains the following fields in wire order.

```text
"SFLI"       version:u16=1      row_bytes:u16=36   flags:u32=0
page_records:u32=1024           record_count:u64   page_count:u32   reserved:u32=0
payload_offset:u64              payload_bytes:u64
directory_offset:u64            directory_xxh3:u64
```

The directory checksum is XXH3-64 over the concatenated 36-byte rows.
A row holds `payload_offset:u64, payload_bytes:u32, record_count:u32,
min_len:u32, max_len:u32, payload_xxh3:u64, encoding:u8, bit_width:u8,
reserved:u16=0`. Encoding 0 repeats a fixed length (`min_len == max_len`)
and has zero payload, checksum and bit width. Encoding 1 stores each
`length − min_len` in `bit_length(max_len − min_len)` bits, least significant
bits first, with zero high padding bits. Verify the XXH3-64 of the packed
payload before decoding it.

## Size accounting

The 192-byte v6 footer begins with `SFRS`, version (u16, 1) and flags
(u16, 0). It contains the following 22 u64 values and ends with the
XXH3-64 of the preceding 184 bytes.

| Slots (zero-based) | Values |
| --- | --- |
| 0–4 | Section header excluding dictionaries, dictionary bytes, group headers, IDs, header suffixes |
| 5–10 | Record metadata, sequence-length metadata, sequence chunk tables, sequence payloads, quality chunk tables, quality payloads |
| 11–16 | Length-index payload, directory and footer bytes, logical length bytes, fixed-page count, packed-page count |
| 17–21 | Group table, hash header, hash bucket directory, hash entries, accounting footer |

Logical length bytes and page counts are statistics. Exclude them when
summing stored bytes. The total covers the record-group section, beginning
with the first group or, for an empty archive, the group table. The container
header is accounted separately. `sfa stats` reads the footer when available.
`sfa stats --exact` independently scans the layout and verifies its counts.
Slots 3–6 include the eight-byte length prefix for each metadata frame.

## Legacy stream layout

Earlier archives use the container directory to locate separate sequence,
ID, header, score and masking stores. Their `seqlocs_loc` points to the
sequence-location store, and `index_loc` locates an optional ID B+ tree.
The RC reader exports all ten records in the bundled
`test_sequence_conversion.sfasta` fixture. The headers, record order and
504,560 bases match the reference FASTA. For other experimental revisions,
retain the original FASTA/FASTQ or the corresponding writer version.

### Stream-store ID index

The legacy tree is built in sorted ID order. Leaf keys are ID bytes and
values are u32 sequence ordinals. Leaves can use front-coded keys.
`SeqLocsStore` uses a payload length, optional compression metadata,
concatenated location vectors and a paged boundary index. Each vector
identifies the blocks and spans that make up a record. Legacy byte stores
write a u32 compressed length before each block and index block locations
using `PagedArray<OffsetOnly>`.

## Reference implementation

Paths are relative to the repository root.

| Wire data | Rust source |
| --- | --- |
| Container, profile and metadata | `libsfasta/src/formats/sfasta.rs`, `libsfasta/src/datatypes/compression_profile.rs` |
| Section layout, group rows and frame boundaries | `libsfasta/src/record_group/writer.rs`, `libsfasta/src/record_group/writer/encoder.rs`, `libsfasta/src/record_group/section_reader.rs` |
| Record lengths and lookup | `libsfasta/src/record_group.rs`, `libsfasta/src/record_group/hash_deltas.rs` |
| Length pages and accounting | `libsfasta/src/record_group/ordinal_lengths.rs`, `libsfasta/src/record_group/accounting_summary.rs` |
| Codecs and transforms | `libsfasta/src/index/compression.rs`, `libsfasta/src/index/compression/dna_runs.rs`, `libsfasta/src/record_group/order2.rs` |
| Legacy streams and indexes | `libsfasta/src/datatypes/stores/bytes_block_store.rs`, `libsfasta/src/datatypes/seq_loc.rs`, `libsfasta/src/index/` |

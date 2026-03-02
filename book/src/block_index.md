# PagedArray Index

`PagedArray<T: FixedWidthValue>` is the fixed-width index used for stream blocks and
seqloc boundaries.

It replaces unbounded vectors for hot-path offsets with compact, page-oriented
metadata and direct arithmetic index math.

## Why It Exists
For a dense key space (`0..N-1`), random access should be O(1).
`PagedArray` stores page metadata so the runtime can jump directly to the page and
slot.

## Serialized Shape

1. `magic` (`u32`, `0x5041_4745`)
2. `logical_items_per_page` (`u64`)
3. `len` (`u64`)
4. `page_count` (`u64`)
5. optional compression marker (`u8` + config)
6. `page_count` × page descriptors
7. concatenated compressed or raw page payloads

## Page Descriptor

Each entry stores:

- `page_index` (`u64`)
- `start_key` (`u64`)
- `item_count` (`u32`)
- `byte_offset` (`u64`)
- `byte_len` (`u32`)

`byte_offset`/`byte_len` point to the payload segment in the concatenated page
stream.

## Read/Write Path

- Writer fills values and flushes each full page.
- Page payloads are optionally compressed (e.g. ZSTD).
- Reader validates keys per page and returns `T` values directly from decoded page bytes.

## Typical Uses in SFASTA

- Block-location indexes for `BytesBlockStore` stores (sequence IDs, headers, raw
  sequence bytes, etc.)
- `SeqLocsStore` boundary index
- Any fixed-width on-disk mapping from contiguous integer key to payload offset

# Legacy stream block index

The legacy stream layout uses `PagedArray<OffsetOnly>` to index byte-store
blocks and sequence-location boundaries. Record-group archives use a
[group table and per-lane chunk tables](file_format.md#section-header-and-group-table).

## Serialized array

The header starts with the little-endian u32 value `0x50414745`. Three u64
values give the number of items per page, the total item count and the page
count. A u8 compression marker follows. Zero selects raw pages. One is
followed by a u8 codec and an i8 compression level.

Next come the 32-byte page descriptors. Each stores a page index (u64),
starting key (u64), item count (u32), byte offset (u64) and byte length
(u32). The concatenated page payloads follow the descriptors. Each byte
offset is relative to the start of this payload area.

For a dense key, divide by the number of items per page to select the
descriptor. Subtract the descriptor's starting key to get the slot in
the decoded fixed-width page.

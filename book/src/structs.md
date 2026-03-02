# Structs

## `DirectoryOnDisk` / `Directory`
Core container pointers at file start:

- stream offsets for sequences, IDs, headers, masking, scores
- seqloc and id-index locations
- optional reserved fields

## `Parameters`
Encoding-time settings written into file header, currently centered on block size.

## `Metadata`
Optional user-facing metadata fields (authoring, provenance, timestamp).

## `BPlusTree` artifacts
- `BPlusTreeMeta`  
  Layout and page-count metadata loaded before node pages.
- `IdIndex` / `PageMeta`  
  Runtime structures for traversing and decoding index pages.

## `SeqLoc` / `Loc` / `SeqLocsStore`
- `SeqLoc` describes where a sequence resides across one or more blocks.
- `Loc` stores `(block, start, len)` for a span.
- `SeqLocsStore` stores a dense vector of `SeqLoc` boundaries and payload.

## `CompressionConfig`
Per-stream codec policy (type + level + optional transform/dictionary settings).

# Datatypes

SFASTA stores each component as a dedicated data type with compact, binary
serialization.

## Stream Stores
- `BytesBlockStore`  
  Compressed chunked container for generic byte payloads.
- `StringBlockStore`  
  Specialization of `BytesBlockStore` used for UTF-8 strings (IDs and headers).
- `SeqLocsStore`  
  Sequence location map for each record (`SeqLoc`), indexed by ordinal.
- `Masking`  
  Stores masking instructions as compact bit-packed data.

## Index Types
- `IdIndex`  
  On-disk B+ tree over sequence IDs for exact-match lookup.
- `PagedArray`  
  Fixed-width, page-oriented index used for dense integer keys
  (block offsets and seqloc boundaries).

## Location Metadata
- `Directory`, `Parameters`, `Metadata` (in `datatypes/simple`)  
  Global file header metadata and directory offsets.

## Related Format Sections
- [Format Overview](./file_format.md)
- [Compressed Blocks](./datatypes/compressed_blocks.md)
- [Block Index / PagedArray](./block_index.md)

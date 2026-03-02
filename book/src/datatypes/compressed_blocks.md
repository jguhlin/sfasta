# Compressed Blocks

Compressed blocks are contiguous blocks of data compressed with the configured
codec and level.

These blocks are written as sequence data is processed and remain
independent for decompression.

Compressed blocks can be data of any type:
* Sequence
* Quality Scores
* Sequence Header / ID
* Sequence Masking

Each block is given a numeric ID (starting at 0), and a location (start and end) in the file.
The locations are stored in a [block index](../block_index.md) (`PagedArray`).

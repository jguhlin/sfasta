# Short Term
## Urgent
- Evaluate whether chunked SeqLocs write paths can reduce overhead for very large files.
- Need the dummy byte?

## Not as urgent
- SeqLoc fields are not being inserted in the correct order...
- Struct's should handle encoding / decoding, so if they require fixed int encoding it's always that way (rather than remembering it elsewhere)
* Output block should have an "is_raw" flag to avoid double bincoding
- Double bincoding is both a serious problem (esp. switching between variable and fixed int encoding) and necessary for compressed blocks
- Replace SeqLoc block loc decompression strategy with direct fixed-width storage or paged indirection where safe.

## Notes
- Rayon does not speed up bincoding seqlocs...


## SFA 
- sfa - Switch to needletail instead of custom made solution 
- Reenable mimalloc
- Optimize sfa builds (lto, num build threads, etc...) enable common compiler options
- look into cargo dist

# Long Term

* Pin compression workers to CPUs
* Use syncmers to group together similar sequences ( Only useful for very large blocks though )
* Use Pulp to speed up on certain platforms
* Custom errors

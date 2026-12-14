# Record data and metadata

A group stores IDs, header suffixes, sequences and FASTQ qualities in separate
byte lanes. Each record contributes its bytes to each lane in input order.
The converter splits a FASTA or FASTQ label at the first ASCII space. For
`>chr1 reference chromosome`, the ID is `chr1` and the suffix is
`reference chromosome`.

Record metadata stores four lengths per record, one for each lane. For an
ID lookup, the reader uses the ID lengths to extract and compare candidate
IDs. For a subsequence query by ordinal, it only needs sequence lengths.
When every sequence in a group has the same length, multiplying the local
record index by that length gives its start. Variable-length groups carry
a separate sequence-length frame.

The sequence and quality lanes have independent chunk tables. A compression
profile can choose different codecs and chunk sizes for them. Case and
ambiguity symbols are part of the sequence data and can be represented by a
lossless nucleotide transform. See [codec configurations and sequence transforms](file_format.md#codec-configurations-and-sequence-transforms).

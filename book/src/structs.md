# How readers locate records

The container directory identifies the record-group section. Its header
(`SFRG`) gives the record count, the lane codecs and the offsets of the
group table and indexes. Each row in the group table covers a consecutive
range of record ordinals.

| Request | What the reader needs |
| --- | --- |
| Exact ID | Hash the ID, read its bucket, then compare the full ID for matching fingerprints. The resulting ordinal identifies the group and record. |
| Subsequence by ordinal | Locate the group and the record's span in the sequence lane. The sequence chunk table identifies the frames that overlap the window. |
| Full FASTQ record | Use the four per-record lengths to locate the ID, header suffix, sequence and qualities in their respective lanes. |
| Sequence length | Use the fixed length from the group row, the optional paged length index or the group's sequence-length metadata. |
| Sequential export | Walk the groups in input order. Sequence and quality chunk sizes may differ. |
| Space usage | Read the checksummed accounting footer. The CLI also provides an exact scan with `sfa stats --exact`. |

An archive created with `--sequence-only` omits the ID text, header suffixes
and ID hash index. Input ordinals still identify records. The layout of each
table and the lookup arithmetic are in the [file format specification](file_format.md).

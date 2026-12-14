"""Measure a bucket-local delta encoding of ordinal rows in v6 SFHI indexes."""

import csv
from mmap import mmap, ACCESS_READ
from pathlib import Path
from struct import pack, unpack_from, iter_unpack
import sys


def put_varint(data, value):
    while value >= 128:
        data.append(128 | (value & 127))
        value >>= 7
    data.append(value)


def encode_bucket(rows):
    data = bytearray(pack("<I", len(rows)))
    for tag, _ in rows:
        data.extend(pack("<H", tag))
    previous = 0
    for _, ordinal in rows:
        assert previous <= ordinal
        put_varint(data, ordinal - previous)
        previous = ordinal

    # Verify the modeled bucket against the original sorted rows.
    pos = 4 + 2 * len(rows)
    ordinal = 0
    for i, row in enumerate(rows):
        shift = 0
        while True:
            byte = data[pos]
            pos += 1
            ordinal += (byte & 127) << shift
            if byte < 128:
                break
            shift += 7
        tag, = unpack_from("<H", data, 4 + 2 * i)
        assert (tag, ordinal) == row
    assert pos == len(data)
    return data


def compare(path):
    with path.open("rb") as stream, mmap(stream.fileno(), 0, access=ACCESS_READ) as data:
        footer = data.rfind(b"SFRG", max(0, len(data) - 4096))
        assert footer >= 0 and unpack_from("<I", data, footer + 4) == (6,)
        _, index, _, accounting = unpack_from("<QQQQ", data, len(data) - 32)
        assert data[index:index + 4] == b"SFHI"
        buckets, count = unpack_from("<IQ", data, index + 4)
        start = index + 16 + 8 * buckets
        assert start + count * 6 == accounting
        # Same prologue, u64 start offsets and one end offset.
        delta = 16 + 8 * (buckets + 1)
        for bucket in range(buckets):
            first, size = unpack_from("<II", data, index + 16 + bucket * 8)
            rows = list(iter_unpack("<HI", data[start + 6 * first:start + 6 * (first + size)]))
            delta += len(encode_bucket(rows))
        width = max(1, ((count - 1).bit_length() + 7) // 8)
        fixed = 16 + 8 * buckets + count * (2 + width)
        return path.stem, len(data), buckets, count, accounting - index, fixed, delta


if __name__ == "__main__":
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["dataset", "archive_bytes", "buckets", "rows", "current_index_bytes",
                     "fixed_width_bytes", "delta_bucket_bytes"])
    for path in map(Path, sys.argv[1:]):
        writer.writerow(compare(path))

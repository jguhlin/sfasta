"""Create deterministic ID/ordinal query manifests and independent result digests."""

import argparse
import csv
from hashlib import sha256
from pathlib import Path
import random
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from prepare import fasta_records, fastq_records

MISSING = (1 << 32) - 1
CHUNK = 65536


def load(path):
    with path.open("rb") as stream:
        if path.suffix == ".fq":
            return [(row[0][1:].split()[0], row[1].rstrip()) for row in fastq_records(stream)]
        return [
            (row[0][1:].split()[0], b"".join(line.rstrip() for line in row[1:]))
            for row in fasta_records(stream)
        ]


def shapes(records, genome):
    rng = random.Random(20261214)
    # Uniform over records. Use clipped widths for short reads and proteins.
    def sample(length):
        ordinal = rng.randrange(len(records))
        size = len(records[ordinal][1])
        length = min(size, length)
        start = rng.randrange(size - length + 1)
        return ordinal, start, start + length

    mixed = []
    for i in range(256):
        if i % 10 == 0:
            mixed.append((MISSING, 1, 2))
        elif i % 10 == 2:
            mixed.append(mixed[-1])
        else:
            mixed.append(sample([1, 31, 257, 1000][i % 4]))
    yield "mixed", mixed
    if not genome:
        return
    large = [i for i, (_, seq) in enumerate(records) if len(seq) >= 2 * CHUNK]
    for width in (1, 1000):
        rows = []
        for _ in range(512):
            i = rng.choice(large)
            start = rng.randrange(len(records[i][1]) - width + 1)
            rows.append((i, start, start + width))
        yield f"dispersed-{width}", rows
        if width == 1:
            yield "single", rows[:1]
    crosses = []
    for _ in range(256):
        i = rng.choice(large)
        boundary = CHUNK * rng.randint(1, (len(records[i][1]) - 1024) // CHUNK)
        crosses.append((i, boundary - 1024, boundary + 1024))
    yield "cross-chunk", crosses
    # Same 64 KiB region, with abundant softmasking. Use the first such block.
    for i in large:
        seq = records[i][1]
        for offset in range(0, len(seq) - CHUNK + 1, CHUNK):
            block = seq[offset:offset + CHUNK]
            if sum(97 <= b <= 122 for b in block) >= CHUNK // 2:
                starts = [offset + rng.randrange(CHUNK - 999) for _ in range(512)]
                yield "same-chunk", [(i, s, s + 1000) for s in starts]
                return
    raise ValueError("missing softmasked region for same-chunk workload")


def prepare(inputs, output):
    output.mkdir(parents=True, exist_ok=False)
    with (output / "checksums.csv").open("w", newline="") as summary:
        writer = csv.writer(summary)
        writer.writerow(["dataset", "shape", "requests", "index_sha256", "slice_sha256"])
        for dataset in ("genome", "dna", "rna", "protein", "masked", "short", "long"):
            suffix = ".fq" if dataset in ("short", "long") else ".fa"
            records = load(inputs / (dataset + suffix))
            assert len(set(name for name, _ in records)) == len(records)
            for shape, requests in shapes(records, dataset == "genome"):
                index, slices = sha256(), sha256()
                with (output / f"{dataset}.{shape}.tsv").open("w") as f:
                    for ordinal, start, end in requests:
                        index.update(struct.pack("<I", ordinal))
                        if ordinal == MISSING:
                            name = b"__absent_sfasta_bench_id__"
                            slices.update(struct.pack("<I", MISSING))
                        else:
                            name, sequence = records[ordinal]
                            data = sequence[start:end]
                            slices.update(struct.pack("<I", len(data)))
                            slices.update(data)
                        print(ordinal, name.decode(), start, end, sep="\t", file=f)
                writer.writerow([dataset, shape, len(requests), index.hexdigest(), slices.hexdigest()])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inputs", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    prepare(args.inputs, args.output)

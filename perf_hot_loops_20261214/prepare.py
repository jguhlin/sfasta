"""Rebuild the timed FASTA/Q prefixes and random ID lists from fixtures.csv."""

import argparse
import csv
import hashlib
import itertools
from pathlib import Path
import random


def fasta_records(stream):
    record = []
    for line in stream:
        if line.startswith(b">") and record:
            yield record
            record = []
        record.append(line)
    if record:
        yield record


def fastq_records(stream):
    while record := list(itertools.islice(stream, 4)):
        if len(record) != 4 or not record[2].startswith(b"+"):
            raise ValueError("Expected four-line FASTQ")
        yield record


def verify(path, expected):
    with path.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
            raise ValueError(f"SHA-256 mismatch for {path}")


def prepare(row, output):
    dataset = row["dataset"]
    fq = dataset in ("short", "long")
    path = output / (dataset + (".fq" if fq else ".fa"))
    ids = []
    with open(row["source"], "rb") as src, path.open("wb") as dest:
        records = fastq_records(src) if fq else fasta_records(src)
        for record in itertools.islice(records, int(row["records"])):
            ids.append(record[0][1:].split()[0])
            dest.write(record[0])
            for line in record[1:]:
                if dataset in ("dna", "rna"):
                    line = line.upper()
                    if dataset == "rna":
                        line = line.replace(b"T", b"U")
                dest.write(line)
    verify(path, row["input_sha256"])
    queries = output / (dataset + ".ids")
    sample = random.Random(142).sample(ids, 128)
    queries.write_bytes(b"\n".join(sample) + b"\n")
    verify(queries, row["ids_sha256"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="New directory for benchmark inputs")
    parser.add_argument("--manifest", type=Path, default=Path(__file__).with_name("fixtures.csv"))
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    with args.manifest.open() as manifest:
        for fixture in csv.DictReader(manifest):
            prepare(fixture, args.output)

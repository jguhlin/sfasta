"""Check first-query latency on Linux after evicting only the selected archive."""
import argparse
import csv
from hashlib import sha256
from pathlib import Path
import random
from struct import pack
import subprocess
import sys

PASS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PASS / "index"))
from bench_lookup import evict_archive, fasta_records, fastq_records

MISSING = 0xffffffff


def full_cases(dataset, inputs, work):
    fastq = dataset == "short"
    size = 2_000_000 if fastq else 571_282
    rng = random.Random(7723)
    ordinals = rng.sample(range(size), 256)
    selected = set(ordinals)
    records = {}
    path = inputs / (dataset + (".fq" if fastq else ".fa"))
    with path.open("rb") as stream:
        for i, row in enumerate(fastq_records(stream) if fastq else fasta_records(stream)):
            if i in selected:
                records[i] = (row[0][1:].split()[0],
                              b"".join(line.rstrip() for line in (row[1:2] if fastq else row[1:])))
    if i + 1 != size:
        raise ValueError(f"Expected {size} records in {path}")
    for sample, ordinal in enumerate(ordinals[:32]):
        manifest = work / f"{dataset}.hit{sample}.tsv"
        manifest.write_bytes(b"%d\t%s\t0\t1\n" % (ordinal, records[ordinal][0]))
        yield "single", sample, "scalar-index", manifest, sha256(pack("<I", ordinal)).hexdigest()

    manifest = work / f"{dataset}.slices.tsv"
    digest = sha256()
    with manifest.open("wb") as out:
        for j, ordinal in enumerate(ordinals):
            if j % 11 == 0:
                out.write(b"%d\t__absent_%d__\t0\t1\n" % (MISSING, j))
                digest.update(pack("<I", MISSING))
                continue
            if j % 13 == 0:
                ordinal = ordinals[1]
            name, seq = records[ordinal]
            start = rng.randrange(len(seq))
            end = min(start + (1, 32, 100, 1000)[j % 4], len(seq))
            out.write(b"%d\t%s\t%d\t%d\n" % (ordinal, name, start, end))
            digest.update(pack("<I", end - start))
            digest.update(seq[start:end])
    for op in ("id", "ordinal"):
        yield "mixed", 0, op, manifest, digest.hexdigest()


def fixture_cases(queries, human_manifest):
    with (PASS / "masked/query-checksums.csv").open() as f:
        for row in csv.DictReader(f):
            if row["shape"] in ("mixed", "cross-chunk"):
                for op in ("id", "ordinal"):
                    ds, shape = row["dataset"], row["shape"]
                    yield ds, shape, 0, op, queries / f"{ds}.{shape}.tsv", row["slice_sha256"]
    with (PASS / "access/checksums.csv").open() as f:
        for row in csv.DictReader(f):
            if row["dataset"] == "human" and row["operation"] in ("id", "ordinal"):
                yield "human", "mixed", 0, row["operation"], human_manifest, row["expected_sha256"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("before", "after", "inputs", "archives", "fixtures", "queries",
                 "human_manifest", "work", "output"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--cpu", default="26")
    args = parser.parse_args()
    args.work.mkdir(parents=True, exist_ok=True)
    jobs = [(ds, args.archives / f"{ds}.sfasta", backend, *case)
            for ds in ("short", "protein") for case in full_cases(ds, args.inputs, args.work)
            for backend in ("pread", "mmap", "buffered")]
    jobs += [(ds + "-fixture", args.fixtures / f"{ds}.sfasta", "pread", *case)
             for ds, *case in fixture_cases(args.queries, args.human_manifest)]
    with args.output.open("x", newline="") as out:
        writer = csv.writer(out, lineterminator="\n")
        writer.writerow(("dataset", "backend", "shape", "sample", "operation", "reader",
                         "round", "open_ms", "query_ms", "resident_pages", "archive_pages"))
        for trial in range(args.runs):
            random.Random(732 + trial).shuffle(jobs)
            for j, (ds, archive, backend, shape, sample, op, manifest, expected) in enumerate(jobs):
                # For singleton distributions, each of the 32 different IDs is timed once per reader.
                if trial and shape == "single":
                    continue
                pair = [("previous", args.before), ("candidate", args.after)]
                for label, probe in (pair if (j + trial) % 2 else reversed(pair)):
                    resident, pages = evict_archive(archive)
                    if resident:
                        raise RuntimeError(f"{resident} pages of {archive} remained resident")
                    proc = subprocess.run(["taskset", "-c", args.cpu, probe, archive, op, manifest, backend],
                                          check=True, capture_output=True)
                    if sha256(proc.stdout).hexdigest() != expected:
                        raise ValueError(f"Incorrect {backend} {op} output for {manifest}")
                    opening, query = map(int, proc.stderr.split())
                    writer.writerow((ds, backend, shape, sample, op, label, trial, opening / 1e6,
                                     query / 1e6, resident, pages))
            out.flush()


if __name__ == "__main__":
    main()

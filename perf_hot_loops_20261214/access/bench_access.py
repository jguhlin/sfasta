"""Benchmark sequential export, random scalar lookups and large-reference queries."""

import argparse
from bisect import bisect_right
import csv
from hashlib import file_digest, sha256
from itertools import accumulate
from pathlib import Path
import random
import struct
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "masked"))
from bench_queries import fasta_records, measure

DATASETS = ("dna", "rna", "masked", "protein", "short", "long", "genome", "human")


def view_digest(dataset, source):
    with source.open("rb") as stream:
        # The reference FASTA is already wrapped at 80, with LF endings.
        if dataset in ("human", "short", "long"):
            return file_digest(stream, "sha256").hexdigest()
        expected = sha256()
        for record in fasta_records(stream):
            expected.update(record[0])
            seq = b"".join(line.rstrip() for line in record[1:])
            expected.update(b"\n".join(seq[i:i + 80] for i in range(0, len(seq), 80)) + b"\n")
        return expected.hexdigest()


def reference_queries(source, output):
    rows = [line.split("\t") for line in Path(str(source) + ".fai").read_text().splitlines()]
    names = [row[0] for row in rows]
    lengths = [int(row[1]) for row in rows]
    offsets = [int(row[2]) for row in rows]
    if any(row[3:] != ["80", "81"] for row in rows):
        raise ValueError("The reference fixture requires 80-column FASTA with LF line endings")

    def offset(ordinal, base):
        return offsets[ordinal] + base // 80 * 81 + base % 80

    rng = random.Random(20261215)
    widths = (1, 31, 257, 1000)
    starts = {w: list(accumulate(max(0, n - w + 1) for n in lengths)) for w in widths}
    hits = []
    with source.open("rb") as f:
        index, slices = sha256(), sha256()
        manifest = output / "human.tsv"
        with manifest.open("w") as out:
            for i in range(512):
                width = widths[i % len(widths)]
                if i % 10 == 0:
                    request = (2**32 - 1, "__sfasta_missing__", 0, 1)
                elif i % 10 == 2:
                    request = hits[-1]
                else:
                    position = rng.randrange(starts[width][-1])
                    ordinal = bisect_right(starts[width], position)
                    start = position - (starts[width][ordinal - 1] if ordinal else 0)
                    request = (ordinal, names[ordinal], start, start + width)
                hits.append(request)
                ordinal, name, start, end = request
                index.update(struct.pack("<I", ordinal))
                if ordinal == 2**32 - 1:
                    slices.update(struct.pack("<I", ordinal))
                else:
                    f.seek(offset(ordinal, start))
                    bases = f.read(offset(ordinal, end - 1) + 1 - f.tell()).replace(b"\n", b"")
                    assert len(bases) == end - start
                    slices.update(struct.pack("<I", len(bases)) + bases)
                print(ordinal, name, start, end, sep="\t", file=out)

        whole = rng.sample(range(len(rows)), 16)
        digest = sha256()
        for ordinal in whole:
            header = 0 if ordinal == 0 else offset(ordinal - 1, lengths[ordinal - 1] - 1) + 2
            f.seek(header)
            line = f.readline()
            assert line.split()[0][1:].decode() == names[ordinal] and f.tell() == offsets[ordinal]
            digest.update(line)
            size = offset(ordinal, lengths[ordinal] - 1) + 1 - offsets[ordinal]
            digest.update(f.read(size).replace(b"\n", b"") + b"\n")
    return manifest, index.hexdigest(), slices.hexdigest(), [names[i] for i in whole], digest.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("inputs", "archives", "manifests", "human_fasta", "human_archive",
                 "before_cli", "after_cli", "before_probe", "after_probe", "output"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--runs", type=int, default=7)
    parser.add_argument("--cpu", default="8")
    parser.add_argument("--four-cpus", default="8,10,12,14")
    args = parser.parse_args()
    if args.runs < 0:
        parser.error("--runs must be nonnegative")
    args.output.mkdir(parents=True, exist_ok=False)
    programs = {"previous": (args.before_cli.resolve(), args.before_probe.resolve()),
                "candidate": (args.after_cli.resolve(), args.after_probe.resolve())}
    archives = {ds: args.archives / (ds + ".sfasta") for ds in DATASETS}
    archives["human"] = args.human_archive
    # Each job has a dataset, operation, command argument(s) and expected SHA-256.
    jobs = []
    with (args.manifests / "checksums.csv").open() as f:
        for row in csv.DictReader(f):
            if row["shape"] == "mixed":
                ds = row["dataset"]
                jobs.append((ds, "scalar-index", args.manifests / f"{ds}.mixed.tsv", row["index_sha256"]))
    manifest, index, slices, ids, whole = reference_queries(args.human_fasta, args.output)
    for op in ("index", "scalar-index", "id", "ordinal"):
        jobs.append(("human", op, manifest, slices if op in ("id", "ordinal") else index))
    jobs.append(("human", "faidx", ids, whole))
    for ds in DATASETS:
        fastq = ds in ("short", "long")
        source = args.human_fasta if ds == "human" else args.inputs / (ds + (".fq" if fastq else ".fa"))
        digest = view_digest(ds, source)
        for threads in (1, 4):
            flags = ["view", "-t", str(threads), *(["--fastq"] if fastq else []), archives[ds]]
            jobs.append((ds, f"view{threads}", flags, digest))
    with (args.output / "checksums.csv").open("w", newline="") as out:
        writer = csv.writer(out)
        writer.writerow(["dataset", "operation", "expected_sha256"])
        writer.writerows((ds, op, digest) for ds, op, _, digest in jobs)
    with (args.output / "timings.csv").open("w", newline="") as out:
        writer = csv.writer(out)
        writer.writerow(["dataset", "operation", "binary", "round", "ms"])
        for trial in range(args.runs + 1):
            order = jobs.copy()
            random.Random(94 + trial).shuffle(order)
            for j, (ds, op, payload, digest) in enumerate(order):
                versions = list(programs)
                if (j + trial) % 2:
                    versions.reverse()
                for name in versions:
                    cli, probe = programs[name]
                    if op.startswith("view"):
                        cpus = args.cpu if op == "view1" else args.four_cpus
                        cmd = ["taskset", "-c", cpus, cli, *payload]
                        if trial == 0:
                            with subprocess.Popen(cmd, stdout=subprocess.PIPE) as child:
                                got = file_digest(child.stdout, "sha256").hexdigest()
                                if child.wait() or got != digest:
                                    raise ValueError(f"Export mismatch for {ds}, {op}, {name}: {got}")
                        start = time.perf_counter_ns()
                        subprocess.run(cmd, stdout=subprocess.DEVNULL, check=True)
                        ms = (time.perf_counter_ns() - start) / 1e6
                    else:
                        ms = measure(cli, probe, archives[ds], op, payload, digest, args.cpu)
                    writer.writerow([ds, op, name, trial, round(ms, 6)])
            out.flush()


if __name__ == "__main__":
    main()

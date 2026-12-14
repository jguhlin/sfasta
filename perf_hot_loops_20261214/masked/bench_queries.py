"""Time query APIs and whole-record faidx. Check every result against the source."""

import argparse
import csv
from hashlib import sha256
from pathlib import Path
import random
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from prepare import fasta_records, fastq_records


def whole_queries(inputs, dataset):
    ids = (inputs / (dataset + ".ids")).read_bytes().splitlines()
    selected = set(ids)
    fq = dataset in ("short", "long")
    source = inputs / (dataset + (".fq" if fq else ".fa"))
    records = {}
    with source.open("rb") as f:
        for row in (fastq_records(f) if fq else fasta_records(f)):
            name = row[0][1:].split()[0]
            if name in selected:
                seq = b"".join(line.rstrip() for line in (row[1:2] if fq else row[1:]))
                records[name] = b">" + row[0][1:].rstrip() + b"\n" + seq + b"\n"
    for size in (1, 128):
        digest = sha256()
        for name in ids[:size]:
            digest.update(records[name])
        yield size, [name.decode() for name in ids[:size]], digest.hexdigest()


def measure(cli, probe, archive, op, payload, expected, cpu):
    if op == "faidx":
        cmd = [cli, "faidx", "--no-wrap", archive, *payload]
    else:
        cmd = [probe, archive, op, payload]
    start = time.perf_counter_ns()
    completed = subprocess.run(["taskset", "-c", cpu, *cmd], check=True, capture_output=True)
    elapsed = time.perf_counter_ns() - start
    if op != "faidx":
        elapsed = int(completed.stderr.strip())
    if sha256(completed.stdout).hexdigest() != expected:
        raise ValueError(f"Unexpected output for {archive} {op} {payload}")
    return elapsed / 1e6


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("inputs", "archives", "manifests", "before_cli", "after_cli",
                 "before_probe", "after_probe", "output"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--runs", type=int, default=9)
    parser.add_argument("--cpu", default="8", help="CPU for each query process")
    args = parser.parse_args()
    if args.runs < 0:
        parser.error("--runs must be nonnegative")
    programs = {"previous": (args.before_cli.resolve(), args.before_probe.resolve()),
                "candidate": (args.after_cli.resolve(), args.after_probe.resolve())}
    cases = []
    with (args.manifests / "checksums.csv").open() as f:
        for row in csv.DictReader(f):
            dataset, shape = row["dataset"], row["shape"]
            path = args.manifests / f"{dataset}.{shape}.tsv"
            for op in ("id", "ordinal", "index"):
                if op == "index" and shape not in ("mixed", "single"):
                    continue
                digest = row["index_sha256" if op == "index" else "slice_sha256"]
                cases.append((dataset, shape, op, path, digest, row["requests"]))
            if shape == "mixed":
                for size, ids, digest in whole_queries(args.inputs, dataset):
                    cases.append((dataset, f"whole-{size}", "faidx", ids, digest, size))
    with args.output.open("x", newline="") as out:
        writer = csv.writer(out)
        writer.writerow(["dataset", "shape", "operation", "requests", "binary", "round", "ms"])
        for trial in range(args.runs + 1):
            jobs = cases.copy()
            random.Random(73 + trial).shuffle(jobs)
            for j, (dataset, shape, op, payload, digest, size) in enumerate(jobs):
                archive = args.archives / (dataset + ".sfasta")
                order = list(programs)
                if (j + trial) % 2:
                    order.reverse()
                for name in order:
                    ms = measure(*programs[name], archive, op, payload, digest, args.cpu)
                    writer.writerow([dataset, shape, op, size, name, trial, round(ms, 6)])
            out.flush()


if __name__ == "__main__":
    main()

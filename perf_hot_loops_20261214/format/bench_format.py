"""Compare two sets of default archives with the same reader on Linux."""

import argparse
import csv
from hashlib import file_digest
from pathlib import Path
import random
import subprocess
import sys
import time

PASS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PASS / "masked"))
from bench_queries import measure


def export(cli, archive, fastq, threads, cpus, expected, verify):
    cmd = ["taskset", "-c", cpus, cli, "view", "-t", str(threads)]
    if fastq:
        cmd.append("--fastq")
    cmd.append(archive)
    if verify:
        with subprocess.Popen(cmd, stdout=subprocess.PIPE) as proc:
            actual = file_digest(proc.stdout, "sha256").hexdigest()
            if proc.wait() or actual != expected:
                raise ValueError(f"Incorrect export of {archive} at {threads} threads")
    start = time.perf_counter_ns()
    subprocess.run(cmd, stdout=subprocess.DEVNULL, check=True)
    return (time.perf_counter_ns() - start) / 1e6


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("before", "after", "queries", "human_manifest", "cli", "probe", "output"):
        parser.add_argument(arg, type=Path)
    parser.add_argument("--previous-cli", type=Path, help="reader for the previous archives (default: same CLI)")
    parser.add_argument("--previous-probe", type=Path, help="probe for the previous archives (default: same probe)")
    parser.add_argument("--cpu", default="8")
    parser.add_argument("--four-cpus", default="8,10,12,14")
    parser.add_argument("--runs", type=int, default=7)
    args = parser.parse_args()

    with (PASS / "access/checksums.csv").open() as f:
        expected = {(row["dataset"], row["operation"]): row["expected_sha256"]
                    for row in csv.DictReader(f)}
    cases = [(ds, op, "all", None, digest) for (ds, op), digest in expected.items()
             if op in ("view1", "view4")]
    with (PASS / "masked/query-checksums.csv").open() as f:
        for row in csv.DictReader(f):
            ds, shape = row["dataset"], row["shape"]
            path = args.queries / f"{ds}.{shape}.tsv"
            for op in ("id", "ordinal", "index"):
                if op == "index" and shape != "mixed":
                    continue
                key = "index_sha256" if op == "index" else "slice_sha256"
                cases.append((ds, op, shape, path, row[key]))
    for op in ("id", "ordinal", "index"):
        cases.append(("human", op, "mixed", args.human_manifest, expected["human", op]))

    with args.output.open("x", newline="") as out:
        writer = csv.writer(out, lineterminator="\n")
        writer.writerow(["dataset", "operation", "shape", "writer", "round", "ms"])
        for trial in range(args.runs + 1):
            jobs = cases.copy()
            random.Random(222 + trial).shuffle(jobs)
            for i, (ds, op, shape, manifest, digest) in enumerate(jobs):
                pair = [("previous", args.before), ("candidate", args.after)]
                if (i + trial) % 2:
                    pair.reverse()
                for label, folder in pair:
                    archive = folder / f"{ds}.sfasta"
                    cli = (args.previous_cli or args.cli) if label == "previous" else args.cli
                    probe = (args.previous_probe or args.probe) if label == "previous" else args.probe
                    if op.startswith("view"):
                        threads = int(op[-1])
                        cpus = args.cpu if threads == 1 else args.four_cpus
                        ms = export(cli, archive, ds in ("short", "long"),
                                    threads, cpus, digest, trial == 0)
                    else:
                        ms = measure(cli, probe, archive, op, manifest, digest, args.cpu)
                    writer.writerow([ds, op, shape, label, trial, round(ms, 6)])
            out.flush()


if __name__ == "__main__":
    main()

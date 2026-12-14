"""Replay the December working-tree comparison. See README.md for input selection."""

import argparse
import csv
import itertools
from pathlib import Path
import random
import subprocess
import time


DATASETS = ("protein", "dna", "rna", "masked", "genome", "short", "long")
OPERATIONS = ("convert1", "convert4", "view1", "view4", "faidx")


def arguments(dataset, operation, archive, source, ids):
    if operation.startswith("convert"):
        return ["convert", "-t", operation[-1], "-o", archive, source]
    if operation.startswith("view"):
        flags = ["--fastq"] if source.suffix == ".fq" else []
        return ["view", "-t", operation[-1], *flags, archive]
    return ["faidx", "--ids-file", ids, "--no-wrap", archive]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("optimized", type=Path)
    parser.add_argument("inputs", type=Path, help="Directory of FASTA/Q files and ID lists")
    parser.add_argument("output", type=Path, help="New directory for archives and timings")
    parser.add_argument("--cpus", default="8,10,12,14", help="CPU list for taskset")
    parser.add_argument("--runs", type=int, default=5)
    args = parser.parse_args()
    if args.runs < 0:
        parser.error("--runs must be nonnegative")
    args.output.mkdir(parents=True, exist_ok=False)
    binaries = {
        "baseline": args.baseline.resolve(),
        "optimized": args.optimized.resolve(),
    }
    affinity = ["taskset", "-c", args.cpus]
    cases = {}
    for dataset in DATASETS:
        suffix = ".fq" if dataset in ("short", "long") else ".fa"
        source = args.inputs / (dataset + suffix)
        ids = args.inputs / (dataset + ".ids")
        archive = args.output / (dataset + ".sfasta")
        create = arguments(dataset, "convert1", archive, source, ids)
        subprocess.run([*affinity, binaries["baseline"], *create], check=True)
        for op, name in itertools.product(OPERATIONS, binaries):
            destination = archive
            if op.startswith("convert"):
                destination = args.output / f"{dataset}.{name}.sfasta"
            flags = arguments(dataset, op, destination, source, ids)
            cases[dataset, op, name] = [*affinity, binaries[name], *flags]

    with (args.output / "timings.csv").open("w", newline="") as output:
        writer = csv.writer(output)
        writer.writerow(["dataset", "operation", "binary", "round", "ms"])
        for trial in range(args.runs + 1):
            workloads = list(itertools.product(DATASETS, OPERATIONS))
            random.Random(42 + trial).shuffle(workloads)
            for index, (dataset, operation) in enumerate(workloads):
                names = list(binaries)
                if (trial + index) % 2:
                    names.reverse()
                for name in names:
                    start = time.perf_counter_ns()
                    subprocess.run(
                        cases[dataset, operation, name],
                        check=True,
                        stdout=subprocess.DEVNULL,
                    )
                    elapsed_ms = (time.perf_counter_ns() - start) / 1_000_000
                    writer.writerow([dataset, operation, name, trial, round(elapsed_ms, 3)])
            output.flush()


if __name__ == "__main__":
    main()

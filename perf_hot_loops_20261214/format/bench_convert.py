"""Time default conversions and verify the resulting archive sizes on Linux."""

import argparse
import csv
from pathlib import Path
import random
import subprocess
from tempfile import TemporaryDirectory
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("inputs", "human", "before_cli", "after_cli", "work", "output"):
        parser.add_argument(arg, type=Path)
    parser.add_argument("--sizes", type=Path, default=Path(__file__).with_name("sizes.csv"))
    parser.add_argument("--cpus", default="16,18,20,22")
    parser.add_argument("--runs", type=int, default=3)
    args = parser.parse_args()
    binaries = [("previous", args.before_cli), ("candidate", args.after_cli)]
    with args.sizes.open() as f:
        sizes = {(row["dataset"], row["writer"]): int(row["archive_bytes"])
                 for row in csv.DictReader(f)}
    datasets = sorted({ds for ds, _ in sizes})
    with TemporaryDirectory(dir=args.work) as temp, args.output.open("x", newline="") as out:
        writer = csv.writer(out, lineterminator="\n")
        writer.writerow(["dataset", "writer", "round", "ms", "archive_bytes"])
        archive = Path(temp) / "output.sfasta"
        for trial in range(args.runs + 1):
            jobs = datasets.copy()
            random.Random(326 + trial).shuffle(jobs)
            for i, ds in enumerate(jobs):
                suffix = ".fq" if ds in ("short", "long") else ".fa"
                source = args.human if ds == "human" else args.inputs / (ds + suffix)
                order = binaries if (i + trial) % 2 == 0 else reversed(binaries)
                for label, cli in order:
                    start = time.perf_counter_ns()
                    subprocess.run(["taskset", "-c", args.cpus, cli, "convert", "-t", "4",
                                    "-o", archive, source], check=True)
                    ms = (time.perf_counter_ns() - start) / 1e6
                    size = archive.stat().st_size
                    if size != sizes[ds, label]:
                        raise ValueError(f"Unexpected {label} archive size for {ds}: {size}")
                    writer.writerow([ds, label, trial, round(ms, 6), size])
                    archive.unlink()
            out.flush()


if __name__ == "__main__":
    main()

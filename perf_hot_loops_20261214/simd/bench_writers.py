"""Compare conversion time and size. Read each writer's archive with both binaries."""

import argparse
import csv
from hashlib import file_digest
from pathlib import Path
import random
import subprocess
import tempfile
import time

PASS = Path(__file__).resolve().parents[1]


def verify_export(cli, archive, cpus, fastq, expected):
    cmd = ["taskset", "-c", cpus, cli, "view", "-t", "4"]
    if fastq:
        cmd.append("--fastq")
    with subprocess.Popen([*cmd, archive], stdout=subprocess.PIPE) as proc:
        digest = file_digest(proc.stdout, "sha256").hexdigest()
        if proc.wait() or digest != expected:
            raise ValueError(f"Wrong export of {archive} using {cli}")


def main():
    with (PASS / "access/checksums.csv").open() as f:
        hashes = {
            row["dataset"]: row["expected_sha256"]
            for row in csv.DictReader(f) if row["operation"] == "view1"
        }

    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("old", "new", "inputs", "human_fasta", "work", "output"):
        parser.add_argument(key, type=Path)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--cpus", default="16,18,20,22")
    parser.add_argument("--datasets", nargs="+", choices=sorted(hashes), default=list(hashes))
    args = parser.parse_args()

    with tempfile.TemporaryDirectory(dir=args.work) as tmp, args.output.open("x", newline="") as out:
        archive = Path(tmp) / "test.sfasta"
        writer = csv.writer(out, lineterminator="\n")
        writer.writerow(["dataset", "writer", "round", "ms", "archive_bytes"])
        for trial in range(args.runs + 1):
            datasets = args.datasets.copy()
            random.Random(337 + trial).shuffle(datasets)
            for j, dataset in enumerate(datasets):
                fastq = dataset in ("short", "long")
                extension = ".fq" if fastq else ".fa"
                source = args.human_fasta if dataset == "human" else args.inputs / (dataset + extension)
                pair = [("previous", args.old), ("candidate", args.new)]
                if (j + trial) % 2 == 0:
                    pair.reverse()
                for label, cli in pair:
                    command = ["taskset", "-c", args.cpus, cli, "convert", "-t", "4", "-o", archive, source]
                    start = time.perf_counter_ns()
                    subprocess.run(command, check=True)
                    ms = (time.perf_counter_ns() - start) / 1e6
                    writer.writerow([dataset, label, trial, ms, archive.stat().st_size])
                    if trial == 0:
                        for reader in (args.old, args.new):
                            verify_export(reader, archive, args.cpus, fastq, hashes[dataset])
                    archive.unlink()
                out.flush()


if __name__ == "__main__":
    main()

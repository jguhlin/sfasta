"""Replay export, whole-genome faidx and fixed-window measurements on Linux."""

import argparse
from bisect import bisect_right
import csv
from itertools import accumulate
from pathlib import Path
import random
import subprocess
import time

from query_manifests import load

CONTROLS = ("sparse", "interleaved", "clustered")


def create_control(kind, output, cli):
    source = output / f"{kind}.fa"
    alphabet = bytes(b"ACGT"[i % 4] for i in range(256))
    rng = random.Random(162)
    with source.open("wb") as stream:
        for i in range(16):
            sequence = bytearray(rng.randbytes(1 << 20).translate(alphabet))
            if kind == "sparse":
                sequence[::257] = b"N" * len(sequence[::257])
            elif kind == "interleaved":
                sequence[::5] = sequence[::5].lower()
            else:
                for start in range(0, len(sequence), 1024):
                    sequence[start:start + 192] = sequence[start:start + 192].lower()
            stream.write(f">r{i}\n".encode() + sequence + b"\n")
    subprocess.run([cli, "convert", "--default-dna", "-t", "1",
                    "-o", output / f"{kind}.sfasta", source], check=True)


def fixed_windows(source, manifest):
    records = load(source)
    counts = list(accumulate(max(0, len(seq) - 999) for _, seq in records))
    rng = random.Random(20261214)
    data = bytearray()
    with manifest.open("w") as out:
        for _ in range(2048):
            pos = rng.randrange(counts[-1])
            ordinal = bisect_right(counts, pos)
            start = pos - (counts[ordinal - 1] if ordinal else 0)
            data.extend(records[ordinal][1][start:start + 1000])
            print(ordinal, start, sep="\t", file=out)
    data.extend(b"\x01" * 2048)  # The fixed-window API also returns a validity mask.
    digest = 0xcbf29ce484222325
    for byte in data:
        digest = ((digest ^ byte) * 0x100000001b3) & 0xffffffffffffffff
    return digest


def measure(cli, probe, archive, op, manifests, inputs, expected, cpus):
    dataset = archive.stem
    prefix = ["taskset", "-c", cpus]
    if op == "windows":
        result = subprocess.check_output(
            [*prefix, probe, archive, "pread", "fixed", manifests / f"{dataset}.tsv", "1"],
            text=True,
        )
        fields = result.splitlines()[-1].split()
        if (int(fields[6]), int(fields[7]), int(fields[8], 16)) != (2048, 2048000, expected):
            raise ValueError(f"Incorrect fixed windows for {dataset}")
        return float(fields[5])
    if op == "faidx":
        args = ["faidx", "--ids-file", inputs / "genome.ids", "--no-wrap"]
    else:
        args = ["view", "-t", op[-1]]
        if dataset in ("long", "short"):
            args.append("--fastq")
    start = time.perf_counter_ns()
    subprocess.run([*prefix, cli, *args, archive], stdout=subprocess.DEVNULL, check=True)
    return (time.perf_counter_ns() - start) / 1e6


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("inputs", "archives", "before_cli", "after_cli",
                 "before_probe", "after_probe", "output"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--cpu", default="8")
    parser.add_argument("--four-cpus", default="8,10,12,14")
    parser.add_argument("--runs", type=int, default=11)
    args = parser.parse_args()
    if args.runs < 0:
        parser.error("--runs must be nonnegative")
    args.output.mkdir(parents=True, exist_ok=False)
    programs = {"previous": (args.before_cli.resolve(), args.before_probe.resolve()),
                "candidate": (args.after_cli.resolve(), args.after_probe.resolve())}
    cases = [("genome", op) for op in ("view1", "view4", "faidx", "windows")]
    digests = {"genome": fixed_windows(args.inputs / "genome.fa", args.output / "genome.tsv")}
    for kind in CONTROLS:
        create_control(kind, args.output, programs["previous"][0])
        digests[kind] = fixed_windows(args.output / f"{kind}.fa", args.output / f"{kind}.tsv")
        cases.extend([(kind, "view1"), (kind, "windows")])
    cases.extend((kind, "view1") for kind in ("protein", "dna", "rna", "masked", "long", "short"))
    with (args.output / "read-timings.csv").open("w", newline="") as stream:
        writer = csv.writer(stream)
        writer.writerow(["dataset", "operation", "binary", "round", "ms"])
        for trial in range(args.runs + 1):
            jobs = cases.copy()
            random.Random(12 + trial).shuffle(jobs)
            for j, (kind, op) in enumerate(jobs):
                archive = (args.output if kind in CONTROLS else args.archives) / f"{kind}.sfasta"
                cpus = args.four_cpus if op == "view4" else args.cpu
                order = list(programs)
                if (j + trial) % 2:
                    order.reverse()
                for name in order:
                    ms = measure(*programs[name], archive, op, args.output, args.inputs,
                                 digests.get(kind), cpus)
                    writer.writerow([kind, op, name, trial, round(ms, 3)])
            stream.flush()


if __name__ == "__main__":
    main()

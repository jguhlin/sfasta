"""Compare the experimental quality predictor with the same CLI and plain profile."""
import argparse
import csv
from pathlib import Path
import random
import subprocess
import sys
import time

PASS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PASS / "format"))
from bench_format import export


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("cli", "inputs", "plain_profile", "delta_profile", "work", "output"):
        parser.add_argument(arg, type=Path)
    args = parser.parse_args()
    args.work.mkdir(parents=True, exist_ok=True)
    with (PASS / "access/checksums.csv").open() as f:
        digests = {r["dataset"]: r["expected_sha256"] for r in csv.DictReader(f)
                   if r["operation"] == "view1"}
    profiles = {"delta": args.delta_profile, "raw": args.plain_profile}
    jobs = [(ds, op) for ds in ("long", "short") for op in ("view1", "view4", "convert4")]
    for ds in ("long", "short"):
        for mode, profile in profiles.items():
            subprocess.run([args.cli, "convert", "-t", "4", "-p", profile,
                            "-o", args.work / f"{ds}.{mode}.sfasta", args.inputs / f"{ds}.fq"], check=True)
    with args.output.open("x", newline="") as out:
        writer = csv.writer(out, lineterminator="\n")
        writer.writerow(["dataset", "operation", "quality", "round", "ms"])
        for trial in range(12):
            tasks = jobs.copy()
            random.Random(101 + trial).shuffle(tasks)
            for i, (ds, op) in enumerate(tasks):
                for mode in (["delta", "raw"] if (trial+i) % 2 else ["raw", "delta"]):
                    archive = args.work / f"{ds}.{mode}.sfasta"
                    if op == "convert4":
                        dest = args.work / "timed.sfasta"
                        start = time.perf_counter_ns()
                        subprocess.run(["taskset", "-c", "0,2,4,6", args.cli, "convert", "-t", "4",
                                        "-p", profiles[mode], "-o", dest, args.inputs / f"{ds}.fq"], check=True)
                        ms = (time.perf_counter_ns() - start) / 1e6
                        if dest.stat().st_size != archive.stat().st_size:
                            raise ValueError(f"Unexpected size for {ds} {mode}")
                        dest.unlink()
                    else:
                        threads = int(op[-1])
                        ms = export(args.cli, archive, True, threads, "0" if threads==1 else "0,2,4,6",
                                    digests[ds], trial == 0)
                    writer.writerow([ds, op, mode, trial, round(ms, 6)])
            out.flush()


if __name__ == "__main__":
    main()

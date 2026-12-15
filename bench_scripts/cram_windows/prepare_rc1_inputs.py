"""Reconstruct the RC1 replay inputs from the public SRA and ONT FASTQ files."""

import argparse
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

from paper_benchmark import make_traces, normalize
from prepare import sha


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("novaseq_r1", type=Path, help="SRR22476789 first mates from fastq-dump")
    parser.add_argument("ont_dir", type=Path, help="directory containing PAF27096 FASTQ parts 10–20")
    parser.add_argument("output", type=Path, help="new benchmark bundle directory")
    args = parser.parse_args()
    parts = [args.ont_dir / f"PAF27096_pass_d9de0dac_{n}.fastq.gz" for n in range(10, 21)]
    for source in [args.novaseq_r1, *parts]:
        if not source.is_file():
            parser.error(f"missing source file: {source}")
    if args.output.exists():
        parser.error(f"output directory already exists: {args.output}")

    manifest = Path(__file__).parent / "results/v0.4.0-rc.1/files.sha256"
    expected = {}
    for line in manifest.read_text().splitlines():
        digest, name = line.split(maxsplit=1)
        expected[name] = digest

    datasets = [
        ("novaseq", 2_000_000, [args.novaseq_r1], "SRR22476789 first mates", 40, 128),
        ("ont-hg002", 40_000, parts, "GM24385 PAF27096 pass reads, parts 10–20", 12, 32),
    ]
    # Stage beside the destination so an interrupted build can be retried.
    with TemporaryDirectory(dir=args.output.parent) as work:
        bundle = Path(work) / "bundle"
        inputs = bundle / "inputs"
        inputs.mkdir(parents=True)
        files = []
        for dataset, records, sources, provenance, full_trials, batch in datasets:
            root = bundle / "results" / dataset
            normalize(argparse.Namespace(root=root, records=records, sources=sources,
                                         provenance=provenance))
            input_info = root / "input.json"
            if json.loads(input_info.read_text())["sha256"] != expected[f"{dataset}/normalized.fastq"]:
                raise ValueError(f"{dataset}/normalized.fastq differs from the measured RC1 input")
            make_traces(root, warm_count=40, cold_count=5, warm_full=full_trials, full_batch=batch)
            traces = root / "traces.json"
            if sha(traces) != expected[f"{dataset}/traces.json"]:
                raise ValueError(f"{dataset}/traces.json differs from the measured RC1 traces")
            compressed = inputs / f"{dataset}.fastq.zst"
            subprocess.run(["zstd", "-q", "-o", compressed, root / "normalized.fastq"], check=True)
            (root / "normalized.fastq").unlink()
            files.extend([compressed, input_info, traces])
            print(f"{dataset}: verified normalized FASTQ and traces", flush=True)
        (bundle / "SHA256SUMS").write_text("".join(f"{sha(p)}  {p.relative_to(bundle)}\n" for p in files))
        bundle.rename(args.output)


if __name__ == "__main__":
    main()

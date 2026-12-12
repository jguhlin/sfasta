"""Benchmark the same indexed FASTQ archives using three quality models."""
import argparse
import csv
import hashlib
import os
from pathlib import Path
import random
import re
import statistics
import subprocess
import time

METHODS = {
    "first-order": [],
    "prefix": ["--experimental-quality-rans2"],
    "representative": ["--experimental-quality-rans2-representative"],
}


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def exact_export(command, expected):
    with subprocess.Popen(command, stdout=subprocess.PIPE) as proc:
        actual = hashlib.file_digest(proc.stdout, "sha256").hexdigest()
        if proc.wait() or actual != expected:
            raise ValueError(f"FASTQ round-trip mismatch for {command[-1]}")


def records_from(path):
    with path.open("rb") as source:
        records = []
        for header in source:
            seq = source.readline().rstrip(b"\r\n")
            source.readline()
            qual = source.readline().rstrip(b"\r\n")
            records.append((header[1:].split()[0], seq, qual))
    return records


def measure(command, **kwargs):
    start = time.perf_counter()
    subprocess.run(command, stdout=subprocess.DEVNULL, check=True, **kwargs)
    return time.perf_counter() - start


def query_batches(reader, ordinals, records):
    times = []
    for i, batch in enumerate(ordinals):
        start = time.perf_counter_ns()
        rows = reader.get_sequence_records_by_index(batch)
        elapsed = (time.perf_counter_ns() - start) / 1_000_000
        assert len(rows) == len(batch)
        for ordinal, row in zip(batch, rows):
            assert (bytes(row[0]), bytes(row[2]), bytes(row[3])) == records[ordinal]
        if i >= 10:
            times.append(elapsed)
    return statistics.median(times), sorted(times)[94]


def measure_trial(encode, decode, log, env, expected, representative):
    with log.open("wb") as stderr:
        conversion = measure(encode, stderr=stderr, env=env)
    sample = None
    if representative:
        found = re.search(
            r"Trained representative previous-two rANS quality model in ([.\d]+) s",
            log.read_text(),
        )
        if found is None:
            raise ValueError(f"missing sample timing in {log}")
        sample = float(found.group(1))
    if expected is not None:
        exact_export(decode, expected)
    return conversion, sample, measure(decode)


def read_accounting(sfa, archive, log):
    stats = subprocess.check_output([sfa, "stats", "--exact", archive], text=True)
    log.write_text(stats)
    keys = ("qual_payload", "seq_payload", "qual_chunk_tbl", "seq_chunk_tbl", "dictionaries")
    return {fields[0]: int(fields[-2]) for line in stats.splitlines()
            if (fields := line.split()) and fields[0] in keys}


def benchmark_corpus(args, path, writer, env, open_reader):
    corpus = path.stem
    expected = digest(path)
    records = records_from(path)
    rng = random.Random(44)
    ordinals = [[rng.randrange(len(records)) for _ in range(128)] for _ in range(110)]
    conversions = {method: [] for method in METHODS}
    exports = {method: [] for method in METHODS}
    queries = {method: [] for method in METHODS}
    samples = []
    methods = list(METHODS)
    logs = args.out / "logs"
    commands = {}
    for method, flags in METHODS.items():
        key = f"{corpus}-{method}"
        archive = args.out / "archives" / f"{key}.sfasta"
        encode = [args.sfa, "convert", "--profile", args.profile, "--threads", "4",
                  *flags, "--output", archive, path]
        decode = [args.sfa, "view", "--strict", "--fastq", "--no-wrap",
                  "--threads", "4", archive]
        commands[method] = key, archive, encode, decode
    for trial in range(args.repeats):
        shift = trial % len(methods)
        for method in methods[shift:] + methods[:shift]:
            key, archive, encode, decode = commands[method]
            log = logs / f"{key}.{trial}.log"
            conversion, sample, export = measure_trial(
                encode, decode, log, env,
                expected if trial == 0 else None, method == "representative",
            )
            conversions[method].append(conversion)
            if sample is not None:
                samples.append(sample)
            exports[method].append(export)
            reader = open_reader(str(archive), io_backend="pread")
            queries[method].append(query_batches(reader, ordinals, records))

    geometry = set()
    for method in methods:
        key, archive, _, _ = commands[method]
        accounting = read_accounting(args.sfa, archive, logs / f"{key}.stats")
        geometry.add((accounting["seq_payload"], accounting.get("seq_chunk_tbl", 0),
                      accounting.get("qual_chunk_tbl", 0)))
        writer.writerow([
            corpus, method, len(records), expected, archive.stat().st_size, accounting["seq_payload"],
            accounting["qual_payload"], accounting.get("qual_chunk_tbl", 0), accounting.get("dictionaries", 0),
            statistics.median(conversions[method]), statistics.median(samples) if method == "representative" else "",
            statistics.median(exports[method]), *(statistics.median(m) for m in zip(*queries[method])),
        ])
    assert len(geometry) == 1, (corpus, geometry)


def benchmark(args):
    import sfasta

    (args.out / "logs").mkdir(parents=True, exist_ok=True)
    (args.out / "archives").mkdir(exist_ok=True)
    env = dict(os.environ, RUST_LOG="libsfasta::conversion=info")
    with (args.out / "quality-comparison.tsv").open("w", newline="") as output:
        writer = csv.writer(output, delimiter="\t", lineterminator="\n")
        writer.writerow(["corpus", "method", "records", "input_sha256", "archive_bytes",
                         "sequence_bytes", "quality_bytes", "table_bytes", "model_bytes",
                         "encode_s", "sample_s", "export_s", "batch128_p50_ms", "batch128_p95_ms"])
        for path in args.inputs:
            path = path.resolve()
            benchmark_corpus(args, path, writer, env, sfasta.Sfasta)
            output.flush()
            print(f"{path.stem} verified", flush=True)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("sfa", type=Path)
    cli.add_argument("profile", type=Path)
    cli.add_argument("out", type=Path)
    cli.add_argument("inputs", nargs="+", type=Path)
    cli.add_argument("--repeats", default=3, type=int)
    opts = cli.parse_args()
    if opts.repeats < 1:
        cli.error("--repeats must be positive")
    opts.out.mkdir(parents=True, exist_ok=True)
    benchmark(opts)

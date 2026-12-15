"""Build and compare named, indexed FASTQ archives for the paper benchmark."""
import argparse
import csv
import ctypes as c
import gzip
import hashlib
import json
import math
import os
from pathlib import Path
import random
import statistics
import subprocess
import sys
import time

from prepare import sha, timed, verify


MODES = {
    "sfa-first-order": [],
    "sfa-prefix": ["--experimental-quality-rans2"],
    "sfa-representative": ["--experimental-quality-rans2-representative"],
}


def fastq(sources):
    for source in sources:
        reader = gzip.open if source.suffix == ".gz" else open
        with reader(source, "rb") as handle:
            for header in handle:
                sequence, separator, quality = (handle.readline().rstrip(b"\r\n") for _ in range(3))
                if not header.startswith(b"@") or not separator.startswith(b"+") or len(sequence) != len(quality):
                    raise ValueError(f"invalid FASTQ record in {source}")
                yield header[1:].split()[0], sequence, quality


def normalize(args):
    args.root.mkdir(parents=True, exist_ok=True)
    target = args.root / "normalized.fastq"
    partial = target.with_suffix(".partial")
    seen = set()
    bases = short = duplicates = 0
    alphabet = set()
    with partial.open("wb") as output:
        for name, sequence, quality in fastq(args.sources):
            if len(sequence) < 50:
                short += 1
                continue
            if name in seen:
                duplicates += 1
                continue
            seen.add(name)
            bases += len(sequence)
            alphabet.update(quality)
            output.write(b"@" + name + b"\n" + sequence + b"\n+\n" + quality + b"\n")
            if len(seen) == args.records:
                break
    if len(seen) != args.records:
        raise ValueError(f"expected {args.records} eligible records, got {len(seen)}")
    partial.replace(target)
    info = dict(dataset=args.root.name, source=args.provenance, local_sources=[str(p) for p in args.sources],
                records=len(seen), bases=bases, short_reads_skipped=short,
                duplicate_names_skipped=duplicates, quality_alphabet=sorted(alphabet),
                bytes=target.stat().st_size, sha256=sha(target))
    (args.root / "input.json").write_text(json.dumps(info, indent=2) + "\n")


def archive_encode(args, archive, name, command):
    log = args.root / "builds" / f"{name}.encode.log"
    timing = log.with_suffix(".time")
    if args.resume and archive.is_file() and timing.is_file():
        row = timing.read_text().strip().split("\t")
        if len(row) == 4:
            wall, user, system, rss = row
            return dict(wall_seconds=float(wall), user_seconds=float(user),
                        system_seconds=float(system), max_rss_kib=int(rss))
    return timed(args.root, command, log)


def build(args):
    root = args.root
    input_path = root / "normalized.fastq"
    expected = json.loads((root / "input.json").read_text())["sha256"]
    builds = root / "builds"
    builds.mkdir(exist_ok=True)
    entries = []
    for key in args.modes:
        flags = MODES[key]
        archive = root / f"{key}.sfasta"
        accumulated = archive_encode(args, archive, key, [args.sfa, "convert", "--profile", args.profile,
                                      "--threads", "4", *flags, "--output", archive, input_path])
        settings = dict(format="sfasta", setting=key, key=key, mode="name",
                        archive=str(archive), sidecars=[], index_s=0.0)
        cmd = [args.sfa, "view", "--strict", "--threads", "4", "--fastq", "--no-wrap", archive]
        verify(root, cmd, expected, builds / f"{key}.verify.log")
        settings.update(encode=accumulated, export=timed(root, cmd, builds / f"{key}.export.log"))
        entries.append(settings)
        with (builds / f"{key}.stats").open("wb") as output:
            subprocess.run([args.sfa, "stats", "--exact", archive], stdout=output, check=True)
        print(root.name, key, "verified", flush=True)

    for size in args.slices:
        key = f"cram-{size}"
        archive = root / f"{key}.cram"
        opts = f"CRAM,version=3.1,seqs_per_slice={size},slices_per_container=1"
        accumulated = archive_encode(args, archive, key, ["samtools", "import", "-@", "3", "-0", input_path,
                                      "-O", opts, "-o", archive])
        cmd = ["samtools", "fastq", "-n", "-@", "3", archive]
        verify(root, cmd, expected, builds / f"{key}.verify.log")
        export = timed(root, cmd, builds / f"{key}.export.log")
        sidecars = [archive.with_suffix(".ord"), archive.with_suffix(".name")]
        index_cmd = [sys.executable, Path(__file__).with_name("prepare.py"), "index",
                     root.parent / "cram_windows.so", archive, sidecars[0]]
        ordinal_time = timed(root, index_cmd, builds / f"{key}.ordinal.log")
        name_time = timed(root, [*index_cmd, sidecars[1]], builds / f"{key}.name.log")
        index_s = ordinal_time["wall_seconds"] + name_time["wall_seconds"]
        entries.append(dict(format="cram", setting=key, key=key, mode="name", archive=str(archive),
                            sidecars=list(map(str, sidecars)), index_s=index_s,
                            encode=accumulated, export=export))
        print(root.name, key, "verified", flush=True)

    for entry in entries:
        entry["archive_bytes"] = Path(entry["archive"]).stat().st_size
        entry["sidecar_bytes"] = sum(Path(item).stat().st_size for item in entry["sidecars"])
        entry["indexed_bytes"] = entry["archive_bytes"] + entry["sidecar_bytes"]
        entry["sha256"] = sha(Path(entry["archive"]))
    (root / "settings.json").write_text(json.dumps(entries, indent=2) + "\n")
    with (root / "storage.tsv").open("w", newline="") as output:
        writer = csv.writer(output, delimiter="\t", lineterminator="\n")
        writer.writerow(["dataset", "key", "archive_bytes", "sidecar_bytes", "indexed_bytes",
                         "encode_s", "index_s", "export_s", "encode_peak_rss_kib"])
        for entry in entries:
            writer.writerow([root.name, *[entry[field] for field in ("key", "archive_bytes", "sidecar_bytes", "indexed_bytes")],
                             entry["encode"]["wall_seconds"], entry["index_s"],
                             entry["export"]["wall_seconds"], entry["encode"]["max_rss_kib"]])


class FullRead(c.Structure):
    _fields_ = [("sequence", c.c_void_p), ("quality", c.c_void_p), ("capacity", c.c_size_t), ("name", c.c_char * 256)]


def full_read(reader, request, binding):
    if reader.sfasta is not None:
        return reader.sfasta.get_sequence_records_by_index([item[0] for item in request])
    lengths = [item[2] for item in request]
    bases = [c.create_string_buffer(length) for length in lengths]
    scores = [c.create_string_buffer(length) for length in lengths]
    full = (FullRead * len(lengths))(*(FullRead(c.addressof(a), c.addressof(b), n)
                                     for a, b, n in zip(bases, scores, lengths, strict=True)))
    native = (binding.Request * len(request))(*(binding.Request(None, item[0], 0) for item in request))
    valid = (c.c_uint8 * len(request))()
    reader.api.cram_query_full(reader.handle, native, len(request), full, valid)
    if not all(valid):
        raise ValueError("CRAM returned a missing full read")
    return [(f.name, None, a.raw, b.raw) for f, a, b in zip(full, bases, scores, strict=True)]


def full_digest(records):
    digest = hashlib.sha256()
    for name, _, seq, quality in records:
        digest.update(bytes(name) + b"\x00")
        digest.update(bytes(seq) + b"\x00")
        digest.update(bytes(quality) + b"\x00")
    return digest.hexdigest()


def make_traces(root, warm_count, cold_count, warm_full, full_batch):
    count = json.loads((root / "input.json").read_text())["records"]
    indices = []
    rng = random.Random(3024)
    for regime, trials in (("warm", warm_count + 5), ("cold", cold_count)):
        for kind, size in (("name-window1", 1), ("name-window128", 128), (f"ordinal-fastq{full_batch}", full_batch)):
            sample_count = warm_full + 5 if regime == "warm" and kind.startswith("ordinal-fastq") else trials
            for i in range(sample_count):
                indices.append((regime, kind, i, rng.sample(range(count), size)))
    needed = {ordinal for *_, batch in indices for ordinal in batch}
    records = {i: row for i, row in enumerate(fastq([root / "normalized.fastq"])) if i in needed}
    traces = []
    for regime, kind, trial, batch in indices:
        requests, windows, full = [], [], []
        for ordinal in batch:
            name, sequence, quality = records[ordinal]
            if kind.startswith("ordinal-fastq"):
                requests.append((ordinal, None, len(sequence), 0))
                full.append((name, None, sequence, quality))
            else:
                start = rng.randrange(len(sequence) - 49)
                requests.append((ordinal, name.decode("ascii"), start, start + 50))
                windows.append(sequence[start:start+50])
        digest = full_digest(full) if full else hashlib.sha256(b"".join(windows)).hexdigest()
        traces.append(dict(regime=regime, kind=kind, trial=trial, requests=requests, sha256=digest))
    target = root / "traces.json"
    target.write_text(json.dumps(traces, separators=(",", ":")) + "\n")
    return traces


def measure(args):
    # Import the bindings after parsing so that normalization and archive
    # construction can run with a plain Python interpreter.
    import retrieve as binding

    if args.traces:
        traces = json.loads(args.traces.read_text())
    else:
        traces = make_traces(args.root, args.warm, args.cold, args.warm_full or args.warm, args.full_batch)
    entries = json.loads((args.root / "settings.json").read_text())
    api = binding.cram_api(args.root)
    api.cram_query_full.argtypes = [c.c_void_p, c.POINTER(binding.Request), c.c_size_t,
                                  c.POINTER(FullRead), c.c_void_p]
    api.cram_query_full.restype = None
    output = args.root / "timings.tsv"
    results = []
    with output.open("w", newline="") as out:
        writer = csv.writer(out, delimiter="\t", lineterminator="\n")
        writer.writerow(["dataset", "key", "cache", "query", "trial", "timed", "elapsed_ms"])

        def record(entry, query, start, reader):
            full = query["kind"].startswith("ordinal-fastq")
            content = full_read(reader, query["requests"], binding) if full else reader.query(query["requests"])
            elapsed = (time.perf_counter_ns() - start) / 1e6
            digest = full_digest(content) if full else hashlib.sha256(content).hexdigest()
            if digest != query["sha256"]:
                raise ValueError(f"incorrect result from {entry['key']} on {query['kind']}")
            timed_row = query["regime"] == "cold" or query["trial"] >= 5
            row = [args.root.name, entry["key"], query["regime"], query["kind"], query["trial"], timed_row, elapsed]
            writer.writerow(row)
            if timed_row:
                results.append(row)

        for entry in entries:
            binding.warm(entry)
            with binding.Reader(entry, api) as reader:
                for query in (item for item in traces if item["regime"] == "warm"):
                    record(entry, query, time.perf_counter_ns(), reader)
            out.flush()
            print(args.root.name, entry["key"], "warm verified", flush=True)

        # Rotate run order between cold trials to distribute time-varying I/O.
        # Filesystem-cache checks and result validation are outside the timer.
        for query in (item for item in traces if item["regime"] == "cold"):
            shift = query["trial"] % len(entries)
            for entry in entries[shift:] + entries[:shift]:
                binding.cold(entry)
                start = time.perf_counter_ns()
                with binding.Reader(entry, api) as reader:
                    record(entry, query, start, reader)
            out.flush()
            print(args.root.name, query["kind"], "cold trial", query["trial"] + 1, "verified", flush=True)

    grouped = {}
    for corpus, key, regime, query, trial, timed_row, elapsed in results:
        grouped.setdefault((corpus, key, regime, query), []).append(elapsed)
    with (args.root / "retrieval.tsv").open("w", newline="") as output:
        writer = csv.writer(output, delimiter="\t", lineterminator="\n")
        writer.writerow(["dataset", "key", "cache", "query", "trials", "median_ms", "p95_ms", "max_ms"])
        for key, samples in grouped.items():
            p95 = sorted(samples)[math.ceil(0.95 * len(samples)) - 1] if key[2] == "warm" and len(samples) >= 20 else ""
            writer.writerow([*key, len(samples), statistics.median(samples), p95, max(samples)])


def cli():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    norm = commands.add_parser("normalize")
    norm.add_argument("root", type=Path)
    norm.add_argument("records", type=int)
    norm.add_argument("provenance")
    norm.add_argument("sources", type=Path, nargs="+")
    encode = commands.add_parser("build")
    encode.add_argument("root", type=Path)
    encode.add_argument("sfa", type=Path)
    encode.add_argument("profile", type=Path)
    encode.add_argument("--modes", nargs="+", choices=MODES, default=list(MODES),
                        help="SFASTA settings to build, in measurement order")
    encode.add_argument("--slices", nargs="+", type=int, default=[256, 1000])
    encode.add_argument("--resume", action="store_true", help="reuse and revalidate already encoded archives")
    retrieval = commands.add_parser("query")
    retrieval.add_argument("root", type=Path)
    retrieval.add_argument("--traces", type=Path, help="replay saved requests and expected SHA-256 digests")
    retrieval.add_argument("--warm", type=int, default=40)
    retrieval.add_argument("--warm-full", type=int)
    retrieval.add_argument("--full-batch", type=int, default=128)
    retrieval.add_argument("--cold", type=int, default=5)
    args = parser.parse_args()
    {"normalize": normalize, "build": build, "query": measure}[args.command](args)


if __name__ == "__main__":
    cli()

#!/usr/bin/env python3
"""Exercise a compiled CRAM benchmark helper against FASTQ and stored traces."""

import argparse
import ctypes as c
import hashlib
import json
import subprocess
import tempfile
from pathlib import Path

import retrieve as binding
from paper_benchmark import FullRead, fastq, full_digest, full_read


def load_api(helper):
    api = c.CDLL(str(helper))
    api.cram_build_ordinals.argtypes = [c.c_char_p] * 2
    api.cram_build_names.argtypes = [c.c_char_p] * 3
    api.cram_reader_open.argtypes = [c.c_char_p] * 3
    api.cram_reader_open.restype = c.c_void_p
    api.cram_reader_close.argtypes = [c.c_void_p]
    api.cram_query.argtypes = [
        c.c_void_p, c.POINTER(binding.Request), c.c_size_t, c.c_size_t,
        c.c_void_p, c.c_void_p,
    ]
    api.cram_query_full.argtypes = [
        c.c_void_p, c.POINTER(binding.Request), c.c_size_t,
        c.POINTER(FullRead), c.c_void_p,
    ]
    for method in (
        api.cram_build_ordinals, api.cram_build_names, api.cram_reader_close,
        api.cram_query, api.cram_query_full,
    ):
        method.restype = None
    return api


def build_fixture(root, api):
    source = root / "reads.fastq"
    bases = b"ACGTN"
    with source.open("wb") as output:
        for ordinal in range(1301):
            name = f"read-{ordinal:04d}".encode()
            length = 50 + ordinal % 97
            sequence = bytes(bases[(ordinal + i) % len(bases)] for i in range(length))
            quality = bytes(33 + (i + 11 * ordinal) % 94 for i in range(length))
            output.write(b"\n".join((b"@" + name, sequence, b"+", quality)) + b"\n")
    archive = root / "reads.cram"
    ordinal = root / "reads.ord"
    names = root / "reads.name"
    subprocess.run([
        "samtools", "import", "-0", source, "-O",
        "CRAM,version=3.1,seqs_per_slice=256,slices_per_container=1", "-o", archive,
    ], check=True, timeout=30)
    api.cram_build_ordinals(bytes(archive), bytes(ordinal))
    api.cram_build_names(bytes(archive), bytes(ordinal), bytes(names))
    return source, {
        "format": "cram", "mode": "name", "archive": archive,
        "sidecars": [ordinal, names],
    }


def test_fixture(api):
    with tempfile.TemporaryDirectory(prefix="sfasta-cram-driver-") as temporary:
        source, setting = build_fixture(Path(temporary), api)
        rows = list(fastq([source]))
        indices = (1300, 256, 0, 511, 512, 0, 768, 1280)
        requests, expected = [], []
        for ordinal in indices:
            name, sequence, _ = rows[ordinal]
            start = len(sequence) - binding.WIDTH
            requests.append((ordinal, name.decode(), start, len(sequence)))
            expected.append(sequence[start:])

        missing_ordinal = len(rows)
        requests.append((missing_ordinal, "missing", 0, binding.WIDTH))
        name, sequence, _ = rows[-1]
        requests.append((len(rows) - 1, name.decode(), len(sequence), len(sequence) + binding.WIDTH))
        expected.extend([None, None])
        with binding.Reader(setting, api) as reader:
            assert reader.query(requests, validate_missing=True) == expected
            assert reader.query([], validate_missing=True) == []
            full = [(ordinal, None, len(rows[ordinal][1]), 0) for ordinal in indices]
            assert full_read(reader, full, binding) == [
                (rows[i][0], None, rows[i][1], rows[i][2]) for i in indices
            ]
        ordinal_only = setting | {"mode": "ordinal", "sidecars": setting["sidecars"][:1]}
        with binding.Reader(ordinal_only, api) as reader:
            assert reader.query(requests, validate_missing=True) == expected


def trace_digest(reader, trace):
    requests = trace["requests"]
    if trace["kind"].startswith("ordinal-fastq"):
        return full_digest(full_read(reader, requests, binding))
    return hashlib.sha256(reader.query(requests)).hexdigest()


def test_smoke(api, root):
    entries = json.loads((root / "settings.json").read_text())
    setting = next(entry for entry in entries if entry["format"] == "cram")
    traces = json.loads((root / "traces.json").read_text())
    with binding.Reader(setting, api) as reader:
        for trace in traces:
            assert trace_digest(reader, trace) == trace["sha256"], trace["kind"]
    print(f"{len(traces)} stored smoke traces matched")


def test_collision(api, root):
    collision = json.loads((root / "screen-check.json").read_text())
    miss, present = (collision[key] for key in ("collision_name", "present_name"))
    source = root / "normalized.fastq"
    count = json.loads((root / "input.json").read_text())["records"]
    ordinal, sequence = next(
        (ordinal, row[1])
        for ordinal, row in enumerate(fastq([source]))
        if row[0] == present.encode()
    )
    entries = json.loads((root / "settings.json").read_text())
    for setting in entries:
        if setting["format"] != "cram" or setting["mode"] != "name":
            continue
        requests = [
            (ordinal, present, 0, binding.WIDTH),
            (count, miss, 0, binding.WIDTH),
            (ordinal, present, 0, binding.WIDTH),
        ]
        with binding.Reader(setting, api) as reader:
            expected = sequence[:binding.WIDTH]
            assert reader.query(requests, validate_missing=True) == [expected, None, expected]
    print("Stored name fingerprint collision was rejected")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("helper", type=Path)
    parser.add_argument("--smoke", type=Path)
    parser.add_argument("--collision-screen", type=Path)
    args = parser.parse_args()
    api = load_api(args.helper.resolve())
    test_fixture(api)
    print("Synthetic CRAM windows and complete reads matched FASTQ")
    if args.smoke:
        test_smoke(api, args.smoke)
    if args.collision_screen:
        test_collision(api, args.collision_screen)


if __name__ == "__main__":
    main()

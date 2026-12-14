"""Exercise sparse, dense and negative public ID lookups against source-derived ordinals."""
import argparse
import csv
from hashlib import sha256
import ctypes
import mmap
import os
from pathlib import Path
import random
from struct import pack
import sys

PASS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PASS / "masked"))
from bench_queries import fasta_records, fastq_records, measure


def manifests(ds, inputs, work):
    fastq = ds == "short"
    with (inputs / (ds + (".fq" if fastq else ".fa"))).open("rb") as source:
        names = [row[0][1:].split()[0] for row in
                 (fastq_records(source) if fastq else fasta_records(source))]
    rng = random.Random(237)
    for shape, count in [("single", 1), ("mixed", 256), ("dense", 4096), ("miss", 256)]:
        path = work / f"{ds}.{shape}.tsv"
        digest = sha256()
        with path.open("wb") as out:
            for i in range(count):
                ordinal = rng.randrange(len(names))
                name = names[ordinal]
                if shape == "miss" or (count > 1 and i % 11 == 0):
                    ordinal, name = 0xffffffff, f"__absent_{i}__".encode()
                out.write(b"%d\t%s\t0\t1\n" % (ordinal, name))
                digest.update(pack("<I", ordinal))
        yield shape, path, digest.hexdigest()


def evict_archive(path):
    # Evict this scratch file only. Use mincore to record what the kernel
    # actually kept resident before starting the process that opens it.
    with path.open("rb") as stream:
        os.fsync(stream.fileno())
        os.posix_fadvise(stream.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        with mmap.mmap(stream.fileno(), 0, access=mmap.ACCESS_COPY) as mapped:
            pages = (len(mapped) + mmap.PAGESIZE - 1) // mmap.PAGESIZE
            vec = (ctypes.c_ubyte * pages)()
            address = ctypes.addressof(ctypes.c_char.from_buffer(mapped))
            libc = ctypes.CDLL(None, use_errno=True)
            if libc.mincore(ctypes.c_void_p(address), ctypes.c_size_t(len(mapped)), vec):
                raise OSError(ctypes.get_errno(), "mincore")
            return sum(v & 1 for v in vec), pages


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for arg in ("inputs", "previous", "candidate", "old_probe", "new_probe", "work", "output"):
        p.add_argument(arg, type=Path)
    p.add_argument("--cold", action="store_true", help="evict archive data pages on Linux before every request list")
    p.add_argument("--cpu", default="16")
    p.add_argument("--runs", type=int, default=11)
    args = p.parse_args()
    args.work.mkdir(parents=True, exist_ok=True)
    jobs = [(ds, shape, op, path, digest) for ds in ("short", "protein")
            for shape, path, digest in manifests(ds, args.inputs, args.work)
            for op in ("scalar-index", "index")]
    with args.output.open("x", newline="") as out:
        writer = csv.writer(out, lineterminator="\n")
        columns = ["dataset", "shape", "operation", "layout", "round", "ms"]
        writer.writerow(columns + (["resident_pages", "archive_pages"] if args.cold else []))
        for trial in range(args.runs + 1):
            tasks = jobs.copy()
            random.Random(234 + trial).shuffle(tasks)
            for i, (ds, shape, op, path, digest) in enumerate(tasks):
                pair = [("previous", args.previous, args.old_probe), ("candidate", args.candidate, args.new_probe)]
                for label, folder, probe in (pair if (i + trial) % 2 else reversed(pair)):
                    archive = folder / (ds + ".sfasta")
                    pages = evict_archive(archive) if args.cold else ()
                    ms = measure(None, probe, archive, op, path, digest, args.cpu)
                    writer.writerow([ds, shape, op, label, trial, round(ms, 6), *pages])
            out.flush()


if __name__ == "__main__":
    main()

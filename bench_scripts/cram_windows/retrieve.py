#!/usr/bin/env python3
"""Replay identical requests against the SFASTA and indexed CRAM readers."""
import argparse
from collections import defaultdict
import csv
import ctypes as c
import hashlib
import json
import math
import os
from pathlib import Path
import random
import re
import statistics
import subprocess
import sys
import time

import sfasta

WIDTH = 50
WARM_TRIALS = 30
COLD_TRIALS = 5
SHAPES = [('scattered', 1), ('scattered', 128), ('scattered', 4096), ('clustered', 128)]


def sha(payload):
    return hashlib.sha256(payload).hexdigest()


def write_tsv(path, rows):
    rows = list(rows)
    if not rows:
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    staging = path.with_suffix('.partial')
    with staging.open('w', newline='') as output:
        writer = csv.DictWriter(output, fieldnames=list(rows[0]), delimiter='\t', lineterminator='\n')
        writer.writeheader()
        writer.writerows(rows)
    staging.replace(path)


def sample_ordinals(rng, count, pattern, size):
    if pattern == 'clustered':
        first = rng.randrange(count - 256 + 1)
        return rng.sample(range(first, first + 256), size)
    return rng.sample(range(count), size)


def sample_batches(rng, count):
    batches = []
    for pattern, size in SHAPES:
        trials = [('warm', WARM_TRIALS)]
        if pattern == 'scattered' and size <= 128:
            trials.append(('cold', COLD_TRIALS))
        for regime, repeats in trials:
            batches.extend((pattern, size, regime, trial, sample_ordinals(rng, count, pattern, size))
                           for trial in range(repeats))
    return batches


def read_requested_sequences(path, count, needed):
    records = {}
    bases = 0
    with path.open('rb') as source:
        for ordinal in range(count):
            name = source.readline()
            sequence = source.readline().rstrip(b'\n')
            source.readline()  # Separator
            source.readline()  # Quality
            bases += len(sequence)
            if ordinal not in needed:
                continue
            if len(sequence) < WIDTH:
                raise ValueError(f'pilot read {ordinal} has fewer than {WIDTH} bases')
            records[ordinal] = (name[1:].rstrip(b'\n').decode(), sequence)
    return records, bases


def materialize_batches(rng, batches, records):
    result = []
    for pattern, size, regime, trial, indices in batches:
        requests, expected = [], bytearray()
        for index in indices:
            name, sequence = records[index]
            start = rng.randrange(len(sequence) - WIDTH + 1)
            requests.append((index, name, start, start + WIDTH))
            expected.extend(sequence[start:start + WIDTH])
        result.append({'pattern': pattern, 'count': size, 'regime': regime, 'trial': trial,
                       'digest': sha(expected), 'requests': requests})
    return result


def manifests(root):
    target = root / 'requests.json'
    if target.is_file():
        return json.loads(target.read_text())
    count = json.loads((root / 'input.json').read_text())['records']
    rng = random.Random(3024)
    batches = sample_batches(rng, count)
    needed = {ordinal for *_, indices in batches for ordinal in indices}
    records, bases = read_requested_sequences(root / 'normalized.fastq', count, needed)
    result = materialize_batches(rng, batches, records)
    target.write_text(json.dumps(result, separators=(',', ':')) + '\n')
    (root / 'query-input.json').write_text(json.dumps({'bases': bases, 'window': WIDTH, 'seed': 3024}) + "\n")
    (root / 'requests.sha256').write_text(f'{sha(target.read_bytes())}  {target.name}\n')
    return result


class Request(c.Structure):
    _fields_ = [('name', c.c_char_p), ('ordinal', c.c_uint64), ('start', c.c_uint32)]


def cram_api(root):
    library = c.CDLL(str(root.parent / 'cram_windows.so'))
    library.cram_reader_open.argtypes = [c.c_char_p] * 3
    library.cram_reader_open.restype = c.c_void_p
    library.cram_reader_close.argtypes = [c.c_void_p]
    library.cram_reader_close.restype = None
    library.cram_query.argtypes = [c.c_void_p, c.POINTER(Request), c.c_size_t, c.c_size_t, c.c_void_p, c.c_void_p]
    library.cram_query.restype = None
    return library


class Reader:
    def __init__(self, setting, api):
        self.setting = setting
        self.api = api
        self.handle = None
        self.sfasta = None

    def __enter__(self):
        archive = self.setting['archive']
        if self.setting['format'] == 'cram':
            ordinal, *names = self.setting['sidecars']
            self.handle = self.api.cram_reader_open(os.fsencode(archive), os.fsencode(ordinal),
                                                     os.fsencode(names[0]) if names else None)
        else:
            self.sfasta = sfasta.Sfasta(archive, io_backend='pread')
        return self

    def __exit__(self, *exc):
        if self.handle is not None:
            self.api.cram_reader_close(self.handle)
            self.handle = None
        self.sfasta = None

    def query(self, requests, validate_missing=False):
        names = self.setting['mode'] == 'name'
        if self.handle is None:
            if names:
                result = self.sfasta.get_sequence_slices_parallel([(name, start, end) for _, name, start, end in requests], threads=4)
            else:
                result = self.sfasta.get_sequence_slices_by_index_parallel([(ordinal, start, end) for ordinal, _, start, end in requests], threads=4)
            return result if validate_missing else b''.join(result)
        count = len(requests)
        native = (Request * count)(*(Request(name.encode() if names else None, ordinal, start)
                                     for ordinal, name, start, _ in requests))
        output = c.create_string_buffer(count * WIDTH)
        valid = (c.c_uint8 * count)()
        self.api.cram_query(self.handle, native, count, WIDTH, output, valid)
        if validate_missing:
            return [output.raw[i * WIDTH:(i + 1) * WIDTH] if present else None for i, present in enumerate(valid)]
        if b'\0' in bytes(valid):
            raise ValueError('CRAM returned a missing request')
        return output.raw


def settings(root):
    return json.loads((root / 'settings.json').read_text())


def test_screen(root, api):
    batches = manifests(root)
    trial = next(batch for batch in batches if batch['count'] == 128)
    reference = next(entry for entry in settings(root) if entry['key'] == 'sfa-archive-dna-name')
    items = trial['requests'][:5]
    # Find a missing name that really triggers a fingerprint hit, using the same hash.
    xxh3 = c.CDLL('libxxhash.so.0').XXH3_64bits
    xxh3.argtypes = [c.c_char_p, c.c_size_t]
    xxh3.restype = c.c_uint64
    bucket_count = 1024  # next power of two above 100,000 / 128
    mask = (bucket_count - 1) | (0xffff << 48)
    matches = {xxh3(name.encode(), len(name.encode())) & mask: (ordinal, name, start, end)
               for ordinal, name, start, end in trial['requests']}
    for number in range(20_000_000):
        miss = f'__sfasta_cram_collision_{number}'
        match = xxh3(miss.encode(), len(miss)) & mask
        if match in matches:
            _, first_name, start, end = matches[match]
            break
    else:
        raise ValueError('did not find a fingerprint collision')
    if f'@{miss}\n'.encode() in (root / 'normalized.fastq').read_bytes():
        raise ValueError('collision name is present in the corpus')
    requests = [items[4], items[0], (100000, miss, start, end), items[1], items[0]]
    with Reader(reference, api) as reader:
        expected = reader.query(requests, validate_missing=True)
    assert expected[2] is None and expected[1] == expected[4]
    for entry in settings(root):
        with Reader(entry, api) as reader:
            assert sha(reader.query(trial['requests'])) == trial['digest'], entry['key']
            assert reader.query(requests, validate_missing=True) == expected, entry['key']
    (root / 'screen-check.json').write_text(json.dumps({'collision_name': miss, 'present_name': first_name,
                                                       'checks': ['order', 'repeat', 'miss', 'SHA-256']}) + '\n')
    print('Screen passed, including a real name fingerprint collision.', flush=True)


def cache_paths(setting):
    return [setting['archive'], *setting.get('sidecars', [])]


def warm(setting):
    for path in cache_paths(setting):
        with open(path, 'rb') as data:
            while data.read(4 * 1024 * 1024):
                pass


def cold(setting):
    paths = cache_paths(setting)
    for _ in range(3):
        for path in paths:
            with open(path, 'rb') as data:
                os.posix_fadvise(data.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        result = subprocess.check_output(['fincore', '-bno', 'RES', *paths], text=True)
        resident = tuple(int(value) for value in result.split())
        if len(resident) == len(paths) and not any(resident):
            return resident
    raise ValueError(f'could not establish cold archive and index pages: {paths}: {resident}')


def replay(root, setting, api, phase):
    cases = [case for case in manifests(root) if case['regime'] == phase]
    results, opens = [], []

    def measure(reader, case):
        start = time.perf_counter_ns()
        output = reader.query(case['requests'])
        elapsed = (time.perf_counter_ns() - start) / 1e6
        if sha(output) != case['digest']:
            raise ValueError(f'query digest mismatch for {setting["key"]} {case["pattern"]} {case["count"]} {case["trial"]}')
        results.append({field: case[field] for field in ('pattern', 'count', 'regime', 'trial', 'digest')}
                       | {'latency_ms': elapsed})

    def opening():
        start = time.perf_counter_ns()
        reader = Reader(setting, api).__enter__()
        opens.append((time.perf_counter_ns() - start) / 1e6)
        return reader

    if phase == 'warm':
        warm(setting)
        # Measure open costs separately from the persistent reader trial.
        for _ in range(30):
            opening().__exit__(None, None, None)
        order = list(cases)
        random.Random(97).shuffle(order)
        reader = opening()
        try:
            for case in order:
                measure(reader, case)
        finally:
            reader.__exit__(None, None, None)
    else:
        for case in cases:
            resident = cold(setting)
            reader = opening()
            try:
                measure(reader, case)
                results[-1]['pre_open_resident_bytes'] = sum(resident)
            finally:
                reader.__exit__(None, None, None)
    write_tsv(root / phase / f'{setting["key"]}.tsv', results)
    write_tsv(root / phase / f'{setting["key"]}.open.tsv',
              [{'trial': i, 'open_ms': value} for i, value in enumerate(opens)])


def trace_query(root, setting, api):
    trial = next(case for case in manifests(root) if (case['regime'], case['pattern'], case['count']) == ('warm','scattered',128))
    with Reader(setting, api) as reader:
        assert sha(reader.query(trial['requests'])) == trial['digest']


def load_rows(path):
    with path.open() as source:
        return list(csv.DictReader(source, delimiter='\t'))


def p95(values):
    return sorted(values)[math.ceil(0.95 * len(values)) - 1]


def summaries(root, phase):
    result = []
    for setting in settings(root):
        path = root / phase / f'{setting["key"]}.tsv'
        if not path.exists():
            continue
        groups = defaultdict(list)
        for row in load_rows(path):
            groups[row['pattern'], int(row['count'])].append(float(row['latency_ms']))
        opens = [float(row['open_ms']) for row in load_rows(path.with_suffix('.open.tsv'))]
        if phase == 'warm':
            opens.pop()  # the persistent query handle
        rss = int(path.with_suffix('.rss').read_text().strip())
        for (pattern, count), values in sorted(groups.items()):
            result.append({'key': setting['key'], 'format': setting['format'], 'mode': setting['mode'],
                           'pattern': pattern, 'count': count, 'total_bytes': setting['archive_bytes'] + setting['index_bytes'],
                           'samples': len(values), 'median_ms': statistics.median(values),
                           'p95_ms': p95(values) if phase == 'warm' else '',
                           'open_median_ms': statistics.median(opens), 'peak_rss_kib': rss})
    write_tsv(root / f'{phase}-summary.tsv', result)
    return result


def frontier(rows):
    candidates = [row for row in rows if (row['pattern'], row['count']) == ('scattered', 128)]
    return {row['key'] for row in candidates if not any(
        row['format'] == peer['format'] and row['mode'] == peer['mode']
        and (peer['total_bytes'], peer['median_ms']) != (row['total_bytes'], row['median_ms'])
        and peer['total_bytes'] <= row['total_bytes'] and peer['median_ms'] <= row['median_ms']
        for peer in candidates)}


def trace_sizes(path):
    total = 0
    pending = set()
    for line in path.read_text().splitlines():
        pid = line.split(maxsplit=1)[0]
        if 'unfinished ...' in line:
            pending.add(pid)
        elif 'resumed>' not in line or pid in pending:
            pending.discard(pid)
            match = re.search(r' = (\d+)$', line)
            if match:
                total += int(match[1])
    return total


def run_all(root):
    entries = settings(root)
    random.Random(427).shuffle(entries)
    manifests(root)
    for phase in ('warm', 'cold', 'trace'):
        directory = root / phase
        directory.mkdir(exist_ok=True)
        selected = frontier(summaries(root, 'warm')) if phase == 'cold' else None
        for setting in entries:
            key = setting['key']
            if selected is not None and key not in selected:
                continue
            done = directory / f'{key}.done'
            if done.exists():
                continue
            command = [sys.executable, '-B', __file__, str(root), phase, key]
            print(f'{phase} {key}', flush=True)
            if phase == 'trace':
                output = directory / f'{key}.strace'
                command = ['strace', '-fqq', '-s', '0', '-yy', '-e', 'trace=read,readv,pread64,preadv,preadv2',
                           '-P', setting['archive'], '-o', output, *command]
            else:
                command = ['/usr/bin/time', '-f', '%M', '-o', directory / f'{key}.rss', *command]
            with (root / 'commands.jsonl').open('a') as log:
                print(json.dumps(list(map(str, command))), file=log)
            subprocess.run(command, check=True)
            done.touch()
        if phase != 'trace':
            summaries(root, phase)
    write_tsv(root / 'read-amplification.tsv',
              [{'key': s['key'], 'archive_read_syscall_bytes': trace_sizes(root / 'trace' / f'{s["key"]}.strace'),
                'returned_bases': 128 * WIDTH} for s in entries])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root', type=Path)
    parser.add_argument('phase', choices=('screen', 'all', 'warm', 'cold', 'trace'))
    parser.add_argument('key', nargs='?')
    args = parser.parse_args()
    root = args.root.resolve()
    if args.phase == 'all':
        run_all(root)
        return
    api = cram_api(root)
    if args.phase == 'screen':
        test_screen(root, api)
        return
    entry = next(s for s in settings(root) if s['key'] == args.key)
    if args.phase == 'trace':
        trace_query(root, entry, api)
    else:
        replay(root, entry, api, args.phase)


if __name__ == '__main__':
    main()

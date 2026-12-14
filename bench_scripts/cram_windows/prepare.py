#!/usr/bin/env python3
"""Build and validate the lossless archives and CRAM sidecars for the pilot."""
import argparse
import csv
import ctypes
import hashlib
import json
from pathlib import Path
import subprocess

REPO = Path(__file__).resolve().parents[2]
SFASTA = {
    'sfa-default': [],
    'sfa-archive-dna': ['--archive-dna'],
    'sfa-archive-dna-random': ['--archive-dna', '--rg-random'],
    'sfa-archive-xz': ['--archive-xz'],
}
CRAM = {
    'cram-256': (256, None),
    'cram-1000': (1000, None),
    'cram-10000': (10000, None),
    'cram-10000-level9': (10000, 9),
}


def sha(path):
    with path.open('rb') as source:
        return hashlib.file_digest(source, 'sha256').hexdigest()


def normalize(source, output, limit):
    seen, skipped = set(), 0
    with source.open('rb') as src, output.open('wb') as dst:
        while len(seen) < limit:
            label = src.readline().split(maxsplit=1)
            sequence = src.readline().rstrip(b'\r\n')
            separator = src.readline().rstrip(b'\r\n')
            quality = src.readline().rstrip(b'\r\n')
            if not (label and label[0].startswith(b'@') and separator.startswith(b'+') and len(sequence) == len(quality)):
                raise ValueError(f'malformed or incomplete FASTQ after {len(seen)} distinct reads')
            if label[0] in seen:
                skipped += 1
                continue
            seen.add(label[0])
            dst.write(b'\n'.join([label[0], sequence, b'+', quality]) + b'\n')
    return {'source': str(source), 'records': limit, 'skipped_duplicate_ids': skipped,
            'bytes': output.stat().st_size, 'sha256': sha(output)}


def record_command(root, command):
    with (root / 'commands.jsonl').open('a') as log:
        print(json.dumps([str(part) for part in command]), file=log)


def timed(root, command, log_path):
    record_command(root, command)
    resource = log_path.with_suffix('.time')
    with log_path.open('wb') as errors:
        subprocess.run(['/usr/bin/time', '-f', '%e\t%U\t%S\t%M', '-o', resource, *command],
                       stdout=subprocess.DEVNULL, stderr=errors, check=True)
    wall, user, system, rss = resource.read_text().strip().split('\t')
    return {'wall_seconds': float(wall), 'user_seconds': float(user),
            'system_seconds': float(system), 'max_rss_kib': int(rss)}


def verify(root, command, digest, log_path):
    record_command(root, command)
    with log_path.open('wb') as errors, subprocess.Popen(command, stdout=subprocess.PIPE, stderr=errors) as proc:
        observed = hashlib.file_digest(proc.stdout, 'sha256').hexdigest()
        if proc.wait() or observed != digest:
            raise ValueError(f'FASTQ round-trip mismatch: {command[0]} {observed} != {digest}')


def build_sfasta_settings(root, input_path, log, binary, expected, screen):
    configurations = ('sfa-archive-dna',) if screen else SFASTA
    for setting in configurations:
        flags = SFASTA[setting]
        for mode in ('ordinal', 'name'):
            key = f'{setting}-{mode}'
            archive = root / f'{key}.sfasta'
            flags_mode = [*flags, '--noindex'] if mode == 'ordinal' else flags
            encode = timed(root, [binary, 'convert', '--threads', '4', *flags_mode, '--output', archive, input_path], log / f'{key}.encode.log')
            decode = [binary, 'view', '--threads', '4', '--fastq', '--no-wrap', archive]
            verify(root, decode, expected, log / f'{key}.verify.log')
            export = [timed(root, decode, log / f'{key}.export-{i}.log') for i in range(3)] if not screen else []
            yield {
                'format': 'sfasta', 'setting': setting, 'key': key, 'mode': mode,
                'archive': str(archive), 'archive_bytes': archive.stat().st_size,
                'sha256': sha(archive), 'index_bytes': 0, 'encode': encode,
                'index_build': None, 'export': export,
            }
            print(f'{key} verified', flush=True)


def build_cram_settings(root, input_path, log, helper, expected, screen, setting):
    slice_records, level = CRAM[setting]
    archive = root / f'{setting}.cram'
    options = f'CRAM,version=3.1,seqs_per_slice={slice_records},slices_per_container=1'
    if level is not None:
        options += f',level={level}'
    encode = timed(root, ['samtools', 'import', '-@', '3', '-0', input_path, '-O', options, '-o', archive], log / f'{setting}.encode.log')
    decode = ['samtools', 'fastq', '-n', '-@', '3', archive]
    verify(root, decode, expected, log / f'{setting}.verify.log')
    export = [timed(root, decode, log / f'{setting}.export-{i}.log') for i in range(3)] if not screen else []
    ordinal = archive.with_suffix('.ord')
    name = archive.with_suffix('.name')
    ord_build = timed(root, ['python3', __file__, 'index', helper, archive, ordinal], log / f'{setting}.ordinal.log')
    name_build = timed(root, ['python3', __file__, 'index', helper, archive, ordinal, name], log / f'{setting}.name.log')
    digest = sha(archive)
    archive_bytes = archive.stat().st_size
    ordinal_bytes = ordinal.stat().st_size
    name_bytes = name.stat().st_size
    for mode in ('ordinal', 'name'):
        sidecars = [ordinal, name] if mode == 'name' else [ordinal]
        yield {
            'format': 'cram', 'setting': setting, 'key': f'{setting}-{mode}',
            'mode': mode, 'archive': str(archive), 'archive_bytes': archive_bytes,
            'sha256': digest, 'sidecars': [str(path) for path in sidecars],
            'index_bytes': ordinal_bytes + (name_bytes if mode == 'name' else 0),
            'encode': encode, 'index_build': [ord_build, name_build] if mode == 'name' else [ord_build],
            'export': export,
        }
    print(f'{setting} verified', flush=True)


def write_settings(root, settings):
    (root / 'settings.json').write_text(json.dumps(settings, indent=2) + '\n')
    with (root / 'storage.tsv').open('w', newline='') as output:
        writer = csv.writer(output, delimiter='\t', lineterminator='\n')
        writer.writerow(['key', 'archive_bytes', 'sidecar_bytes', 'total_bytes', 'encode_s', 'index_s', 'encode_peak_rss_kib', 'index_peak_rss_kib'])
        for setting in settings:
            index = setting['index_build']
            writer.writerow([setting['key'], setting['archive_bytes'], setting['index_bytes'],
                             setting['archive_bytes'] + setting['index_bytes'], setting['encode']['wall_seconds'],
                             sum(r['wall_seconds'] for r in index) if index else '', setting['encode']['max_rss_kib'],
                             max(r['max_rss_kib'] for r in index) if index else ''])


def make_dataset(root, source, records, screen):
    input_path = root / 'normalized.fastq'
    # Preserve the canonical input for reruns and make the input identity explicit.
    provenance = normalize(source, input_path, records)
    (root / 'input.json').write_text(json.dumps(provenance, indent=2) + '\n')
    log = root / 'builds'
    log.mkdir(exist_ok=True)
    binary = REPO / 'target/release/sfa'
    helper = root.parent / 'cram_windows.so'
    expected = provenance['sha256']
    settings = list(build_sfasta_settings(root, input_path, log, binary, expected, screen))
    configurations = ('cram-256', 'cram-10000') if screen else CRAM
    for setting in configurations:
        settings.extend(build_cram_settings(root, input_path, log, helper, expected, screen, setting))
    write_settings(root, settings)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    sub = cli.add_subparsers(dest='mode', required=True)
    index = sub.add_parser('index')
    for argument in ('helper', 'archive', 'ordinal'):
        index.add_argument(argument, type=Path)
    index.add_argument('name', type=Path, nargs='?')
    prep = sub.add_parser('prepare')
    prep.add_argument('root', type=Path)
    prep.add_argument('source', type=Path)
    prep.add_argument('records', type=int)
    prep.add_argument('--screen', action='store_true')
    args = cli.parse_args()
    if args.mode == 'index':
        library = ctypes.CDLL(str(args.helper))
        method = library.cram_build_names if args.name else library.cram_build_ordinals
        values = [bytes(args.archive), bytes(args.ordinal)]
        if args.name:
            values.append(bytes(args.name))
        method.argtypes = [ctypes.c_char_p] * len(values)
        method.restype = None
        method(*values)
    else:
        args.root.mkdir(parents=True, exist_ok=True)
        make_dataset(args.root.resolve(), args.source, args.records, args.screen)


if __name__ == '__main__':
    main()

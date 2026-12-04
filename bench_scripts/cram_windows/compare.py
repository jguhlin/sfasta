#!/usr/bin/env python3
"""Report storage, sequential export, and matched-budget retrieval from the raw trials."""
import argparse
import csv
import json
from pathlib import Path
import statistics


def rows(path):
    with path.open() as stream:
        return list(csv.DictReader(stream, delimiter='\t'))


def write(path, records):
    with path.open('w', newline='') as output:
        writer = csv.DictWriter(output, delimiter='\t', lineterminator='\n', fieldnames=list(records[0]))
        writer.writeheader()
        writer.writerows(records)


def compare(root):
    timing = [dict(row, regime=phase, total_bytes=int(row['total_bytes']),
                   median_ms=float(row['median_ms']))
              for phase in ('warm', 'cold') for row in rows(root / f'{phase}-summary.tsv')]
    comparisons = []
    for target in timing:
        peers = [p for p in timing if p['format'] != target['format'] and all(
            p[tag] == target[tag] for tag in ('regime', 'mode', 'pattern', 'count'))]
        size_match = min((p for p in peers if p['total_bytes'] <= target['total_bytes']),
                         key=lambda p: (p['median_ms'], p['total_bytes']), default=None)
        time_match = min((p for p in peers if p['median_ms'] <= target['median_ms']),
                         key=lambda p: (p['total_bytes'], p['median_ms']), default=None)
        comparisons.append({
            'regime': target['regime'], 'mode': target['mode'], 'pattern': target['pattern'],
            'windows': target['count'], 'key': target['key'], 'total_bytes': target['total_bytes'],
            'median_ms': target['median_ms'], 'p95_ms': target['p95_ms'],
            'fastest_peer_at_or_below_size': size_match['key'] if size_match else '',
            'peer_median_ms': size_match['median_ms'] if size_match else '',
            'smallest_peer_at_or_below_latency': time_match['key'] if time_match else '',
            'peer_total_bytes': time_match['total_bytes'] if time_match else '',
        })
    write(root / 'matched-budgets.tsv', comparisons)
    settings = json.loads((root / 'settings.json').read_text())
    provenance = json.loads((root / 'input.json').read_text())
    bases = json.loads((root / 'query-input.json').read_text())['bases']
    results = []
    for setting in settings:
        exports = setting['export']
        elapsed = statistics.median(run['wall_seconds'] for run in exports)
        size = setting['archive_bytes'] + setting['index_bytes']
        results.append({'key': setting['key'], 'total_bytes': size, 'bytes_per_base': size / bases,
                        'export_median_s': elapsed, 'export_reads_s': provenance['records'] / elapsed,
                        'export_uncompressed_mb_s': provenance['bytes'] / 1e6 / elapsed,
                        'export_peak_rss_kib': max(run['max_rss_kib'] for run in exports)})
    write(root / 'export-summary.tsv', results)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root', type=Path)
    compare(parser.parse_args().root)

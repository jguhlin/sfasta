#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 1 ]]; then
    echo "Usage: $0 <fasta> [threads=14] [query_runs=10]"
    echo "Optional env vars:"
    echo "  BLOCK_SIZES_OVERRIDE=\"64 128 256 ...\""
    echo "  QUERY_IDS=\"id1 id2 ...\""
    echo "  QUERY_IDS_FILE=<file>"
    echo "  CONVERT_RUNS=<runs> (default 3)"
    exit 1
fi

FASTA="${1}"
THREADS="${2:-14}"
RUNS="${3:-10}"
CONVERT_RUNS="${CONVERT_RUNS:-3}"
SFA_BIN="${SFA_BIN:-./target/release/sfa}"

if [[ ! -x "${SFA_BIN}" ]]; then
    echo "sfa binary not found at ${SFA_BIN}. Building release binary..."
    cargo build --release -p sfa
fi

if ! command -v hyperfine >/dev/null; then
    echo "hyperfine is required for benchmarking"
    exit 1
fi

extract_hyperfine_metric() {
    local csv_file="$1"
    local key="$2"
    python3 - "$csv_file" "$key" <<'PY'
import csv
import sys

path, key = sys.argv[1], sys.argv[2]

with open(path, newline="") as f:
    rows = csv.DictReader(f)
    row = next(rows, None)
    if row is None:
        raise SystemExit(f"No benchmark rows in {path}")
    print(row[key])
PY
}

BASE_NAME="${FASTA%.*}"
if [[ -n "${BLOCK_SIZES_OVERRIDE:-}" ]]; then
    read -r -a BLOCK_SIZES <<< "${BLOCK_SIZES_OVERRIDE}"
else
    BLOCK_SIZES=(64 128 256 512 1024 2048 4096 8192 16384 32768)
fi
SUMMARY_PREFIX="${BASE_NAME}_blocksize_summary"
rm -f "${SUMMARY_PREFIX}.tmp"

if [[ -n "${QUERY_IDS:-}" ]]; then
    read -r -a IDS <<< "${QUERY_IDS}"
elif [[ -n "${QUERY_IDS_FILE:-}" ]]; then
    mapfile -t IDS < <(rg -v '^$' "${QUERY_IDS_FILE}")
else
    IDS=(
        "sp|Q8CIX8|LGSN_MOUSE"
        "sp|O31861|YOJB_BACSU"
        "sp|B2XTX0|PSAJ_HETA4"
        "sp|A2YNP0|SPX6_ORYSI"
        "sp|P69474|CAPSD_CGMVS"
    )
fi

ID_ARGS=""
for id in "${IDS[@]}"; do
    ID_ARGS="${ID_ARGS} $(printf '%q' "$id")"
done

echo "========================================"
echo "Input FASTA: ${FASTA}"
echo "Block sizes (KB): ${BLOCK_SIZES[*]}"
echo "Threads: ${THREADS}"
echo "Runs per query: ${RUNS}"
echo "sfasta binary: ${SFA_BIN}"
echo "========================================"

for block_size in "${BLOCK_SIZES[@]}"; do
    sfasta_out="${BASE_NAME}.bs${block_size}k.sfasta"
    sfasta_tmp="${BASE_NAME}.sfasta"

    echo
    echo ">>> Building ${sfasta_out}"

    # Fresh output file to avoid stale file reuse.
    rm -f "${sfasta_tmp}"

    hyperfine \
        --warmup 1 \
        --runs "${CONVERT_RUNS}" \
        --export-markdown "bench_access_bs_${block_size}_convert.md" \
        --export-csv "bench_access_bs_${block_size}_convert.csv" \
        "${SFA_BIN} convert ${FASTA} --threads ${THREADS} --blocksize ${block_size}"

    mv "${sfasta_tmp}" "${sfasta_out}"
    BLOCK_SIZE_BYTES="$(stat --printf '%s' "${sfasta_out}")"
    echo "${block_size} block -> output size: ${BLOCK_SIZE_BYTES} bytes"

    echo ">>> Benchmarking faidx on ${sfasta_out}"

    query_cmd="${SFA_BIN} faidx ${sfasta_out} ${ID_ARGS} > /tmp/sfasta_bench.out"
    hyperfine \
        --warmup 1 \
        --runs "${RUNS}" \
        --export-markdown "bench_access_bs_${block_size}_query.md" \
        --export-csv "bench_access_bs_${block_size}_query.csv" \
        "${query_cmd}"

    # Extract the single-row mean/min/max values from Hyperfine CSV files.
    convert_csv="bench_access_bs_${block_size}_convert.csv"
    query_csv="bench_access_bs_${block_size}_query.csv"

    if [[ ! -f "${convert_csv}" ]]; then
        echo "Missing convert benchmark CSV: ${convert_csv}"
        exit 1
    fi
    if [[ ! -f "${query_csv}" ]]; then
        echo "Missing query benchmark CSV: ${query_csv}"
        exit 1
    fi

    convert_mean="$(extract_hyperfine_metric "${convert_csv}" mean)"
    query_mean="$(extract_hyperfine_metric "${query_csv}" mean)"
    query_min="$(extract_hyperfine_metric "${query_csv}" min)"
    query_max="$(extract_hyperfine_metric "${query_csv}" max)"

    echo "${block_size},${BLOCK_SIZE_BYTES},${convert_mean},${query_mean},${query_min},${query_max}" >> "${SUMMARY_PREFIX}.tmp"
done

echo
echo "Benchmark complete. Per-block-size outputs are:"
echo "  - bench_access_bs_<block>_convert.md / .csv"
echo "  - bench_access_bs_<block>_query.md / .csv"

# Build consolidated summary
mv "${SUMMARY_PREFIX}.tmp" "${SUMMARY_PREFIX}.csv"

{
    echo "# Block-size Access Benchmark Summary"
    echo ""
    echo "| block_kb | sfasta_size_bytes | convert_mean | query_mean | query_min | query_max |"
    echo "|---------:|------------------:|------------:|-----------:|----------:|----------:|"
} > "${SUMMARY_PREFIX}.md"

python3 - "${SUMMARY_PREFIX}.csv" "${SUMMARY_PREFIX}.md" <<'PY'
import csv
import sys

summary = sys.argv[1]
md = sys.argv[2]

rows = []
with open(summary, newline="") as f:
    reader = csv.reader(f)
    rows = [r for r in reader if r and len(r) >= 6]
    rows = sorted(rows, key=lambda r: int(r[0]))

with open(md, "a") as out:
    for block_kb, size_b, convert_mean, query_mean, query_min, query_max in rows:
        out.write(
            f"| {int(block_kb)} | {int(size_b)} | {convert_mean} | {query_mean} | {query_min} | {query_max} |\n"
        )
PY

echo "Consolidated summary:"
echo "  - ${SUMMARY_PREFIX}.csv"
echo "  - ${SUMMARY_PREFIX}.md"

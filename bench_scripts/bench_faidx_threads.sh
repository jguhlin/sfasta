#!/usr/bin/env bash

set -euo pipefail

# Benchmark faidx performance as a function of worker thread count and sync/async mode.
#
# Usage:
#   bench_scripts/bench_faidx_threads.sh <sfasta> [query_ids_file] [runs] [out_dir]
#
# Required:
#   - Either pass a query-id file as the second positional argument, or
#     export QUERY_IDS_FILE (newline/space separated IDs).
#   - Or export QUERY_IDS with space-separated IDs to synthesize a temporary file.
#
# Optional env vars:
#   THREADS_OVERRIDE="1 2 4 8"

if [[ $# -lt 1 ]]; then
  echo "Usage: $0 <sfasta_file> [query_ids_file] [runs] [out_dir]"
  exit 1
fi

SFA_FILE=$(realpath "$1")
if [[ ! -f "${SFA_FILE}" ]]; then
  echo "Input file not found: ${SFA_FILE}"
  exit 1
fi

IDS_FILE="${2:-}"
RUNS="${3:-5}"
OUT_DIR="${4:-bench_faidx_threads}"

if [[ -z "${IDS_FILE}" ]]; then
  if [[ -n "${QUERY_IDS:-}" ]]; then
    IDS_FILE="$(mktemp)"
    printf '%s\n' ${QUERY_IDS} > "${IDS_FILE}"
    CLEANUP_IDS_FILE=1
  elif [[ -n "${QUERY_IDS_FILE:-}" ]]; then
    IDS_FILE="${QUERY_IDS_FILE}"
  else
    echo "Need query IDs: provide either QUERY_IDS, QUERY_IDS_FILE, or positional [query_ids_file]."
    exit 1
  fi
else
  if [[ ! -f "${IDS_FILE}" ]]; then
    echo "ID file not found: ${IDS_FILE}"
    exit 1
  fi
  CLEANUP_IDS_FILE=0
fi

if [[ ! -f "${IDS_FILE}" ]]; then
  echo "ID file not found: ${IDS_FILE}"
  exit 1
fi

THREADS=(1 2 4 8)
if [[ -n "${THREADS_OVERRIDE:-}" ]]; then
  THREADS=(${THREADS_OVERRIDE})
fi

SFA_BIN="${SFA_BIN:-./target/release/sfa}"
if [[ ! -x "${SFA_BIN}" ]]; then
  echo "sfasta binary not found at ${SFA_BIN}. Building release binary..."
  cargo build --release -p sfa
fi

if ! command -v hyperfine >/dev/null; then
  echo "hyperfine required"
  exit 1
fi

mkdir -p "${OUT_DIR}"

commands=()
labels=()
for threads in "${THREADS[@]}"; do
  commands+=("${SFA_BIN} faidx ${SFA_FILE} --ids-file ${IDS_FILE} --threads ${threads} > /tmp/sfasta_faidx_threads.out")
  labels+=("sync-${threads}")
  commands+=("${SFA_BIN} faidx ${SFA_FILE} --ids-file ${IDS_FILE} --threads ${threads} --async > /tmp/sfasta_faidx_threads.out")
  labels+=("async-${threads}")
done

echo "Running faidx thread/mode sweep on ${SFA_FILE}"
echo "Queries from: ${IDS_FILE}"

hyperfine_args=()
for idx in "${!commands[@]}"; do
  hyperfine_args+=(--command-name)
  hyperfine_args+=("${labels[$idx]}")
  hyperfine_args+=("${commands[$idx]}")
done

hyperfine \
  --runs "${RUNS}" \
  --export-csv "${OUT_DIR}/faidx_threads.csv" \
  --export-markdown "${OUT_DIR}/faidx_threads.md" \
  "${hyperfine_args[@]}"

if [[ "${CLEANUP_IDS_FILE:-0}" == "1" ]]; then
  rm -f "${IDS_FILE}"
fi

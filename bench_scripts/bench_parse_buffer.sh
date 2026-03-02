#!/usr/bin/env bash

set -euo pipefail

# Benchmark parse throughput against different BufReader sizes during conversion.
#
# Usage:
#   bench_scripts/bench_parse_buffer.sh <input_fasta> [threads] [blocksize_kb] [runs] [out_dir]
#
# Optional env vars:
#   NOINDEX=1 -> pass --noindex to each run

if [[ $# -lt 1 ]]; then
  echo "Usage: $0 <input_fasta> [threads] [blocksize_kb] [runs] [out_dir]"
  exit 1
fi

INPUT_FASTA=$(realpath "$1")
THREADS=${2:-14}
BLOCKSIZE=${3:-512}
RUNS=${4:-5}
OUT_DIR=${5:-"bench_parse_buffer"}

if [[ ! -f "${INPUT_FASTA}" ]]; then
  echo "Input FASTA not found: ${INPUT_FASTA}"
  exit 1
fi

SFA_BIN="${SFA_BIN:-sfa}"
if ! command -v "${SFA_BIN}" >/dev/null; then
  echo "sfa binary not found: ${SFA_BIN}. Set SFA_BIN or add it to PATH."
  exit 1
fi

if ! command -v hyperfine >/dev/null; then
  echo "hyperfine is required. Install it first (https://github.com/sharkdp/hyperfine)."
  exit 1
fi

mkdir -p "${OUT_DIR}"

index_flag=""
if [[ "${NOINDEX:-0}" == "1" ]]; then
  index_flag="--noindex"
fi

commands=()
buffer_sizes_kb=(256 512 1024 2048 4096 8192)
for buffer_kb in "${buffer_sizes_kb[@]}"; do
  cmd="${SFA_BIN} convert ${INPUT_FASTA} --threads ${THREADS} --blocksize ${BLOCKSIZE} --parse-buffer-kb ${buffer_kb} ${index_flag} > /dev/null"
  commands+=("${cmd}")
done

cmd_desc="Parse buffer conversion comparison"
if [[ -n "${index_flag}" ]]; then
  cmd_desc+=" (${index_flag})"
fi

echo "Running hyperfine for ${cmd_desc}"
hyperfine \
  --runs "${RUNS}" \
  --export-csv "${OUT_DIR}/parse_buffer_convert.csv" \
  --export-markdown "${OUT_DIR}/parse_buffer_convert.md" \
  "${commands[@]}"

size_csv="${OUT_DIR}/parse_buffer_sizes.csv"
echo "parse_buffer_kb,size_bytes" > "${size_csv}"
sfasta_file="${INPUT_FASTA%.*}.sfasta"
for buffer_kb in "${buffer_sizes_kb[@]}"; do
  rm -f "${sfasta_file}"
  "${SFA_BIN}" convert "${INPUT_FASTA}" --threads "${THREADS}" --blocksize "${BLOCKSIZE}" --parse-buffer-kb "${buffer_kb}" ${index_flag} >/dev/null
  size_bytes=$(stat -c '%s' "${sfasta_file}")
  echo "${buffer_kb},${size_bytes}" >> "${size_csv}"
  rm -f "${sfasta_file}"
done

echo "Results:"
echo "  CSV: ${OUT_DIR}/parse_buffer_convert.csv"
echo "  Markdown: ${OUT_DIR}/parse_buffer_convert.md"
echo "  Sizes: ${size_csv}"

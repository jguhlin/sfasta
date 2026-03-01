#!/usr/bin/env bash

set -euo pipefail

# Quick side-by-side benchmark for archive presets:
#   - --archive   (ZSTD level 22, large blocks)
#   - --archive-xz (XZ level 9, large blocks)
#
# Usage:
#   bench_scripts/bench_archive_presets.sh <input_fasta> [threads] [blocksize_kb] [runs] [out_dir]
#
# Optional env var:
#   NOINDEX=1  -> add --noindex to each conversion

if [[ $# -lt 1 ]]; then
  echo "Usage: $0 <input_fasta> [threads] [blocksize_kb] [runs] [out_dir]"
  exit 1
fi

input_fasta=$(realpath "$1")
threads=${2:-14}
blocksize=${3:-32768}
runs=${4:-3}
out_dir=${5:-"bench_archive_presets"}

if [[ ! -f "${input_fasta}" ]]; then
  echo "Input not found: ${input_fasta}"
  exit 1
fi

SFA_BIN="${SFA_BIN:-sfa}"
if ! command -v "${SFA_BIN}" >/dev/null; then
  echo "sfa binary not found: ${SFA_BIN}. Build or add it to PATH."
  exit 1
fi

if ! command -v hyperfine >/dev/null; then
  echo "hyperfine not found. Install it first (https://github.com/sharkdp/hyperfine)."
  exit 1
fi

mkdir -p "${out_dir}"

tmp_dir=$(mktemp -d)
trap 'rm -rf "${tmp_dir}"' EXIT

profiles=(archive archive-xz)
declare -A input_paths

for profile in "${profiles[@]}"; do
  link_path="${tmp_dir}/$(basename "${input_fasta}")_${profile}"
  ln -sfn "${input_fasta}" "${link_path}"
  input_paths["${profile}"]="${link_path}"
done

index_flag=""
if [[ "${NOINDEX:-0}" == "1" ]]; then
  index_flag="--noindex"
fi

commands=()
for profile in "${profiles[@]}"; do
  input_path=${input_paths["${profile}"]}
  output_path="${input_path%.*}.sfasta"
  rm -f "${output_path}"
  commands+=("${SFA_BIN} convert --threads ${threads} --${profile} --blocksize ${blocksize} ${index_flag} ${input_path}")
done

command_desc="Archive preset comparison"
if [[ -n "${index_flag}" ]]; then
  command_desc+=" (${index_flag})"
fi

echo "Running hyperfine for ${command_desc}"
hyperfine \
  --runs "${runs}" \
  --export-csv "${out_dir}/archive_presets_${command_desc// /_}.csv" \
  --export-markdown "${out_dir}/archive_presets_${command_desc// /_}.md" \
  "${commands[@]}"

sizes_csv="${out_dir}/archive_presets_sizes.csv"
echo "profile,size_bytes" > "${sizes_csv}"
for profile in "${profiles[@]}"; do
  input_path=${input_paths["${profile}"]}
  output_path="${input_path%.*}.sfasta"
  if [[ ! -s "${output_path}" ]]; then
    # One final run in case hyperfine cleanup behavior changed.
    ${SFA_BIN} convert --threads "${threads}" --${profile} --blocksize "${blocksize}" ${index_flag} "${input_path}" >/dev/null
  fi
  size_bytes=$(stat -c '%s' "${output_path}")
  echo "${profile},${size_bytes}" >> "${sizes_csv}"
  echo "  ${profile}: ${size_bytes} bytes"
done

echo "Results:"
echo "  CSV: ${out_dir}/archive_presets_${command_desc// /_}.csv"
echo "  Markdown: ${out_dir}/archive_presets_${command_desc// /_}.md"
echo "  Sizes: ${sizes_csv}"

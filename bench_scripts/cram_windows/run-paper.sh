#!/usr/bin/env bash
set -Eeuo pipefail

if [[ $# -ne 4 ]]; then
    printf 'Usage: %s OUTPUT_DIR NOVASEQ.fastq.zst ONT.fastq.zst CPU_LIST\n' "$0" >&2
    exit 2
fi

scripts=$(cd -- "$(dirname -- "$0")" && pwd -P)
repo=$(cd -- "$scripts/../.." && pwd -P)
short=$(realpath -- "$2")
long=$(realpath -- "$3")
mkdir -- "$1"
output=$(realpath -- "$1")
cpus=$4
maturin=${SFASTA_MATURIN:-maturin}

cd "$repo"
cargo build --release --locked -p sfasta
uv venv --python 3.12 "$output/env"
python="$output/env/bin/python"
"$maturin" build --manifest-path python/Cargo.toml --locked --release \
    --interpreter "$python" --out "$output/wheels"
uv pip install --python "$python" "$output"/wheels/*.whl
# pkg-config prints separate compiler arguments.
cc -std=c11 -O3 -Wall -Wextra -Werror -shared -fPIC -pthread \
    "$scripts/cram_windows.c" -o "$output/cram_windows.so" \
    $(pkg-config --cflags --libs htslib) -l:libxxhash.so.0

mkdir "$output/downloads"
zstd -q -d -o "$output/downloads/novaseq.fastq" "$short"
zstd -q -d -o "$output/downloads/ont-hg002.fastq" "$long"
driver="$scripts/paper_benchmark.py"
"$python" -B "$driver" normalize "$output/novaseq" 2000000 'bundled SRR22476789 input' \
    "$output/downloads/novaseq.fastq"
"$python" -B "$driver" normalize "$output/ont-hg002" 40000 'bundled PAF27096 input' \
    "$output/downloads/ont-hg002.fastq"
{
    git rev-parse HEAD
    rustc --version --verbose
    samtools --version
    pkg-config --modversion htslib
    cc --version
    lscpu
    findmnt -T "$output"
    printf 'CPU affinity %s\n' "$cpus"
} > "$output/environment.txt"
for dataset in novaseq ont-hg002; do
    slices=(256 1000)
    query_args=()
    if [[ $dataset == novaseq ]]; then
        slices+=(10000)
    else
        query_args=(--full-batch 32 --warm-full 12)
    fi
    taskset -c "$cpus" "$python" -B "$driver" build "$output/$dataset" \
        "$repo/target/release/sfa" "$scripts/paper-profile.yaml" --slices "${slices[@]}"
    taskset -c "$cpus" "$python" -B "$driver" query "$output/$dataset" "${query_args[@]}"
done

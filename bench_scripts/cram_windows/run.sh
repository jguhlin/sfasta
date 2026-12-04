#!/usr/bin/env bash
set -Eeuo pipefail

if [[ $# -ne 4 ]]; then
    printf 'Usage: %s NORMALIZED_100K.fastq SOURCE.fastq NEW_OUTPUT_DIR FOUR_CPUS\n' "$0" >&2
    printf 'Use four distinct CPU cores and set SFASTA_MATURIN to the path of maturin 1.16.0 if needed.\n' >&2
    exit 2
fi

scripts=$(cd -- "$(dirname -- "$0")" && pwd -P)
repository=$(cd -- "$scripts/../.." && pwd -P)
screen=$(realpath -- "$1")
source=$(realpath -- "$2")
mkdir -- "$3"
output=$(realpath -- "$3")
cpus=$4
maturin=${SFASTA_MATURIN:-maturin}

cd "$repository"
baseline=3024b182d62fb459dabb7a25bdec581b49f4b68f
git merge-base --is-ancestor "$baseline" HEAD
git diff --quiet "$baseline" -- Cargo.toml Cargo.lock rust-toolchain.toml libsfasta sfa preload python
[[ $(pkg-config --modversion htslib) == 1.19 ]]
[[ $(samtools --version | sed -n '1p') == 'samtools 1.19.2' ]]
[[ $("$maturin" --version) == 'maturin 1.16.0' ]]
{
    printf 'SFASTA baseline %s\n' "$baseline"
    git rev-parse HEAD
    rustc +1.92 --version --verbose
    samtools --version
    pkg-config --modversion htslib
    cc --version
    uname -a
    lscpu
    findmnt -T "$output"
    printf 'CPU affinity %s\n' "$cpus"
} > "$output/environment.txt"
(cd "$scripts" && sha256sum ./*.py ./*.c ./run.sh) > "$output/harness.sha256"

cargo +1.92 build --locked --release -p sfasta
uv venv --python python3 "$output/venv"
python_bin="$output/venv/bin/python"
RUSTUP_TOOLCHAIN=1.92 "$maturin" build --manifest-path python/Cargo.toml \
    --locked --release --interpreter "$python_bin" --out "$output/wheels"
uv pip install --python "$python_bin" "$output"/wheels/sfasta-*.whl
cc -std=c11 -O3 -Wall -Wextra -Werror -shared -fPIC -pthread \
    "$scripts/cram_windows.c" -o "$output/cram_windows.so" \
    $(pkg-config --cflags --libs htslib) -l:libxxhash.so.0
sha256sum target/release/sfa "$output/cram_windows.so" "$output"/wheels/*.whl > "$output/binaries.sha256"

taskset -c "$cpus" "$python_bin" -B "$scripts/prepare.py" prepare "$output/screen" "$screen" 100000 --screen
taskset -c "$cpus" "$python_bin" -B "$scripts/retrieve.py" "$output/screen" screen
taskset -c "$cpus" "$python_bin" -B "$scripts/prepare.py" prepare "$output/main" "$source" 5000000
taskset -c "$cpus" "$python_bin" -B "$scripts/retrieve.py" "$output/main" all
"$python_bin" -B "$scripts/compare.py" "$output/main"

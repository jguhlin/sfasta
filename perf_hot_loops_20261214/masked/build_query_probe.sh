#!/usr/bin/env bash
# Link the query driver to a standalone release build of libsfasta.
set -eu
release_dir=${1:?usage: bash build_query_probe.sh RELEASE_DIR OUTPUT [DRIVER_RS]}
output=${2:?missing output binary path}
source_dir=$(dirname "$0")
driver=${3:-"$source_dir/query_ranges.rs"}
native_args=()
for dir in "$release_dir"/build/*/out "$release_dir"/build/*/out/lib; do
    if [[ -d $dir ]]; then
        native_args+=(-L "native=$dir")
    fi
done
rustc +1.92 --edition=2021 -C opt-level=3 -C debuginfo=1 \
    -L "dependency=$release_dir/deps" --extern "libsfasta=$release_dir/liblibsfasta.rlib" \
    "${native_args[@]}" "$driver" -o "$output"

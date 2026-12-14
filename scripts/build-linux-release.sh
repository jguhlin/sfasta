#!/usr/bin/env bash
# Build the Rust crates, CLI bundle and Python distributions for this checkout.
set -euo pipefail

cd "$(dirname "$0")/.."
target_dir=$(realpath -m "${CARGO_TARGET_DIR:-target}")
export CARGO_TARGET_DIR="$target_dir"
cargo build --release --locked -p sfasta -p preload
cli="$target_dir/release/sfa"
version=$("$cli" --version | awk '{print $2}')
host=$(rustc -vV | awk '/^host: / {print $2}')
case "$host" in
    *-linux-gnu) ;;
    *) echo "The translator bundle requires Linux with glibc" >&2; exit 1 ;;
esac
out=$(realpath -m "${1:-$target_dir/dist/v$version}")
mkdir -p "$out"
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
mkdir "$stage/artifacts" "$stage/bootstrap" "$stage/source" "$stage/verified"

bundle="sfasta-$version-$host"
mkdir "$stage/$bundle"
install -m 755 "$cli" "$target_dir/release/libsfasta_translator.so" "$stage/$bundle/"
install -m 644 LICENSE LICENSE-APACHE python/LICENSE-HTSCODECS.md "$stage/$bundle/"
tar -czf "$stage/artifacts/$bundle.tar.gz" -C "$stage" "$bundle"

# Verify the packaged sources in isolation. Their crate names match the
# checkout, but their source paths and Cargo dependency graphs can differ.
CARGO_TARGET_DIR="$stage/crates" cargo package --locked -p libsfasta -p sfasta
cp "$stage/crates/package/libsfasta-$version.crate" "$stage/crates/package/sfasta-$version.crate" "$stage/artifacts/"

# Maturin includes the workspace lockfile but exports only the Python and
# library crates. Let Cargo prune the unused members before shipping that lock.
maturin sdist --manifest-path python/Cargo.toml --out "$stage/bootstrap"
tar -xzf "$stage"/bootstrap/*.tar.gz -C "$stage/source"
(
    cd "$stage"/source/sfasta-*
    cargo metadata --format-version 1 > /dev/null
    maturin sdist --manifest-path python/Cargo.toml --out "$stage/artifacts"
)
sdist=$(basename "$stage"/bootstrap/*.tar.gz)
tar -xzf "$stage/artifacts/$sdist" -C "$stage/verified"
(
    cd "$stage"/verified/sfasta-*
    CARGO_TARGET_DIR="$stage/wheel-target" maturin build --release --locked --interpreter "${PYTHON:-python3}" --out "$stage/artifacts"
)
(
    cd "$stage/artifacts"
    sha256sum -- * > SHA256SUMS
)
cp "$stage"/artifacts/* "$out/"
printf 'Release artifacts are in %s\n' "$out"

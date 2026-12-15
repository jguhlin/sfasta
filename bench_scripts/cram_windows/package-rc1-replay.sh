#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
    echo "Usage: $0 RC_DIST_DIR NEW_REPLAY_TAR_GZ" >&2
    exit 2
fi
dist=$(realpath -- "$1")
output=$(realpath -m -- "$2")
root=$(git -C "$(dirname -- "$0")" rev-parse --show-toplevel)
cd "$root"
# Stage beside the output so publishing the completed archive is atomic.
tmp=$(mktemp -d -- "$(dirname -- "$output")/.rc1-replay.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
name=sfasta-0.4.0-rc.1-replay
stage="$tmp/$name"
scripts=bench_scripts/cram_windows
results="$scripts/results/v0.4.0-rc.1"
control="$stage/$scripts/archived-control"
mkdir -p "$stage/source" "$stage/dist" "$control" "$stage/$results/reconstructed"

# Export only the release build inputs. Worktrees and Git history contain datasets.
git archive v0.4.0-rc.1 -- Cargo.toml Cargo.lock rust-toolchain.toml \
    README.md FORMAT.md CITATION.cff LICENSE LICENSE-APACHE \
    sfa/{Cargo.toml,README.md,LICENSE-APACHE,LICENSE-MIT,src} \
    libsfasta/{Cargo.toml,LICENSE-APACHE,LICENSE-MIT,LICENSE-HTSCODECS.md,src,benches,examples,compression_profiles} \
    preload/{Cargo.toml,README.md,build.rs,src} \
    python/{Cargo.toml,pyproject.toml,README.md,LICENSE-APACHE,LICENSE-MIT,LICENSE-HTSCODECS.md,src} \
    xtask/{Cargo.toml,src} | tar -xf - -C "$stage/source"

cli=sfasta-0.4.0-rc.1-x86_64-unknown-linux-gnu.tar.gz
wheel=sfasta-0.4.0rc1-cp38-abi3-manylinux_2_34_x86_64.whl
cp -- "$dist/$cli" "$dist/$wheel" "$stage/dist/"
# Pin the actual artifacts used for the recorded measurements.
cat > "$stage/dist/SHA256SUMS" <<SUMS
41d0d348efe559f7a4f46784a710cdeb6f22a8f829370a1896338769bdaee829  $cli
03c2e80997b9b93fd5a89d10c2db96fb8aa0a18f79da115a767c8b1d68006871  $wheel
SUMS
(cd "$stage/dist" && sha256sum -c SHA256SUMS)

cp paper/archive-readme.md "$stage/README.md"
cp "$scripts"/{prepare_rc1_inputs.py,paper_benchmark.py,prepare.py,retrieve.py,paper-profile.yaml,run-matched-rc1.sh} "$stage/$scripts/"
git show "paper-benchmark-v6:$scripts/cram_windows.c" > "$control/cram_windows.c"
git rev-parse 'v0.4.0-rc.1^{}' 'paper-benchmark-v6^{}' > "$control/revisions.txt"
for dir in "$results" "$results/reconstructed"; do
    cp "$dir"/{storage.tsv,timings.tsv,retrieval.tsv,files.sha256,environment.txt} "$stage/$dir/"
done
(
    cd "$stage"
    find . -type f ! -path './SHA256SUMS' -print0 | LC_ALL=C sort -z | xargs -0 sha256sum > SHA256SUMS
)
epoch=$(git log -1 --format=%ct v0.4.0-rc.1)
tar -C "$tmp" --sort=name --format=gnu --mtime="@$epoch" --owner=0 --group=0 \
    --numeric-owner --mode='u+rwX,go=rX' -cf - "$name" | gzip -n > "$tmp/archive.tar.gz"
# Refuse to replace any existing file.
ln -T -- "$tmp/archive.tar.gz" "$output"

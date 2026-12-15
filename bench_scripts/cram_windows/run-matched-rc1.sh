#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 4 ]]; then
    echo "Usage: $0 PAPER_BUNDLE_DIR RC_DIST_DIR NEW_RUN_DIR CPU_LIST" >&2
    exit 2
fi

scripts=$(cd -- "$(dirname -- "$0")" && pwd -P)
bundle=$(realpath -- "$1")
dist=$(realpath -- "$2")
mkdir -- "$3"
run=$(realpath -- "$3")
cpus=$4
cli=sfasta-0.4.0-rc.1-x86_64-unknown-linux-gnu
wheel=sfasta-0.4.0rc1-cp38-abi3-manylinux_2_34_x86_64.whl

(cd "$dist" && sha256sum -c SHA256SUMS)
(cd "$bundle" && sha256sum -c SHA256SUMS)
tar -xzf "$dist/$cli.tar.gz" -C "$run"
sfa="$run/$cli/sfa"
uv venv --python 3.12 "$run/env"
python="$run/env/bin/python"
uv pip install --python "$python" --no-index --no-deps "$dist/$wheel"

# Keep the benchmark's original HTSlib reader and index layout as the control.
if [[ -d "$scripts/archived-control" ]]; then
    cp "$scripts/archived-control/cram_windows.c" "$run/cram_windows.c"
    revisions=$(cat "$scripts/archived-control/revisions.txt")
else
    git -C "$scripts" show paper-benchmark-v6:bench_scripts/cram_windows/cram_windows.c > "$run/cram_windows.c"
    revisions=$(git -C "$scripts" rev-parse 'v0.4.0-rc.1^{}' 'paper-benchmark-v6^{}')
fi
(cd "$run" && awk '$2 == "cram_windows.c"' "$scripts/results/v0.4.0-rc.1/files.sha256" | sha256sum -c -)
cc -std=c11 -O3 -Wall -Wextra -Werror -shared -fPIC -pthread \
    "$run/cram_windows.c" -o "$run/cram_windows.so" $(pkg-config --cflags --libs htslib) -l:libxxhash.so.0
{
    date --iso-8601=seconds
    uname -srmo
    lscpu | sed -n '/^Model name:/p'
    lscpu -p=CPU,CORE,NODE | awk -F, -v list=",$cpus," '$1 ~ /^[0-9]+$/ && index(list, "," $1 ",")'
    findmnt -T "$run" -no SOURCE,FSTYPE
    "$sfa" --version
    "$python" -c 'import platform, importlib.metadata as m; print("Python", platform.python_version(), "sfasta", m.version("sfasta"))'
    samtools --version | sed -n '1,2p'
    fincore --version
    cc -dumpfullversion
    printf '%s\n' "$revisions"
} > "$run/environment.txt"

for dataset in novaseq ont-hg002; do
    root="$run/$dataset"
    mkdir "$root"
    cp "$bundle/results/$dataset/"{traces,input}.json "$root/"
    zstd -qd "$bundle/inputs/$dataset.fastq.zst" -o "$root/normalized.fastq"
    expected=$("$python" -c 'import json,sys; print(json.load(open(sys.argv[1]))["sha256"])' "$root/input.json")
    (cd "$root" && echo "$expected  normalized.fastq" | sha256sum -c -)
    taskset -c "$cpus" "$python" -B "$scripts/paper_benchmark.py" build "$root" \
        "$sfa" "$scripts/paper-profile.yaml" --modes sfa-representative --slices 1000
    sync -d "$root/"{sfa-representative.sfasta,cram-1000.cram,cram-1000.ord,cram-1000.name}
done

for dataset in novaseq ont-hg002; do
    root="$run/$dataset"
    taskset -c "$cpus" "$python" -B "$scripts/paper_benchmark.py" query "$root" --traces "$root/traces.json"
done

for table in storage retrieval timings; do
    cat "$run/novaseq/$table.tsv" > "$run/$table.tsv"
    tail -n +2 "$run/ont-hg002/$table.tsv" >> "$run/$table.tsv"
done
(
    cd "$run"
    sha256sum "$cli/sfa" env/lib/python3.12/site-packages/sfasta/sfasta.abi3.so \
        cram_windows.{c,so} {novaseq,ont-hg002}/{normalized.fastq,traces.json,sfa-representative.sfasta,cram-1000.{cram,ord,name}} \
        {storage,retrieval,timings}.tsv > files.sha256
)

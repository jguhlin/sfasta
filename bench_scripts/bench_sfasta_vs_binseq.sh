#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<USAGE
Usage:
  bench_scripts/bench_sfasta_vs_binseq.sh <name> <input> <kind> [out_dir] [random_count] [runs] [threads] [binseq_blocksize_kb]

Arguments:
  name                  Dataset label used in output filenames
  input                 Input FASTA/FASTQ path
  kind                  dna | fastq | protein
  out_dir               Output directory (default: bench_compare_<name>)
  random_count          Random full-record fetch count (default: 100)
  runs                  hyperfine runs per command (default: 5)
  threads               Threads for random fetch and binseq read (default: 8)
  binseq_blocksize_kb   Override binseq CBQ blocksize in KiB (default: 128)

Notes:
  - protein kind benchmarks sfasta only. binseq CBQ is not protein-safe.
  - random fetch uses ordinal indices, not IDs.
  - conversion benchmarks use default parameters for each tool, except the optional binseq blocksize override.
USAGE
}

if [[ ${1:-} == "-h" || ${1:-} == "--help" || $# -lt 3 ]]; then
  usage
  exit 0
fi

NAME="$1"
INPUT="$2"
KIND="$3"
OUT_DIR="${4:-bench_compare_${NAME}}"
RANDOM_COUNT="${5:-100}"
RUNS="${6:-5}"
THREADS="${7:-8}"
BINSEQ_BLOCKSIZE_KB="${8:-128}"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BINSEQ_ROOT="$(cd "$ROOT/../binseq" && pwd)"
SFA_BIN="$ROOT/target/release/sfa"
SFA_FETCH_MANIFEST="$ROOT/bench_helpers/sfasta_random_fetch/Cargo.toml"
BINSEQ_FETCH_MANIFEST="$ROOT/bench_helpers/binseq_random_fetch/Cargo.toml"
BINSEQ_WRITE="$BINSEQ_ROOT/target/release/examples/write"
BINSEQ_READ="$BINSEQ_ROOT/target/release/examples/read"

command -v hyperfine >/dev/null || { echo "hyperfine required" >&2; exit 1; }
command -v python3 >/dev/null || { echo "python3 required" >&2; exit 1; }

OUT_DIR="$(mkdir -p "$OUT_DIR" && cd "$OUT_DIR" && pwd)"
WORK_DIR="$OUT_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$WORK_DIR"
ln -sf "$(realpath "$INPUT")" "$WORK_DIR/$(basename "$INPUT")"
INPUT_BASENAME="$(basename "$INPUT")"
INPUT_STEM="${INPUT_BASENAME%.*}"

pushd "$ROOT" >/dev/null
cargo build --release -q -p sfasta
cargo build --release -q --manifest-path "$SFA_FETCH_MANIFEST"
popd >/dev/null

if [[ "$KIND" != "protein" ]]; then
  pushd "$BINSEQ_ROOT" >/dev/null
  cargo build --release -q --examples
  cargo build --release -q --manifest-path "$BINSEQ_FETCH_MANIFEST"
  popd >/dev/null
fi

pushd "$WORK_DIR" >/dev/null

SF_OUT="${INPUT_STEM}.sfasta"
rm -f "$SF_OUT"
"$SFA_BIN" convert "$INPUT_BASENAME" >/dev/null
mv "$SF_OUT" "${NAME}.sfasta"
SF_OUT="${NAME}.sfasta"

if [[ "$KIND" != "protein" ]]; then
  rm -f "${NAME}.cbq"
  BINSEQ_WRITE_ARGS=( -f cbq )
  if [[ "$KIND" == "dna" ]]; then
    BINSEQ_WRITE_ARGS+=( -Q )
  fi
  if [[ "$KIND" == "fastq" ]]; then
    BINSEQ_WRITE_ARGS+=( -o "${NAME}.cbq" )
  else
    BINSEQ_WRITE_ARGS+=( --blocksize "$BINSEQ_BLOCKSIZE_KB" -o "${NAME}.cbq" )
  fi
  "$BINSEQ_WRITE" "${BINSEQ_WRITE_ARGS[@]}" "$INPUT_BASENAME" >/dev/null
fi

SF_COUNT=$("$SFA_BIN" stats "$SF_OUT" | awk '/seqlocs|record_groups/ { for (i=1;i<=NF;i++) if ($i ~ /^entries=/) { sub("entries=","",$i); print $i; exit } }')
ORDINALS_FILE="$WORK_DIR/${NAME}_ordinals_${RANDOM_COUNT}.txt"
python3 - <<PY
import random
count = int(${SF_COUNT})
n = min(int(${RANDOM_COUNT}), count)
rng = random.Random(7)
vals = sorted(rng.sample(range(count), n))
with open(${ORDINALS_FILE@Q}, 'w', encoding='utf-8') as fh:
    for v in vals:
        fh.write(f"{v}\n")
PY

cat > "$OUT_DIR/${NAME}_sizes.tsv" <<TSV
label	bytes
input	$(stat -Lc %s "$INPUT_BASENAME")
sfasta_default	$(stat -c %s "$SF_OUT")
TSV
if [[ "$KIND" != "protein" ]]; then
  printf 'binseq_default\t%s\n' "$(stat -c %s "${NAME}.cbq")" >> "$OUT_DIR/${NAME}_sizes.tsv"
fi

convert_args=(
  --warmup 1
  --runs "$RUNS"
  --export-markdown "$OUT_DIR/${NAME}_convert.md"
  --export-csv "$OUT_DIR/${NAME}_convert.csv"
  --prepare "rm -f ${INPUT_STEM}.sfasta ${NAME}.cbq"
  --command-name sfasta_default
  "$SFA_BIN convert '$INPUT_BASENAME' >/dev/null"
)
if [[ "$KIND" != "protein" ]]; then
  binseq_convert_cmd="$BINSEQ_WRITE -f cbq"
  if [[ "$KIND" == "dna" ]]; then
    binseq_convert_cmd+=" -Q"
  fi
  if [[ "$KIND" == "fastq" ]]; then
    binseq_convert_cmd+=" -o '${NAME}.cbq' '$INPUT_BASENAME' >/dev/null"
  else
    binseq_convert_cmd+=" --blocksize '$BINSEQ_BLOCKSIZE_KB' -o '${NAME}.cbq' '$INPUT_BASENAME' >/dev/null"
  fi
  convert_args+=( --command-name binseq_default "$binseq_convert_cmd" )
fi
hyperfine "${convert_args[@]}"

linear_args=(
  --warmup 1
  --runs "$RUNS"
  --export-markdown "$OUT_DIR/${NAME}_linear.md"
  --export-csv "$OUT_DIR/${NAME}_linear.csv"
  --command-name sfasta_view
  "$SFA_BIN view --threads 4 '$SF_OUT' >/dev/null"
)
if [[ "$KIND" != "protein" ]]; then
  linear_args+=( --command-name binseq_read "$BINSEQ_READ -T '$THREADS' '${NAME}.cbq' >/dev/null" )
fi
hyperfine "${linear_args[@]}"

random_args=(
  --warmup 1
  --runs "$RUNS"
  --export-markdown "$OUT_DIR/${NAME}_random_full_records.md"
  --export-csv "$OUT_DIR/${NAME}_random_full_records.csv"
  --command-name sfasta_random8
  "cargo run --release -q --manifest-path '$SFA_FETCH_MANIFEST' -- '$SF_OUT' '$ORDINALS_FILE' '$THREADS' >/dev/null"
)
if [[ "$KIND" != "protein" ]]; then
  random_args+=( --command-name binseq_random8 "cargo run --release -q --manifest-path '$BINSEQ_FETCH_MANIFEST' -- '${NAME}.cbq' '$ORDINALS_FILE' '$THREADS' >/dev/null" )
fi
hyperfine "${random_args[@]}"

/usr/bin/time -f 'sfasta_default\t%e\t%U\t%S\t%P\t%M' "$SFA_BIN" convert "$INPUT_BASENAME" >/dev/null 2> "$OUT_DIR/${NAME}_convert_resources.tsv"
if [[ "$KIND" != "protein" ]]; then
  /usr/bin/time -f 'binseq_default\t%e\t%U\t%S\t%P\t%M' "$BINSEQ_WRITE" -f cbq $(if [[ "$KIND" == "dna" ]]; then printf -- '-Q '; fi) $(if [[ "$KIND" != "fastq" ]]; then printf -- '--blocksize %q ' "$BINSEQ_BLOCKSIZE_KB"; fi) -o "${NAME}.cbq.res" "$INPUT_BASENAME" >/dev/null 2>> "$OUT_DIR/${NAME}_convert_resources.tsv"
  rm -f "${NAME}.cbq.res"
fi

/usr/bin/time -f 'sfasta_view\t%e\t%U\t%S\t%P\t%M' "$SFA_BIN" view --threads 4 "$SF_OUT" >/dev/null 2> "$OUT_DIR/${NAME}_linear_resources.tsv"
if [[ "$KIND" != "protein" ]]; then
  /usr/bin/time -f 'binseq_read\t%e\t%U\t%S\t%P\t%M' "$BINSEQ_READ" -T "$THREADS" "${NAME}.cbq" >/dev/null 2>> "$OUT_DIR/${NAME}_linear_resources.tsv"
fi

/usr/bin/time -f 'sfasta_random8\t%e\t%U\t%S\t%P\t%M' cargo run --release -q --manifest-path "$SFA_FETCH_MANIFEST" -- "$SF_OUT" "$ORDINALS_FILE" "$THREADS" >/dev/null 2> "$OUT_DIR/${NAME}_random_resources.tsv"
if [[ "$KIND" != "protein" ]]; then
  /usr/bin/time -f 'binseq_random8\t%e\t%U\t%S\t%P\t%M' cargo run --release -q --manifest-path "$BINSEQ_FETCH_MANIFEST" -- "${NAME}.cbq" "$ORDINALS_FILE" "$THREADS" >/dev/null 2>> "$OUT_DIR/${NAME}_random_resources.tsv"
fi

popd >/dev/null

echo "Wrote benchmark artifacts to $OUT_DIR"

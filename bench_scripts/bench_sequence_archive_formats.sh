#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<USAGE
Usage:
  bench_scripts/bench_sequence_archive_formats.sh <name> <input.fasta> <kind> [out_dir] [runs] [threads]

Kinds:
  dna | protein

Benchmarks sequence archive formats:
  - sfasta
  - bgzip FASTA
  - NAF, when ennaf/unnaf are installed
  - binseq, when kind=dna and ../binseq is available

Outputs:
  <name>_sizes.tsv
  <name>_convert.{md,csv}
  <name>_linear_fasta.{md,csv}
  <name>_convert_resources.tsv
  <name>_linear_resources.tsv
USAGE
}

if [[ ${1:-} == "-h" || ${1:-} == "--help" || $# -lt 3 ]]; then
  usage
  exit 0
fi

NAME="$1"
INPUT="$2"
KIND="$3"
OUT_DIR="${4:-bench_sequence_archive_${NAME}}"
RUNS="${5:-5}"
THREADS="${6:-8}"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SFA_BIN="$ROOT/target/release/sfa"
BINSEQ_ROOT="$ROOT/../binseq"
BINSEQ_WRITE="$BINSEQ_ROOT/target/release/examples/write"
BINSEQ_READ="$BINSEQ_ROOT/target/release/examples/read"

command -v hyperfine >/dev/null || { echo "hyperfine required" >&2; exit 1; }
command -v bgzip >/dev/null || { echo "bgzip required" >&2; exit 1; }

HAVE_NAF=0
if command -v ennaf >/dev/null && command -v unnaf >/dev/null; then
  HAVE_NAF=1
fi

HAVE_BINSEQ=0
if [[ "$KIND" == "dna" && -d "$BINSEQ_ROOT" ]]; then
  HAVE_BINSEQ=1
fi

OUT_DIR="$(mkdir -p "$OUT_DIR" && cd "$OUT_DIR" && pwd)"
WORK_DIR="$OUT_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$WORK_DIR"
ln -sf "$(realpath "$INPUT")" "$WORK_DIR/$(basename "$INPUT")"
INPUT_BASENAME="$(basename "$INPUT")"
INPUT_STEM="${INPUT_BASENAME%.*}"

pushd "$ROOT" >/dev/null
cargo build --release -q -p sfasta
popd >/dev/null

if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
  pushd "$BINSEQ_ROOT" >/dev/null
  cargo build --release -q --examples
  popd >/dev/null
fi

pushd "$WORK_DIR" >/dev/null

"$SFA_BIN" convert "$INPUT_BASENAME" >/dev/null
mv "${INPUT_STEM}.sfasta" "${NAME}.sfasta"
SF_OUT="${NAME}.sfasta"

bgzip -kf --threads "$THREADS" "$INPUT_BASENAME"
mv "${INPUT_BASENAME}.gz" "${NAME}.fasta.gz"

if [[ "$HAVE_NAF" -eq 1 ]]; then
  if [[ "$KIND" == "protein" ]]; then
    ennaf --protein --temp-dir "$WORK_DIR" "$INPUT_BASENAME" -o "${NAME}.naf" >/dev/null
  else
    ennaf --dna --temp-dir "$WORK_DIR" "$INPUT_BASENAME" -o "${NAME}.naf" >/dev/null
  fi
fi

if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
  "$BINSEQ_WRITE" -f cbq -Q --blocksize 8192 -o "${NAME}.cbq" "$INPUT_BASENAME" >/dev/null
fi

{
  printf 'label\tbytes\n'
  printf 'input\t%s\n' "$(stat -Lc %s "$INPUT_BASENAME")"
  printf 'sfasta\t%s\n' "$(stat -c %s "$SF_OUT")"
  printf 'bgzip_fasta\t%s\n' "$(stat -c %s "${NAME}.fasta.gz")"
  if [[ "$HAVE_NAF" -eq 1 ]]; then
    printf 'naf\t%s\n' "$(stat -c %s "${NAME}.naf")"
  fi
  if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
    printf 'binseq_cbq\t%s\n' "$(stat -c %s "${NAME}.cbq")"
  fi
} > "$OUT_DIR/${NAME}_sizes.tsv"

convert_args=(
  --warmup 1
  --runs "$RUNS"
  --export-markdown "$OUT_DIR/${NAME}_convert.md"
  --export-csv "$OUT_DIR/${NAME}_convert.csv"
  --prepare "rm -f ${INPUT_STEM}.sfasta ${NAME}.sfasta ${NAME}.fasta.gz ${NAME}.naf ${NAME}.cbq"
  --command-name sfasta
  "$SFA_BIN convert '$INPUT_BASENAME' >/dev/null && mv '${INPUT_STEM}.sfasta' '${NAME}.sfasta'"
  --command-name bgzip_fasta
  "bgzip -kf --threads '$THREADS' '$INPUT_BASENAME' && mv '${INPUT_BASENAME}.gz' '${NAME}.fasta.gz'"
)
if [[ "$HAVE_NAF" -eq 1 ]]; then
  if [[ "$KIND" == "protein" ]]; then
    convert_args+=( --command-name naf "ennaf --protein --temp-dir '$WORK_DIR' '$INPUT_BASENAME' -o '${NAME}.naf' >/dev/null" )
  else
    convert_args+=( --command-name naf "ennaf --dna --temp-dir '$WORK_DIR' '$INPUT_BASENAME' -o '${NAME}.naf' >/dev/null" )
  fi
fi
if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
  convert_args+=( --command-name binseq_cbq "$BINSEQ_WRITE -f cbq -Q --blocksize 8192 -o '${NAME}.cbq' '$INPUT_BASENAME' >/dev/null" )
fi
hyperfine "${convert_args[@]}"

rm -f "${NAME}.sfasta" "${NAME}.fasta.gz" "${NAME}.naf" "${NAME}.cbq"
"$SFA_BIN" convert "$INPUT_BASENAME" >/dev/null
mv "${INPUT_STEM}.sfasta" "${NAME}.sfasta"
SF_OUT="${NAME}.sfasta"
bgzip -kf --threads "$THREADS" "$INPUT_BASENAME"
mv "${INPUT_BASENAME}.gz" "${NAME}.fasta.gz"
if [[ "$HAVE_NAF" -eq 1 ]]; then
  if [[ "$KIND" == "protein" ]]; then
    ennaf --protein --temp-dir "$WORK_DIR" "$INPUT_BASENAME" -o "${NAME}.naf" >/dev/null
  else
    ennaf --dna --temp-dir "$WORK_DIR" "$INPUT_BASENAME" -o "${NAME}.naf" >/dev/null
  fi
fi
if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
  "$BINSEQ_WRITE" -f cbq -Q --blocksize 8192 -o "${NAME}.cbq" "$INPUT_BASENAME" >/dev/null
fi

linear_args=(
  --warmup 1
  --runs "$RUNS"
  --export-markdown "$OUT_DIR/${NAME}_linear_fasta.md"
  --export-csv "$OUT_DIR/${NAME}_linear_fasta.csv"
  --command-name sfasta_fasta
  "$SFA_BIN view '$SF_OUT' >/dev/null"
  --command-name bgzip_fasta
  "bgzip -dc '${NAME}.fasta.gz' >/dev/null"
)
if [[ "$HAVE_NAF" -eq 1 ]]; then
  linear_args+=( --command-name naf_fasta "unnaf '${NAME}.naf' >/dev/null" )
fi
if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
  linear_args+=( --command-name binseq_cbq "$BINSEQ_READ -T '$THREADS' '${NAME}.cbq' >/dev/null" )
fi
hyperfine "${linear_args[@]}"

{
  /usr/bin/time -f 'sfasta\t%e\t%U\t%S\t%P\t%M' sh -c "$SFA_BIN convert '$INPUT_BASENAME' >/dev/null && mv '${INPUT_STEM}.sfasta' '${NAME}.sfasta.res'"
  /usr/bin/time -f 'bgzip_fasta\t%e\t%U\t%S\t%P\t%M' sh -c "bgzip -kf --threads '$THREADS' '$INPUT_BASENAME' && mv '${INPUT_BASENAME}.gz' '${NAME}.fasta.gz.res'"
  if [[ "$HAVE_NAF" -eq 1 ]]; then
    if [[ "$KIND" == "protein" ]]; then
      /usr/bin/time -f 'naf\t%e\t%U\t%S\t%P\t%M' ennaf --protein --temp-dir "$WORK_DIR" "$INPUT_BASENAME" -o "${NAME}.naf.res" >/dev/null
    else
      /usr/bin/time -f 'naf\t%e\t%U\t%S\t%P\t%M' ennaf --dna --temp-dir "$WORK_DIR" "$INPUT_BASENAME" -o "${NAME}.naf.res" >/dev/null
    fi
  fi
  if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
    /usr/bin/time -f 'binseq_cbq\t%e\t%U\t%S\t%P\t%M' "$BINSEQ_WRITE" -f cbq -Q --blocksize 8192 -o "${NAME}.cbq.res" "$INPUT_BASENAME" >/dev/null
  fi
} 2> "$OUT_DIR/${NAME}_convert_resources.tsv"

{
  /usr/bin/time -f 'sfasta_fasta\t%e\t%U\t%S\t%P\t%M' "$SFA_BIN" view "$SF_OUT" >/dev/null
  /usr/bin/time -f 'bgzip_fasta\t%e\t%U\t%S\t%P\t%M' bgzip -dc "${NAME}.fasta.gz" >/dev/null
  if [[ "$HAVE_NAF" -eq 1 ]]; then
    /usr/bin/time -f 'naf_fasta\t%e\t%U\t%S\t%P\t%M' unnaf "${NAME}.naf" >/dev/null
  fi
  if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
    /usr/bin/time -f 'binseq_cbq\t%e\t%U\t%S\t%P\t%M' "$BINSEQ_READ" -T "$THREADS" "${NAME}.cbq" >/dev/null
  fi
} 2> "$OUT_DIR/${NAME}_linear_resources.tsv"

rm -f \
  "${NAME}.sfasta.res" \
  "${NAME}.fasta.gz.res" \
  "${NAME}.naf.res" \
  "${NAME}.cbq.res"

popd >/dev/null

cat > "$OUT_DIR/README.md" <<MD
# Sequence archive format benchmark: $NAME

Input: \`$INPUT\`
Kind: \`$KIND\`

Artifacts:
- \`${NAME}_sizes.tsv\`: compressed output sizes
- \`${NAME}_convert.md\`: conversion wall-time benchmark
- \`${NAME}_linear_fasta.md\`: decode-to-FASTA wall-time benchmark
- \`${NAME}_convert_resources.tsv\`: one-shot conversion resource usage
- \`${NAME}_linear_resources.tsv\`: one-shot decode resource usage

Skipped optional tools:
- NAF: $([[ "$HAVE_NAF" -eq 1 ]] && echo "available" || echo "missing ennaf/unnaf")
- binseq: $([[ "$HAVE_BINSEQ" -eq 1 ]] && echo "available" || echo "missing ../binseq or non-DNA kind")
MD

echo "Wrote benchmark artifacts to $OUT_DIR"

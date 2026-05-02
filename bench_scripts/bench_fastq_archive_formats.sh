#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<USAGE
Usage:
  bench_scripts/bench_fastq_archive_formats.sh <name> <input.fastq> [out_dir] [runs] [threads]

Benchmarks FASTQ archival formats that can round-trip to FASTQ text:
  - sfasta
  - bgzip FASTQ
  - uBAM
  - uCRAM
  - NAF, when ennaf/unnaf are installed
  - binseq, when ../binseq is available

Outputs:
  <name>_sizes.tsv
  <name>_convert.{md,csv}
  <name>_linear_fastq.{md,csv}
  <name>_convert_resources.tsv
  <name>_linear_resources.tsv

Notes:
  - uBAM/uCRAM are created with samtools import from FASTQ.
  - CRAM is decoded with samtools fastq and does not require a reference for this
    unmapped-read benchmark path.
  - Commands are skipped when their tools are unavailable.
USAGE
}

if [[ ${1:-} == "-h" || ${1:-} == "--help" || $# -lt 2 ]]; then
  usage
  exit 0
fi

NAME="$1"
INPUT="$2"
OUT_DIR="${3:-bench_fastq_archive_${NAME}}"
RUNS="${4:-5}"
THREADS="${5:-8}"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SFA_BIN="$ROOT/target/release/sfa"
BINSEQ_ROOT="$ROOT/../binseq"
BINSEQ_WRITE="$BINSEQ_ROOT/target/release/examples/write"
BINSEQ_READ="$BINSEQ_ROOT/target/release/examples/read"

command -v hyperfine >/dev/null || { echo "hyperfine required" >&2; exit 1; }
command -v samtools >/dev/null || { echo "samtools required" >&2; exit 1; }
command -v bgzip >/dev/null || { echo "bgzip required" >&2; exit 1; }

HAVE_NAF=0
if command -v ennaf >/dev/null && command -v unnaf >/dev/null; then
  HAVE_NAF=1
fi

HAVE_BINSEQ=0
if [[ -d "$BINSEQ_ROOT" ]]; then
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

SF_OUT="${INPUT_STEM}.sfasta"
"$SFA_BIN" convert "$INPUT_BASENAME" >/dev/null
mv "$SF_OUT" "${NAME}.fastq.sfasta"
SF_OUT="${NAME}.fastq.sfasta"

bgzip -kf --threads "$THREADS" "$INPUT_BASENAME"
mv "${INPUT_BASENAME}.gz" "${NAME}.fastq.gz"

samtools import -@ "$THREADS" -O BAM "$INPUT_BASENAME" -o "${NAME}.ubam"
samtools import -@ "$THREADS" -O CRAM "$INPUT_BASENAME" -o "${NAME}.ucram"

if [[ "$HAVE_NAF" -eq 1 ]]; then
  ennaf --dna --fastq --temp-dir "$WORK_DIR" "$INPUT_BASENAME" -o "${NAME}.naf" >/dev/null
fi

if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
  "$BINSEQ_WRITE" -f cbq -o "${NAME}.cbq" "$INPUT_BASENAME" >/dev/null
fi

{
  printf 'label\tbytes\n'
  printf 'input\t%s\n' "$(stat -Lc %s "$INPUT_BASENAME")"
  printf 'sfasta\t%s\n' "$(stat -c %s "$SF_OUT")"
  printf 'bgzip_fastq\t%s\n' "$(stat -c %s "${NAME}.fastq.gz")"
  printf 'ubam\t%s\n' "$(stat -c %s "${NAME}.ubam")"
  printf 'ucram\t%s\n' "$(stat -c %s "${NAME}.ucram")"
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
  --prepare "rm -f ${INPUT_STEM}.sfasta ${NAME}.fastq.gz ${NAME}.ubam ${NAME}.ucram ${NAME}.naf ${NAME}.cbq"
  --command-name sfasta
  "$SFA_BIN convert '$INPUT_BASENAME' >/dev/null && mv '${INPUT_STEM}.sfasta' '${NAME}.fastq.sfasta'"
  --command-name bgzip_fastq
  "bgzip -kf --threads '$THREADS' '$INPUT_BASENAME' && mv '${INPUT_BASENAME}.gz' '${NAME}.fastq.gz'"
  --command-name ubam
  "samtools import -@ '$THREADS' -O BAM '$INPUT_BASENAME' -o '${NAME}.ubam'"
  --command-name ucram
  "samtools import -@ '$THREADS' -O CRAM '$INPUT_BASENAME' -o '${NAME}.ucram'"
)
if [[ "$HAVE_NAF" -eq 1 ]]; then
  convert_args+=(
    --command-name naf
    "ennaf --dna --fastq --temp-dir '$WORK_DIR' '$INPUT_BASENAME' -o '${NAME}.naf' >/dev/null"
  )
fi
if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
  convert_args+=(
    --command-name binseq_cbq
    "$BINSEQ_WRITE -f cbq -o '${NAME}.cbq' '$INPUT_BASENAME' >/dev/null"
  )
fi
hyperfine "${convert_args[@]}"

rm -f "${NAME}.fastq.sfasta" "${NAME}.fastq.gz" "${NAME}.ubam" "${NAME}.ucram" "${NAME}.naf" "${NAME}.cbq"
"$SFA_BIN" convert "$INPUT_BASENAME" >/dev/null
mv "${INPUT_STEM}.sfasta" "${NAME}.fastq.sfasta"
SF_OUT="${NAME}.fastq.sfasta"
bgzip -kf --threads "$THREADS" "$INPUT_BASENAME"
mv "${INPUT_BASENAME}.gz" "${NAME}.fastq.gz"
samtools import -@ "$THREADS" -O BAM "$INPUT_BASENAME" -o "${NAME}.ubam"
samtools import -@ "$THREADS" -O CRAM "$INPUT_BASENAME" -o "${NAME}.ucram"
if [[ "$HAVE_NAF" -eq 1 ]]; then
  ennaf --dna --fastq --temp-dir "$WORK_DIR" "$INPUT_BASENAME" -o "${NAME}.naf" >/dev/null
fi
if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
  "$BINSEQ_WRITE" -f cbq -o "${NAME}.cbq" "$INPUT_BASENAME" >/dev/null
fi

linear_args=(
  --warmup 1
  --runs "$RUNS"
  --export-markdown "$OUT_DIR/${NAME}_linear_fastq.md"
  --export-csv "$OUT_DIR/${NAME}_linear_fastq.csv"
  --command-name sfasta_fastq
  "$SFA_BIN view --fastq '$SF_OUT' >/dev/null"
  --command-name bgzip_fastq
  "bgzip -dc '${NAME}.fastq.gz' >/dev/null"
  --command-name ubam_fastq
  "samtools fastq -@ '$THREADS' '${NAME}.ubam' >/dev/null"
  --command-name ucram_fastq
  "samtools fastq -@ '$THREADS' '${NAME}.ucram' >/dev/null"
)
if [[ "$HAVE_NAF" -eq 1 ]]; then
  linear_args+=( --command-name naf_fastq "unnaf '${NAME}.naf' >/dev/null" )
fi
if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
  linear_args+=( --command-name binseq_cbq "$BINSEQ_READ -T '$THREADS' '${NAME}.cbq' >/dev/null" )
fi
hyperfine "${linear_args[@]}"

{
  /usr/bin/time -f 'sfasta\t%e\t%U\t%S\t%P\t%M' sh -c "$SFA_BIN convert '$INPUT_BASENAME' >/dev/null && mv '${INPUT_STEM}.sfasta' '${NAME}.fastq.sfasta.res'"
  /usr/bin/time -f 'bgzip_fastq\t%e\t%U\t%S\t%P\t%M' sh -c "bgzip -kf --threads '$THREADS' '$INPUT_BASENAME' && mv '${INPUT_BASENAME}.gz' '${NAME}.fastq.gz.res'"
  /usr/bin/time -f 'ubam\t%e\t%U\t%S\t%P\t%M' samtools import -@ "$THREADS" -O BAM "$INPUT_BASENAME" -o "${NAME}.ubam.res"
  /usr/bin/time -f 'ucram\t%e\t%U\t%S\t%P\t%M' samtools import -@ "$THREADS" -O CRAM "$INPUT_BASENAME" -o "${NAME}.ucram.res"
  if [[ "$HAVE_NAF" -eq 1 ]]; then
    /usr/bin/time -f 'naf\t%e\t%U\t%S\t%P\t%M' ennaf --dna --fastq --temp-dir "$WORK_DIR" "$INPUT_BASENAME" -o "${NAME}.naf.res" >/dev/null
  fi
  if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
    /usr/bin/time -f 'binseq_cbq\t%e\t%U\t%S\t%P\t%M' "$BINSEQ_WRITE" -f cbq -o "${NAME}.cbq.res" "$INPUT_BASENAME" >/dev/null
  fi
} 2> "$OUT_DIR/${NAME}_convert_resources.tsv"

{
  /usr/bin/time -f 'sfasta_fastq\t%e\t%U\t%S\t%P\t%M' "$SFA_BIN" view --fastq "$SF_OUT" >/dev/null
  /usr/bin/time -f 'bgzip_fastq\t%e\t%U\t%S\t%P\t%M' bgzip -dc "${NAME}.fastq.gz" >/dev/null
  /usr/bin/time -f 'ubam_fastq\t%e\t%U\t%S\t%P\t%M' samtools fastq -@ "$THREADS" "${NAME}.ubam" >/dev/null
  /usr/bin/time -f 'ucram_fastq\t%e\t%U\t%S\t%P\t%M' samtools fastq -@ "$THREADS" "${NAME}.ucram" >/dev/null
  if [[ "$HAVE_NAF" -eq 1 ]]; then
    /usr/bin/time -f 'naf_fastq\t%e\t%U\t%S\t%P\t%M' unnaf "${NAME}.naf" >/dev/null
  fi
  if [[ "$HAVE_BINSEQ" -eq 1 ]]; then
    /usr/bin/time -f 'binseq_cbq\t%e\t%U\t%S\t%P\t%M' "$BINSEQ_READ" -T "$THREADS" "${NAME}.cbq" >/dev/null
  fi
} 2> "$OUT_DIR/${NAME}_linear_resources.tsv"

rm -f \
  "${NAME}.fastq.sfasta.res" \
  "${NAME}.fastq.gz.res" \
  "${NAME}.ubam.res" \
  "${NAME}.ucram.res" \
  "${NAME}.naf.res" \
  "${NAME}.cbq.res"

popd >/dev/null

cat > "$OUT_DIR/README.md" <<MD
# FASTQ archive format benchmark: $NAME

Input: \`$INPUT\`

Artifacts:
- \`${NAME}_sizes.tsv\`: compressed output sizes
- \`${NAME}_convert.md\`: conversion wall-time benchmark
- \`${NAME}_linear_fastq.md\`: decode-to-FASTQ wall-time benchmark
- \`${NAME}_convert_resources.tsv\`: one-shot conversion resource usage
- \`${NAME}_linear_resources.tsv\`: one-shot decode resource usage

Skipped optional tools:
- NAF: $([[ "$HAVE_NAF" -eq 1 ]] && echo "available" || echo "missing ennaf/unnaf")
- binseq: $([[ "$HAVE_BINSEQ" -eq 1 ]] && echo "available" || echo "missing ../binseq")
MD

echo "Wrote benchmark artifacts to $OUT_DIR"

#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 3 || $# -gt 5 ]]; then
  cat >&2 <<'EOF'
usage: bench_scripts/bench_preload_tool_matrix.sh <ref_fasta> <query_fastx> <tool> [out_dir] [runs]

Examples:
  bench_scripts/bench_preload_tool_matrix.sh /path/ref.fna /path/reads.fastq minimap2
  bench_scripts/bench_preload_tool_matrix.sh /path/ref.fna /path/reads.fastq seqkit perf_out 5
EOF
  exit 64
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REF="$(realpath "$1")"
QUERY="$(realpath "$2")"
TOOL="$3"
OUT_DIR="${4:-$ROOT/perf_baseline_2026-03-25/preload_tool_matrix}"
RUNS="${5:-5}"
WORK_DIR="${OUT_DIR}/work"

mkdir -p "$OUT_DIR" "$WORK_DIR"
rm -f "$OUT_DIR"/*.md "$OUT_DIR"/*.csv "$OUT_DIR"/*.tsv || true

case "$TOOL" in
  minimap2|seqkit) ;;
  *)
    echo "unsupported tool: $TOOL" >&2
    exit 65
    ;;
esac

command -v hyperfine >/dev/null
command -v gzip >/dev/null
if [[ "$TOOL" == "seqkit" ]]; then
  command -v pixi >/dev/null
else
  command -v "$TOOL" >/dev/null
fi

pushd "$ROOT" >/dev/null
cargo build --release -p sfasta >/dev/null
cargo build --release -p preload >/dev/null

REF_BASE="$WORK_DIR/ref.fa"
QUERY_BASE="$WORK_DIR/$(basename "$QUERY")"
cp "$REF" "$REF_BASE"
cp "$QUERY" "$QUERY_BASE"
gzip -c "$REF_BASE" > "$WORK_DIR/ref.fa.gz"

./target/release/sfa convert "$REF_BASE" >/dev/null 2>&1
mv "$WORK_DIR/ref.sfasta" "$WORK_DIR/ref.fa.sfasta"

cargo run --manifest-path ../binseq/Cargo.toml --example write --release --quiet -- \
  --output "$WORK_DIR/ref.fa.cbq" \
  --format cbq \
  --threads 1 \
  --exclude-quality \
  --blocksize 8192 \
  "$REF_BASE"

case "$TOOL" in
  minimap2)
    PLAIN_CMD="$TOOL -x sr '$REF_BASE' '$QUERY_BASE' >/dev/null"
    GZ_CMD="$TOOL -x sr '$WORK_DIR/ref.fa.gz' '$QUERY_BASE' >/dev/null"
    SFASTA_CMD="./target/release/sfa run -- $TOOL -x sr '$WORK_DIR/ref.fa.sfasta' '$QUERY_BASE' >/dev/null"
    BINSEQ_CMD="./target/release/sfa run -- $TOOL -x sr '$WORK_DIR/ref.fa.cbq' '$QUERY_BASE' >/dev/null"
    TOOL_NATIVE_PLAIN=(minimap2 -x sr "$REF_BASE" "$QUERY_BASE")
    TOOL_NATIVE_GZ=(minimap2 -x sr "$WORK_DIR/ref.fa.gz" "$QUERY_BASE")
    TOOL_SFASTA=(./target/release/sfa run -- minimap2 -x sr "$WORK_DIR/ref.fa.sfasta" "$QUERY_BASE")
    TOOL_BINSEQ=(./target/release/sfa run -- minimap2 -x sr "$WORK_DIR/ref.fa.cbq" "$QUERY_BASE")
    ENABLE_PRELOAD_FORMATS=1
    ;;
  seqkit)
    PLAIN_CMD="pixi run seqkit seq '$REF_BASE' >/dev/null"
    GZ_CMD="pixi run seqkit seq '$WORK_DIR/ref.fa.gz' >/dev/null"
    SFASTA_CMD="./target/release/sfa run -- pixi run seqkit seq '$WORK_DIR/ref.fa.sfasta' >/dev/null"
    BINSEQ_CMD="./target/release/sfa run -- pixi run seqkit seq '$WORK_DIR/ref.fa.cbq' >/dev/null"
    TOOL_NATIVE_PLAIN=(pixi run seqkit seq "$REF_BASE")
    TOOL_NATIVE_GZ=(pixi run seqkit seq "$WORK_DIR/ref.fa.gz")
    TOOL_SFASTA=(./target/release/sfa run -- pixi run seqkit seq "$WORK_DIR/ref.fa.sfasta")
    TOOL_BINSEQ=(./target/release/sfa run -- pixi run seqkit seq "$WORK_DIR/ref.fa.cbq")
    ENABLE_PRELOAD_FORMATS=0
    ;;
esac

if [[ "$ENABLE_PRELOAD_FORMATS" == "1" ]]; then
  hyperfine --warmup 1 --runs "$RUNS" \
    --export-markdown "$OUT_DIR/${TOOL}_sfasta.md" \
    --export-csv "$OUT_DIR/${TOOL}_sfasta.csv" \
    "$SFASTA_CMD"
  /usr/bin/time -f 'sfasta\t%e\t%U\t%S\t%P\t%M' \
    "${TOOL_SFASTA[@]}" >/dev/null \
    2> "$OUT_DIR/${TOOL}_sfasta_resources.tsv"

  hyperfine --warmup 1 --runs "$RUNS" \
    --export-markdown "$OUT_DIR/${TOOL}_binseq.md" \
    --export-csv "$OUT_DIR/${TOOL}_binseq.csv" \
    "$BINSEQ_CMD"
  /usr/bin/time -f 'binseq\t%e\t%U\t%S\t%P\t%M' \
    "${TOOL_BINSEQ[@]}" >/dev/null \
    2> "$OUT_DIR/${TOOL}_binseq_resources.tsv"
else
  {
    echo -e "format\tstatus\tnote"
    if "${TOOL_SFASTA[@]}" >/dev/null 2>"$OUT_DIR/${TOOL}_sfasta_stderr.txt"; then
      echo -e "sfasta\tok\tdirect .sfasta path accepted"
    else
      echo -e "sfasta\tunsupported\tdirect .sfasta path rejected by tool"
    fi
    if "${TOOL_BINSEQ[@]}" >/dev/null 2>"$OUT_DIR/${TOOL}_binseq_stderr.txt"; then
      echo -e "binseq\tok\tdirect .cbq path accepted"
    else
      echo -e "binseq\tunsupported\tdirect .cbq path rejected by tool"
    fi
  } > "$OUT_DIR/${TOOL}_preload_support.tsv"
fi

hyperfine --warmup 1 --runs "$RUNS" \
  --export-markdown "$OUT_DIR/${TOOL}_native.md" \
  --export-csv "$OUT_DIR/${TOOL}_native.csv" \
  "$PLAIN_CMD" \
  "$GZ_CMD"
/usr/bin/time -f 'plain\t%e\t%U\t%S\t%P\t%M' \
  "${TOOL_NATIVE_PLAIN[@]}" >/dev/null \
  2> "$OUT_DIR/${TOOL}_plain_resources.tsv"
/usr/bin/time -f 'gzip\t%e\t%U\t%S\t%P\t%M' \
  "${TOOL_NATIVE_GZ[@]}" >/dev/null \
  2> "$OUT_DIR/${TOOL}_gzip_resources.tsv"

{
  echo -e "format\tsize"
  echo -e "plain\t$(stat -c %s "$REF_BASE")"
  echo -e "gzip\t$(stat -c %s "$WORK_DIR/ref.fa.gz")"
  echo -e "sfasta\t$(stat -c %s "$WORK_DIR/ref.fa.sfasta")"
  echo -e "binseq\t$(stat -c %s "$WORK_DIR/ref.fa.cbq")"
} > "$OUT_DIR/sizes.tsv"

cat > "$OUT_DIR/README.md" <<EOF
# Preload Tool Matrix

Tool:
- $TOOL

Reference:
- \`$REF\`

Query:
- \`$QUERY\`

Compared formats:
- plain FASTA
- gzip FASTA
- sfasta via \`sfa run\` preload
- binseq CBQ via \`sfa run\` preload
EOF

popd >/dev/null

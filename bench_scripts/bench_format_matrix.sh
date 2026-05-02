#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<USAGE
Usage:
  bench_scripts/bench_format_matrix.sh <matrix.tsv> [out_dir] [runs] [threads]

Matrix TSV columns:
  name<TAB>kind<TAB>path

Kinds:
  nanopore-fastq       Long-read FASTQ reads.
  illumina-pe-fastq    Paired-end short-read FASTQ. Use comma-separated R1,R2 paths.
  assembly-fasta       Assembly or transcriptome FASTA.
  fragmented-genome    Many-contig genome FASTA.
  genome-fasta         Non-fragmented or chromosome-scale genome FASTA.
  transcriptome-fasta  RNA-seq assembly/transcriptome FASTA.
  protein-fasta        Protein FASTA.

Output:
  One benchmark subdirectory per row under out_dir.

Examples:
  nanopore    nanopore-fastq       /data/nanopore.fastq
  illumina_pe illumina-pe-fastq    /data/sample_R1.fastq,/data/sample_R2.fastq
  vgerm       fragmented-genome    /data/Vgerm.assembly.fna
USAGE
}

if [[ ${1:-} == "-h" || ${1:-} == "--help" || $# -lt 1 ]]; then
  usage
  exit 0
fi

MATRIX="$1"
OUT_DIR="${2:-bench_format_matrix}"
RUNS="${3:-5}"
THREADS="${4:-8}"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FASTQ_BENCH="$ROOT/bench_scripts/bench_fastq_archive_formats.sh"
SEQ_BENCH="$ROOT/bench_scripts/bench_sequence_archive_formats.sh"

[[ -f "$MATRIX" ]] || { echo "matrix not found: $MATRIX" >&2; exit 1; }

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"

while IFS=$'\t' read -r name kind path; do
  [[ -z "${name:-}" || "${name:0:1}" == "#" ]] && continue
  dataset_out="$OUT_DIR/$name"
  case "$kind" in
    nanopore-fastq)
      bash "$FASTQ_BENCH" "$name" "$path" "$dataset_out" "$RUNS" "$THREADS"
      ;;
    illumina-pe-fastq)
      IFS=',' read -r r1 r2 extra <<< "$path"
      if [[ -z "${r1:-}" || -z "${r2:-}" || -n "${extra:-}" ]]; then
        echo "illumina-pe-fastq path must be R1,R2: $name" >&2
        exit 1
      fi
      bash "$FASTQ_BENCH" "${name}_R1" "$r1" "$dataset_out/R1" "$RUNS" "$THREADS"
      bash "$FASTQ_BENCH" "${name}_R2" "$r2" "$dataset_out/R2" "$RUNS" "$THREADS"
      ;;
    assembly-fasta|fragmented-genome|genome-fasta|transcriptome-fasta)
      bash "$SEQ_BENCH" "$name" "$path" dna "$dataset_out" "$RUNS" "$THREADS"
      ;;
    protein-fasta)
      bash "$SEQ_BENCH" "$name" "$path" protein "$dataset_out" "$RUNS" "$THREADS"
      ;;
    *)
      echo "unknown kind '$kind' for dataset '$name'" >&2
      exit 1
      ;;
  esac
done < "$MATRIX"

cat > "$OUT_DIR/README.md" <<MD
# Format benchmark matrix

Matrix: \`$MATRIX\`

Each subdirectory contains size, conversion, linear decode, and resource artifacts
for the relevant archive formats. FASTQ rows include uBAM/uCRAM. FASTA rows focus
on sequence archive formats and omit uBAM/uCRAM because those are read containers.
MD

echo "Wrote matrix benchmark artifacts to $OUT_DIR"

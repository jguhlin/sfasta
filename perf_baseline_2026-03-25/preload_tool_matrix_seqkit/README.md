# Preload Tool Matrix

Tool:
- seqkit

Reference:
- `/mnt/data/data/sfasta_testing/Vgerm.assembly.fna`

Query:
- `/tmp/reads_100k.fastq`

Compared formats:
- plain FASTA
- gzip FASTA
- sfasta via `sfa run` preload
- binseq CBQ via `sfa run` preload

Result:
- native plain/gzip `seqkit` runs are valid benchmark targets
- preload-backed direct `.sfasta` / `.cbq` runs are not valid in the current design
- `seqkit` uses a Go/raw-syscall-heavy file path and reads the underlying container bytes directly
- under preload it still sees `sfasta...` / `cbq...` file content rather than the virtual FASTA stream and fails with `fastx: invalid FASTA/Q format`

Conclusion:
- keep `seqkit` as a native tool benchmark if useful
- do not treat it as an LD_PRELOAD compatibility target for the current shim

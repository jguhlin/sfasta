# Run existing tools on SFASTA

Build and distribute the Linux/glibc CLI and translator together.

```sh
cargo build --release --locked -p sfasta -p preload
target/release/sfa run -- cat reference.fa.sfasta
target/release/sfa run -- minimap2 -x sr reference.fa.sfasta reads.fastq.sfasta
target/release/sfa run -- samtools faidx reference.fa.sfasta
target/release/sfa run -- samtools faidx reference.fa.sfasta chr1:10001-11000
```

Keep the translator beside `sfa`, set `SFASTA_PRELOAD` to its path, or pass
`sfa run --preload PATH -- COMMAND …`. Archive translation requires `sfa run`.
Its mount lives under a private directory in `/tmp` for the command's lifetime.

## File handling

- Use `.sfasta` or `.sfa` for direct access. Names ending in `.fastq.sfasta`,
  `.fq.sfasta`, `.fastq.sfa`, or `.fq.sfa` request FASTQ. Other names request FASTA.
  FASTQ requires an archive with quality scores.
- Existing gzip/BGZF files take precedence. A missing name ending in
  `.gz`, `.bgz`, or `.fgz` can resolve to the same base name with `.sfasta`.
  The optional BINSEQ backend also recognizes `.cbq`, `.vbq`, and `.bq` for
  direct FASTA reads and as fallback candidates, in that order after SFASTA.
- `samtools faidx` writes its ordinary `.fai` beside the supplied filename.
  Rebuild any index that was made from different text, including differently
  wrapped FASTA. The virtual FASTA uses one sequence line per record.
- SFASTA first access indexes record labels and lengths using memory
  proportional to the record count. Reads decode only the relevant payload
  chunks and can use the kernel page cache. BINSEQ first access scans records
  using the BINSEQ reader to compute text offsets. Keep source archives
  immutable for the duration of the command.

Set `SFASTA_PRELOAD_DISABLE_FALLBACK=1` to disable missing-name substitution.
Set `SFASTA_PRELOAD_DISABLE_PLAIN_HOOKS=1` to limit routing to zlib and HTSlib
open calls. `SFASTA_PRELOAD_FADVISE` accepts `random` (default), `sequential`,
or `off` for SFASTA source access. The former pipe worker and prefetch settings
have been retired.

## Compatibility and verification

The compatibility path requires a Linux/glibc dynamically linked command
using the intercepted libc, zlib, or HTSlib path functions, a usable
`/dev/fuse`, and permission to mount via `fusermount3`. Direct-syscall
programs such as seqkit, statically linked executables, and secure-execution
programs are outside this scope. Descendants that use the mount need to
finish within the lifetime of the wrapped command.

A setup failure exits with status 125. A decode failure is returned to the
reader as an I/O error and makes the wrapper fail even if the tool exits
successfully. Otherwise the wrapper preserves the command's exit status or
reports `128 + signal`.

Run the FUSE compatibility suite on the deployment host:

```sh
SFASTA_TEST_FUSE=1 cargo test --release --locked -p sfasta --test preload_integration
```

The suite requires a C compiler, zlib headers, Python 3, minimap2 and
samtools. It checks Unix file APIs, corrupt and scoreless input, and
alignment and indexed subsequence parity. The initial Linux test versions
are minimap2 2.28-r1209 and samtools 1.19.2 with HTSlib 1.19.

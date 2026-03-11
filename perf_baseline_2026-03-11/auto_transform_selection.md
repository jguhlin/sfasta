# Auto Transform Selection

Current auto-selection behavior for `--archive`:

- sample the first `2048` records or `4 MiB` of sequence, whichever comes first
- if the sample is mostly canonical DNA with only sparse ambiguity, switch sequence compression to `pack2_bit_masked`
- otherwise keep raw sequence compression

## Observed behavior

### `Vgerm.assembly.fna`
- command: `sfa convert --archive Vgerm.assembly.fna`
- selected profile in output: `archive-dna`
- output size: `42,569,499`
- this matches the explicit `--archive-dna` result

### `uniprot_sprot.fasta`
- command: `sfa convert --archive uniprot_sprot.fasta`
- selected profile in output: `archive`
- output size: `64,972,185`
- no DNA transform was applied

## Practical conclusion

Auto-selection is doing the intended job:
- DNA reference-like input is promoted to the DNA archive transform automatically
- non-DNA/protein-like input stays on the plain archive path

That gives a safer archive default without forcing the wrong transform onto proteins.

# Default metadata-level tuning

Question: should `default` / `default-dna` lower zstd levels for `ids`, `headers`, and `quality` while leaving sequence at level 9?

Test profiles:
- baseline current defaults
- `meta_low`: `ids=headers=quality` data/index stores at zstd level 3, sequence unchanged
- `ih_low`: `ids=headers` data/index stores at zstd level 3, sequence and quality unchanged

## Results

### `Vgerm.assembly.fna`

Baseline current auto-selected DNA default:
- file: `42,590,973`
- wall: `0.98s`
- RSS: `94,852 KB`

`meta_low`:
- file: `42,602,656`
- wall: `0.67s`
- RSS: `90,964 KB`
- delta size: `+11,683` (`+0.03%`)

Interpretation:
- On DNA references with negligible IDs/headers, lowering metadata levels barely changes size and improves conversion speed a bit.
- The gain is too small to justify a global preset change on its own.

### `reads_100k.fastq`

Baseline current auto-selected DNA default:
- file: `5,876,597`
- wall: `0.22s`
- RSS: `69,584 KB`

`meta_low` (`ids=headers=quality` at level 3):
- file: `6,134,897`
- wall: `0.18s`
- RSS: `53,804 KB`
- delta size: `+258,300` (`+4.39%`)

`ih_low` (`ids=headers` only at level 3):
- file: `6,375,878`
- wall: `0.31s`
- RSS: `70,092 KB`
- delta size vs baseline: `+499,281` (`+8.50%`)

Interpretation:
- Lowering quality compression is clearly bad.
- Lowering only ids/headers is also bad here because the custom profile did not auto-select the DNA transform that the baseline default uses.
- For FASTQ-like inputs, the current defaults are the right baseline.

### `uniprot_sprot.fasta`

Baseline current default:
- file: `81,303,460`
- wall: `2.35s`
- RSS: `93,112 KB`

`ih_low` (`ids=headers` only at level 3):
- file: `82,768,656`
- wall: `2.07s`
- RSS: `103,192 KB`
- delta size: `+1,465,196` (`+1.80%`)

Interpretation:
- Protein IDs and headers compress materially better at zstd level 9 than level 3.
- Lowering those store levels is not a good default change.

## Conclusion

Do not change the default zstd levels.

What the data says:
- `quality` should stay at level 9 under the current design.
- `ids` and `headers` also benefit materially from the current level on realistic FASTA/FASTQ corpora.
- The one case where lower metadata levels helped (`Vgerm`) was the case where metadata is already negligible.

So the default-level tuning pass does not justify a preset change.

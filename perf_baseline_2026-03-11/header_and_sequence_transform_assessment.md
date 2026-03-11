# Header And Sequence Transform Assessment

## 1. Header transforms

### Current state

After removing the dead header ordinal index, header storage is already mostly just compressed payload bytes.

`uniprot_sprot` archive build:
- header payload: `279,594` bytes
- entries: `571,282`
- average stored suffix length: about `100.94` bytes
- implied raw suffix bytes: about `57.7 MB`
- compressed payload ratio: about `0.48%`

`aves_refprot` archive build:
- header payload: `12,020,556` bytes
- entries: `5,059,383`
- average stored suffix length from sample: about `85` bytes
- implied raw suffix bytes: about `430 MB`
- compressed payload ratio: about `2.8%`

### Header pattern observations

`uniprot` suffixes are highly structured:
- common keys: `OS=`, `OX=`, `PE=`, `SV=`, often `GN=`
- repeated phrases compress extremely well under block-level ZSTD

`aves_refprot` also shows repeated key/value structure in sampled headers.

### Conclusion

A domain-specific header transform is not the next high-value default optimization.

Reason:
- the remaining header payload is already heavily compressed
- repeated tokens like `OS=` and `PE=` are exactly the kind of structure ZSTD already handles well
- added format complexity is unlikely to pay for itself except on a narrow set of header conventions

Recommendation:
- keep headers as plain compressed text by default
- only revisit header transforms if we want an opt-in transform for one specific ecosystem, e.g. UniProt-style metadata splitting

## 2. Sequence transforms for archive-heavy DNA datasets

### Experiment: `Vgerm.assembly.fna`

Baseline:
- profile: `--archive`
- file size: `45,092,184` bytes (`43.00 MiB`)
- sequence section: `43,731,920` bytes
- `faidx` all `138` IDs: `6.031 s`
- conversion time: `93.25 s`

Candidate: sequence `pack3bit + zstd`
- file size: `49,236,888` bytes (`46.96 MiB`)
- sequence section: `47,876,624` bytes
- `faidx` all `138` IDs: `5.913 s`
- conversion time: `52.23 s`

Result:
- file got **larger** by `4,144,704` bytes (`+9.19%`)
- random access was roughly unchanged/slightly faster in this run
- conversion was much faster

### 2-bit transform failure mode

The current `pack2bit` transform hard-fails on any non-`A/C/G/T/U` base.

`Vgerm.assembly.fna` contains `N`, so `pack2bit` is not usable there.

### Interpretation

Current transform support is useful as an opt-in experiment, but not strong enough to be a default archive strategy for real DNA references.

- `pack3bit` is robust to `N`, but it can defeat ZSTD's natural compression and produce larger files.
- `pack2bit` can help on very clean alphabets, but it is too brittle for general reference data.

### What is actually worth building

If we want a serious DNA archive transform, the next transform should be:
- `pack2bit_with_escape` or `pack2bit_masked`

That would mean:
- pack the dominant `A/C/G/T` stream densely
- store sparse `N` / ambiguity positions separately
- keep the transform reversible and block-local

That is much more likely to beat raw `ZSTD` on real genomic references than plain 3-bit packing.

## Overall recommendation

Do not make either of these the next default optimization target.

Priority order:
1. Keep header transforms out of the default path.
2. Keep current sequence transforms opt-in only.
3. If we want another real archive-size project, build a hybrid DNA transform rather than extending plain 2-bit/3-bit packing.

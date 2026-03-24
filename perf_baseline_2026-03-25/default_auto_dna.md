# Default preset auto-promotion to DNA mode

The general `default` preset now samples early input and promotes to `default-dna` when the input is clearly DNA/RNA-like.

Current spot-checks:

| input | command | result |
|---|---|---|
| `Vgerm.assembly.fna` | `sfa convert Vgerm.assembly.fna` | promotes to `default-dna` behavior (`pack2_bit_masked + ZSTD`) |
| protein-like input | default conversion in regression test | stays `default` |

Current DNA access timing on `Vgerm.assembly.sfasta`:

| mode | wall | max rss (KB) |
|---|---:|---:|
| `sfa faidx ... --ids-file /tmp/vgerm_ids_100.txt` | `0:00.35` | `198008` |
| `sfa faidx --threads 8 ... --ids-file /tmp/vgerm_ids_100.txt` | `0:00.18` | `200828` |

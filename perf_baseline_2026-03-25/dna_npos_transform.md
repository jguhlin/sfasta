# DNA N-position transform experiment

Added `pack2_bit_npos`, a specialized DNA transform for canonical `A/C/G/T` plus sparse `N` positions.

Sequence-only compression on `Vgerm.assembly.fna` (`178,317,658` bases, ZSTD level 9):

| transform | compressed bytes |
|---|---:|
| `none` | `51,412,382` |
| `pack2_bit_masked` | `41,320,937` |
| `pack2_bit_npos` | `41,311,297` |

Result:
- `pack2_bit_npos` beats `pack2_bit_masked` by `9,640` bytes on the sequence stream alone.
- It is only valid for DNA-like input with sparse `N` and no `U`/other ambiguous bases.
- Default conversion now auto-selects this narrower transform when the early sample fits that shape; otherwise it falls back to `pack2_bit_masked` or no transform.

//! Expand packed pairs of bases using two register-sized lookup
//! tables.

#[cfg(target_arch = "aarch64")]
use pulp::aarch64::Neon;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
use pulp::x86::V2;

fn nibble_tables(fourth: u8) -> ([u8; 16], [u8; 16])
{
    let alphabet = [b'A', b'C', b'G', fourth];
    (
        std::array::from_fn(|n| alphabet[n >> 2]),
        std::array::from_fn(|n| alphabet[n & 3]),
    )
}

/// Decode complete 16-byte blocks. The caller handles any remaining
/// quads with its scalar lookup table, including on CPUs without this
/// backend.
pub(super) fn unpack_prefix(
    input: &[u8],
    out: &mut [[u8; 4]],
    fourth: u8,
) -> usize
{
    if input.len() < 32 {
        return 0;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let Some(simd) = V2::try_new() else {
        return 0;
    };
    #[cfg(target_arch = "aarch64")]
    let Some(simd) = Neon::try_new() else {
        return 0;
    };

    let (blocks, _) = input.as_chunks::<16>();
    let (output, _) = out.as_chunks_mut::<16>();
    debug_assert_eq!(blocks.len(), output.len());
    simd.vectorize(|| {
        let (first, second) = nibble_tables(fourth);
        for (block, dest) in blocks.iter().zip(output) {
            *dest = expand(simd, block, first, second);
        }
    });
    blocks.len() * 16
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[inline(always)]
fn expand(
    simd: V2,
    input: &[u8; 16],
    first: [u8; 16],
    second: [u8; 16],
) -> [[u8; 4]; 16]
{
    let x = pulp::cast!(*input);
    let mask = simd.sse2._mm_set1_epi8(15);
    let hi = simd
        .sse2
        ._mm_and_si128(simd.sse2._mm_srli_epi16::<4>(x), mask);
    let lo = simd.sse2._mm_and_si128(x, mask);
    let expand_pairs = |nibbles| {
        let a = simd.ssse3._mm_shuffle_epi8(pulp::cast!(first), nibbles);
        let b = simd.ssse3._mm_shuffle_epi8(pulp::cast!(second), nibbles);
        [
            simd.sse2._mm_unpacklo_epi8(a, b),
            simd.sse2._mm_unpackhi_epi8(a, b),
        ]
    };
    pulp::cast!([
        expand_pairs(simd.sse2._mm_unpacklo_epi8(hi, lo)),
        expand_pairs(simd.sse2._mm_unpackhi_epi8(hi, lo)),
    ])
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn expand(
    simd: Neon,
    input: &[u8; 16],
    first: [u8; 16],
    second: [u8; 16],
) -> [[u8; 4]; 16]
{
    let neon = simd.neon;
    let x = pulp::cast!(*input);
    let hi = neon.vshrq_n_u8::<4>(x);
    let lo = neon.vandq_u8(x, neon.vdupq_n_u8(15));
    let expand_pairs = |nibbles| {
        let a = neon.vqtbl1q_u8(pulp::cast!(first), nibbles);
        let b = neon.vqtbl1q_u8(pulp::cast!(second), nibbles);
        [neon.vzip1q_u8(a, b), neon.vzip2q_u8(a, b)]
    };
    pulp::cast!([
        expand_pairs(neon.vzip1q_u8(hi, lo)),
        expand_pairs(neon.vzip2q_u8(hi, lo))
    ])
}

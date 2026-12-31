//! The form for arm64, where every CPU has NEON.
#![allow(unsafe_code)]

use std::arch::aarch64::{
    uint8x16_t, uint8x16x2_t, vandq_u8, vdupq_n_u8, veorq_u8, vld1q_u8, vld2q_u8, vqtbl1q_u8,
    vshrq_n_u8, vst2q_u8,
};

use super::{Tables, scalar};

pub(super) fn mul_add(dst: &mut [u8], src: &[u8], tables: &Tables) {
    // SAFETY: NEON is part of arm64.
    unsafe { neon(dst, src, tables) }
}

#[target_feature(enable = "neon")]
fn neon(dst: &mut [u8], src: &[u8], tables: &Tables) {
    let (dst, dst_rest) = dst.as_chunks_mut::<32>();
    let (src, src_rest) = src.as_chunks::<32>();
    // SAFETY: a table is an array of the 16 bytes that are read.
    let load = |table: [u8; 16]| unsafe { vld1q_u8(table.as_ptr()) };
    let (low, high) = (tables.low.map(load), tables.high.map(load));
    let nibble = vdupq_n_u8(15);
    for (dst, src) in dst.iter_mut().zip(src) {
        // SAFETY: both are arrays of the 32 bytes that are read. The low bytes
        // of the 16 words go into one vector, the high ones into another.
        let (words, sums) = unsafe { (vld2q_u8(src.as_ptr()), vld2q_u8(dst.as_ptr())) };
        let nibbles = [
            vandq_u8(words.0, nibble),
            vshrq_n_u8::<4>(words.0),
            vandq_u8(words.1, nibble),
            vshrq_n_u8::<4>(words.1),
        ];
        let sums = uint8x16x2_t(
            veorq_u8(sums.0, product(&low, &nibbles)),
            veorq_u8(sums.1, product(&high, &nibbles)),
        );
        // SAFETY: `dst` is an array of the 32 bytes that are written.
        unsafe { vst2q_u8(dst.as_mut_ptr(), sums) };
    }
    scalar(dst_rest, src_rest, tables);
}

/// One byte of 16 products: the sum of what the four tables have for the
/// four nibbles.
#[inline]
#[target_feature(enable = "neon")]
fn product(tables: &[uint8x16_t; 4], nibbles: &[uint8x16_t; 4]) -> uint8x16_t {
    veorq_u8(
        veorq_u8(
            vqtbl1q_u8(tables[0], nibbles[0]),
            vqtbl1q_u8(tables[1], nibbles[1]),
        ),
        veorq_u8(
            vqtbl1q_u8(tables[2], nibbles[2]),
            vqtbl1q_u8(tables[3], nibbles[3]),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::super::tests::assert_scalar;
    use super::*;

    #[test]
    fn forms_agree() {
        assert_scalar(mul_add);
    }
}

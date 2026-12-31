//! The forms for x86-64: AVX2, or SSSE3 on a CPU without it.
#![allow(unsafe_code)]

use std::arch::x86_64::{
    __m128i, __m256i, _mm_and_si128, _mm_loadu_si128, _mm_packus_epi16, _mm_set1_epi8,
    _mm_set1_epi16, _mm_shuffle_epi8, _mm_srli_epi16, _mm_storeu_si128, _mm_unpackhi_epi8,
    _mm_unpacklo_epi8, _mm_xor_si128, _mm256_and_si256, _mm256_broadcastsi128_si256,
    _mm256_loadu_si256, _mm256_packus_epi16, _mm256_set1_epi8, _mm256_set1_epi16,
    _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256, _mm256_unpackhi_epi8,
    _mm256_unpacklo_epi8, _mm256_xor_si256,
};

use super::{Tables, scalar};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Form {
    Scalar,
    Ssse3,
    Avx2,
}

fn pick(ssse3: bool, avx2: bool) -> Form {
    if avx2 {
        Form::Avx2
    } else if ssse3 {
        Form::Ssse3
    } else {
        Form::Scalar
    }
}

pub(super) fn mul_add(dst: &mut [u8], src: &[u8], tables: &Tables) {
    let form = pick(
        is_x86_feature_detected!("ssse3"),
        is_x86_feature_detected!("avx2"),
    );
    // SAFETY: `form` is one this CPU has.
    unsafe { run(form, dst, src, tables) }
}

/// # Safety
///
/// The CPU has to have what `form` is named after.
unsafe fn run(form: Form, dst: &mut [u8], src: &[u8], tables: &Tables) {
    match form {
        Form::Scalar => scalar(dst, src, tables),
        // SAFETY: the caller's.
        Form::Ssse3 => unsafe { ssse3(dst, src, tables) },
        // SAFETY: the caller's.
        Form::Avx2 => unsafe { avx2(dst, src, tables) },
    }
}

/// Splits 16 words into their low and their high bytes, looks up what the
/// four nibbles of each add to the product, and zips the bytes back.
#[target_feature(enable = "ssse3")]
fn ssse3(dst: &mut [u8], src: &[u8], tables: &Tables) {
    let (dst, dst_rest) = dst.as_chunks_mut::<32>();
    let (src, src_rest) = src.as_chunks::<32>();
    // SAFETY: a table is an array of the 16 bytes that are read.
    let load = |table: [u8; 16]| unsafe { _mm_loadu_si128(table.as_ptr().cast()) };
    let (low, high) = (tables.low.map(load), tables.high.map(load));
    let (nibble, byte) = (_mm_set1_epi8(15), _mm_set1_epi16(255));
    let product = |tables: &[__m128i; 4], nibbles: &[__m128i; 4]| {
        _mm_xor_si128(
            _mm_xor_si128(
                _mm_shuffle_epi8(tables[0], nibbles[0]),
                _mm_shuffle_epi8(tables[1], nibbles[1]),
            ),
            _mm_xor_si128(
                _mm_shuffle_epi8(tables[2], nibbles[2]),
                _mm_shuffle_epi8(tables[3], nibbles[3]),
            ),
        )
    };
    for (dst, src) in dst.iter_mut().zip(src) {
        let (src, dst) = (src.as_ptr(), dst.as_mut_ptr());
        // SAFETY: both point to arrays of the 32 bytes that are read.
        let (words, sums) = unsafe {
            (
                [
                    _mm_loadu_si128(src.cast()),
                    _mm_loadu_si128(src.add(16).cast()),
                ],
                [
                    _mm_loadu_si128(dst.cast()),
                    _mm_loadu_si128(dst.add(16).cast()),
                ],
            )
        };
        let lows = _mm_packus_epi16(_mm_and_si128(words[0], byte), _mm_and_si128(words[1], byte));
        let highs = _mm_packus_epi16(_mm_srli_epi16::<8>(words[0]), _mm_srli_epi16::<8>(words[1]));
        let nibbles = [
            _mm_and_si128(lows, nibble),
            _mm_and_si128(_mm_srli_epi16::<4>(lows), nibble),
            _mm_and_si128(highs, nibble),
            _mm_and_si128(_mm_srli_epi16::<4>(highs), nibble),
        ];
        let (lows, highs) = (product(&low, &nibbles), product(&high, &nibbles));
        let sums = [
            _mm_xor_si128(sums[0], _mm_unpacklo_epi8(lows, highs)),
            _mm_xor_si128(sums[1], _mm_unpackhi_epi8(lows, highs)),
        ];
        // SAFETY: `dst` points to an array of the 32 bytes that are written.
        unsafe {
            _mm_storeu_si128(dst.cast(), sums[0]);
            _mm_storeu_si128(dst.add(16).cast(), sums[1]);
        }
    }
    scalar(dst_rest, src_rest, tables);
}

/// The same for 32 words. Packing and unpacking work on each half of a
/// vector alone, so the one undoes the other here too.
#[target_feature(enable = "avx2")]
fn avx2(dst: &mut [u8], src: &[u8], tables: &Tables) {
    let (dst, dst_rest) = dst.as_chunks_mut::<64>();
    let (src, src_rest) = src.as_chunks::<64>();
    // SAFETY: a table is an array of the 16 bytes that are read.
    let load = |table: [u8; 16]| unsafe {
        _mm256_broadcastsi128_si256(_mm_loadu_si128(table.as_ptr().cast()))
    };
    let (low, high) = (tables.low.map(load), tables.high.map(load));
    let (nibble, byte) = (_mm256_set1_epi8(15), _mm256_set1_epi16(255));
    let product = |tables: &[__m256i; 4], nibbles: &[__m256i; 4]| {
        _mm256_xor_si256(
            _mm256_xor_si256(
                _mm256_shuffle_epi8(tables[0], nibbles[0]),
                _mm256_shuffle_epi8(tables[1], nibbles[1]),
            ),
            _mm256_xor_si256(
                _mm256_shuffle_epi8(tables[2], nibbles[2]),
                _mm256_shuffle_epi8(tables[3], nibbles[3]),
            ),
        )
    };
    for (dst, src) in dst.iter_mut().zip(src) {
        let (src, dst) = (src.as_ptr(), dst.as_mut_ptr());
        // SAFETY: both point to arrays of the 64 bytes that are read.
        let (words, sums) = unsafe {
            (
                [
                    _mm256_loadu_si256(src.cast()),
                    _mm256_loadu_si256(src.add(32).cast()),
                ],
                [
                    _mm256_loadu_si256(dst.cast()),
                    _mm256_loadu_si256(dst.add(32).cast()),
                ],
            )
        };
        let lows = _mm256_packus_epi16(
            _mm256_and_si256(words[0], byte),
            _mm256_and_si256(words[1], byte),
        );
        let highs = _mm256_packus_epi16(
            _mm256_srli_epi16::<8>(words[0]),
            _mm256_srli_epi16::<8>(words[1]),
        );
        let nibbles = [
            _mm256_and_si256(lows, nibble),
            _mm256_and_si256(_mm256_srli_epi16::<4>(lows), nibble),
            _mm256_and_si256(highs, nibble),
            _mm256_and_si256(_mm256_srli_epi16::<4>(highs), nibble),
        ];
        let (lows, highs) = (product(&low, &nibbles), product(&high, &nibbles));
        let sums = [
            _mm256_xor_si256(sums[0], _mm256_unpacklo_epi8(lows, highs)),
            _mm256_xor_si256(sums[1], _mm256_unpackhi_epi8(lows, highs)),
        ];
        // SAFETY: `dst` points to an array of the 64 bytes that are written.
        unsafe {
            _mm256_storeu_si256(dst.cast(), sums[0]);
            _mm256_storeu_si256(dst.add(32).cast(), sums[1]);
        }
    }
    scalar(dst_rest, src_rest, tables);
}

#[cfg(test)]
mod tests {
    use super::super::tests::assert_scalar;
    use super::*;

    /// Does nothing on a CPU without the form.
    fn agrees(has: bool, form: Form) {
        let _ = has.then(|| {
            // SAFETY: the CPU has it.
            assert_scalar(|dst, src, tables| unsafe { run(form, dst, src, tables) });
        });
    }

    #[test]
    fn picks_the_fastest() {
        assert_eq!(pick(false, false), Form::Scalar);
        assert_eq!(pick(true, false), Form::Ssse3);
        assert_eq!(pick(false, true), Form::Avx2);
        assert_eq!(pick(true, true), Form::Avx2);
    }

    #[test]
    fn scalar_agrees() {
        agrees(true, Form::Scalar);
    }

    #[test]
    fn ssse3_agrees() {
        agrees(is_x86_feature_detected!("ssse3"), Form::Ssse3);
    }

    #[test]
    fn avx2_agrees() {
        agrees(is_x86_feature_detected!("avx2"), Form::Avx2);
    }
}

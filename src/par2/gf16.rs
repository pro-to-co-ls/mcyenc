//! Arithmetic in GF(2^16) with the polynomial 0x1100B, the field PAR2 is
//! computed in.

#[cfg(target_arch = "aarch64")]
mod neon;
#[cfg(target_arch = "x86_64")]
mod x86;

/// The polynomial without its highest bit, which a doubling shifts out.
const POLYNOMIAL: u16 = 0x100B;

fn double(a: u16) -> u16 {
    (a << 1) ^ ((a >> 15) * POLYNOMIAL)
}

/// The product of two elements, bit by bit. `mul_add` is the fast way to
/// multiply many by the same one.
pub fn mul(a: u16, b: u16) -> u16 {
    (0..16)
        .rev()
        .fold(0, |product, bit| double(product) ^ (((b >> bit) & 1) * a))
}

/// The constants of the input slices, in slice order: the powers of 2 with
/// the order 65535, which are those whose exponent shares no factor with it.
/// There are 32,768.
pub(super) fn constants() -> impl Iterator<Item = u16> {
    let powers = std::iter::successors(Some(2), |power| Some(double(*power)));
    (1_u32..)
        .zip(powers)
        .filter(|(n, _)| [3, 5, 17, 257].iter().all(|factor| n % factor != 0))
        .map(|(_, power)| power)
}

/// The products of one coefficient with the 16 values of each nibble of a
/// word, lowest nibble first, as their low and their high bytes. A product
/// is the sum of its four nibbles' products, so 16 bytes a table is all a
/// byte shuffle needs to multiply 16 words.
struct Tables {
    low: [[u8; 16]; 4],
    high: [[u8; 16]; 4],
}

impl Tables {
    fn new(coefficient: u16) -> Self {
        let mut tables = Self {
            low: [[0; 16]; 4],
            high: [[0; 16]; 4],
        };
        let mut product = coefficient;
        for nibble in 0..4 {
            for bit in [1, 2, 4, 8] {
                let [low, high] = product.to_le_bytes();
                for value in 0..bit {
                    tables.low[nibble][bit + value] = tables.low[nibble][value] ^ low;
                    tables.high[nibble][bit + value] = tables.high[nibble][value] ^ high;
                }
                product = double(product);
            }
        }
        tables
    }
}

/// The form every other one has to equal. It also takes the last words, too
/// few for a vector.
fn scalar(dst: &mut [u8], src: &[u8], tables: &Tables) {
    let (dst, src) = (dst.as_chunks_mut::<2>().0, src.as_chunks::<2>().0);
    for (dst, src) in dst.iter_mut().zip(src) {
        let nibbles = [src[0] & 15, src[0] >> 4, src[1] & 15, src[1] >> 4];
        for (nibble, value) in nibbles.into_iter().enumerate() {
            dst[0] ^= tables.low[nibble][usize::from(value)];
            dst[1] ^= tables.high[nibble][usize::from(value)];
        }
    }
}

/// Adds `src` times `coefficient` to `dst`, both of the same even length and
/// read as 16-bit little-endian words, with the fastest form this CPU has.
pub fn mul_add(dst: &mut [u8], src: &[u8], coefficient: u16) {
    let tables = Tables::new(coefficient);
    #[cfg(target_arch = "aarch64")]
    neon::mul_add(dst, src, &tables);
    #[cfg(target_arch = "x86_64")]
    x86::mul_add(dst, src, &tables);
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    scalar(dst, src, &tables);
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// Repeatable random bytes.
    pub fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut state = seed;
        let mut next = || {
            state = state.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            (state >> 56) as u8
        };
        (0..len).map(|_| next()).collect()
    }

    /// Holds a form against the scalar one, for every length up to a few
    /// vectors and coefficients that set every bit.
    pub fn assert_scalar(form: impl Fn(&mut [u8], &[u8], &Tables)) {
        for len in (0..=300).step_by(2) {
            for seed in 0..24 {
                let coefficient = noise(seed ^ 0xC0EF, 2);
                let tables = Tables::new(u16::from_le_bytes([coefficient[0], coefficient[1]]));
                let src = noise(seed + 1000, len);
                let mut expected = noise(seed + 2000, len);
                let mut dst = expected.clone();
                scalar(&mut expected, &src, &tables);
                form(&mut dst, &src, &tables);
                assert_eq!(dst, expected, "{len} bytes times {coefficient:x?}");
            }
        }
    }

    proptest! {
        #[test]
        fn field_laws(a: u16, b: u16, c: u16) {
            prop_assert_eq!(mul(a, 1), a);
            prop_assert_eq!(mul(a, 0), 0);
            prop_assert_eq!(mul(a, b), mul(b, a));
            prop_assert_eq!(mul(a, mul(b, c)), mul(mul(a, b), c));
            prop_assert_eq!(mul(a, b ^ c), mul(a, b) ^ mul(a, c));
        }

        /// What every form is held against is itself held against `mul`.
        #[test]
        fn scalar_multiplies_words(dst: [u16; 5], src: [u16; 5], coefficient: u16) {
            let mut sum = dst.map(u16::to_le_bytes).concat();
            scalar(&mut sum, &src.map(u16::to_le_bytes).concat(), &Tables::new(coefficient));
            let expected: Vec<u8> = dst
                .iter()
                .zip(src)
                .flat_map(|(d, s)| (d ^ mul(s, coefficient)).to_le_bytes())
                .collect();
            prop_assert_eq!(sum, expected);
        }
    }

    #[test]
    fn polynomial() {
        assert_eq!(mul(2, 0x8000), 0x100B);
    }

    #[test]
    fn forms_agree() {
        for seed in 0..24 {
            let src = noise(seed, 300);
            let mut expected = noise(seed + 100, 300);
            let mut dst = expected.clone();
            let coefficient = 0x9D1B_u16.rotate_left(seed as u32) ^ seed as u16;
            scalar(&mut expected, &src, &Tables::new(coefficient));
            mul_add(&mut dst, &src, coefficient);
            assert_eq!(dst, expected);
        }
    }

    #[test]
    fn constants_of_the_input_slices() {
        let first: Vec<u16> = constants().take(8).collect();
        let powers = [1, 2, 4, 7, 8, 11, 13, 14];
        let expected = powers.map(|n| (0..n).fold(1, |power, _| mul(power, 2)));
        assert_eq!(first, expected);
        // Every element of order 65535, each once.
        let mut all: Vec<u16> = constants().take(32_768).collect();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 32_768);
    }
}

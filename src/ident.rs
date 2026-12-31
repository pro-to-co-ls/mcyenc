//! The random identity of a post.

use std::fmt;

use sha2::{Digest, Sha256};

const HEX: &[u8] = b"0123456789abcdef";
const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
const PASSWORD: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
const ID: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
const TLDS: [&str; 3] = ["com", "net", "org"];

/// What a post shows, and the secret its message IDs come from.
pub struct Identity {
    pub hash: String,
    pub password: String,
    pub poster: String,
    pub secret: [u8; 32],
}

/// Without the password and the secret: this ends up in logs and panics.
impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Identity")
            .field("hash", &self.hash)
            .field("password", &format_args!("***"))
            .field("poster", &self.poster)
            .field("secret", &format_args!("***"))
            .finish()
    }
}

impl Identity {
    /// Draws a new identity from `fill`, a source of random bytes.
    pub fn random(fill: &mut dyn FnMut(&mut [u8])) -> Identity {
        let mut hash = [0; 16];
        fill(&mut hash);
        let mut secret = [0; 32];
        fill(&mut secret);
        let password = draw(fill, PASSWORD, 32);
        let name = word(fill);
        let local = word(fill);
        let domain = word(fill);
        let tld = TLDS[below(fill, TLDS.len())];
        Identity {
            hash: hash
                .iter()
                .flat_map(|byte| [byte >> 4, byte & 0x0f])
                .map(|digit| char::from(HEX[usize::from(digit)]))
                .collect(),
            password,
            poster: format!("{name} <{local}@{domain}.{tld}>"),
            secret,
        }
    }
}

/// A number below `n`. Eight random bytes scaled down to the range: the bias
/// is below 2^-57, and any source of bytes gives an answer at once.
fn below(fill: &mut dyn FnMut(&mut [u8]), n: usize) -> usize {
    let mut bytes = [0; 8];
    fill(&mut bytes);
    ((u128::from(u64::from_le_bytes(bytes)) * n as u128) >> 64) as usize
}

/// `length` characters of `alphabet`.
fn draw(fill: &mut dyn FnMut(&mut [u8]), alphabet: &[u8], length: usize) -> String {
    (0..length)
        .map(|_| char::from(alphabet[below(fill, alphabet.len())]))
        .collect()
}

/// 6 to 12 lowercase letters.
fn word(fill: &mut dyn FnMut(&mut [u8])) -> String {
    let length = 6 + below(fill, 7);
    draw(fill, LETTERS, length)
}

/// The message ID of one attempt at one part, without angle brackets.
pub fn message_id(secret: &[u8; 32], file: u32, part: u32, attempt: u32) -> String {
    let mut seed = Sha256::new().chain_update(secret);
    for number in [file, part, attempt] {
        seed.update(number.to_be_bytes());
    }
    // The ID takes more bytes than one digest has: the ones after the first
    // have a counter byte appended. `below` takes 8 bytes at a time.
    let mut block: [u8; 32] = seed.clone().finalize().into();
    let mut used = 0;
    let mut counter = 0u8;
    let mut fill = |bytes: &mut [u8]| {
        if used == block.len() {
            counter += 1;
            block = seed.clone().chain_update([counter]).finalize().into();
            used = 0;
        }
        bytes.copy_from_slice(&block[used..used + bytes.len()]);
        used += bytes.len();
    };

    let local = draw(&mut fill, ID, 24);
    let length = 8 + below(&mut fill, 5);
    let domain = draw(&mut fill, LETTERS, length);
    let tld = TLDS[below(&mut fill, TLDS.len())];
    format!("{local}@{domain}.{tld}")
}

/// The subject of one part, counters padded to the width of their totals.
pub fn subject(hash: &str, file: u32, files: u32, name: &str, part: u32, parts: u32) -> String {
    let file_width = files.to_string().len();
    let part_width = parts.to_string().len();
    format!("{hash} [{file:0file_width$}/{files}] \"{name}\" yEnc ({part:0part_width$}/{parts})")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `word` is `length` characters that all pass `allowed`.
    fn assert_made_of(
        word: &str,
        length: std::ops::RangeInclusive<usize>,
        allowed: fn(&u8) -> bool,
    ) {
        assert!(length.contains(&word.len()), "length of {word}");
        assert!(
            word.bytes().all(|byte| allowed(&byte)),
            "characters of {word}"
        );
    }

    fn assert_lowercase(word: &str, length: std::ops::RangeInclusive<usize>) {
        assert_made_of(word, length, u8::is_ascii_lowercase);
    }

    fn tld(word: &str) -> bool {
        ["com", "net", "org"].contains(&word)
    }

    fn assert_forms(identity: &Identity) {
        assert_made_of(
            &identity.hash,
            32..=32,
            |byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        );
        assert_made_of(&identity.password, 32..=32, u8::is_ascii_alphanumeric);
        let (name, address) = identity.poster.split_once(" <").unwrap();
        let (local, domain) = address.strip_suffix('>').unwrap().split_once('@').unwrap();
        let (domain, ending) = domain.split_once('.').unwrap();
        for word in [name, local, domain] {
            assert_lowercase(word, 6..=12);
        }
        assert!(tld(ending), "{}", identity.poster);
    }

    fn random() -> Identity {
        Identity::random(&mut |buffer| getrandom::fill(buffer).unwrap())
    }

    #[test]
    fn forms() {
        for _ in 0..100 {
            assert_forms(&random());
        }
    }

    #[test]
    fn two_draws_differ() {
        let (one, two) = (random(), random());
        assert_ne!(one.hash, two.hash);
        assert_ne!(one.password, two.password);
        assert_ne!(one.poster, two.poster);
        assert_ne!(one.secret, two.secret);
    }

    #[test]
    fn lowest_draws() {
        let identity = Identity::random(&mut |buffer| buffer.fill(0));
        assert_forms(&identity);
        assert_eq!(identity.hash, "0".repeat(32));
        assert_eq!(identity.password, "A".repeat(32));
        assert_eq!(identity.poster, "aaaaaa <aaaaaa@aaaaaa.com>");
        assert_eq!(identity.secret, [0; 32]);
    }

    #[test]
    fn highest_draws() {
        let identity = Identity::random(&mut |buffer| buffer.fill(0xff));
        assert_forms(&identity);
        assert_eq!(identity.hash, "f".repeat(32));
        assert_eq!(identity.password, "9".repeat(32));
        assert_eq!(
            identity.poster,
            "zzzzzzzzzzzz <zzzzzzzzzzzz@zzzzzzzzzzzz.org>"
        );
        assert_eq!(identity.secret, [0xff; 32]);
    }

    #[test]
    fn debug_hides_password_and_secret() {
        let identity = random();
        let text = format!("{identity:?}");
        assert!(!text.contains(&identity.password), "{text}");
        assert!(!text.contains(&format!("{:?}", identity.secret)), "{text}");
        assert!(text.contains("password: ***, "), "{text}");
        assert!(text.contains("secret: ***"), "{text}");
        assert!(text.contains(&identity.hash), "{text}");
    }

    #[test]
    fn message_id_form() {
        for part in 0..100 {
            let id = message_id(&[3; 32], 1, part, 1);
            let (local, domain) = id.split_once('@').unwrap();
            let (domain, ending) = domain.split_once('.').unwrap();
            assert_made_of(local, 24..=24, |byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit()
            });
            assert_lowercase(domain, 8..=12);
            assert!(tld(ending), "{id}");
        }
    }

    /// IDs are derived again on every later start, so they must not move.
    /// The value was computed outside this code, with Python's hashlib.
    #[test]
    fn message_id_known_answer() {
        let secret: [u8; 32] = std::array::from_fn(|index| index as u8);
        assert_eq!(
            message_id(&secret, 1, 2, 3),
            "0rl7p34tr2z3pn3wwpuui2p7@mqnebxagah.net"
        );
    }

    #[test]
    fn message_id_depends_on_every_input() {
        let id = message_id(&[3; 32], 1, 2, 3);
        assert_eq!(message_id(&[3; 32], 1, 2, 3), id);
        assert_ne!(message_id(&[4; 32], 1, 2, 3), id);
        assert_ne!(message_id(&[3; 32], 9, 2, 3), id);
        assert_ne!(message_id(&[3; 32], 1, 9, 3), id);
        assert_ne!(message_id(&[3; 32], 1, 2, 9), id);
    }

    #[test]
    fn subjects() {
        assert_eq!(
            subject("h", 3, 14, "h.7z.003", 17, 140),
            "h [03/14] \"h.7z.003\" yEnc (017/140)"
        );
        assert_eq!(
            subject("h", 1, 1, "h.7z", 1, 1),
            "h [1/1] \"h.7z\" yEnc (1/1)"
        );
    }
}

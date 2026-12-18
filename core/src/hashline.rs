//! Hashline anchor hashing (pure Rust): `LINE#HASH` where HASH is two
//! characters of a fixed alphabet derived from xxh32 of the trimmed line.

pub const HASH_ALPHABET: [u8; 16] = *b"ZPMQVRWSNKTXJBYH";
const HASH_SEED: u32 = 0;

pub fn compute_line_hash(content: &str, line_number: usize) -> String {
    let trimmed = content.trim_end_matches([' ', '\t', '\r']);
    let hash_input: &str = if trimmed.is_empty() {
        &line_number.to_string()
    } else {
        trimmed
    };
    let h = xxhash_rust::xxh32::xxh32(hash_input.as_bytes(), HASH_SEED);
    let b = h as u8;
    format!(
        "{}{}",
        HASH_ALPHABET[(b >> 4) as usize] as char,
        HASH_ALPHABET[(b & 0x0f) as usize] as char
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_is_stable_two_chars_and_normalizes_whitespace() {
        let a = compute_line_hash("fn main() {}", 1);
        assert_eq!(a, compute_line_hash("fn main() {}", 1));
        assert_eq!(a.len(), 2);
        assert!(a.bytes().all(|b| HASH_ALPHABET.contains(&b)));
        assert_eq!(
            compute_line_hash("let x = 1  ", 2),
            compute_line_hash("let x = 1", 2)
        );
        assert_ne!(compute_line_hash("", 1), compute_line_hash("", 2));
        assert_ne!(compute_line_hash("a", 1), compute_line_hash("b", 1));
    }
}

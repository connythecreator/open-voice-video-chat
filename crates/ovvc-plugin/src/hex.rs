//! Lowercase hex for the manifest wire format.
//!
//! The crate deliberately keeps the dependency list to the signing and hashing
//! primitives the manifest needs, so the two direction conversions live here
//! instead of pulling in `hex`.

/// Encode bytes as lowercase hex.
pub(crate) fn encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)] as char);
        out.push(DIGITS[usize::from(byte & 0x0f)] as char);
    }
    out
}

/// Decode `text` into exactly `N` bytes.
///
/// Uppercase digits are accepted on the way in: a hand-written manifest is a
/// manifest, and normalising it to the canonical lowercase form happens on the
/// next encode.
pub(crate) fn decode_into<const N: usize>(text: &str) -> Option<[u8; N]> {
    let bytes = text.as_bytes();
    if bytes.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for i in 0..N {
        let high = digit(bytes[i * 2])?;
        let low = digit(bytes[i * 2 + 1])?;
        out[i] = (high << 4) | low;
    }
    Some(out)
}

/// Whether `text` is exactly `len` lowercase hex digits, the canonical form.
pub(crate) fn is_canonical_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

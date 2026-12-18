//! Lowercase hexadecimal, kept local so the adapter has no extra dependency.

use crate::Error;

pub fn encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

pub fn decode_20(value: &str) -> Result<[u8; 20], Error> {
    let bytes = value.as_bytes();
    if bytes.len() != 40 {
        return Err(Error::InvalidMagnet(
            "btih hex must be 40 characters".into(),
        ));
    }
    let mut out = [0u8; 20];
    for (index, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        out[index] = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Ok(out)
}

fn nibble(byte: u8) -> Result<u8, Error> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(Error::InvalidMagnet("invalid hex digit".into())),
    }
}

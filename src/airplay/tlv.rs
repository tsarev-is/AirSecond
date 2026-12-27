//! TLV8, the encoding of HomeKit-style pairing messages.

use std::collections::HashMap;

pub const METHOD: u8 = 0x00;
pub const IDENTIFIER: u8 = 0x01;
pub const SALT: u8 = 0x02;
pub const PUBLIC_KEY: u8 = 0x03;
pub const PROOF: u8 = 0x04;
pub const ENCRYPTED: u8 = 0x05;
pub const STATE: u8 = 0x06;
pub const ERROR: u8 = 0x07;
pub const RETRY_DELAY: u8 = 0x08;
pub const SIGNATURE: u8 = 0x0a;
pub const ACL: u8 = 0x12;

pub fn encode(items: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (tag, value) in items {
        if value.is_empty() {
            out.extend([*tag, 0]);
        }
        for chunk in value.chunks(255) {
            out.extend([*tag, chunk.len() as u8]);
            out.extend(chunk);
        }
    }
    out
}

/// Decodes a message, joining values split over several items of one tag.
pub fn decode(mut data: &[u8]) -> HashMap<u8, Vec<u8>> {
    let mut items: HashMap<u8, Vec<u8>> = HashMap::new();
    while let [tag, length, rest @ ..] = data {
        let length = *length as usize;
        if length > rest.len() {
            break;
        }
        items.entry(*tag).or_default().extend(&rest[..length]);
        data = &rest[length..];
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_values_survive_the_round_trip() {
        let key = vec![7u8; 384];
        let wire = encode(&[(STATE, &[3]), (PUBLIC_KEY, &key)]);
        assert_eq!(wire.len(), 3 + 384 + 4);
        let items = decode(&wire);
        assert_eq!(items[&STATE], [3]);
        assert_eq!(items[&PUBLIC_KEY], key);
    }

    #[test]
    fn truncated_input_does_not_panic() {
        assert!(decode(&[STATE, 5, 1]).is_empty());
        assert!(decode(&[STATE]).is_empty());
    }
}

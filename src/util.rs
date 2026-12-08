//! Small shared helpers.

/// Decode a 64-character hex string into 32 bytes.
pub fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    hex::decode_to_slice(s.trim(), &mut out).ok()?;
    Some(out)
}

/// Full lowercase hex of a 32-byte id.
pub fn hex32(b: &[u8; 32]) -> String {
    hex::encode(b)
}

/// First four bytes as hex, for log lines.
pub fn hex_prefix(id: &[u8; 32]) -> String {
    hex::encode(&id[..4])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let id = [0xabu8; 32];
        assert_eq!(parse_hex32(&hex32(&id)), Some(id));
        assert_eq!(hex_prefix(&id), "abababab");
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_hex32("zz").is_none());
        assert!(parse_hex32(&"a".repeat(63)).is_none());
        assert!(parse_hex32(&"g".repeat(64)).is_none());
    }
}

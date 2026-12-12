fn decode_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Strict standard base64 (RFC 4648 §4) with optional padding.
/// When padding is present, the input length must be a multiple of 4 and the
/// trailing unused bits in the final quantum must be zero.
pub fn decode(input: &[u8]) -> Option<Vec<u8>> {
    if input.is_empty() {
        return Some(Vec::new());
    }

    let data = if input.ends_with(b"=") {
        if !input.len().is_multiple_of(4) {
            return None;
        }
        if input.ends_with(b"==") {
            &input[..input.len() - 2]
        } else {
            &input[..input.len() - 1]
        }
    } else {
        input
    };

    if data.len() % 4 == 1 {
        return None;
    }

    let mut out = Vec::with_capacity((data.len() / 4) * 3 + (data.len() % 4).saturating_sub(1));
    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        let a = decode_val(chunk[0])?;
        let b = decode_val(chunk[1])?;
        let c = decode_val(chunk[2])?;
        let d = decode_val(chunk[3])?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
    }

    match chunks.remainder() {
        [] => {}
        [x, y] => {
            let a = decode_val(*x)?;
            let b = decode_val(*y)?;
            if b & 0x0f != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        }
        [x, y, z] => {
            let a = decode_val(*x)?;
            let b = decode_val(*y)?;
            let c = decode_val(*z)?;
            if c & 0x03 != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => return None,
    }

    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_standard_padded_and_unpadded() {
        assert_eq!(decode(b""), Some(b"".to_vec()));
        assert_eq!(decode(b"Zg=="), Some(b"f".to_vec()));
        assert_eq!(decode(b"Zg"), Some(b"f".to_vec()));
        assert_eq!(decode(b"Zm8="), Some(b"fo".to_vec()));
        assert_eq!(decode(b"Zm8"), Some(b"fo".to_vec()));
        assert_eq!(decode(b"Zm9v"), Some(b"foo".to_vec()));
        assert_eq!(
            decode(b"SW5zdGFsbGluZyB1cGRhdGVz"),
            Some(b"Installing updates".to_vec())
        );
        assert_eq!(
            decode(b"QXBwbHkgMyB0byBhZGQsIDEgdG8gY2hhbmdlLCAwIHRvIGRlc3Ryb3k/"),
            Some(b"Apply 3 to add, 1 to change, 0 to destroy?".to_vec())
        );
        assert_eq!(decode(b"+/8="), Some(vec![0xfb, 0xff]));
        assert_eq!(decode(b"+/8"), Some(vec![0xfb, 0xff]));
    }

    #[test]
    fn rejects_invalid_padding_length_chars_and_nonzero_trailing_bits() {
        assert_eq!(decode(b"A"), None);
        assert_eq!(decode(b"Zg="), None);
        assert_eq!(decode(b"Zm8=="), None);
        assert_eq!(decode(b"Zm9v="), None);
        assert_eq!(decode(b"==="), None);
        assert_eq!(decode(b"===="), None);
        assert_eq!(decode(b"Zg==Zg=="), None);
        assert_eq!(decode(b"Zh=="), None);
        assert_eq!(decode(b"Zm9="), None);
        assert_eq!(decode(b"Zm9!"), None);
        assert_eq!(decode(b"Zm 9v"), None);
        assert_eq!(decode(b"Zm-v"), None);
        assert_eq!(decode(b"Zm_v"), None);
    }
}

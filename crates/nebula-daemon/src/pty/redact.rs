use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::Engine;

/// Shorter values would match ordinary output.
const MIN_VALUE_LEN: usize = 8;

pub struct Redactor {
    patterns: Vec<(Vec<u8>, Vec<u8>)>,
    held: Vec<u8>,
}

impl Redactor {
    /// None when no injected value reaches [`MIN_VALUE_LEN`].
    pub fn new(secrets: &[(String, String)]) -> Option<Self> {
        let mut patterns = Vec::new();
        Self::push_patterns(&mut patterns, secrets);
        (!patterns.is_empty()).then_some(Self {
            patterns,
            held: Vec::new(),
        })
    }

    /// Appends patterns for `secrets`, leaving existing patterns and any held
    /// tail untouched. Values shorter than [`MIN_VALUE_LEN`] are ignored.
    pub fn extend(&mut self, secrets: &[(String, String)]) {
        Self::push_patterns(&mut self.patterns, secrets);
    }

    fn push_patterns(patterns: &mut Vec<(Vec<u8>, Vec<u8>)>, secrets: &[(String, String)]) {
        for (key, value) in secrets {
            if value.len() < MIN_VALUE_LEN {
                continue;
            }
            let label = format!("[REDACTED:{key}]").into_bytes();
            let encoded = STANDARD_NO_PAD.encode(value).into_bytes();
            if value.contains('\n') {
                let onlcr = value.replace('\n', "\r\n").into_bytes();
                patterns.push((onlcr, label.clone()));
            }
            patterns.push((value.as_bytes().to_vec(), label.clone()));
            patterns.push((encoded, label));
        }
    }

    /// Redacts one read. Holds back only a tail that is still the start of
    /// some value; the next [`Self::feed`] or [`Self::finish`] releases it.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut buf = std::mem::take(&mut self.held);
        buf.extend_from_slice(chunk);
        self.scan(&buf, false)
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let buf = std::mem::take(&mut self.held);
        self.scan(&buf, true)
    }

    pub(crate) fn has_short_held(&self) -> bool {
        !self.held.is_empty() && self.held.len() < MIN_VALUE_LEN
    }

    pub(crate) fn flush_short_held(&mut self) -> Vec<u8> {
        if self.has_short_held() {
            self.finish()
        } else {
            Vec::new()
        }
    }

    fn scan(&mut self, buf: &[u8], eof: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(buf.len());
        let mut i = 0;
        while i < buf.len() {
            let rest = &buf[i..];
            let full = self
                .patterns
                .iter()
                .filter(|(value, _)| rest.starts_with(value))
                .max_by_key(|(value, _)| value.len());
            let may_grow = !eof
                && self
                    .patterns
                    .iter()
                    .any(|(value, _)| value.len() > rest.len() && value.starts_with(rest));
            if may_grow {
                self.held = rest.to_vec();
                return out;
            }
            match full {
                Some((value, label)) => {
                    out.extend_from_slice(label);
                    i += value.len();
                }
                None => {
                    out.push(buf[i]);
                    i += 1;
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "s3cr3t-T0KEN-value";

    fn redactor(pairs: &[(&str, &str)]) -> Redactor {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Redactor::new(&owned).expect("a value of 8+ bytes seeds a redactor")
    }

    fn run(r: &mut Redactor, chunks: &[&[u8]]) -> String {
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend(r.feed(chunk));
        }
        out.extend(r.finish());
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_value_in_one_chunk_is_replaced_by_its_key() {
        let mut r = redactor(&[("API_TOKEN", TOKEN)]);
        let out = run(&mut r, &[format!("token={TOKEN}\r\n").as_bytes()]);
        assert_eq!(out, "token=[REDACTED:API_TOKEN]\r\n");
    }

    #[test]
    fn a_value_split_across_two_and_three_chunks_is_still_replaced() {
        let line = format!("a {TOKEN} b");
        let bytes = line.as_bytes();
        for cut in 1..bytes.len() {
            let mut r = redactor(&[("API_TOKEN", TOKEN)]);
            let out = run(&mut r, &[&bytes[..cut], &bytes[cut..]]);
            assert_eq!(out, "a [REDACTED:API_TOKEN] b", "two chunks cut at {cut}");
        }
        for first in 1..bytes.len() - 1 {
            for second in first + 1..bytes.len() {
                let mut r = redactor(&[("API_TOKEN", TOKEN)]);
                let out = run(
                    &mut r,
                    &[&bytes[..first], &bytes[first..second], &bytes[second..]],
                );
                assert_eq!(
                    out, "a [REDACTED:API_TOKEN] b",
                    "three chunks cut at {first},{second}"
                );
            }
        }
    }

    #[test]
    fn the_longest_of_two_values_sharing_a_prefix_wins() {
        let mut r = redactor(&[("SHORT", "prefix-12345"), ("LONG", "prefix-12345-and-more")]);
        let out = run(&mut r, &[b"x prefix-12345-and", b"-more y prefix-12345 z"]);
        assert_eq!(out, "x [REDACTED:LONG] y [REDACTED:SHORT] z");
    }

    #[test]
    fn a_read_ending_where_the_shorter_value_ends_still_masks_the_longer() {
        let mut r = redactor(&[("SHORT", "prefix-12345"), ("LONG", "prefix-12345-and-more")]);
        let out = run(&mut r, &[b"x prefix-12345", b"-and-more y"]);
        assert_eq!(out, "x [REDACTED:LONG] y");
    }

    #[test]
    fn a_false_start_restarts_the_match_one_byte_later() {
        let mut r = redactor(&[("K", "abcabcdx")]);
        let out = run(&mut r, &[b"abcab", b"cabcdx!"]);
        assert_eq!(out, "abc[REDACTED:K]!");
    }

    #[test]
    fn non_matching_bytes_are_never_held_back() {
        let mut r = redactor(&[("API_TOKEN", TOKEN)]);
        assert_eq!(r.feed(b"plain output\r\n"), b"plain output\r\n");
        assert_eq!(
            r.feed(b"ends in s3c"),
            b"ends in ",
            "only the possible prefix waits"
        );
        assert_eq!(
            r.feed(b"ond line"),
            b"s3cond line",
            "a dead prefix goes out on the next read"
        );
        assert_eq!(r.feed(b"tail s3cr3t"), b"tail ");
        assert_eq!(r.finish(), b"s3cr3t", "EOF flushes what was held");
    }

    #[test]
    fn values_shorter_than_eight_bytes_are_not_redacted() {
        assert!(Redactor::new(&[("PORT".into(), "5432".into())]).is_none());
        let mut r = redactor(&[("PORT", "5432"), ("API_TOKEN", TOKEN)]);
        assert_eq!(run(&mut r, &[b"port 5432"]), "port 5432");
    }

    #[test]
    fn a_multiline_value_is_replaced_in_the_ptys_crlf_form_even_split_at_the_newline() {
        let mut r = redactor(&[("CERT", "first-line-secret\nsecond-line-secret")]);
        let shown = b"x first-line-secret\r\nsecond-line-secret y";
        let cut = shown.iter().position(|b| *b == b'\r').unwrap() + 1;
        let out = run(&mut r, &[&shown[..cut], &shown[cut..]]);
        assert_eq!(out, "x [REDACTED:CERT] y");
    }

    #[test]
    fn the_base64_form_of_a_value_is_replaced_too() {
        let mut r = redactor(&[("API_TOKEN", TOKEN)]);
        let encoded = "czNjcjN0LVQwS0VOLXZhbHVl";
        let out = run(&mut r, &[format!("b64 {encoded}\n").as_bytes()]);
        assert_eq!(out, "b64 [REDACTED:API_TOKEN]\n");
    }
}

//! Native halves of the Rust runtime's `TextEncoder` / `TextDecoder` and
//! `atob` / `btoa` (crates/sandbox/runtime/text.js and small.js). The JS
//! classes keep the web API (labels, options, streaming state, error types);
//! the byte work happens here, because pure-JS polyfills are O(n²) in
//! QuickJS (encoding 1 MB took minutes).
//!
//! The engine exposes these as `__host_utf8_*`, `__host_atob` and `__host_btoa`.
//! Unlike the other `__host_*` functions they are used only by the runtime,
//! which captures them while it is evaluated and deletes them from the global
//! object before any site code runs.

use std::borrow::Cow;

use base64::Engine as _;
use base64::alphabet;
use base64::engine::general_purpose::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

/// Unpadded standard base64 that ignores the leftover bits of a partial final
/// group, as `atob` does.
const FORGIVING: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireNone),
);

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// UTF-8 decode as the WHATWG Encoding Standard's decoder: a leading BOM is
/// dropped when `strip_bom`, and each invalid sequence becomes one U+FFFD
/// (substitution of maximal subparts, which is what both the standard and
/// `String::from_utf8_lossy` do) or, when `fatal`, the result is `None`.
pub(crate) fn utf8_decode(bytes: &[u8], fatal: bool, strip_bom: bool) -> Option<Cow<'_, str>> {
    let bytes = if strip_bom {
        bytes.strip_prefix(BOM).unwrap_or(bytes)
    } else {
        bytes
    };
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(Cow::Borrowed(s)),
        Err(_) if fatal => None,
        Err(_) => Some(String::from_utf8_lossy(bytes)),
    }
}

/// The longest prefix of `s` whose UTF-8 fits in `cap` bytes
/// without splitting a character, and how many UTF-16 code units it covers.
pub(crate) fn encode_into_prefix(s: &str, cap: usize) -> (&str, usize) {
    if s.len() <= cap {
        return (s, s.encode_utf16().count());
    }
    let mut end = 0;
    let mut units = 0;
    for c in s.chars() {
        let next = end + c.len_utf8();
        if next > cap {
            break;
        }
        end = next;
        units += c.len_utf16();
    }
    (&s[..end], units)
}

/// `atob` (the HTML standard's forgiving-base64 decode): drop
/// `[\t\n\f\r ]`, strip one or two trailing `=` when the length is a multiple
/// of 4, then reject a length of 4n+1 or anything outside `[+/0-9A-Za-z]`.
/// Leftover bits of a partial final group are ignored. The result is a binary
/// string (one char per byte); `None` means InvalidCharacterError.
pub(crate) fn atob(s: &str) -> Option<String> {
    let mut input: Vec<u8> = Vec::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' | '\n' | '\x0C' | '\r' | ' ' => {}
            'A'..='Z' | 'a'..='z' | '0'..='9' | '+' | '/' | '=' => input.push(c as u8),
            _ => return None,
        }
    }
    if input.len().is_multiple_of(4) {
        if input.ends_with(b"==") {
            input.truncate(input.len() - 2);
        } else if input.ends_with(b"=") {
            input.truncate(input.len() - 1);
        }
    }
    if input.len() % 4 == 1 || input.contains(&b'=') {
        return None;
    }
    // The input is now unpadded base64 alphabet of a valid length.
    let bytes = FORGIVING.decode(&input).ok()?;
    Some(bytes.into_iter().map(char::from).collect())
}

/// `btoa`: standard, padded base64 of a binary string; `None` (an
/// InvalidCharacterError) if a char is above U+00FF.
pub(crate) fn btoa(s: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(s.len());
    for c in s.chars() {
        bytes.push(u8::try_from(u32::from(c)).ok()?);
    }
    Some(STANDARD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_replaces_maximal_subparts() {
        let d = |b: &[u8]| utf8_decode(b, false, true).map(Cow::into_owned);
        assert_eq!(d(b"a\xffb").as_deref(), Some("a\u{fffd}b"));
        // A truncated 3-byte sequence is one replacement, then the next byte.
        assert_eq!(d(b"\xe2\x82A").as_deref(), Some("\u{fffd}A"));
        // Overlong / surrogate encodings: one replacement per byte.
        assert_eq!(d(b"\xc0\xaf").as_deref(), Some("\u{fffd}\u{fffd}"));
        assert_eq!(
            d(b"\xed\xa0\x80").as_deref(),
            Some("\u{fffd}\u{fffd}\u{fffd}")
        );
        assert_eq!(d(b"\xef\xbb\xbfhi").as_deref(), Some("hi"));
        assert_eq!(
            utf8_decode(b"\xef\xbb\xbfhi", false, false).as_deref(),
            Some("\u{feff}hi")
        );
        assert_eq!(utf8_decode(b"a\xff", true, true), None);
        assert_eq!(utf8_decode(b"ok", true, true).as_deref(), Some("ok"));
    }

    #[test]
    fn encode_into_never_splits_a_char() {
        assert_eq!(
            encode_into_prefix("a\u{e9}\u{1f44b}", 100),
            ("a\u{e9}\u{1f44b}", 4)
        );
        assert_eq!(encode_into_prefix("a\u{e9}\u{1f44b}", 6), ("a\u{e9}", 2));
        assert_eq!(
            encode_into_prefix("a\u{e9}\u{1f44b}", 7),
            ("a\u{e9}\u{1f44b}", 4)
        );
        assert_eq!(encode_into_prefix("\u{e9}", 1), ("", 0));
        assert_eq!(encode_into_prefix("", 0), ("", 0));
    }

    #[test]
    fn atob_matches_the_base64_package() {
        assert_eq!(atob("aGkh/w==").as_deref(), Some("hi!\u{ff}"));
        assert_eq!(atob(" aG\tkh\n/w = =").as_deref(), Some("hi!\u{ff}"));
        assert_eq!(atob("aGkh/w").as_deref(), Some("hi!\u{ff}"));
        assert_eq!(atob("YQ").as_deref(), Some("a"));
        assert_eq!(atob("YR").as_deref(), Some("a")); // leftover bits ignored
        assert_eq!(atob("").as_deref(), Some(""));
        assert_eq!(atob("abc=").as_deref(), atob("abc").as_deref());
        for bad in [
            "a",
            "ab=",
            "a===",
            "ab=c",
            "aGk-",
            "aGk_",
            "\u{e9}AAA",
            "AAA\u{b}",
        ] {
            assert_eq!(atob(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn btoa_is_latin1_only() {
        assert_eq!(btoa("hi!\u{ff}").as_deref(), Some("aGkh/w=="));
        assert_eq!(btoa("").as_deref(), Some(""));
        assert_eq!(btoa("\u{100}"), None);
    }
}

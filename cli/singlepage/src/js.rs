//! The bits of JavaScript semantics the Bun CLI's output depends on, so files
//! and messages come out byte-identical: an order-preserving JSON value with
//! `JSON.parse` / `JSON.stringify(v, null, 2)` behaviour, `String(v)`,
//! `String.prototype.trim`, `encodeURIComponent` and `replaceAll` with `$`
//! substitution patterns.

use std::fmt::{self, Write as _};

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

/// A parsed JSON value. Objects keep insertion order like JS objects (no
/// integer-like keys are expected in these files, which JS would reorder).
#[derive(Debug, Clone, PartialEq)]
pub enum Js {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Js>),
    Obj(Obj),
}

/// A JS object: keys in insertion order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Obj(pub Vec<(String, Js)>);

impl Obj {
    pub fn get(&self, key: &str) -> Option<&Js> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// `obj[key] = value`: an existing key keeps its position.
    pub fn set(&mut self, key: &str, value: Js) {
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some((_, v)) => *v = value,
            None => self.0.push((key.to_string(), value)),
        }
    }

    /// `obj[key] = value` where `value` may be `undefined` (JSON.stringify
    /// then omits the key; dropping it is equivalent).
    pub fn set_opt(&mut self, key: &str, value: Option<Js>) {
        match value {
            Some(v) => self.set(key, v),
            None => self.remove(key),
        }
    }

    pub fn remove(&mut self, key: &str) {
        self.0.retain(|(k, _)| k != key);
    }
}

impl Js {
    pub fn str(s: impl Into<String>) -> Js {
        Js::Str(s.into())
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Js::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_obj(&self) -> Option<&Obj> {
        match self {
            Js::Obj(o) => Some(o),
            _ => None,
        }
    }

    pub fn as_arr(&self) -> Option<&[Js]> {
        match self {
            Js::Arr(a) => Some(a),
            _ => None,
        }
    }

    /// `obj.key` (`None` = undefined).
    pub fn get(&self, key: &str) -> Option<&Js> {
        self.as_obj().and_then(|o| o.get(key))
    }

    /// JS truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            Js::Null => false,
            Js::Bool(b) => *b,
            Js::Num(n) => *n != 0.0 && !n.is_nan(),
            Js::Str(s) => !s.is_empty(),
            Js::Arr(_) | Js::Obj(_) => true,
        }
    }

    /// `String(v)` / template-literal interpolation.
    pub fn to_js_string(&self) -> String {
        match self {
            Js::Null => "null".into(),
            Js::Bool(b) => b.to_string(),
            Js::Num(n) => number_to_string(*n),
            Js::Str(s) => s.clone(),
            Js::Arr(a) => join(a, ","),
            Js::Obj(_) => "[object Object]".into(),
        }
    }

    /// `JSON.parse(text)`, after stripping a UTF-8 BOM (as `Bun.file().json()` does).
    pub fn parse(text: &str) -> Option<Js> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        serde_json::from_str(text).ok()
    }

    /// `JSON.stringify(v, null, 2)`.
    pub fn pretty(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, Some(0));
        out
    }

    /// `JSON.stringify(v)`.
    pub fn compact(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, None);
        out
    }

    fn write(&self, out: &mut String, depth: Option<usize>) {
        let nl = |out: &mut String, d: usize| {
            out.push('\n');
            out.extend(std::iter::repeat_n("  ", d));
        };
        match self {
            Js::Null => out.push_str("null"),
            Js::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Js::Num(n) if n.is_finite() => out.push_str(&number_to_string(*n)),
            Js::Num(_) => out.push_str("null"),
            Js::Str(s) => quote(s, out),
            Js::Arr(items) if items.is_empty() => out.push_str("[]"),
            Js::Obj(o) if o.0.is_empty() => out.push_str("{}"),
            Js::Arr(items) => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if let Some(d) = depth {
                        nl(out, d + 1);
                    }
                    v.write(out, depth.map(|d| d + 1));
                }
                if let Some(d) = depth {
                    nl(out, d);
                }
                out.push(']');
            }
            Js::Obj(o) => {
                out.push('{');
                for (i, (k, v)) in o.0.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if let Some(d) = depth {
                        nl(out, d + 1);
                    }
                    quote(k, out);
                    out.push(':');
                    if depth.is_some() {
                        out.push(' ');
                    }
                    v.write(out, depth.map(|d| d + 1));
                }
                if let Some(d) = depth {
                    nl(out, d);
                }
                out.push('}');
            }
        }
    }
}

/// `arr.join(sep)` (null/undefined elements become "").
pub fn join(items: &[Js], sep: &str) -> String {
    items
        .iter()
        .map(|v| match v {
            Js::Null => String::new(),
            v => v.to_js_string(),
        })
        .collect::<Vec<_>>()
        .join(sep)
}

/// JSON.stringify's string quoting.
fn quote(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `Number.prototype.toString()` (radix 10).
pub fn number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n == 0.0 {
        return "0".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let sign = if n < 0.0 { "-" } else { "" };
    // Rust's `{:e}` prints the shortest round-tripping digits, like JS.
    let e = format!("{:e}", n.abs());
    let (mantissa, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i64;
    let n_pos = exp.parse::<i64>().unwrap_or(0) + 1;
    let body = if k <= n_pos && n_pos <= 21 {
        format!("{digits}{}", "0".repeat((n_pos - k) as usize))
    } else if 0 < n_pos && n_pos <= 21 {
        format!(
            "{}.{}",
            &digits[..n_pos as usize],
            &digits[n_pos as usize..]
        )
    } else if -6 < n_pos && n_pos <= 0 {
        format!("0.{}{digits}", "0".repeat((-n_pos) as usize))
    } else {
        let e = n_pos - 1;
        let es = if e < 0 {
            format!("-{}", -e)
        } else {
            format!("+{e}")
        };
        if k == 1 {
            format!("{digits}e{es}")
        } else {
            format!("{}.{}e{es}", &digits[..1], &digits[1..])
        }
    };
    format!("{sign}{body}")
}

/// JS `WhiteSpace` + `LineTerminator` (what `trim()` and `\s` match).
pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `String.prototype.trim`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// `s.replaceAll(pattern, replacement)` with a string pattern, including the
/// replacement's `$$`, `$&`, `` $` `` and `$'` patterns.
pub fn replace_all(s: &str, pattern: &str, replacement: &str) -> String {
    if pattern.is_empty() {
        // Not used with an empty pattern; JS would insert between every unit.
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for (pos, m) in s.match_indices(pattern) {
        out.push_str(&s[last..pos]);
        let mut chars = replacement.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '$' {
                out.push(c);
                continue;
            }
            match chars.peek() {
                Some('$') => out.push('$'),
                Some('&') => out.push_str(m),
                Some('`') => out.push_str(&s[..pos]),
                Some('\'') => out.push_str(&s[pos + m.len()..]),
                _ => {
                    out.push('$');
                    continue;
                }
            }
            chars.next();
        }
        last = pos + m.len();
    }
    out.push_str(&s[last..]);
    out
}

/// Prefix every line, as `text.replace(/^/gm, prefix)` (JS `^` with the `m`
/// flag matches after `\n`, `\r`, U+2028 and U+2029).
pub fn indent_lines(text: &str, prefix: &str) -> String {
    let mut out = String::from(prefix);
    for c in text.chars() {
        out.push(c);
        if matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            out.push_str(prefix);
        }
    }
    out
}

// --- JSON.parse via serde ------------------------------------------------------

impl<'de> Deserialize<'de> for Js {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Js, D::Error> {
        d.deserialize_any(JsVisitor)
    }
}

const ARBITRARY_PRECISION_TOKEN: &str = "$serde_json::private::Number";

struct JsVisitor;

impl<'de> Visitor<'de> for JsVisitor {
    type Value = Js;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("JSON")
    }
    fn visit_unit<E>(self) -> Result<Js, E> {
        Ok(Js::Null)
    }
    fn visit_bool<E>(self, b: bool) -> Result<Js, E> {
        Ok(Js::Bool(b))
    }
    fn visit_u64<E>(self, n: u64) -> Result<Js, E> {
        Ok(Js::Num(n as f64))
    }
    fn visit_i64<E>(self, n: i64) -> Result<Js, E> {
        Ok(Js::Num(n as f64))
    }
    fn visit_f64<E>(self, n: f64) -> Result<Js, E> {
        Ok(Js::Num(n))
    }
    fn visit_str<E>(self, s: &str) -> Result<Js, E> {
        Ok(Js::Str(s.to_string()))
    }
    fn visit_string<E>(self, s: String) -> Result<Js, E> {
        Ok(Js::Str(s))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Js, A::Error> {
        let mut v = Vec::new();
        while let Some(x) = seq.next_element()? {
            v.push(x);
        }
        Ok(Js::Arr(v))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Js, A::Error> {
        // Duplicate keys: the last value wins at the first key's position.
        let mut o = Obj::default();
        while let Some(k) = map.next_key::<String>()? {
            // With serde_json's `arbitrary_precision` (enabled elsewhere in the
            // workspace by feature unification) numbers arrive as this map.
            if o.0.is_empty() && k == ARBITRARY_PRECISION_TOKEN {
                let n: String = map.next_value()?;
                return Ok(Js::Num(n.parse().unwrap_or(f64::NAN)));
            }
            let v: Js = map.next_value()?;
            o.set(&k, v);
        }
        Ok(Js::Obj(o))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_format_like_js() {
        for (n, s) in [
            (1.0, "1"),
            (1.5, "1.5"),
            (-2.25, "-2.25"),
            (1e21, "1e+21"),
            (1e20, "100000000000000000000"),
            (123456789012345680000.0, "123456789012345680000"),
            (0.000001, "0.000001"),
            (1e-7, "1e-7"),
            (1.5e-7, "1.5e-7"),
            (0.1 + 0.2, "0.30000000000000004"),
            (2.5e300, "2.5e+300"),
            (-0.0, "0"),
        ] {
            assert_eq!(number_to_string(n), s, "{n}");
        }
    }

    #[test]
    fn parse_and_stringify_match_json_stringify() {
        // Output checked against `JSON.stringify(JSON.parse(src), null, 2)` in Bun.
        let src = "\u{feff}{\"b\":2, \"a\":1.50, \"c\":1e21, \"d\":[], \"e\":{}, \"a\":3, \"s\":\"\\u2028\\u0007\\u00e9/\"}";
        let v = Js::parse(src).expect("parses");
        assert_eq!(
            v.pretty(),
            "{\n  \"b\": 2,\n  \"a\": 3,\n  \"c\": 1e+21,\n  \"d\": [],\n  \"e\": {},\n  \"s\": \"\u{2028}\\u0007é/\"\n}"
        );
        assert_eq!(
            Js::parse("[1,[2,{\"x\":null}],true]").map(|v| v.pretty()),
            Some("[\n  1,\n  [\n    2,\n    {\n      \"x\": null\n    }\n  ],\n  true\n]".into())
        );
        assert_eq!(
            Js::parse("{\"a\":[1,\"x\"],\"b\":{}}").map(|v| v.compact()),
            Some("{\"a\":[1,\"x\"],\"b\":{}}".into())
        );
        assert!(Js::parse("{\"a\":1,}").is_none());
        assert!(Js::parse("// c\n{}").is_none());
    }

    #[test]
    fn to_string_and_join() {
        let arr = Js::parse("[1,null,\"a\",[2,3],{}]").expect("parses");
        assert_eq!(arr.to_js_string(), "1,,a,2,3,[object Object]");
        assert_eq!(Js::Null.to_js_string(), "null");
    }

    #[test]
    fn encode_uri_component_matches_js() {
        assert_eq!(
            encode_uri_component("public/a b/é?&=#+!~*'()"),
            "public%2Fa%20b%2F%C3%A9%3F%26%3D%23%2B!~*'()"
        );
    }

    #[test]
    fn replace_all_substitution_patterns() {
        assert_eq!(replace_all("a-X-b", "X", "[$&]"), "a-[X]-b");
        assert_eq!(replace_all("a-X-b", "X", "$$"), "a-$-b");
        assert_eq!(replace_all("a-X-b", "X", "$`|$'"), "a-a-|-b-b");
        assert_eq!(replace_all("XX", "X", "$1$<n>$"), "$1$<n>$$1$<n>$");
    }

    #[test]
    fn trim_and_indent() {
        assert_eq!(trim("\u{feff}\u{a0} x \u{2028}"), "x");
        assert_eq!(trim("\u{85}x"), "\u{85}x"); // NEL is not JS whitespace
        assert_eq!(indent_lines("a\nb", "  "), "  a\n  b");
        assert_eq!(indent_lines("a\r\nb", ">"), ">a\r>\n>b");
    }
}

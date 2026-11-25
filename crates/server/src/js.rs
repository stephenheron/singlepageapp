//! JavaScript built-in semantics the Bun server relies on, reproduced exactly
//! where they differ from Rust's std equivalents.

/// `WhiteSpace` + `LineTerminator` as `String.prototype.trim` and `Number()`
/// define them. Differs from `char::is_whitespace`: includes U+FEFF, excludes U+0085.
pub fn is_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// `String.prototype.trim`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_whitespace)
}

/// `Number(string)` (ECMAScript StringToNumber): NaN for anything that isn't a
/// numeric literal, 0 for an empty/blank string.
pub fn to_number(s: &str) -> f64 {
    let s = trim(s);
    if s.is_empty() {
        return 0.0;
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = s.strip_prefix(prefix) {
            if digits.is_empty() {
                return f64::NAN;
            }
            let mut n = 0.0_f64;
            for c in digits.chars() {
                match c.to_digit(radix) {
                    Some(d) => n = n * f64::from(radix) + f64::from(d),
                    None => return f64::NAN,
                }
            }
            return n;
        }
    }
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    if unsigned == "Infinity" {
        return if s.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    if !is_decimal_literal(unsigned) {
        return f64::NAN;
    }
    s.parse::<f64>().unwrap_or(f64::NAN)
}

/// `StrUnsignedDecimalLiteral` minus `Infinity`: `1`, `1.`, `.5`, `1.5e-3`, ...
fn is_decimal_literal(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - start
    };
    let int = digits(&mut i);
    let mut frac = 0;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        frac = digits(&mut i);
    }
    if int == 0 && frac == 0 {
        return false;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return false;
        }
    }
    i == b.len()
}

/// `Math.round`: halves round towards +∞ (`Math.round(-2.5) === -2`).
pub fn round(x: f64) -> f64 {
    // std rounds halves away from zero; only negative halves differ.
    let r = x.round();
    if x - r == 0.5 { r + 1.0 } else { r }
}

/// `Number.prototype.toString()` (radix 10), i.e. `String(n)`: the shortest
/// round-tripping digits, written out plainly for decimal exponents in
/// `-6..=21` and in `1.5e+21` form outside that.
pub fn number_to_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".to_owned();
    }
    if x == 0.0 {
        return "0".to_owned(); // -0 too
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    let sign = if x < 0.0 { "-" } else { "" };
    // `{:e}` is the shortest round-trip representation: `d[.ddd]e<exp>`.
    let sci = format!("{:e}", x.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i64;
    // ECMAScript's n: the value is 0.digits × 10^n.
    let n = exp.parse::<i64>().unwrap_or(0) + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        let (int, frac) = digits.split_at(n as usize);
        format!("{int}.{frac}")
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let e = if e >= 0 {
            format!("+{e}")
        } else {
            e.to_string()
        };
        match digits.split_at(1) {
            (d, "") => format!("{d}e{e}"),
            (d, rest) => format!("{d}.{rest}e{e}"),
        }
    };
    format!("{sign}{body}")
}

/// `String(value)` for a value produced by `JSON.parse`.
pub fn json_to_string(v: &serde_json::Value) -> String {
    use serde_json::Value;
    match v {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        // Array.prototype.join(","): null/undefined elements become "".
        Value::Array(items) => items
            .iter()
            .map(|i| match i {
                Value::Null => String::new(),
                other => json_to_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// `decodeURIComponent` failed (`URIError: URI malformed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UriError;

/// `decodeURIComponent`: every `%XX` escape is decoded (nothing is reserved);
/// a truncated escape, a non-hex digit, or escapes that don't form valid UTF-8
/// (overlong, surrogate, > U+10FFFF, stray continuation) are an error.
pub fn decode_uri_component(s: &str) -> Result<String, UriError> {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            // Copy the run up to the next escape verbatim (keeps it valid UTF-8).
            let next = s[i..].find('%').map_or(s.len(), |off| i + off);
            out.push_str(&s[i..next]);
            i = next;
            continue;
        }
        let first = hex_byte(bytes, i)?;
        i += 3;
        if first < 0x80 {
            out.push(char::from(first));
            continue;
        }
        let len = match first {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => return Err(UriError),
        };
        let mut seq = [first, 0, 0, 0];
        for slot in seq.iter_mut().take(len).skip(1) {
            if bytes.get(i) != Some(&b'%') {
                return Err(UriError);
            }
            *slot = hex_byte(bytes, i)?;
            i += 3;
        }
        // std's validator rejects exactly what the spec does (overlongs,
        // surrogates, out-of-range code points, bad continuation bytes).
        let decoded = std::str::from_utf8(&seq[..len]).map_err(|_| UriError)?;
        out.push_str(decoded);
    }
    Ok(out)
}

fn hex_byte(bytes: &[u8], at: usize) -> Result<u8, UriError> {
    let hex = |b: Option<&u8>| b.and_then(|b| char::from(*b).to_digit(16)).ok_or(UriError);
    let hi = hex(bytes.get(at + 1))?;
    let lo = hex(bytes.get(at + 2))?;
    // Both digits are < 16, so this always fits in a byte.
    u8::try_from(hi * 16 + lo).map_err(|_| UriError)
}

// --- JSON.stringify(JSON.parse(text)) ------------------------------------------

/// A value as `JSON.parse` builds it: numbers are doubles and objects keep
/// their property order (a repeated key keeps its first position and takes
/// the last value). Serialised by [`JsonValue::stringify`], objects list their
/// array-index keys first, as JS enumerates them.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl<'de> serde::Deserialize<'de> for JsonValue {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = JsonValue;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_unit<E>(self) -> Result<JsonValue, E> {
                Ok(JsonValue::Null)
            }
            fn visit_bool<E>(self, b: bool) -> Result<JsonValue, E> {
                Ok(JsonValue::Bool(b))
            }
            fn visit_u64<E>(self, n: u64) -> Result<JsonValue, E> {
                Ok(JsonValue::Number(n as f64))
            }
            fn visit_i64<E>(self, n: i64) -> Result<JsonValue, E> {
                Ok(JsonValue::Number(n as f64))
            }
            fn visit_f64<E>(self, n: f64) -> Result<JsonValue, E> {
                Ok(JsonValue::Number(n))
            }
            fn visit_str<E>(self, s: &str) -> Result<JsonValue, E> {
                Ok(JsonValue::String(s.to_owned()))
            }
            fn visit_string<E>(self, s: String) -> Result<JsonValue, E> {
                Ok(JsonValue::String(s))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<JsonValue, A::Error> {
                let mut items = Vec::new();
                while let Some(v) = seq.next_element()? {
                    items.push(v);
                }
                Ok(JsonValue::Array(items))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<JsonValue, A::Error> {
                let mut props: Vec<(String, JsonValue)> = Vec::new();
                let mut index: std::collections::HashMap<String, usize> =
                    std::collections::HashMap::new();
                while let Some((k, v)) = map.next_entry::<String, JsonValue>()? {
                    match index.get(&k) {
                        Some(&i) => props[i].1 = v,
                        None => {
                            index.insert(k.clone(), props.len());
                            props.push((k, v));
                        }
                    }
                }
                Ok(JsonValue::Object(props))
            }
        }
        d.deserialize_any(V)
    }
}

impl JsonValue {
    /// `JSON.parse(text)`, or `None` where it would throw (with the gaps
    /// listed on [`reserialize_json`]).
    pub fn parse(text: &str) -> Option<JsonValue> {
        serde_json::from_str(text).ok()
    }

    /// `JSON.stringify(value)`.
    pub fn stringify(&self) -> String {
        let mut out = String::new();
        write_json(self, &mut out);
        out
    }

    /// An object's property (`value[key]`); `None` for a missing key or a
    /// non-object.
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            JsonValue::Object(props) => props.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// `String(value)`.
    pub fn to_js_string(&self) -> String {
        match self {
            JsonValue::Null => "null".to_owned(),
            JsonValue::Bool(b) => b.to_string(),
            JsonValue::Number(n) => number_to_string(*n),
            JsonValue::String(s) => s.clone(),
            // Array.prototype.join(","): null elements become "".
            JsonValue::Array(items) => items
                .iter()
                .map(|i| match i {
                    JsonValue::Null => String::new(),
                    other => other.to_js_string(),
                })
                .collect::<Vec<_>>()
                .join(","),
            JsonValue::Object(_) => "[object Object]".to_owned(),
        }
    }

    /// `Number(value)` (ToNumber, objects via their string form).
    pub fn to_number(&self) -> f64 {
        match self {
            JsonValue::Null => 0.0,
            JsonValue::Bool(b) => f64::from(u8::from(*b)),
            JsonValue::Number(n) => *n,
            JsonValue::String(s) => to_number(s),
            JsonValue::Array(_) | JsonValue::Object(_) => to_number(&self.to_js_string()),
        }
    }

    /// An object's own enumerable properties in JS order (array-index keys
    /// first, ascending, then the rest in insertion order), as `{ ...value }`
    /// copies them: an array's elements and a string's characters by index,
    /// nothing for other primitives. A string spreads by UTF-16 code unit; a
    /// character outside the BMP comes out as its two surrogate halves,
    /// represented here as U+FFFD (no caller can use a lone surrogate).
    pub fn own_entries(&self) -> Vec<(String, JsonValue)> {
        match self {
            JsonValue::Object(props) => {
                let mut indexed: Vec<(u32, &(String, JsonValue))> = props
                    .iter()
                    .filter_map(|p| array_index(&p.0).map(|i| (i, p)))
                    .collect();
                indexed.sort_by_key(|(i, _)| *i);
                indexed
                    .into_iter()
                    .map(|(_, p)| p)
                    .chain(props.iter().filter(|p| array_index(&p.0).is_none()))
                    .cloned()
                    .collect()
            }
            JsonValue::Array(items) => items
                .iter()
                .enumerate()
                .map(|(i, v)| (i.to_string(), v.clone()))
                .collect(),
            JsonValue::String(s) => s
                .chars()
                .flat_map(|c| {
                    let unit = if (c as u32) < 0x1_0000 { c } else { '\u{FFFD}' };
                    std::iter::repeat_n(unit, c.len_utf16())
                })
                .enumerate()
                .map(|(i, c)| (i.to_string(), JsonValue::String(c.to_string())))
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// An array index key (`"0"`, `"17"`, < 2^32 - 1, no leading zeros): JS
/// objects list these first, ascending, before the other keys.
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    if !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|&n| n != u32::MAX)
}

fn write_json(v: &JsonValue, out: &mut String) {
    match v {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Number(n) if n.is_finite() => out.push_str(&number_to_string(*n)),
        JsonValue::Number(_) => out.push_str("null"),
        // serde_json escapes exactly as JSON.stringify does for valid strings.
        JsonValue::String(s) => out.push_str(&serde_json::to_string(s).unwrap_or_default()),
        JsonValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        JsonValue::Object(props) => {
            let mut indexed: Vec<(u32, &(String, JsonValue))> = props
                .iter()
                .filter_map(|p| array_index(&p.0).map(|i| (i, p)))
                .collect();
            indexed.sort_by_key(|(i, _)| *i);
            let ordered = indexed
                .into_iter()
                .map(|(_, p)| p)
                .chain(props.iter().filter(|p| array_index(&p.0).is_none()));
            out.push('{');
            for (i, (k, v)) in ordered.enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                write_json(v, out);
            }
            out.push('}');
        }
    }
}

/// `JSON.stringify(JSON.parse(text))`, or `None` where `JSON.parse` would
/// throw. Known gaps, all for input no JSON encoder produces: lone UTF-16
/// surrogate escapes, numbers beyond the double range and nesting deeper than
/// 128 levels are treated as unparseable here, where JavaScript accepts them.
pub fn reserialize_json(text: &str) -> Option<String> {
    let v: JsonValue = serde_json::from_str(text).ok()?;
    let mut out = String::with_capacity(text.len());
    write_json(&v, &mut out);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number() {
        assert_eq!(to_number(""), 0.0);
        assert_eq!(to_number("  \n"), 0.0);
        assert_eq!(to_number(" 42 "), 42.0);
        assert_eq!(to_number("1e3"), 1000.0);
        assert_eq!(to_number("-.5"), -0.5);
        assert_eq!(to_number("5."), 5.0);
        assert_eq!(to_number("0x1F"), 31.0);
        assert_eq!(to_number("0b101"), 5.0);
        assert_eq!(to_number("-Infinity"), f64::NEG_INFINITY);
        for nan in [
            "abc", "1_000", "0x", "-0x1", "inf", "NaN", "1e", ".", "1 2", "12px", "infinity",
        ] {
            assert!(to_number(nan).is_nan(), "{nan}");
        }
    }

    #[test]
    fn number_strings() {
        for (n, s) in [
            (0.0, "0"),
            (-0.0, "0"),
            (1.0, "1"),
            (-42.0, "-42"),
            (1.5, "1.5"),
            (5242880.0, "5242880"),
            (1e21, "1e+21"),
            (1e20, "100000000000000000000"),
            (123456789012345678901234567890.0, "1.2345678901234568e+29"),
            (0.000001, "0.000001"),
            (1e-7, "1e-7"),
            (1.5e-7, "1.5e-7"),
            (0.1 + 0.2, "0.30000000000000004"),
            (f64::NAN, "NaN"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(number_to_string(n), s, "{n}");
        }
    }

    #[test]
    fn json_strings() {
        let s = |j: &str| json_to_string(&serde_json::from_str(j).expect("json"));
        // Measured against Bun: String(JSON.parse(j)).
        assert_eq!(s("[1,[2,null],{\"a\":1}]"), "1,2,,[object Object]");
        assert_eq!(s("true"), "true");
        assert_eq!(s("null"), "null");
        assert_eq!(s("1e21"), "1e+21");
        assert_eq!(s("\"x\""), "x");
    }

    #[test]
    fn trim_matches_js() {
        assert_eq!(trim("\u{FEFF}\u{A0} a b \u{3000}"), "a b");
        assert_eq!(trim("\u{85}x\u{85}"), "\u{85}x\u{85}");
    }

    #[test]
    fn math_round() {
        assert_eq!(round(2.5), 3.0);
        assert_eq!(round(-2.5), -2.0);
        assert_eq!(round(1.4), 1.0);
        assert_eq!(round(-0.4), -0.0);
    }

    #[test]
    fn decode() {
        assert_eq!(
            decode_uri_component("/a%20b/%2F%3f").as_deref(),
            Ok("/a b//?")
        );
        assert_eq!(decode_uri_component("caf%C3%A9").as_deref(), Ok("café"));
        assert_eq!(decode_uri_component("%F0%9F%98%80").as_deref(), Ok("😀"));
        assert_eq!(decode_uri_component("%00").as_deref(), Ok("\0"));
        assert_eq!(decode_uri_component("plain/é").as_deref(), Ok("plain/é"));
        for bad in [
            "%",
            "%z1",
            "%1",
            "%%41",
            "%FF",
            "%C3",
            "%C3%41",
            "%C0%AF",
            "%ED%A0%80",
            "%F4%90%80%80",
            "%80",
        ] {
            assert_eq!(decode_uri_component(bad), Err(UriError), "{bad}");
        }
    }

    #[test]
    fn json_value_helpers() {
        let v = |j: &str| JsonValue::parse(j).expect("json");
        assert_eq!(
            v(r#"[1,[2,null],{"a":1}]"#).to_js_string(),
            "1,2,,[object Object]"
        );
        assert_eq!(v("1e21").to_js_string(), "1e+21");
        for (j, n) in [
            ("null", 0.0),
            ("true", 1.0),
            ("\"  201 \"", 201.0),
            ("\"0x12C\"", 300.0),
            ("[404]", 404.0),
            ("[]", 0.0),
            ("200.5", 200.5),
        ] {
            assert_eq!(v(j).to_number(), n, "{j}");
        }
        assert!(v("{}").to_number().is_nan());
        assert!(v("\"abc\"").to_number().is_nan());
        let o = v(r#"{"b":1,"2":"x","a":[1],"1":null}"#);
        let keys: Vec<String> = o.own_entries().into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["1", "2", "b", "a"]);
        assert_eq!(
            o.get("a"),
            Some(&JsonValue::Array(vec![JsonValue::Number(1.0)]))
        );
        assert_eq!(o.get("zz"), None);
        assert_eq!(v(r#""ab""#).own_entries().len(), 2);
        assert_eq!(v(r#""a😀""#).own_entries().len(), 3);
        assert!(v("5").own_entries().is_empty());
        assert_eq!(
            v(r#"["p","q"]"#).own_entries()[1],
            ("1".to_owned(), JsonValue::String("q".into()))
        );
        assert_eq!(o.stringify(), r#"{"1":null,"2":"x","b":1,"a":[1]}"#);
    }

    #[test]
    fn json_round_trip() {
        for (input, out) in [
            (r#"{"n":1}"#, r#"{"n":1}"#),
            (
                " [1.0, 2.50, -0, 1e21, 1E-7, 12345678901234567890] ",
                "[1,2.5,0,1e+21,1e-7,12345678901234567000]",
            ),
            (
                r#"{"b":1,"2":2,"a":3,"1":4,"01":5,"4294967295":6,"4294967294":7}"#,
                r#"{"1":4,"2":2,"4294967294":7,"b":1,"a":3,"01":5,"4294967295":6}"#,
            ),
            (r#"{"a":1,"b":2,"a":3}"#, r#"{"a":3,"b":2}"#),
            (
                r#""\u0001\b\f\n\r\t\"\\\/é ""#,
                "\"\\u0001\\b\\f\\n\\r\\t\\\"\\\\/é\u{2028}\"",
            ),
            ("null", "null"),
            ("true", "true"),
            ("[]", "[]"),
            ("{}", "{}"),
            (r#"[{"x":[null,{}]}]"#, r#"[{"x":[null,{}]}]"#),
        ] {
            assert_eq!(reserialize_json(input).as_deref(), Some(out), "{input}");
        }
        for bad in [
            "",
            "plain text",
            "{",
            "[1,]",
            "NaN",
            "'x'",
            "\u{feff}1",
            "1 2",
        ] {
            assert_eq!(reserialize_json(bad), None, "{bad:?}");
        }
    }
}

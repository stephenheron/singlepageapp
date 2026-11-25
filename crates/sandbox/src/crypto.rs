//! Host halves of the runtime's crypto bridges (sandbox-runtime/host-bridges.js
//! and the CLI's node:crypto shim): `__host_crypto`, `__host_random`,
//! `__host_uuid`. JSON shapes are byte-compatible with src/sandbox.ts.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::Value;
use sha2::Digest;

/// `__host_crypto(json)`: `{op: "digest"|"hmac", hash, dataB64, keyB64?}` ->
/// `{"b64": ...}` or `{"error": ...}`. Any op other than "digest" is HMAC.
pub(crate) fn host_crypto(args_json: &str) -> String {
    match crypto_inner(args_json) {
        Ok(b64) => serde_json::json!({ "b64": b64 }).to_string(),
        Err(error) => serde_json::json!({ "error": error }).to_string(),
    }
}

fn crypto_inner(args_json: &str) -> Result<String, String> {
    let req: Value = serde_json::from_str(args_json).map_err(|e| e.to_string())?;
    let hash = match req.get("hash") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => js_string(other),
        None => "undefined".to_owned(),
    };
    if !["sha1", "sha256", "sha384", "sha512"].contains(&hash.as_str()) {
        return Err(format!("unsupported hash {hash}"));
    }
    let data = match req.get("dataB64") {
        Some(Value::String(s)) => lenient_b64_decode(s),
        _ => return Err("dataB64 must be a base64 string".to_owned()),
    };
    let out = if req.get("op").and_then(Value::as_str) == Some("digest") {
        digest(&hash, &data)
    } else {
        let key = match req.get("keyB64") {
            Some(Value::String(s)) => lenient_b64_decode(s),
            _ => Vec::new(),
        };
        hmac(&hash, &key, &data)
    };
    Ok(STANDARD.encode(out))
}

fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => "[object Object]".to_owned(),
    }
}

fn digest(hash: &str, data: &[u8]) -> Vec<u8> {
    match hash {
        "sha1" => sha1::Sha1::digest(data).to_vec(),
        "sha256" => sha2::Sha256::digest(data).to_vec(),
        "sha384" => sha2::Sha384::digest(data).to_vec(),
        _ => sha2::Sha512::digest(data).to_vec(),
    }
}

fn hmac(hash: &str, key: &[u8], data: &[u8]) -> Vec<u8> {
    fn run<M: Mac + KeyInit>(key: &[u8], data: &[u8]) -> Vec<u8> {
        // HMAC takes keys of any length, so new_from_slice cannot fail.
        match <M as KeyInit>::new_from_slice(key) {
            Ok(mut m) => {
                m.update(data);
                m.finalize().into_bytes().to_vec()
            }
            Err(_) => Vec::new(),
        }
    }
    match hash {
        "sha1" => run::<Hmac<sha1::Sha1>>(key, data),
        "sha256" => run::<Hmac<sha2::Sha256>>(key, data),
        "sha384" => run::<Hmac<sha2::Sha384>>(key, data),
        _ => run::<Hmac<sha2::Sha512>>(key, data),
    }
}

/// `__host_random(n)`: `n` (floored, clamped to [0, 65536]; NaN is 0) random
/// bytes as base64.
pub(crate) fn host_random(n: f64) -> String {
    let n = if n.is_nan() {
        0.0
    } else {
        n.floor().clamp(0.0, 65536.0)
    };
    let mut buf = vec![0u8; n as usize];
    if getrandom::fill(&mut buf).is_err() {
        // The OS RNG doesn't fail on supported platforms; never hand out zeros.
        return String::new();
    }
    STANDARD.encode(buf)
}

/// `__host_uuid()`: a v4 UUID.
pub(crate) fn host_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Base64 decoding as lenient as Node's `Buffer.from(s, "base64")`: accepts the
/// standard and URL-safe alphabets, skips anything else (whitespace), stops at
/// the first `=`, and tolerates missing padding.
pub(crate) fn lenient_b64_decode(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3 + 3);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenient_base64() {
        assert_eq!(lenient_b64_decode("aGkh/w=="), b"hi!\xff");
        assert_eq!(lenient_b64_decode("aGkh_w"), b"hi!\xff");
        assert_eq!(lenient_b64_decode(" aG\nkh "), b"hi!");
        assert_eq!(lenient_b64_decode(""), b"");
    }

    #[test]
    fn crypto_shapes() {
        assert_eq!(
            host_crypto(r#"{"op":"digest","hash":"md5","dataB64":""}"#),
            r#"{"error":"unsupported hash md5"}"#
        );
        assert_eq!(
            host_crypto(r#"{"op":"digest","hash":"sha1","dataB64":""}"#),
            r#"{"b64":"2jmj7l5rSw0yVb/vlWAYkK/YBwk="}"#
        );
        assert!(host_crypto("{nope").starts_with(r#"{"error":"#));
    }

    #[test]
    fn random_clamps() {
        assert_eq!(host_random(-5.0), "");
        assert_eq!(host_random(f64::NAN), "");
        assert_eq!(lenient_b64_decode(&host_random(3.9)).len(), 3);
        assert_eq!(lenient_b64_decode(&host_random(1e9)).len(), 65536);
    }
}

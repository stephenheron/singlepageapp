//! Public-key signatures for the sandbox's crypto: RSASSA-PKCS1-v1_5
//! (RS256/384/512) and ECDSA on P-256 and P-384 (ES256, ES384), with the key
//! formats they come in. The runtime's `crypto.subtle` and the bundler's
//! `node:crypto` shim call these through `__host_key_import`, `__host_sign`
//! and `__host_verify`.
//!
//! Keys cross the boundary as DER: an import parses whatever the site has
//! (PEM, SPKI, PKCS#8, PKCS#1, SEC1, an X.509 certificate, a JWK, a raw EC
//! point) and returns canonical DER (SPKI for public keys, PKCS#8 for private
//! ones) that JS keeps in its key object and hands back to sign or verify.
//! The host keeps no key state.

use rsa::pkcs1::{DecodeRsaPrivateKey, DecodeRsaPublicKey};
use rsa::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey};
use rsa::signature::hazmat::{PrehashSigner, PrehashVerifier};
use rsa::traits::PublicKeyParts;
use rsa::{BoxedUint, Pkcs1v15Sign};
use serde_json::Value;

use crate::crypto::{Hash, digest};

/// The largest RSA modulus accepted, in bits. Larger keys are rare and make
/// each private-key operation (which can't be interrupted) slow.
pub(crate) const MAX_RSA_BITS: usize = 4096;

/// A named curve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Curve {
    P256,
    P384,
}

impl Curve {
    pub(crate) fn parse(name: &str) -> Result<Self, String> {
        match name {
            "P-256" => Ok(Self::P256),
            "P-384" => Ok(Self::P384),
            other => Err(format!("unsupported curve {other:?} (P-256 or P-384)")),
        }
    }

    /// The Web Crypto / JWK name.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::P256 => "P-256",
            Self::P384 => "P-384",
        }
    }
}

/// What kind of key, and its public parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeyKind {
    Rsa {
        modulus_bits: usize,
        /// Big-endian, without leading zeros.
        public_exponent: Vec<u8>,
    },
    Ec(Curve),
}

/// An imported key in canonical form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Key {
    pub private: bool,
    pub kind: KeyKind,
    /// PKCS#8 for a private key, SPKI for a public one.
    pub der: Vec<u8>,
    /// The public half as SPKI (equal to `der` for a public key).
    pub spki: Vec<u8>,
}

/// A signature algorithm, by its Web Crypto name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scheme {
    RsaPkcs1v15,
    Ecdsa,
}

impl Scheme {
    pub(crate) fn parse(name: &str) -> Result<Self, String> {
        match name {
            "RSASSA-PKCS1-v1_5" => Ok(Self::RsaPkcs1v15),
            "ECDSA" => Ok(Self::Ecdsa),
            other => Err(format!(
                "unsupported signature algorithm {other:?} (RSASSA-PKCS1-v1_5 or ECDSA)"
            )),
        }
    }
}

/// How an ECDSA signature is encoded: `r || s` (Web Crypto, JOSE) or DER
/// (Node's default). RSA signatures have one encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SigFormat {
    P1363,
    Der,
}

impl SigFormat {
    /// Node's `dsaEncoding` names.
    pub(crate) fn parse(name: &str) -> Result<Self, String> {
        match name {
            "ieee-p1363" => Ok(Self::P1363),
            "der" => Ok(Self::Der),
            other => Err(format!(
                "unsupported signature encoding {other:?} (ieee-p1363 or der)"
            )),
        }
    }
}

/// Import a key. `format` is one of:
///
/// - `pem`: a PEM block (the first one in `data`) labelled `PUBLIC KEY`,
///   `PRIVATE KEY`, `RSA PUBLIC KEY`, `RSA PRIVATE KEY`, `EC PRIVATE KEY` or
///   `CERTIFICATE` (its subject public key);
/// - `spki`, `pkcs8`, `pkcs1` (an RSA public or private key), `sec1` (an EC
///   private key): DER;
/// - `jwk`: the UTF-8 JSON of an RSA or EC JSON Web Key;
/// - `raw`: an uncompressed or compressed EC point on `curve`.
pub(crate) fn import(format: &str, data: &[u8], curve: Option<Curve>) -> Result<Key, String> {
    let parsed = match format {
        "pem" => import_pem(data)?,
        "spki" => import_spki(data)?,
        "pkcs8" => import_pkcs8(data)?,
        "pkcs1" => match rsa::PrivateKey::from_pkcs1_der(data) {
            Ok(k) => Parsed::RsaPrivate(k),
            Err(_) => Parsed::RsaPublic(
                rsa::PublicKey::from_pkcs1_der(data).map_err(|_| invalid("PKCS#1 RSA key"))?,
            ),
        },
        "sec1" => import_sec1(data)?,
        "jwk" => import_jwk(data)?,
        "raw" => match curve.ok_or("a raw EC key needs a namedCurve")? {
            Curve::P256 => Parsed::P256Public(
                p256::PublicKey::from_sec1_bytes(data).map_err(|_| invalid("P-256 point"))?,
            ),
            Curve::P384 => Parsed::P384Public(
                p384::PublicKey::from_sec1_bytes(data).map_err(|_| invalid("P-384 point"))?,
            ),
        },
        other => {
            return Err(format!(
                "unsupported key format {other:?} (pem, spki, pkcs8, pkcs1, sec1, jwk or raw)"
            ));
        }
    };
    let key = parsed.canonical()?;
    if let Some(c) = curve
        && key.kind != KeyKind::Ec(c)
    {
        return Err(format!("the key is not a {} key", c.name()));
    }
    Ok(key)
}

/// Sign `data` with the PKCS#8 private key `pkcs8`.
pub(crate) fn sign(
    scheme: Scheme,
    hash: Hash,
    pkcs8: &[u8],
    data: &[u8],
    format: SigFormat,
) -> Result<Vec<u8>, String> {
    let prehash = digest(hash, data);
    match (scheme, import_pkcs8(pkcs8)?) {
        (Scheme::RsaPkcs1v15, Parsed::RsaPrivate(k)) => k
            .sign_with_rng(&mut getrandom::SysRng, pkcs1v15(hash), &prehash)
            .map_err(|e| format!("RSA signing failed: {e}")),
        (Scheme::Ecdsa, Parsed::P256Private(k)) => {
            let sig: p256::ecdsa::Signature = p256::ecdsa::SigningKey::from(k)
                .sign_prehash(&prehash)
                .map_err(|e| format!("ECDSA signing failed: {e}"))?;
            Ok(match format {
                SigFormat::P1363 => sig.to_bytes().to_vec(),
                SigFormat::Der => sig.to_der().to_bytes().to_vec(),
            })
        }
        (Scheme::Ecdsa, Parsed::P384Private(k)) => {
            let sig: p384::ecdsa::Signature = p384::ecdsa::SigningKey::from(k)
                .sign_prehash(&prehash)
                .map_err(|e| format!("ECDSA signing failed: {e}"))?;
            Ok(match format {
                SigFormat::P1363 => sig.to_bytes().to_vec(),
                SigFormat::Der => sig.to_der().to_bytes().to_vec(),
            })
        }
        _ => Err(mismatch(scheme)),
    }
}

/// Whether `sig` is a valid signature of `data` under the SPKI public key
/// `spki`. A malformed signature is `Ok(false)`; a malformed key or one that
/// doesn't fit `scheme` is an error.
pub(crate) fn verify(
    scheme: Scheme,
    hash: Hash,
    spki: &[u8],
    sig: &[u8],
    data: &[u8],
    format: SigFormat,
) -> Result<bool, String> {
    let prehash = digest(hash, data);
    Ok(match (scheme, import_spki(spki)?) {
        (Scheme::RsaPkcs1v15, Parsed::RsaPublic(k)) => {
            k.verify(pkcs1v15(hash), &prehash, sig).is_ok()
        }
        (Scheme::Ecdsa, Parsed::P256Public(k)) => {
            let sig = match format {
                SigFormat::P1363 => p256::ecdsa::Signature::from_slice(sig),
                SigFormat::Der => p256::ecdsa::Signature::from_der(sig),
            };
            sig.is_ok_and(|s| {
                p256::ecdsa::VerifyingKey::from(k)
                    .verify_prehash(&prehash, &s)
                    .is_ok()
            })
        }
        (Scheme::Ecdsa, Parsed::P384Public(k)) => {
            let sig = match format {
                SigFormat::P1363 => p384::ecdsa::Signature::from_slice(sig),
                SigFormat::Der => p384::ecdsa::Signature::from_der(sig),
            };
            sig.is_ok_and(|s| {
                p384::ecdsa::VerifyingKey::from(k)
                    .verify_prehash(&prehash, &s)
                    .is_ok()
            })
        }
        _ => return Err(mismatch(scheme)),
    })
}

fn pkcs1v15(hash: Hash) -> Pkcs1v15Sign {
    match hash {
        Hash::Sha1 => Pkcs1v15Sign::new::<sha1::Sha1>(),
        Hash::Sha256 => Pkcs1v15Sign::new::<sha2::Sha256>(),
        Hash::Sha384 => Pkcs1v15Sign::new::<sha2::Sha384>(),
        Hash::Sha512 => Pkcs1v15Sign::new::<sha2::Sha512>(),
    }
}

fn mismatch(scheme: Scheme) -> String {
    match scheme {
        Scheme::RsaPkcs1v15 => "RSASSA-PKCS1-v1_5 needs an RSA key".to_owned(),
        Scheme::Ecdsa => "ECDSA needs an EC key".to_owned(),
    }
}

fn invalid(what: &str) -> String {
    format!("invalid {what}")
}

/// A decoded key of one of the supported types.
enum Parsed {
    RsaPublic(rsa::PublicKey),
    RsaPrivate(rsa::PrivateKey),
    P256Public(p256::PublicKey),
    P256Private(p256::SecretKey),
    P384Public(p384::PublicKey),
    P384Private(p384::SecretKey),
}

impl Parsed {
    fn canonical(self) -> Result<Key, String> {
        let enc = |e: rsa::pkcs8::spki::Error| format!("could not encode the key: {e}");
        let enc8 = |e: rsa::pkcs8::Error| format!("could not encode the key: {e}");
        let rsa_kind = |k: &rsa::PublicKey| -> Result<KeyKind, String> {
            let modulus_bits = k.n().bit_width() as usize;
            if modulus_bits > MAX_RSA_BITS {
                return Err(format!(
                    "RSA keys over {MAX_RSA_BITS} bits aren't supported ({modulus_bits} bits)"
                ));
            }
            Ok(KeyKind::Rsa {
                modulus_bits,
                public_exponent: k.e().to_be_bytes_trimmed_vartime().into_vec(),
            })
        };
        Ok(match self {
            Parsed::RsaPublic(k) => {
                let der = k.to_public_key_der().map_err(enc)?.into_vec();
                Key {
                    private: false,
                    kind: rsa_kind(&k)?,
                    spki: der.clone(),
                    der,
                }
            }
            Parsed::RsaPrivate(k) => {
                let public = k.to_public_key();
                Key {
                    private: true,
                    kind: rsa_kind(&public)?,
                    der: k.to_pkcs8_der().map_err(enc8)?.as_bytes().to_vec(),
                    spki: public.to_public_key_der().map_err(enc)?.into_vec(),
                }
            }
            Parsed::P256Public(k) => {
                let der = k.to_public_key_der().map_err(enc)?.into_vec();
                Key {
                    private: false,
                    kind: KeyKind::Ec(Curve::P256),
                    spki: der.clone(),
                    der,
                }
            }
            Parsed::P256Private(k) => Key {
                private: true,
                kind: KeyKind::Ec(Curve::P256),
                der: k.to_pkcs8_der().map_err(enc8)?.as_bytes().to_vec(),
                spki: k.public_key().to_public_key_der().map_err(enc)?.into_vec(),
            },
            Parsed::P384Public(k) => {
                let der = k.to_public_key_der().map_err(enc)?.into_vec();
                Key {
                    private: false,
                    kind: KeyKind::Ec(Curve::P384),
                    spki: der.clone(),
                    der,
                }
            }
            Parsed::P384Private(k) => Key {
                private: true,
                kind: KeyKind::Ec(Curve::P384),
                der: k.to_pkcs8_der().map_err(enc8)?.as_bytes().to_vec(),
                spki: k.public_key().to_public_key_der().map_err(enc)?.into_vec(),
            },
        })
    }
}

fn import_spki(der: &[u8]) -> Result<Parsed, String> {
    if let Ok(k) = rsa::PublicKey::from_public_key_der(der) {
        return Ok(Parsed::RsaPublic(k));
    }
    if let Ok(k) = p256::PublicKey::from_public_key_der(der) {
        return Ok(Parsed::P256Public(k));
    }
    if let Ok(k) = p384::PublicKey::from_public_key_der(der) {
        return Ok(Parsed::P384Public(k));
    }
    Err("invalid or unsupported SPKI public key (RSA, P-256 or P-384)".to_owned())
}

fn import_pkcs8(der: &[u8]) -> Result<Parsed, String> {
    if let Ok(k) = rsa::PrivateKey::from_pkcs8_der(der) {
        return Ok(Parsed::RsaPrivate(k));
    }
    if let Ok(k) = p256::SecretKey::from_pkcs8_der(der) {
        return Ok(Parsed::P256Private(k));
    }
    if let Ok(k) = p384::SecretKey::from_pkcs8_der(der) {
        return Ok(Parsed::P384Private(k));
    }
    Err(
        "invalid or unsupported PKCS#8 private key (RSA, P-256 or P-384; encrypted keys aren't supported)"
            .to_owned(),
    )
}

fn import_sec1(der: &[u8]) -> Result<Parsed, String> {
    if let Ok(k) = p256::SecretKey::from_sec1_der(der) {
        return Ok(Parsed::P256Private(k));
    }
    if let Ok(k) = p384::SecretKey::from_sec1_der(der) {
        return Ok(Parsed::P384Private(k));
    }
    Err("invalid or unsupported SEC1 EC private key (P-256 or P-384)".to_owned())
}

/// The first PEM block in `data` (text around it, and further blocks such as
/// the rest of a certificate chain, are ignored).
fn import_pem(data: &[u8]) -> Result<Parsed, String> {
    let text = std::str::from_utf8(data).map_err(|_| invalid("PEM key (not UTF-8)"))?;
    let text = text.replace("\r\n", "\n");
    let start = text.find("-----BEGIN ").ok_or_else(|| invalid("PEM key"))?;
    let rest = &text[start..];
    let end = rest
        .find("-----END ")
        .and_then(|i| rest[i + 9..].find("-----").map(|j| i + 9 + j + 5))
        .ok_or_else(|| invalid("PEM key"))?;
    let (label, der) = x509_cert::der::pem::decode_vec(rest[..end].trim().as_bytes())
        .map_err(|e| format!("invalid PEM key: {e}"))?;
    match label {
        "PUBLIC KEY" => import_spki(&der),
        "PRIVATE KEY" => import_pkcs8(&der),
        "RSA PUBLIC KEY" => rsa::PublicKey::from_pkcs1_der(&der)
            .map(Parsed::RsaPublic)
            .map_err(|_| invalid("PKCS#1 RSA public key")),
        "RSA PRIVATE KEY" => rsa::PrivateKey::from_pkcs1_der(&der)
            .map(Parsed::RsaPrivate)
            .map_err(|_| invalid("PKCS#1 RSA private key")),
        "EC PRIVATE KEY" => import_sec1(&der),
        "CERTIFICATE" => {
            use x509_cert::der::{Decode, Encode};
            let cert = x509_cert::Certificate::from_der(&der)
                .map_err(|e| format!("invalid certificate: {e}"))?;
            let spki = cert
                .tbs_certificate()
                .subject_public_key_info()
                .to_der()
                .map_err(|e| format!("invalid certificate: {e}"))?;
            import_spki(&spki)
        }
        other => Err(format!(
            "unsupported PEM block {other:?} (PUBLIC KEY, PRIVATE KEY, RSA PUBLIC KEY, RSA PRIVATE KEY, EC PRIVATE KEY or CERTIFICATE)"
        )),
    }
}

/// An RSA or EC JSON Web Key (RFC 7517/7518), public or private.
fn import_jwk(data: &[u8]) -> Result<Parsed, String> {
    let jwk: Value = serde_json::from_slice(data).map_err(|e| format!("invalid JWK: {e}"))?;
    let field = |name: &str| -> Result<Option<Vec<u8>>, String> {
        match jwk.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => b64url(s)
                .map(Some)
                .ok_or_else(|| format!("invalid JWK: \"{name}\" is not base64url")),
            Some(_) => Err(format!("invalid JWK: \"{name}\" must be a string")),
        }
    };
    let need = |name: &str| -> Result<Vec<u8>, String> {
        field(name)?.ok_or_else(|| format!("invalid JWK: \"{name}\" is missing"))
    };
    let uint = |b: &[u8]| BoxedUint::from_be_slice_vartime(b);
    match jwk.get("kty").and_then(Value::as_str) {
        Some("RSA") => {
            let (n, e) = (need("n")?, need("e")?);
            match field("d")? {
                None => rsa::PublicKey::new(uint(&n), uint(&e))
                    .map(Parsed::RsaPublic)
                    .map_err(|e| format!("invalid RSA JWK: {e}")),
                Some(d) => {
                    let primes = match (field("p")?, field("q")?) {
                        (Some(p), Some(q)) => vec![uint(&p), uint(&q)],
                        _ => Vec::new(),
                    };
                    rsa::PrivateKey::from_components(uint(&n), uint(&e), uint(&d), primes)
                        .map(Parsed::RsaPrivate)
                        .map_err(|e| format!("invalid RSA JWK: {e}"))
                }
            }
        }
        Some("EC") => {
            let crv = match jwk.get("crv") {
                Some(Value::String(c)) => Curve::parse(c)?,
                _ => return Err("invalid JWK: \"crv\" is missing".to_owned()),
            };
            let (x, y) = (need("x")?, need("y")?);
            let mut point = Vec::with_capacity(1 + x.len() + y.len());
            point.push(0x04);
            point.extend_from_slice(&x);
            point.extend_from_slice(&y);
            let d = field("d")?;
            let bad = |_| invalid("EC JWK");
            match (crv, d) {
                (Curve::P256, None) => p256::PublicKey::from_sec1_bytes(&point)
                    .map(Parsed::P256Public)
                    .map_err(bad),
                (Curve::P384, None) => p384::PublicKey::from_sec1_bytes(&point)
                    .map(Parsed::P384Public)
                    .map_err(bad),
                (Curve::P256, Some(d)) => {
                    let k = p256::SecretKey::from_slice(&d).map_err(bad)?;
                    if *k.public_key().to_sec1_bytes() != point[..] {
                        return Err(
                            "invalid EC JWK: \"d\" doesn't match \"x\" and \"y\"".to_owned()
                        );
                    }
                    Ok(Parsed::P256Private(k))
                }
                (Curve::P384, Some(d)) => {
                    let k = p384::SecretKey::from_slice(&d).map_err(bad)?;
                    if *k.public_key().to_sec1_bytes() != point[..] {
                        return Err(
                            "invalid EC JWK: \"d\" doesn't match \"x\" and \"y\"".to_owned()
                        );
                    }
                    Ok(Parsed::P384Private(k))
                }
            }
        }
        Some(other) => Err(format!(
            "unsupported JWK kty {other:?} (RSA or EC; use raw or JWK import for oct keys)"
        )),
        None => Err("invalid JWK: \"kty\" is missing".to_owned()),
    }
}

/// Unpadded base64url, as JWKs use.
fn b64url(s: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(s)
        .ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Test keys made with openssl (tests/fixtures/keys); they guard nothing.
    macro_rules! fixture {
        ($name:literal) => {
            include_bytes!(concat!("../tests/fixtures/keys/", $name)).as_slice()
        };
    }

    const MSG: &[u8] = b"hello sandbox";

    fn import_ok(format: &str, data: &[u8]) -> Key {
        import(format, data, None).unwrap_or_else(|e| panic!("{format}: {e}"))
    }

    #[test]
    fn every_format_of_one_key_imports_to_the_same_der() {
        let private = import_ok("pem", fixture!("rsa2048.pkcs8.pem"));
        assert!(private.private);
        assert_eq!(
            private.kind,
            KeyKind::Rsa {
                modulus_bits: 2048,
                public_exponent: vec![1, 0, 1]
            }
        );
        let public = import_ok("pem", fixture!("rsa2048.spki.pem"));
        assert!(!public.private);
        assert_eq!(public.der, public.spki);
        assert_eq!(private.spki, public.spki);
        for (format, data) in [
            ("pem", fixture!("rsa2048.pkcs1.pem")),
            ("jwk", fixture!("rsa2048.private.jwk.json")),
            ("pkcs8", &private.der[..]),
        ] {
            assert_eq!(import_ok(format, data), private, "{format}");
        }
        for (format, data) in [
            ("pem", fixture!("rsa2048.cert.pem")),
            ("jwk", fixture!("rsa2048.public.jwk.json")),
            ("spki", &public.der[..]),
        ] {
            assert_eq!(import_ok(format, data), public, "{format}");
        }
        // PKCS#1 DER, both halves.
        let (_, pkcs1) = x509_cert::der::pem::decode_vec(fixture!("rsa2048.pkcs1.pem")).unwrap();
        assert_eq!(import_ok("pkcs1", &pkcs1), private);

        let ec = import_ok("pem", fixture!("p256.pkcs8.pem"));
        assert_eq!(ec.kind, KeyKind::Ec(Curve::P256));
        assert_eq!(import_ok("pem", fixture!("p256.sec1.pem")), ec);
        assert_eq!(import_ok("jwk", fixture!("p256.private.jwk.json")), ec);
        let ec_pub = import_ok("pem", fixture!("p256.spki.pem"));
        assert_eq!(ec_pub.spki, ec.spki);
        assert_eq!(import_ok("jwk", fixture!("p256.public.jwk.json")), ec_pub);
        let p384 = import_ok("jwk", fixture!("p384.private.jwk.json"));
        assert_eq!(p384.kind, KeyKind::Ec(Curve::P384));
        assert_eq!(import_ok("pem", fixture!("p384.pkcs8.pem")), p384);
    }

    #[test]
    fn raw_points_and_curve_checks() {
        let public = import_ok("pem", fixture!("p256.spki.pem"));
        let point = p256::PublicKey::from_public_key_der(&public.der)
            .unwrap()
            .to_sec1_bytes();
        assert_eq!(import("raw", &point, Some(Curve::P256)), Ok(public.clone()));
        assert!(import("raw", &point, Some(Curve::P384)).is_err());
        assert!(import("raw", &point, None).is_err());
        assert_eq!(
            import("spki", &public.der, Some(Curve::P384)),
            Err("the key is not a P-384 key".to_owned())
        );
    }

    #[test]
    fn malformed_keys_are_errors_not_panics() {
        let cases: &[(&str, &[u8])] = &[
            ("pem", b""),
            ("pem", b"s3cret"),
            ("pem", b"-----BEGIN PUBLIC KEY-----\nnot base64\n-----END PUBLIC KEY-----\n"),
            ("pem", b"-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----\n"),
            ("pem", b"-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n"),
            ("pem", b"-----BEGIN PUBLIC KEY-----\nAAAA"),
            ("pem", &[0xff, 0xfe]),
            ("spki", b""),
            ("spki", &[0x30, 0x82, 0xff, 0xff]),
            ("pkcs8", &[0x30; 64]),
            ("pkcs1", b"x"),
            ("sec1", b"x"),
            ("jwk", b"{"),
            ("jwk", b"[]"),
            ("jwk", br#"{"kty":"oct","k":"AA"}"#),
            ("jwk", br#"{"kty":"RSA","n":"AQAB"}"#),
            ("jwk", br#"{"kty":"RSA","n":"AQAB","e":"AQAB"}"#),
            ("jwk", br#"{"kty":"RSA","n":5,"e":"AQAB"}"#),
            ("jwk", br#"{"kty":"RSA","n":"***","e":"AQAB"}"#),
            ("jwk", br#"{"kty":"EC","crv":"P-521","x":"AA","y":"AA"}"#),
            ("jwk", br#"{"kty":"EC","crv":"P-256","x":"AA","y":"AA"}"#),
            ("jwk", br#"{"kty":"EC","crv":"P-256"}"#),
            ("raw", b""),
            ("der", b""),
        ];
        for (format, data) in cases {
            let curve = (*format == "raw").then_some(Curve::P256);
            assert!(
                import(format, data, curve).is_err(),
                "{format} {:?}",
                String::from_utf8_lossy(data)
            );
        }
        // A private JWK whose d doesn't match its point.
        let mut jwk: Value = serde_json::from_slice(fixture!("p256.private.jwk.json")).unwrap();
        let other: Value = serde_json::from_slice(fixture!("p384.private.jwk.json")).unwrap();
        jwk["d"] = Value::String(
            other["d"].as_str().unwrap()[..43].to_owned(), // 32 bytes of someone else's d
        );
        assert!(import("jwk", jwk.to_string().as_bytes(), None).is_err());
        // Keys over the size cap.
        assert_eq!(
            import("pem", fixture!("rsa8192.pkcs8.pem"), None),
            Err("RSA keys over 4096 bits aren't supported (8192 bits)".to_owned())
        );
    }

    #[test]
    fn signatures_made_by_openssl_verify() {
        let rsa = import_ok("pem", fixture!("rsa2048.spki.pem"));
        let s = Scheme::RsaPkcs1v15;
        let sig = fixture!("rs256.sig");
        assert_eq!(
            verify(s, Hash::Sha256, &rsa.der, sig, MSG, SigFormat::P1363),
            Ok(true)
        );
        assert_eq!(
            verify(s, Hash::Sha256, &rsa.der, sig, b"hello", SigFormat::P1363),
            Ok(false)
        );
        assert_eq!(
            verify(s, Hash::Sha384, &rsa.der, sig, MSG, SigFormat::P1363),
            Ok(false)
        );
        assert_eq!(
            verify(s, Hash::Sha256, &rsa.der, &sig[1..], MSG, SigFormat::P1363),
            Ok(false)
        );
        assert_eq!(
            verify(s, Hash::Sha256, &rsa.der, b"", MSG, SigFormat::P1363),
            Ok(false)
        );

        let ec = import_ok("pem", fixture!("p256.spki.pem"));
        let der = fixture!("es256.der.sig");
        let e = Scheme::Ecdsa;
        assert_eq!(
            verify(e, Hash::Sha256, &ec.der, der, MSG, SigFormat::Der),
            Ok(true)
        );
        assert_eq!(
            verify(e, Hash::Sha256, &ec.der, der, MSG, SigFormat::P1363),
            Ok(false)
        );
        let raw = p256::ecdsa::Signature::from_der(der).unwrap().to_bytes();
        assert_eq!(
            verify(e, Hash::Sha256, &ec.der, &raw, MSG, SigFormat::P1363),
            Ok(true)
        );
        assert_eq!(
            verify(e, Hash::Sha256, &ec.der, &raw, b"x", SigFormat::P1363),
            Ok(false)
        );
        assert_eq!(
            verify(e, Hash::Sha256, &ec.der, &[0; 64], MSG, SigFormat::P1363),
            Ok(false)
        );

        let p384 = import_ok("pem", fixture!("p384.spki.pem"));
        let der = fixture!("es384.der.sig");
        assert_eq!(
            verify(e, Hash::Sha384, &p384.der, der, MSG, SigFormat::Der),
            Ok(true)
        );

        // Scheme and key must agree; a malformed key is an error.
        assert!(verify(e, Hash::Sha256, &rsa.der, sig, MSG, SigFormat::P1363).is_err());
        assert!(verify(s, Hash::Sha256, &ec.der, sig, MSG, SigFormat::P1363).is_err());
        assert!(verify(s, Hash::Sha256, b"junk", sig, MSG, SigFormat::P1363).is_err());
    }

    #[test]
    fn sign_then_verify() {
        for (name, scheme, hash) in [
            (
                fixture!("rsa2048.pkcs8.pem"),
                Scheme::RsaPkcs1v15,
                Hash::Sha256,
            ),
            (
                fixture!("rsa2048.pkcs8.pem"),
                Scheme::RsaPkcs1v15,
                Hash::Sha512,
            ),
            (fixture!("p256.pkcs8.pem"), Scheme::Ecdsa, Hash::Sha256),
            (fixture!("p384.pkcs8.pem"), Scheme::Ecdsa, Hash::Sha384),
            (fixture!("p256.pkcs8.pem"), Scheme::Ecdsa, Hash::Sha1),
        ] {
            let key = import_ok("pem", name);
            for format in [SigFormat::P1363, SigFormat::Der] {
                let sig = sign(scheme, hash, &key.der, MSG, format).unwrap();
                assert_eq!(verify(scheme, hash, &key.spki, &sig, MSG, format), Ok(true));
                assert_eq!(
                    verify(scheme, hash, &key.spki, &sig, b"other", format),
                    Ok(false)
                );
            }
        }
        let rsa = import_ok("pem", fixture!("rsa2048.pkcs8.pem"));
        assert_eq!(
            sign(
                Scheme::RsaPkcs1v15,
                Hash::Sha256,
                &rsa.der,
                MSG,
                SigFormat::P1363
            ),
            Ok(fixture!("rs256.sig").to_vec()),
            "PKCS#1 v1.5 signatures are deterministic"
        );
        // Signing needs a private key of the scheme's type.
        assert!(
            sign(
                Scheme::RsaPkcs1v15,
                Hash::Sha256,
                &rsa.spki,
                MSG,
                SigFormat::P1363
            )
            .is_err()
        );
        assert!(sign(Scheme::Ecdsa, Hash::Sha256, &rsa.der, MSG, SigFormat::P1363).is_err());
        assert_eq!(
            Scheme::parse("RSA-PSS").map(|_| ()),
            Err(
                "unsupported signature algorithm \"RSA-PSS\" (RSASSA-PKCS1-v1_5 or ECDSA)"
                    .to_owned()
            )
        );
        assert!(SigFormat::parse("raw").is_err());
        assert!(Curve::parse("P-521").is_err());
    }
}

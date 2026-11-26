//! Host halves of the sandbox's crypto: the runtime's `crypto` global
//! (runtime/host-bridges.js) and the bundler's `node:crypto` shim both call
//! these through the `__host_*` functions the engine installs. Bytes in,
//! bytes out; the engine checks argument types before calling here.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Digest;

/// The most bytes one `__host_random` call returns (the Web Crypto limit for
/// `getRandomValues`). Larger requests are filled in chunks by the caller.
pub(crate) const MAX_RANDOM_BYTES: usize = 65536;

/// A hash, by its Web Crypto name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hash {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Hash {
    /// `SHA-1`, `SHA-256`, `SHA-384` or `SHA-512` (exactly; callers normalise
    /// case and Node's names).
    pub(crate) fn parse(name: &str) -> Result<Self, String> {
        match name {
            "SHA-1" => Ok(Self::Sha1),
            "SHA-256" => Ok(Self::Sha256),
            "SHA-384" => Ok(Self::Sha384),
            "SHA-512" => Ok(Self::Sha512),
            other => Err(format!(
                "unsupported hash {other:?} (SHA-1, SHA-256, SHA-384 or SHA-512)"
            )),
        }
    }
}

pub(crate) fn digest(hash: Hash, data: &[u8]) -> Vec<u8> {
    match hash {
        Hash::Sha1 => sha1::Sha1::digest(data).to_vec(),
        Hash::Sha256 => sha2::Sha256::digest(data).to_vec(),
        Hash::Sha384 => sha2::Sha384::digest(data).to_vec(),
        Hash::Sha512 => sha2::Sha512::digest(data).to_vec(),
    }
}

/// A keyed HMAC for `hash`, ready for `update`.
enum AnyHmac {
    Sha1(Hmac<sha1::Sha1>),
    Sha256(Hmac<sha2::Sha256>),
    Sha384(Hmac<sha2::Sha384>),
    Sha512(Hmac<sha2::Sha512>),
}

impl AnyHmac {
    fn new(hash: Hash, key: &[u8], data: &[u8]) -> Option<Self> {
        // HMAC takes keys of any length, so new_from_slice does not fail.
        fn keyed<M: Mac + KeyInit>(key: &[u8], data: &[u8]) -> Option<M> {
            let mut m = <M as KeyInit>::new_from_slice(key).ok()?;
            m.update(data);
            Some(m)
        }
        Some(match hash {
            Hash::Sha1 => Self::Sha1(keyed(key, data)?),
            Hash::Sha256 => Self::Sha256(keyed(key, data)?),
            Hash::Sha384 => Self::Sha384(keyed(key, data)?),
            Hash::Sha512 => Self::Sha512(keyed(key, data)?),
        })
    }

    fn finalize(self) -> Vec<u8> {
        match self {
            Self::Sha1(m) => m.finalize().into_bytes().to_vec(),
            Self::Sha256(m) => m.finalize().into_bytes().to_vec(),
            Self::Sha384(m) => m.finalize().into_bytes().to_vec(),
            Self::Sha512(m) => m.finalize().into_bytes().to_vec(),
        }
    }

    /// Constant-time comparison with `tag` (the `hmac` crate's `verify_slice`).
    fn verify(self, tag: &[u8]) -> bool {
        match self {
            Self::Sha1(m) => m.verify_slice(tag).is_ok(),
            Self::Sha256(m) => m.verify_slice(tag).is_ok(),
            Self::Sha384(m) => m.verify_slice(tag).is_ok(),
            Self::Sha512(m) => m.verify_slice(tag).is_ok(),
        }
    }
}

pub(crate) fn hmac(hash: Hash, key: &[u8], data: &[u8]) -> Vec<u8> {
    AnyHmac::new(hash, key, data).map_or_else(Vec::new, AnyHmac::finalize)
}

/// Whether `tag` is the HMAC of `data` under `key`, compared in constant time.
pub(crate) fn hmac_verify(hash: Hash, key: &[u8], data: &[u8], tag: &[u8]) -> bool {
    AnyHmac::new(hash, key, data).is_some_and(|m| m.verify(tag))
}

/// `n` bytes from the OS RNG, `n` at most [`MAX_RANDOM_BYTES`].
pub(crate) fn random(n: usize) -> Result<Vec<u8>, String> {
    if n > MAX_RANDOM_BYTES {
        return Err(format!(
            "at most {MAX_RANDOM_BYTES} random bytes per call, {n} asked for"
        ));
    }
    let mut buf = vec![0u8; n];
    // The OS RNG doesn't fail on supported platforms; never hand out zeros.
    getrandom::fill(&mut buf).map_err(|e| format!("no randomness available: {e}"))?;
    Ok(buf)
}

/// A v4 UUID.
pub(crate) fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn hash_names_are_web_crypto_names() {
        assert_eq!(Hash::parse("SHA-256"), Ok(Hash::Sha256));
        for bad in ["sha256", "SHA256", "MD5", "", "SHA-256 "] {
            assert!(Hash::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn digests_and_hmacs() {
        assert_eq!(
            hex(&digest(Hash::Sha1, b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            hex(&digest(Hash::Sha256, b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(digest(Hash::Sha384, b"").len(), 48);
        assert_eq!(digest(Hash::Sha512, b"").len(), 64);
        // RFC 4231 test case 2.
        let mac = hmac(Hash::Sha256, b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert!(hmac_verify(
            Hash::Sha256,
            b"Jefe",
            b"what do ya want for nothing?",
            &mac
        ));
        let mut bad = mac.clone();
        bad[31] ^= 1;
        assert!(!hmac_verify(
            Hash::Sha256,
            b"Jefe",
            b"what do ya want for nothing?",
            &bad
        ));
        assert!(!hmac_verify(
            Hash::Sha256,
            b"Jefe",
            b"what do ya want for nothing?",
            &mac[..31]
        ));
        assert!(!hmac_verify(
            Hash::Sha256,
            b"Jefe",
            b"what do ya want for nothing?",
            b""
        ));
        // Empty and long keys are fine.
        assert_eq!(hmac(Hash::Sha1, b"", b"x").len(), 20);
        assert_eq!(hmac(Hash::Sha512, &[7u8; 1000], b"x").len(), 64);
    }

    #[test]
    fn random_is_capped() {
        assert_eq!(random(0).map(|b| b.len()), Ok(0));
        assert_eq!(random(16).map(|b| b.len()), Ok(16));
        assert_eq!(
            random(MAX_RANDOM_BYTES).map(|b| b.len()),
            Ok(MAX_RANDOM_BYTES)
        );
        assert!(random(MAX_RANDOM_BYTES + 1).is_err());
        assert_ne!(random(32), random(32));
    }
}

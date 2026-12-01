// PKCE: `packages/ai/src/auth/oauth/pkce.ts`.
//
// A verifier is 32 random bytes in unpadded base64url (43 characters, inside RFC 7636's 43..128
// range) and the challenge is `SHA-256(verifier)` in the same encoding, for
// `code_challenge_method=S256`. The original draws the bytes from `crypto.getRandomValues` and
// hashes them with `crypto.subtle.digest`; here both come from the injected
// [`OAuthRandom`](crate::oauth::runtime::OAuthRandom) and the `sha2` crate, and the encoding is the
// original's own `btoa(...).replace(/\+/g, "-").replace(/\//g, "_").replace(/=/g, "")`: url-safe,
// no padding.

use base64::Engine;
use sha2::{Digest, Sha256};

use crate::oauth::runtime::OAuthRandom;

/// The verifier/challenge pair one login uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pkce {
    /// `code_verifier`: also the flow's `state` where the provider uses one value for both.
    pub verifier: String,
    /// `code_challenge`.
    pub challenge: String,
}

/// `generatePKCE`: a fresh verifier and its S256 challenge.
#[must_use]
pub fn generate_pkce(random: &dyn OAuthRandom) -> Pkce {
    let verifier = base64url(&random.bytes(32));
    let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
    Pkce {
        verifier,
        challenge,
    }
}

/// The original's `base64urlEncode`: the url-safe alphabet with the padding removed.
fn base64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Tests for the digest and the encoding, against RFC 7636's recorded pair.
#[cfg(test)]
mod tests {
    use super::*;

    /// A source that always returns the same byte.
    struct FixedRandom(u8);

    impl OAuthRandom for FixedRandom {
        fn bytes(&self, len: usize) -> Vec<u8> {
            vec![self.0; len]
        }

        fn uuid_v4(&self) -> String {
            String::new()
        }
    }

    /// RFC 7636 appendix B, through the same digest and encoding the flow uses.
    #[test]
    fn the_rfc_7636_vector_hashes_to_its_recorded_challenge() {
        let digest = Sha256::digest(b"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(
            base64url(&digest),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn a_verifier_is_43_url_safe_characters_and_the_challenge_differs() {
        let pkce = generate_pkce(&FixedRandom(0));
        assert_eq!(pkce.verifier, "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
        assert_eq!(pkce.verifier.len(), 43);
        assert!(
            pkce.verifier
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        assert_ne!(pkce.challenge, pkce.verifier);
        assert!(!pkce.challenge.contains('='));
    }
}

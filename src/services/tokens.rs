//! Signed, tamper-proof tokens the server hands out and later verifies itself.
//!
//! Four kinds exist, and a token of one kind never verifies as another:
//! - `Stream`: put into the TwiML by a (signature-checked) Twilio webhook and
//!   presented by Twilio on the media stream's `start` event. It is the only
//!   way a Twilio stream learns which organization it belongs to.
//! - `Api`: a long-lived per-organization token for non-Twilio stream clients
//!   (the Bluetooth bridge, the e2e harness). Revocable through its record in
//!   `orgs/{org}/api_tokens/{token_id}`.
//! - `OauthState`: the `state` parameter of the Google Calendar OAuth flow.
//! - `Demo`: handed to a landing-page visitor for one demo call
//!   (`services/demo.rs`). It belongs to no organization; the call id in it
//!   is good for one stream and only for a minute.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// How long Twilio has to open the media stream after fetching the TwiML.
pub const STREAM_TOKEN_TTL_SECS: i64 = 120;
/// How long a user has to finish the Google consent screen.
pub const OAUTH_STATE_TTL_SECS: i64 = 600;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Claims {
    Stream {
        call_sid: String,
        org_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
        exp: i64,
    },
    Api {
        org_id: String,
        token_id: String,
    },
    OauthState {
        org_id: String,
        label: String,
        exp: i64,
    },
    Demo {
        call_id: String,
        exp: i64,
    },
}

#[derive(Clone)]
pub struct Signer {
    key: Vec<u8>,
}

impl Signer {
    pub fn new(secret: impl AsRef<[u8]>) -> Self {
        Self {
            key: secret.as_ref().to_vec(),
        }
    }

    /// The signer for this deployment: `APP_SECRET` if set, otherwise a key
    /// derived from the Twilio auth token so existing deployments keep
    /// working without a new variable.
    pub fn from_env() -> Self {
        match std::env::var("APP_SECRET") {
            Ok(s) if !s.trim().is_empty() => Self::new(s.trim()),
            _ => {
                let twilio = std::env::var("TWILIO_AUTH_TOKEN")
                    .expect("APP_SECRET or TWILIO_AUTH_TOKEN must be set");
                tracing::warn!(
                    "APP_SECRET is not set; deriving the signing key from TWILIO_AUTH_TOKEN"
                );
                let mut mac = HmacSha256::new_from_slice(twilio.as_bytes())
                    .expect("HMAC accepts any key length");
                mac.update(b"steve-assist/app-secret/v1");
                Self::new(mac.finalize().into_bytes())
            }
        }
    }

    fn mac(&self, payload: &[u8]) -> HmacSha256 {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("HMAC accepts any key length");
        mac.update(payload);
        mac
    }

    pub fn sign(&self, claims: &Claims) -> String {
        let payload = serde_json::to_vec(claims).expect("claims serialize");
        let sig = self.mac(&payload).finalize().into_bytes();
        format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(&payload),
            URL_SAFE_NO_PAD.encode(sig)
        )
    }

    /// The claims of a token this signer issued, or `None` if the token is
    /// malformed or was not signed with this key. Expiry is the caller's check.
    pub fn verify(&self, token: &str) -> Option<Claims> {
        let (payload_b64, sig_b64) = token.split_once('.')?;
        let payload = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
        let sig = URL_SAFE_NO_PAD.decode(sig_b64).ok()?;
        self.mac(&payload).verify_slice(&sig).ok()?;
        serde_json::from_slice(&payload).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(exp: i64) -> Claims {
        Claims::Stream {
            call_sid: "CA123".into(),
            org_id: "org1".into(),
            profile_id: None,
            exp,
        }
    }

    #[test]
    fn a_signed_token_verifies_to_the_same_claims() {
        let signer = Signer::new("secret");
        let token = signer.sign(&stream(42));
        assert_eq!(signer.verify(&token), Some(stream(42)));
    }

    #[test]
    fn a_token_signed_with_another_key_is_rejected() {
        let token = Signer::new("secret").sign(&stream(42));
        assert_eq!(Signer::new("other").verify(&token), None);
    }

    #[test]
    fn a_token_with_a_swapped_payload_is_rejected() {
        let signer = Signer::new("secret");
        let token = signer.sign(&stream(42));
        let other = signer.sign(&Claims::Stream {
            call_sid: "CA123".into(),
            org_id: "someone-else".into(),
            profile_id: None,
            exp: 42,
        });
        let forged = format!(
            "{}.{}",
            other.split_once('.').unwrap().0,
            token.split_once('.').unwrap().1
        );
        assert_eq!(signer.verify(&forged), None);
    }

    #[test]
    fn a_demo_token_is_not_an_api_token() {
        let signer = Signer::new("secret");
        let token = signer.sign(&Claims::Demo {
            call_id: "abc".into(),
            exp: 42,
        });
        assert!(matches!(signer.verify(&token), Some(Claims::Demo { .. })));
        assert!(!matches!(signer.verify(&token), Some(Claims::Api { .. })));
    }

    #[test]
    fn garbage_is_rejected() {
        let signer = Signer::new("secret");
        assert_eq!(signer.verify(""), None);
        assert_eq!(signer.verify("abc"), None);
        assert_eq!(signer.verify("a.b"), None);
    }
}

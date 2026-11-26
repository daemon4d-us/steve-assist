//! Twilio webhook authentication (`X-Twilio-Signature`).
//!
//! Twilio signs every webhook with the account's auth token: HMAC-SHA1 over
//! the full request URL followed by each POST parameter's name and value,
//! sorted by name, base64-encoded. Without this check anyone could POST to
//! the webhooks and mint a stream token for any organization's number.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use sha1::Sha1;

use crate::state::AppState;

/// Twilio webhook bodies are a few hundred bytes of form fields.
const MAX_BODY_BYTES: usize = 64 * 1024;

fn mac_for(auth_token: &str, url: &str, params: &[(String, String)]) -> Hmac<Sha1> {
    let mut sorted: Vec<&(String, String)> = params.iter().collect();
    sorted.sort();
    let mut mac =
        Hmac::<Sha1>::new_from_slice(auth_token.as_bytes()).expect("HMAC accepts any key length");
    mac.update(url.as_bytes());
    for (k, v) in sorted {
        mac.update(k.as_bytes());
        mac.update(v.as_bytes());
    }
    mac
}

/// The signature Twilio would send for this request.
pub fn expected_signature(auth_token: &str, url: &str, params: &[(String, String)]) -> String {
    STANDARD.encode(mac_for(auth_token, url, params).finalize().into_bytes())
}

/// Constant-time check of a received `X-Twilio-Signature` value.
pub fn is_valid(auth_token: &str, url: &str, params: &[(String, String)], signature: &str) -> bool {
    let Ok(received) = STANDARD.decode(signature.trim()) else {
        return false;
    };
    mac_for(auth_token, url, params)
        .verify_slice(&received)
        .is_ok()
}

/// Axum middleware: reject any request that Twilio did not sign.
///
/// The signed URL is rebuilt from the `Host` header and the request path and
/// query, which is what Twilio called as long as the reverse proxy passes
/// `Host` through (Caddy and ngrok both do). The scheme is https unless the
/// proxy says otherwise.
pub async fn require_twilio_signature(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let (parts, body) = request.into_parts();

    let signature = parts
        .headers
        .get("x-twilio-signature")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::FORBIDDEN)?
        .to_string();
    let host = parts
        .headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::BAD_REQUEST)?;
    let scheme = parts
        .headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|s| *s == "http" || *s == "https")
        .unwrap_or("https");
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let url = format!("{scheme}://{host}{path_and_query}");

    let bytes = to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let params: Vec<(String, String)> = url::form_urlencoded::parse(&bytes)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    if !is_valid(&state.twilio_auth_token, &url, &params, &signature) {
        tracing::warn!("Rejected webhook with a bad Twilio signature: {url}");
        return Err(StatusCode::FORBIDDEN);
    }

    Ok(next
        .run(Request::from_parts(parts, Body::from(bytes)))
        .await)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(caller: &str) -> Vec<(String, String)> {
        [
            ("To", "+18005551212"),
            ("CallSid", "CA1234567890ABCDE"),
            ("Caller", caller),
            ("Digits", "1234"),
            ("From", caller),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    const URL: &str = "https://mycompany.com/myapp.php?foo=1&bar=2";

    // The two worked examples from Twilio's "Validating requests" documentation.
    #[test]
    fn matches_twilios_documented_examples() {
        assert_eq!(
            expected_signature("12345", URL, &params("+12349013030")),
            "0/KCTR6DLpKmkAf8muzZqo1nDgQ="
        );
        assert_eq!(
            expected_signature("12345", URL, &params("+14158675309")),
            "RSOYDt4T1cUTdK1PDd93/VVr8B8="
        );
    }

    #[test]
    fn accepts_the_right_signature_and_nothing_else() {
        let p = params("+12349013030");
        assert!(is_valid("12345", URL, &p, "0/KCTR6DLpKmkAf8muzZqo1nDgQ="));
        assert!(!is_valid("54321", URL, &p, "0/KCTR6DLpKmkAf8muzZqo1nDgQ="));
        assert!(!is_valid(
            "12345",
            "https://mycompany.com/other",
            &p,
            "0/KCTR6DLpKmkAf8muzZqo1nDgQ="
        ));
        assert!(!is_valid(
            "12345",
            URL,
            &params("+19999999999"),
            "0/KCTR6DLpKmkAf8muzZqo1nDgQ="
        ));
        assert!(!is_valid("12345", URL, &p, "not base64!"));
        assert!(!is_valid("12345", URL, &p, ""));
    }
}

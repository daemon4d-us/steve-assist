use std::collections::HashMap;
use std::sync::Arc;

use axum::Form;
use axum::extract::{Host, State};
use axum::http::header;
use axum::response::IntoResponse;
use chrono::Utc;

use crate::services::db;
use crate::services::tokens::{Claims, STREAM_TOKEN_TTL_SECS};
use crate::state::AppState;
use crate::twilio::xml_escape;

const NOT_IN_SERVICE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
    <Say>This number is not in service.</Say>
    <Hangup/>
</Response>"#;

/// For a subscribed number whose included minutes are used up. The caller is
/// a third party, so it says nothing about why.
const UNAVAILABLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
    <Say>This number cannot take calls right now. Please try again later.</Say>
    <Hangup/>
</Response>"#;

/// Which organization (and optionally profile) answers calls to `to`: its
/// `phone_numbers` entry, or the deployment's default organization.
async fn route(state: &AppState, to: &str) -> Option<(String, Option<String>)> {
    match db::get_phone_number(&state.firestore_db, to).await {
        Ok(Some(entry)) => return Some((entry.org_id, entry.profile_id)),
        Ok(None) => {}
        Err(e) => tracing::error!("Phone number lookup for {to} failed: {e}"),
    }
    state.default_org_id.clone().map(|org| (org, None))
}

/// Twilio voice webhook for inbound calls. The request has already passed the
/// Twilio signature check, so `To` and `CallSid` can be trusted; the stream
/// token carries the resulting organization to `/media-stream`.
pub async fn incoming_call(
    State(state): State<Arc<AppState>>,
    Host(host): Host,
    Form(params): Form<HashMap<String, String>>,
) -> impl IntoResponse {
    let from = params.get("From").cloned().unwrap_or_default();
    let to = params.get("To").cloned().unwrap_or_default();
    let call_sid = params.get("CallSid").cloned().unwrap_or_default();

    tracing::info!("Incoming call: call_sid={call_sid}, from={from}, to={to}, host={host}");

    let Some((org_id, profile_id)) = route(&state, &to).await else {
        tracing::warn!("No organization answers {to}; rejecting call {call_sid}");
        return (
            [(header::CONTENT_TYPE, "text/xml")],
            NOT_IN_SERVICE.to_string(),
        );
    };

    // No subscription, no service; no minutes left, no calls until the next
    // period. If the check itself fails the call is answered: a Firestore
    // hiccup must not turn paying callers away.
    match state.org_allowance(&org_id).await {
        Ok(allowance) if !allowance.entitlement.inbound => {
            tracing::warn!(
                "Organization {org_id} has no active subscription; rejecting {call_sid}"
            );
            return (
                [(header::CONTENT_TYPE, "text/xml")],
                NOT_IN_SERVICE.to_string(),
            );
        }
        Ok(allowance) if allowance.cap_reached() => {
            tracing::warn!(
                "Organization {org_id} has used its {} call minutes; rejecting {call_sid}",
                allowance.minutes_used()
            );
            return (
                [(header::CONTENT_TYPE, "text/xml")],
                UNAVAILABLE.to_string(),
            );
        }
        Ok(_) => {}
        Err(e) => tracing::error!("Entitlement check for {org_id} failed: {e}"),
    }

    let token = state.signer.sign(&Claims::Stream {
        call_sid,
        org_id,
        profile_id,
        exp: Utc::now().timestamp() + STREAM_TOKEN_TTL_SECS,
    });

    let twiml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Response>
    <Connect>
        <Stream url="wss://{host}/media-stream">
            <Parameter name="callerPhone" value="{from}"/>
            <Parameter name="streamToken" value="{token}"/>
        </Stream>
    </Connect>
</Response>"#,
        host = xml_escape(&host),
        from = xml_escape(&from),
        token = xml_escape(&token),
    );

    ([(header::CONTENT_TYPE, "text/xml")], twiml)
}

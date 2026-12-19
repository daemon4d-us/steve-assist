//! Deepgram Flux: conversational speech recognition with turn detection built
//! into the model (`wss://api.deepgram.com/v2/listen`).
//!
//! Nova-3 with `endpointing=300` finalizes a transcript after 300 ms of
//! silence, so a caller who pauses mid-sentence ("I'd like to book... for
//! Tuesday") is answered twice, half-way through. Flux decides that a turn
//! is over from what was said as well as from silence, and reports the turn
//! as events: `StartOfTurn` (the caller began speaking; the signal Steve uses
//! for barge-in), `Update` (the transcript so far) and `EndOfTurn` (the whole
//! turn, once). Flux accepts Twilio's 8 kHz mu-law as is.
//!
//! Tuning (environment): `FLUX_EOT_THRESHOLD` (0.5-0.9, Deepgram's default
//! 0.7: higher waits for more certainty), `FLUX_EOT_TIMEOUT_MS` (Deepgram's
//! default 5000: the longest silence before a turn ends regardless).

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use crate::services::speech::SpeechEvent;

/// Deepgram recommends ~80 ms chunks; Twilio sends 20 ms frames.
const CHUNK_BYTES: usize = 640;

pub async fn start_session(
    api_key: &str,
    mut audio_rx: mpsc::Receiver<Vec<u8>>,
    events_tx: mpsc::Sender<SpeechEvent>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut url = String::from(
        "wss://api.deepgram.com/v2/listen?model=flux-general-en&encoding=mulaw&sample_rate=8000",
    );
    for (env, param) in [
        ("FLUX_EOT_THRESHOLD", "eot_threshold"),
        ("FLUX_EOT_TIMEOUT_MS", "eot_timeout_ms"),
    ] {
        if let Ok(v) = std::env::var(env)
            && !v.trim().is_empty()
        {
            url.push_str(&format!("&{param}={}", v.trim()));
        }
    }

    let mut request = url.as_str().into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Token {api_key}"))?,
    );
    let (ws, _response) = tokio_tungstenite::connect_async(request).await?;
    let (mut ws_sink, mut ws_stream) = ws.split();
    tracing::info!("Connected to Deepgram Flux STT");

    tokio::spawn(async move {
        let mut buf: Vec<u8> = Vec::with_capacity(CHUNK_BYTES * 2);
        while let Some(audio) = audio_rx.recv().await {
            buf.extend_from_slice(&audio);
            if buf.len() < CHUNK_BYTES {
                continue;
            }
            let chunk = std::mem::take(&mut buf);
            if ws_sink.send(WsMessage::Binary(chunk)).await.is_err() {
                tracing::warn!("Deepgram Flux send failed");
                return;
            }
        }
        if !buf.is_empty() {
            let _ = ws_sink.send(WsMessage::Binary(buf)).await;
        }
        let _ = ws_sink
            .send(WsMessage::Text(r#"{"type":"CloseStream"}"#.into()))
            .await;
        let _ = ws_sink.close().await;
        tracing::info!("Deepgram Flux audio forwarding ended");
    });

    tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_stream.next().await {
            let WsMessage::Text(text) = msg else {
                continue;
            };
            match parse_message(&text) {
                Parsed::Event(event) => {
                    if let SpeechEvent::TurnEnded(t) = &event {
                        tracing::info!("Transcript (end of turn): {t}");
                    }
                    if events_tx.send(event).await.is_err() {
                        break;
                    }
                }
                Parsed::Error(e) => tracing::error!("Deepgram Flux error: {e}"),
                Parsed::Ignore => {}
            }
        }
        tracing::info!("Deepgram Flux response stream ended");
    });

    Ok(())
}

#[derive(Debug, Deserialize)]
struct FluxMessage {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    event: String,
    #[serde(default)]
    transcript: String,
    #[serde(default)]
    description: String,
}

#[derive(Debug, PartialEq)]
enum Parsed {
    Event(SpeechEvent),
    Error(String),
    Ignore,
}

fn parse_message(text: &str) -> Parsed {
    let Ok(m) = serde_json::from_str::<FluxMessage>(text) else {
        return Parsed::Ignore;
    };
    if m.kind == "Error" || m.kind == "FatalError" {
        return Parsed::Error(if m.description.is_empty() {
            text.to_string()
        } else {
            m.description
        });
    }
    let transcript = m.transcript.trim().to_string();
    match m.event.as_str() {
        "StartOfTurn" => Parsed::Event(SpeechEvent::TurnStarted(transcript)),
        "Update" | "TurnResumed" if !transcript.is_empty() => {
            Parsed::Event(SpeechEvent::Partial(transcript))
        }
        "EndOfTurn" if !transcript.is_empty() => Parsed::Event(SpeechEvent::TurnEnded(transcript)),
        _ => Parsed::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_events_map_to_speech_events() {
        assert_eq!(
            parse_message(
                r#"{"type":"TurnInfo","event":"StartOfTurn","turn_index":0,"transcript":"Hi I"}"#
            ),
            Parsed::Event(SpeechEvent::TurnStarted("Hi I".into()))
        );
        assert_eq!(
            parse_message(
                r#"{"type":"TurnInfo","event":"Update","turn_index":0,"transcript":"Hi I need"}"#
            ),
            Parsed::Event(SpeechEvent::Partial("Hi I need".into()))
        );
        assert_eq!(
            parse_message(
                r#"{"type":"TurnInfo","event":"EndOfTurn","turn_index":0,"transcript":" Hi I need to cancel. ","trigger":"model"}"#
            ),
            Parsed::Event(SpeechEvent::TurnEnded("Hi I need to cancel.".into()))
        );
    }

    #[test]
    fn empty_updates_and_unknown_messages_are_ignored() {
        assert_eq!(
            parse_message(r#"{"type":"TurnInfo","event":"Update","transcript":""}"#),
            Parsed::Ignore
        );
        assert_eq!(
            parse_message(r#"{"type":"Connected","request_id":"x"}"#),
            Parsed::Ignore
        );
        assert_eq!(parse_message("not json"), Parsed::Ignore);
    }

    #[test]
    fn errors_are_reported() {
        assert_eq!(
            parse_message(r#"{"type":"Error","description":"bad sample rate"}"#),
            Parsed::Error("bad sample rate".into())
        );
    }
}

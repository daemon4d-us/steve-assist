use tokio::sync::mpsc;

use crate::services::{deepgram, deepgram_flux, google_stt};
use crate::state::AppState;

/// What the speech recognizer reports about the caller's side of the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeechEvent {
    /// The caller started speaking (barge-in signal). Carries the first words.
    TurnStarted(String),
    /// The caller is still speaking; the transcript of the turn so far.
    Partial(String),
    /// The caller finished a turn; the complete transcript.
    TurnEnded(String),
}

/// Start the recognizer for one call. With `DEEPGRAM_API_KEY`, Deepgram Flux
/// (turn detection built in) unless `DEEPGRAM_MODEL` names a Nova model;
/// otherwise Google STT. Nova and Google only report finished transcripts,
/// so with them Steve has no barge-in signal.
pub async fn start_session(
    state: &AppState,
    audio_rx: mpsc::Receiver<Vec<u8>>,
    events_tx: mpsc::Sender<SpeechEvent>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let model = std::env::var("DEEPGRAM_MODEL").unwrap_or_default();
    match state.deepgram_api_key {
        Some(ref api_key) if model.is_empty() || model.starts_with("flux") => {
            tracing::info!("Using Deepgram Flux STT");
            deepgram_flux::start_session(api_key, audio_rx, events_tx).await
        }
        Some(ref api_key) => {
            tracing::info!("Using Deepgram {model} STT");
            deepgram::start_session(api_key, audio_rx, finals_as_turns(events_tx)).await
        }
        None => {
            tracing::info!("Using Google STT");
            google_stt::start_session(audio_rx, finals_as_turns(events_tx)).await
        }
    }
}

/// Adapt a recognizer that only reports final transcripts: each one becomes
/// a finished turn.
fn finals_as_turns(events_tx: mpsc::Sender<SpeechEvent>) -> mpsc::Sender<String> {
    let (tx, mut rx) = mpsc::channel::<String>(32);
    tokio::spawn(async move {
        while let Some(t) = rx.recv().await {
            if events_tx.send(SpeechEvent::TurnEnded(t)).await.is_err() {
                break;
            }
        }
    });
    tx
}

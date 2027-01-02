use std::collections::HashMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "camelCase")]
#[allow(dead_code)]
pub enum TwilioInbound {
    Connected {
        protocol: String,
        version: String,
    },
    Start {
        #[serde(rename = "streamSid")]
        stream_sid: String,
        start: StartMeta,
    },
    Media {
        #[serde(rename = "streamSid")]
        stream_sid: String,
        media: MediaPayload,
    },
    Stop {
        #[serde(rename = "streamSid")]
        stream_sid: String,
    },
    /// Echo of a `mark` Steve sent: playback reached it (or it was cleared).
    Mark {
        mark: MarkPayload,
    },
    /// Evaluation mode only: the harness's answer to a `tool_call` event.
    #[serde(rename = "tool_result")]
    ToolResult {
        id: String,
        #[serde(default)]
        result: serde_json::Value,
    },
    /// Evaluation mode only: the harness has Steve speak a line as its own
    /// reply (`services/eval_mode.rs`).
    #[serde(rename = "say")]
    Say {
        text: String,
        /// Cut short what Steve is saying or preparing (the default), or wait
        /// until it has finished speaking.
        #[serde(default = "yes")]
        interrupt: bool,
        /// End the call once the line has played.
        #[serde(default, rename = "endCall")]
        end_call: bool,
    },
    #[serde(other)]
    Unknown,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct StartMeta {
    pub call_sid: String,
    pub tracks: Vec<String>,
    #[serde(default)]
    pub custom_parameters: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
pub struct MediaPayload {
    pub payload: String,
}

#[derive(Debug, Serialize)]
pub struct OutboundMedia {
    pub event: &'static str,
    #[serde(rename = "streamSid")]
    pub stream_sid: String,
    pub media: OutboundMediaPayload,
}

#[derive(Debug, Serialize)]
pub struct OutboundMediaPayload {
    pub payload: String,
}

impl OutboundMedia {
    pub fn new(stream_sid: String, payload: String) -> Self {
        Self {
            event: "media",
            stream_sid,
            media: OutboundMediaPayload { payload },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ClearMessage {
    pub event: &'static str,
    #[serde(rename = "streamSid")]
    pub stream_sid: String,
}

impl ClearMessage {
    pub fn new(stream_sid: String) -> Self {
        Self {
            event: "clear",
            stream_sid,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MarkPayload {
    pub name: String,
}

/// A named point in the outbound audio; Twilio echoes it when playback
/// reaches it.
#[derive(Debug, Serialize)]
pub struct MarkMessage {
    pub event: &'static str,
    #[serde(rename = "streamSid")]
    pub stream_sid: String,
    pub mark: MarkPayload,
}

impl MarkMessage {
    pub fn new(stream_sid: String, name: String) -> Self {
        Self {
            event: "mark",
            stream_sid,
            mark: MarkPayload { name },
        }
    }
}

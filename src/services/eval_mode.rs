//! Evaluation mode: lets a benchmark harness (EVA-Bench, via its `steve`
//! assistant server) run Steve against a scenario it controls.
//!
//! A harness opens `/media-stream` with an organization API token, exactly
//! like `steve-e2e`, and adds an `eval` custom parameter: a JSON object with
//! the business instructions, the scenario's date and time, the tools the
//! scenario offers and, optionally, a fixed greeting. Steve then:
//!
//! - builds its prompt from those instructions plus its own production rules
//!   (spoken-only replies, the `end_call` tool), instead of the caller
//!   identity and memory layers;
//! - offers the scenario's tools (plus `end_call`) instead of the calendar
//!   tools, and executes each call by sending a `tool_call` event back over
//!   the same WebSocket and waiting for the harness's `tool_result`;
//! - reports what it heard and what it said as `transcript` and
//!   `assistant_text` events, so the harness gets exact text;
//! - speaks a line of the harness's as its own reply when sent a `say` event
//!   (`text`, and optionally `interrupt: false` to wait until Steve has
//!   finished speaking, or `endCall: true` to hang up after the line);
//! - with `confirmEndCall` in the scenario, asks the harness before it hangs
//!   up: an `end_call` tool call whose result `{"allow": false}` keeps the
//!   call going;
//! - writes nothing to Firestore and meters no call minutes, unless the
//!   scenario says `record`: then the call's session, messages and summary
//!   go to the organization's call log like a phone call's (and still no
//!   caller profile, no memories, no metering).
//!
//! The public demo on the landing page (`services/demo.rs`) is a variant: the
//! scenario is one of the server's own and its tools are answered in-process,
//! so nothing about the call is under the browser's control.
//!
//! Twilio streams can never enter this mode: a stream that carries a Twilio
//! `streamToken` ignores the `eval` parameter (see [`allowed`]).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use futures_util::SinkExt;
use futures_util::stream::SplitSink;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, oneshot};

use crate::services::demo::DemoCall;
use crate::services::llm;

/// The custom parameter that carries the scenario.
pub const EVAL_PARAM: &str = "eval";

/// How long Steve waits for the harness to answer a tool call.
const TOOL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long Steve waits for the harness to say whether the call may end. The
/// caller hears nothing meanwhile, so it is short, and no answer means yes.
const END_CALL_TIMEOUT: Duration = Duration::from_secs(3);

pub type WsSink = Arc<Mutex<SplitSink<WebSocket, Message>>>;

/// One tool as the harness describes it: a JSON Schema for its input.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(alias = "input_schema", alias = "parameters")]
    pub input_schema: Value,
}

/// What a harness asks for in the `eval` parameter.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalSession {
    /// The business's instructions: role, policies, procedures.
    pub system_prompt: String,
    /// The scenario's "now", used verbatim (e.g. "2026-06-10 09:30 EST").
    pub current_date_time: String,
    #[serde(default)]
    pub tools: Vec<EvalTool>,
    /// Spoken word for word as the opening line, when set. Benchmarks fix the
    /// greeting so every agent starts from the same place.
    #[serde(default)]
    pub greeting: Option<String>,
    /// Model id for the conversation turns, overriding the agent profile's.
    /// Must be one the server's `LLM_PROVIDER` serves.
    #[serde(default)]
    pub model: Option<String>,
    /// ElevenLabs voice for the call, overriding the agent profile's.
    #[serde(default)]
    pub voice_id: Option<String>,
    /// Ask the harness before hanging up (see [`EvalBridge::may_end_call`]).
    #[serde(default)]
    pub confirm_end_call: bool,
    /// Keep the call in the organization's call log: its session, messages
    /// and summary, under the `callerPhone` the harness gave. Still no
    /// caller profile, memories or metering.
    #[serde(default)]
    pub record: bool,
}

impl EvalSession {
    /// The scenario's tools in the provider-neutral form the LLM layer takes.
    pub fn llm_tools(&self) -> Vec<llm::Tool> {
        self.tools
            .iter()
            .map(|t| llm::Tool {
                name: t.name.clone(),
                description: t.description.clone(),
                input_schema: normalize_schema(&t.input_schema),
            })
            .collect()
    }
}

/// Providers want an object schema with `properties`; accept a bare one.
fn normalize_schema(schema: &Value) -> Value {
    let mut s = if schema.is_object() {
        schema.clone()
    } else {
        json!({})
    };
    let obj = s.as_object_mut().expect("object");
    obj.entry("type").or_insert_with(|| json!("object"));
    obj.entry("properties").or_insert_with(|| json!({}));
    s
}

/// Whether a stream may use evaluation mode: only streams authorized by an
/// organization API token, never a Twilio call.
pub fn allowed(params: &HashMap<String, String>) -> bool {
    !params.contains_key("streamToken") && params.contains_key("token")
}

/// Parse the `eval` parameter. `Ok(None)` when the stream did not ask for
/// evaluation mode or is not allowed to.
pub fn from_params(params: &HashMap<String, String>) -> Result<Option<EvalSession>, String> {
    let Some(raw) = params.get(EVAL_PARAM) else {
        return Ok(None);
    };
    if !allowed(params) {
        return Ok(None);
    }
    let session: EvalSession =
        serde_json::from_str(raw).map_err(|e| format!("invalid eval parameter: {e}"))?;
    if session.system_prompt.trim().is_empty() {
        return Err("eval parameter has an empty systemPrompt".into());
    }
    Ok(Some(session))
}

/// A running evaluation call: the scenario plus the tool calls waiting for an
/// answer from the harness.
pub struct EvalBridge {
    pub session: EvalSession,
    /// Set for a public demo call (`services/demo.rs`): the scenario is the
    /// server's own and its tools run here instead of at a harness.
    pub demo: Option<Arc<DemoCall>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
}

impl EvalBridge {
    pub fn new(session: EvalSession) -> Self {
        Self {
            session,
            demo: None,
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// The bridge of a demo call in `call`'s role.
    pub fn for_demo(call: Arc<DemoCall>) -> Self {
        Self {
            session: call.session(),
            demo: Some(call),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Whether this call is kept in the organization's call log.
    pub fn records(&self) -> bool {
        self.demo.is_none() && self.session.record
    }

    /// Send one event to the harness. Failures are logged, never fatal.
    pub async fn emit(sink: &WsSink, stream_sid: &str, event: &str, body: Value) {
        let mut msg = json!({ "event": event, "streamSid": stream_sid });
        if let (Some(m), Some(b)) = (msg.as_object_mut(), body.as_object()) {
            for (k, v) in b {
                m.insert(k.clone(), v.clone());
            }
        }
        if let Err(e) = sink
            .lock()
            .await
            .send(Message::Text(msg.to_string().into()))
            .await
        {
            tracing::warn!("Failed to send eval event {event}: {e}");
        }
    }

    /// Ask the harness to execute a tool and wait for its result. A timeout
    /// or a dropped connection becomes an error result the model can read.
    pub async fn call_tool(&self, sink: &WsSink, stream_sid: &str, call: &llm::ToolCall) -> Value {
        // A demo call's tools are canned and run here. The page only learns
        // that one is running, to show it.
        if let Some(demo) = &self.demo {
            Self::emit(
                sink,
                stream_sid,
                "tool_activity",
                json!({ "name": call.name }),
            )
            .await;
            return demo.run_tool(&call.name, &call.input).await;
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(call.id.clone(), tx);
        Self::emit(
            sink,
            stream_sid,
            "tool_call",
            json!({ "toolCall": { "id": call.id, "name": call.name, "arguments": call.input } }),
        )
        .await;
        match tokio::time::timeout(TOOL_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => json!({ "error": "the tool service disconnected" }),
            Err(_) => {
                self.pending.lock().await.remove(&call.id);
                json!({ "error": "the tool service did not answer in time" })
            }
        }
    }

    /// Steve is about to end the call with `reply`. A harness that asked for
    /// it (`confirmEndCall`) is sent an `end_call` tool call carrying the
    /// reply and may answer `{"allow": false}` to keep the call going; it can
    /// then have Steve say something with a `say` event. No answer in time,
    /// or any other answer, lets the call end.
    pub async fn may_end_call(&self, sink: &WsSink, stream_sid: &str, reply: &str) -> bool {
        if self.demo.is_some() || !self.session.confirm_end_call {
            return true;
        }
        let id = format!("end-{}", crate::services::db::random_hex(6));
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id.clone(), tx);
        Self::emit(
            sink,
            stream_sid,
            "tool_call",
            json!({ "toolCall": { "id": id, "name": crate::services::call_control::END_CALL_TOOL, "arguments": { "reply": reply } } }),
        )
        .await;
        match tokio::time::timeout(END_CALL_TIMEOUT, rx).await {
            Ok(Ok(result)) => result["allow"] != json!(false),
            Ok(Err(_)) => true,
            Err(_) => {
                self.pending.lock().await.remove(&id);
                tracing::warn!("No answer to the end_call request in time; ending the call");
                true
            }
        }
    }

    /// Deliver a `tool_result` the harness sent. Unknown ids are ignored.
    pub async fn resolve(&self, id: &str, result: Value) {
        if let Some(tx) = self.pending.lock().await.remove(id) {
            let _ = tx.send(result);
        } else {
            tracing::warn!("tool_result for unknown call id {id}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    const EVAL: &str = r#"{"systemPrompt":"You are an airline agent.","currentDateTime":"2026-06-10 09:30 EST",
        "tools":[{"name":"get_reservation","description":"Look up","inputSchema":{"type":"object","properties":{"confirmation_number":{"type":"string"}},"required":["confirmation_number"]}}],
        "greeting":"Hello! How can I help you today?"}"#;

    #[test]
    fn api_token_streams_may_use_eval_mode() {
        let p = params(&[("token", "t"), ("eval", EVAL)]);
        let s = from_params(&p).unwrap().unwrap();
        assert_eq!(s.current_date_time, "2026-06-10 09:30 EST");
        assert_eq!(
            s.greeting.as_deref(),
            Some("Hello! How can I help you today?")
        );
        let tools = s.llm_tools();
        assert_eq!(tools[0].name, "get_reservation");
        assert_eq!(tools[0].input_schema["required"][0], "confirmation_number");
    }

    /// The scenario as the landing service writes it (its `Scenario` in
    /// `crates/steve-landing/src/demo.rs`): the two must agree on the names.
    #[test]
    fn the_landing_services_scenario_is_understood() {
        let scenario = r#"{"systemPrompt":"You are Jordan.","currentDateTime":"Friday, January 1, 2027, 4:00 PM PST",
            "tools":[{"name":"check_visit_windows","description":"List windows","inputSchema":{"type":"object","properties":{"date":{"type":"string"}},"required":["date"]}}],
            "greeting":"Curbside Auto Repair, this is Jordan.","voiceId":"voice-123","confirmEndCall":true,"record":true}"#;
        let s = from_params(&params(&[("token", "t"), ("eval", scenario)]))
            .unwrap()
            .unwrap();
        assert_eq!(s.voice_id.as_deref(), Some("voice-123"));
        assert!(s.confirm_end_call && s.record);
        assert_eq!(s.llm_tools()[0].input_schema["required"][0], "date");
        // A harness that says nothing about them gets neither.
        let s = from_params(&params(&[("token", "t"), ("eval", EVAL)]))
            .unwrap()
            .unwrap();
        assert!(!s.confirm_end_call && !s.record && s.voice_id.is_none());
    }

    #[test]
    fn twilio_streams_never_enter_eval_mode() {
        let p = params(&[("streamToken", "s"), ("token", "t"), ("eval", EVAL)]);
        assert!(from_params(&p).unwrap().is_none());
        let p = params(&[("eval", EVAL)]);
        assert!(from_params(&p).unwrap().is_none());
    }

    #[test]
    fn no_eval_parameter_means_a_normal_call() {
        assert!(from_params(&params(&[("token", "t")])).unwrap().is_none());
    }

    #[test]
    fn malformed_or_empty_scenarios_are_rejected() {
        assert!(from_params(&params(&[("token", "t"), ("eval", "{")])).is_err());
        let empty = r#"{"systemPrompt":"  ","currentDateTime":"x"}"#;
        assert!(from_params(&params(&[("token", "t"), ("eval", empty)])).is_err());
    }

    #[test]
    fn tool_result_events_parse() {
        use crate::twilio::messages::TwilioInbound;
        let m: TwilioInbound =
            serde_json::from_str(r#"{"event":"tool_result","id":"c1","result":{"ok":true}}"#)
                .unwrap();
        match m {
            TwilioInbound::ToolResult { id, result } => {
                assert_eq!(id, "c1");
                assert_eq!(result["ok"], true);
            }
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn eval_prompt_keeps_steves_production_rules() {
        let p = crate::services::assistant::build_eval_prompt(
            "You are an airline agent.",
            "2026-06-10 09:30 EST",
        );
        assert!(p.starts_with("You are an airline agent."));
        assert!(p.contains("2026-06-10 09:30 EST"));
        assert!(p.contains("end_call tool"));
        assert!(p.contains("spoken aloud"));
    }

    #[test]
    fn bare_schemas_become_object_schemas() {
        let s = normalize_schema(&json!({}));
        assert_eq!(s["type"], "object");
        assert!(s["properties"].is_object());
        let s = normalize_schema(&Value::Null);
        assert_eq!(s["type"], "object");
    }
}

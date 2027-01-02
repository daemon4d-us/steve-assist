use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, header};
use axum::response::IntoResponse;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::Mutex;

use crate::services::db::{AgentProfile, OrgDb};
use crate::services::eval_mode::{self, EvalBridge, WsSink};
use crate::services::speech::SpeechEvent;
use crate::services::tokens::Claims;
use crate::services::turn_taking::{self, CallerTurn, Playback};
use crate::services::{
    assistant, billing, calendar_tools, call_control, db, demo, elevenlabs, llm, speech,
};
use crate::state::AppState;
use crate::twilio::{audio, dtmf, messages as twilio_msg};

pub async fn media_stream(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Only a browser sends an Origin; a demo call must come from a page that
    // is allowed to offer the demo.
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    ws.on_upgrade(|socket| handle_connection(socket, state, origin))
}

async fn handle_connection(socket: WebSocket, state: Arc<AppState>, origin: Option<String>) {
    tracing::info!("Twilio WebSocket connected");

    let (twilio_sink, mut twilio_stream) = socket.split();
    let twilio_sink = Arc::new(Mutex::new(twilio_sink));

    let stream_sid: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let call_sid: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let caller_phone: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let caller_name: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let system_prompt: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let conversation: Arc<Mutex<Vec<llm::Message>>> = Arc::new(Mutex::new(Vec::new()));
    // True while a caller-name extraction is running, so unknown-caller turns
    // don't launch overlapping extractions.
    let name_lookup_inflight: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
    // The organization this call belongs to. Set once, on the `start` event,
    // from a token the server signed itself; nothing is read from or written
    // to Firestore before that.
    let org: Arc<OnceLock<OrgDb>> = Arc::new(OnceLock::new());
    // When the authorized stream started; what the call is metered from.
    let call_started: Arc<OnceLock<std::time::Instant>> = Arc::new(OnceLock::new());
    // The agent profile this call runs with. Starts as the built-in template
    // and is replaced by the organization's latest Firestore copy on the
    // `start` event, so dashboard edits (name, prompts, model, voice) apply
    // to the next call without a restart.
    let call_profile: Arc<Mutex<Arc<AgentProfile>>> =
        Arc::new(Mutex::new(Arc::new(state.template_profile(""))));
    let is_outbound_call: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
    // Set when a benchmark harness runs this call in evaluation mode
    // (services/eval_mode.rs); never set for a Twilio call.
    let eval: Arc<OnceLock<Arc<EvalBridge>>> = Arc::new(OnceLock::new());
    // Signalled when the stream turns out to be a public demo call, which
    // starts its (short) time limit.
    let demo_started = Arc::new(tokio::sync::Notify::new());
    // Lines the server or an evaluation client wants spoken as a reply.
    let (say_tx, say_rx) = tokio::sync::mpsc::channel::<SayRequest>(8);

    // Create audio channel upfront
    let (audio_tx, audio_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(100);
    let (speech_tx, speech_rx) = tokio::sync::mpsc::channel::<SpeechEvent>(64);
    // The reply currently playing at the caller's end, for barge-in.
    let playback: Arc<Mutex<Option<Playback>>> = Arc::new(Mutex::new(None));

    // Spawn Speech session setup in background
    let state_for_speech = state.clone();
    tokio::spawn(async move {
        if let Err(e) = speech::start_session(&state_for_speech, audio_rx, speech_tx).await {
            tracing::error!("Failed to start Speech session: {e:?}");
        }
    });

    // Task A: Twilio → Google Speech (forward audio)
    let twilio_task = {
        let stream_sid = stream_sid.clone();
        let call_sid = call_sid.clone();
        let caller_phone = caller_phone.clone();
        let caller_name = caller_name.clone();
        let system_prompt = system_prompt.clone();
        let conversation = conversation.clone();
        let twilio_sink = twilio_sink.clone();
        let call_profile = call_profile.clone();
        let is_outbound_call = is_outbound_call.clone();
        let org = org.clone();
        let call_started = call_started.clone();
        let eval = eval.clone();
        let playback = playback.clone();
        let state = state.clone();
        let demo_started = demo_started.clone();
        let say_tx_inbound = say_tx.clone();
        async move {
            // Audio bytes a demo call has sent, to hold it to real time.
            let mut demo_audio_bytes: u64 = 0;
            while let Some(Ok(msg)) = twilio_stream.next().await {
                let Message::Text(text) = msg else {
                    continue;
                };

                let Ok(event) = serde_json::from_str::<twilio_msg::TwilioInbound>(&text) else {
                    tracing::warn!("Failed to parse Twilio message");
                    continue;
                };

                match event {
                    twilio_msg::TwilioInbound::Connected { .. } => {
                        tracing::info!("Twilio media stream connected");
                    }
                    twilio_msg::TwilioInbound::Start {
                        stream_sid: sid,
                        start,
                    } => {
                        tracing::info!("Stream started: call_sid={}", start.call_sid);

                        // Nothing below runs for a stream that cannot prove
                        // which organization it belongs to.
                        let mut start = start;
                        let auth = if org.get().is_some() {
                            // Before anything is spent on it, and before a
                            // demo token could be used up.
                            tracing::warn!("Ignoring a second start event on one stream");
                            continue;
                        } else {
                            authorize_stream(&state, &start, origin.as_deref()).await
                        };
                        let (odb, token_profile_id, demo_call) = match auth {
                            Ok(StreamAuth::Org(odb, profile_id)) => (odb, profile_id, None),
                            Ok(StreamAuth::Demo(call)) => {
                                // The call id is the server's, whatever the
                                // page sent: nothing a visitor types may look
                                // like a Twilio call sid.
                                start.call_sid = format!("DEMO{}", call.id);
                                let odb = state
                                    .org_db(demo::PLACEHOLDER_ORG)
                                    .expect("the placeholder id is valid");
                                (odb, None, Some(call))
                            }
                            Err(reason) => {
                                tracing::warn!(
                                    "Rejected media stream for call {}: {reason}",
                                    start.call_sid
                                );
                                let _ = twilio_sink.lock().await.send(Message::Close(None)).await;
                                break;
                            }
                        };
                        if org.set(odb.clone()).is_err() {
                            tracing::warn!("Ignoring a second start event on one stream");
                            continue;
                        }
                        if demo_call.is_some() {
                            demo_started.notify_one();
                        }
                        let _ = call_started.set(std::time::Instant::now());
                        tracing::info!(
                            "Call {} belongs to organization {}",
                            start.call_sid,
                            odb.org_id()
                        );
                        *stream_sid.lock().await = Some(sid.clone());
                        *call_sid.lock().await = Some(start.call_sid.clone());

                        // Evaluation mode: a benchmark harness runs a scenario it
                        // controls. Only API-token streams may ask for it.
                        // A demo call is the same thing with a scenario of the
                        // server's own choosing and no Firestore at all.
                        let eval_bridge = match demo_call {
                            Some(call) => Some(EvalBridge::for_demo(call)),
                            None => match eval_mode::from_params(&start.custom_parameters) {
                                Ok(session) => session.map(EvalBridge::new),
                                Err(reason) => {
                                    tracing::warn!(
                                        "Rejected evaluation stream for call {}: {reason}",
                                        start.call_sid
                                    );
                                    let _ =
                                        twilio_sink.lock().await.send(Message::Close(None)).await;
                                    break;
                                }
                            },
                        };
                        if let Some(bridge) = eval_bridge {
                            let session = &bridge.session;
                            let mut profile = match &bridge.demo {
                                Some(call) => {
                                    Arc::new(call.role.profile(state.template_profile("")))
                                }
                                None => {
                                    let profile_id = token_profile_id
                                        .as_deref()
                                        .unwrap_or(db::DEFAULT_PROFILE_ID);
                                    load_call_profile(&state, &odb, profile_id).await
                                }
                            };
                            if let Some(model) = session.model.clone().filter(|m| !m.is_empty()) {
                                let mut p = (*profile).clone();
                                p.model = model;
                                profile = Arc::new(p);
                            }
                            if let Some(voice) = session.voice_id.clone().filter(|v| !v.is_empty())
                            {
                                let mut p = (*profile).clone();
                                p.voice_id = Some(voice);
                                profile = Arc::new(p);
                            }
                            *call_profile.lock().await = profile.clone();
                            *caller_phone.lock().await = Some(
                                start
                                    .custom_parameters
                                    .get("callerPhone")
                                    .cloned()
                                    .unwrap_or_else(|| "eval".to_string()),
                            );
                            let prompt = assistant::build_eval_prompt(
                                &session.system_prompt,
                                &session.current_date_time,
                            );
                            *system_prompt.lock().await = prompt.clone();
                            tracing::info!(
                                "{} call {}: {} scenario tools, model {}",
                                match &bridge.demo {
                                    Some(call) => format!("Demo ({})", call.role.id),
                                    None => "Evaluation".to_string(),
                                },
                                start.call_sid,
                                session.tools.len(),
                                profile.model
                            );
                            let fixed_greeting =
                                session.greeting.clone().filter(|g| !g.trim().is_empty());
                            // A recorded evaluation call is in the call log
                            // from its first moment, like a phone call.
                            let recorded = bridge.records();
                            if recorded {
                                let (db, csid) = (odb.clone(), start.call_sid.clone());
                                let who = caller_phone.lock().await.clone().unwrap_or_default();
                                tokio::spawn(async move {
                                    if let Err(e) =
                                        db::create_session(&db, &csid, &who, "inbound").await
                                    {
                                        tracing::error!("Failed to create session: {e}");
                                    }
                                });
                            }
                            let _ = eval.set(Arc::new(bridge));

                            let greeting = match fixed_greeting {
                                Some(g) => Some(g),
                                None => assistant::respond(
                                    state.llm.as_ref(),
                                    &prompt,
                                    &[llm::Message::user_text(
                                        "[The phone is ringing and the caller just picked up. Greet them.]",
                                    )],
                                    &profile,
                                )
                                .await
                                .map_err(|e| tracing::error!("Eval greeting error: {e}"))
                                .ok(),
                            };
                            if let Some(greeting) = greeting {
                                conversation
                                    .lock()
                                    .await
                                    .push(llm::Message::assistant_text(greeting.clone()));
                                EvalBridge::emit(
                                    &twilio_sink,
                                    &sid,
                                    "assistant_text",
                                    json!({ "text": greeting }),
                                )
                                .await;
                                if recorded {
                                    let (db, csid, g) =
                                        (odb.clone(), start.call_sid.clone(), greeting.clone());
                                    tokio::spawn(async move {
                                        if let Err(e) =
                                            db::save_message(&db, &csid, "assistant", &g).await
                                        {
                                            tracing::error!("Failed to save greeting: {e}");
                                        }
                                    });
                                }
                                if let Err(e) =
                                    speak(&state, &profile, &twilio_sink, &sid, &greeting).await
                                {
                                    tracing::error!("Eval greeting TTS error: {e}");
                                }
                            }
                            continue;
                        }

                        // Outbound call: a scheduler assignment (assignmentId) or a call the
                        // Bluetooth bridge placed / attached to with an objective.
                        let is_outbound = start.custom_parameters.contains_key("assignmentId")
                            || start.custom_parameters.contains_key("objective");
                        *is_outbound_call.lock().await = is_outbound;

                        if is_outbound {
                            let objective = start
                                .custom_parameters
                                .get("objective")
                                .cloned()
                                .unwrap_or_default();
                            let contact_name_val = start
                                .custom_parameters
                                .get("contactName")
                                .cloned()
                                .unwrap_or_default();
                            let contact_phone = start
                                .custom_parameters
                                .get("contactPhone")
                                .cloned()
                                .unwrap_or_default();
                            let profile_id = start
                                .custom_parameters
                                .get("profileId")
                                .cloned()
                                .filter(|p| !p.is_empty())
                                .unwrap_or_else(|| db::DEFAULT_PROFILE_ID.to_string());
                            let assignment_id = start
                                .custom_parameters
                                .get("assignmentId")
                                .cloned()
                                .unwrap_or_default();
                            let contact_index: usize = start
                                .custom_parameters
                                .get("contactIndex")
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(0);

                            tracing::info!(
                                "Outbound call: assignment={assignment_id} contact={contact_phone} objective={objective}"
                            );

                            *caller_phone.lock().await = Some(contact_phone.clone());
                            if !contact_name_val.is_empty() {
                                *caller_name.lock().await = Some(contact_name_val.clone());
                            }

                            // Load the assignment's agent profile
                            let profile = load_call_profile(&state, &odb, &profile_id).await;
                            *call_profile.lock().await = profile.clone();

                            let cn = if contact_name_val.is_empty() {
                                None
                            } else {
                                Some(contact_name_val.as_str())
                            };
                            let prompt = assistant::build_outbound_prompt(
                                &profile,
                                &objective,
                                cn,
                                &contact_phone,
                            );
                            *system_prompt.lock().await = prompt;

                            // Create session record
                            let db = odb.clone();
                            let csid = start.call_sid.clone();
                            let ph = contact_phone.clone();
                            tokio::spawn(async move {
                                if let Err(e) =
                                    db::create_session(&db, &csid, &ph, "outbound").await
                                {
                                    tracing::error!("Failed to create session: {e}");
                                }
                            });

                            // Generate and send outbound greeting
                            let greeting_started = std::time::Instant::now();
                            let greeting_prompt = system_prompt.lock().await.clone();
                            let greeting_messages = vec![llm::Message::user_text(format!(
                                "[You just called {contact_phone}. They picked up. Introduce yourself and work toward your objective: {objective}]"
                            ))];
                            match assistant::respond(
                                state.llm.as_ref(),
                                &greeting_prompt,
                                &greeting_messages,
                                &profile,
                            )
                            .await
                            {
                                Ok(greeting) => {
                                    let greeting_llm_ms = greeting_started.elapsed().as_millis();
                                    tracing::info!("Outbound greeting: {greeting}");
                                    {
                                        let db = odb.clone();
                                        let csid = start.call_sid.clone();
                                        let g = greeting.clone();
                                        tokio::spawn(async move {
                                            if let Err(e) =
                                                db::save_message(&db, &csid, "assistant", &g).await
                                            {
                                                tracing::error!(
                                                    "Failed to save greeting message: {e}"
                                                );
                                            }
                                        });
                                    }
                                    conversation
                                        .lock()
                                        .await
                                        .push(llm::Message::assistant_text(greeting.clone()));

                                    let active_voice =
                                        active_voice(&profile, &state.elevenlabs_voice_id);
                                    match elevenlabs::text_to_speech(
                                        &state.elevenlabs_api_key,
                                        &active_voice,
                                        &strip_markdown(&greeting),
                                    )
                                    .await
                                    {
                                        Ok(tts_audio) => {
                                            tracing::info!(
                                                target: "steve_assist::metrics",
                                                "greeting call_sid={} llm_ms={} tts_ms={} audio_ms={}",
                                                start.call_sid,
                                                greeting_llm_ms,
                                                greeting_started.elapsed().as_millis() - greeting_llm_ms,
                                                tts_audio.len() / 8
                                            );
                                            if let Some(ref sid_val) = *stream_sid.lock().await {
                                                let mut sink = twilio_sink.lock().await;
                                                for chunk in audio::chunk_audio(&tts_audio) {
                                                    let payload = audio::encode_payload(chunk);
                                                    let media = twilio_msg::OutboundMedia::new(
                                                        sid_val.clone(),
                                                        payload,
                                                    );
                                                    let json =
                                                        serde_json::to_string(&media).unwrap();
                                                    if let Err(e) =
                                                        sink.send(Message::Text(json.into())).await
                                                    {
                                                        tracing::error!(
                                                            "Failed to send outbound greeting audio: {e}"
                                                        );
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            tracing::error!("Outbound greeting TTS error: {e}")
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::error!("Outbound greeting generation error: {e}")
                                }
                            }
                        }

                        // Extract caller phone from custom parameters (inbound calls)
                        let phone = start
                            .custom_parameters
                            .get("callerPhone")
                            .cloned()
                            .unwrap_or_default();

                        if !is_outbound && !phone.is_empty() {
                            tracing::info!("Caller phone: {phone}");
                            *caller_phone.lock().await = Some(phone.clone());

                            // Everything the greeting prompt needs from Firestore, fetched
                            // at once: these four reads are independent and were the bulk
                            // of the 2-3 s before the first word. The profile is the latest
                            // copy so dashboard edits apply without a restart; memories for
                            // an unknown number simply come back empty.
                            let setup_started = std::time::Instant::now();
                            let inbound_profile_id = token_profile_id
                                .as_deref()
                                .unwrap_or(db::DEFAULT_PROFILE_ID);
                            let (profile, calendar_tools, caller_lookup, memories) = tokio::join!(
                                load_call_profile(&state, &odb, inbound_profile_id),
                                calendar_tools::available_tools(&state, &odb),
                                db::get_caller(&odb, &phone),
                                db::get_memories(&odb, &phone, state.memory_depth),
                            );
                            let setup_ms = setup_started.elapsed().as_millis();
                            *call_profile.lock().await = profile.clone();
                            let calendar_ctx = calendar_tools::build_calendar_context(
                                &profile,
                                !calendar_tools.is_empty(),
                            );

                            match caller_lookup {
                                Ok(Some(caller)) => {
                                    tracing::info!("Returning caller: {}", caller.name);
                                    *caller_name.lock().await = Some(caller.name.clone());
                                    let memories = memories.unwrap_or_default();

                                    let mut prompt = assistant::build_system_prompt(
                                        &profile,
                                        &phone,
                                        Some(&caller.name),
                                        &memories,
                                    );
                                    prompt.push_str(&calendar_ctx);
                                    *system_prompt.lock().await = prompt;
                                }
                                Ok(None) => {
                                    tracing::info!("New caller from {phone}");
                                    let mut prompt =
                                        assistant::build_system_prompt(&profile, &phone, None, &[]);
                                    prompt.push_str(&calendar_ctx);
                                    *system_prompt.lock().await = prompt;
                                }
                                Err(e) => {
                                    tracing::error!("Firestore caller lookup failed: {e}");
                                    let mut prompt =
                                        assistant::build_system_prompt(&profile, &phone, None, &[]);
                                    prompt.push_str(&calendar_ctx);
                                    *system_prompt.lock().await = prompt;
                                }
                            }

                            // Create session record (fire-and-forget)
                            let db = odb.clone();
                            let csid = start.call_sid.clone();
                            let ph = phone.clone();
                            tokio::spawn(async move {
                                if let Err(e) = db::create_session(&db, &csid, &ph, "inbound").await
                                {
                                    tracing::error!("Failed to create session: {e}");
                                }
                            });

                            // Generate and send opening greeting
                            let greeting_started = std::time::Instant::now();
                            let greeting_prompt = system_prompt.lock().await.clone();
                            let greeting_messages = vec![llm::Message::user_text(
                                "[The phone is ringing and the caller just picked up. Greet them.]",
                            )];
                            match assistant::respond(
                                state.llm.as_ref(),
                                &greeting_prompt,
                                &greeting_messages,
                                &profile,
                            )
                            .await
                            {
                                Ok(greeting) => {
                                    let greeting_llm_ms = greeting_started.elapsed().as_millis();
                                    tracing::info!("Opening greeting: {greeting}");

                                    // Add to conversation history
                                    conversation
                                        .lock()
                                        .await
                                        .push(llm::Message::assistant_text(greeting.clone()));

                                    // Persist the greeting as the first assistant
                                    // turn so it appears in the transcript.
                                    {
                                        let db = odb.clone();
                                        let csid = start.call_sid.clone();
                                        let g = greeting.clone();
                                        tokio::spawn(async move {
                                            if let Err(e) =
                                                db::save_message(&db, &csid, "assistant", &g).await
                                            {
                                                tracing::error!(
                                                    "Failed to save greeting message: {e}"
                                                );
                                            }
                                        });
                                    }

                                    // Convert to speech and send
                                    let active_voice =
                                        active_voice(&profile, &state.elevenlabs_voice_id);
                                    match elevenlabs::text_to_speech(
                                        &state.elevenlabs_api_key,
                                        &active_voice,
                                        &strip_markdown(&greeting),
                                    )
                                    .await
                                    {
                                        Ok(tts_audio) => {
                                            tracing::info!(
                                                target: "steve_assist::metrics",
                                                "greeting call_sid={} setup_ms={} llm_ms={} tts_ms={} audio_ms={}",
                                                start.call_sid,
                                                setup_ms,
                                                greeting_llm_ms,
                                                greeting_started.elapsed().as_millis() - greeting_llm_ms,
                                                tts_audio.len() / 8
                                            );
                                            if let Some(ref sid_val) = *stream_sid.lock().await {
                                                let mut sink = twilio_sink.lock().await;
                                                for chunk in audio::chunk_audio(&tts_audio) {
                                                    let payload = audio::encode_payload(chunk);
                                                    let media = twilio_msg::OutboundMedia::new(
                                                        sid_val.clone(),
                                                        payload,
                                                    );
                                                    let json =
                                                        serde_json::to_string(&media).unwrap();
                                                    if let Err(e) =
                                                        sink.send(Message::Text(json.into())).await
                                                    {
                                                        tracing::error!(
                                                            "Failed to send greeting audio: {e}"
                                                        );
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        Err(e) => tracing::error!("Greeting TTS error: {e}"),
                                    }
                                }
                                Err(e) => tracing::error!("Greeting generation error: {e}"),
                            }
                        }
                    }
                    twilio_msg::TwilioInbound::Media { media, .. } => {
                        // No audio reaches the recognizer before the stream
                        // has proven which organization it belongs to.
                        if org.get().is_none() {
                            continue;
                        }
                        let raw = audio::decode_payload(&media.payload);
                        // A demo call may not send audio faster than it is
                        // spoken: what is transcribed is what is paid for.
                        if eval.get().is_some_and(|b| b.demo.is_some()) {
                            let elapsed = call_started.get().map_or(0, |t| t.elapsed().as_secs());
                            demo_audio_bytes += raw.len() as u64;
                            if demo_audio_bytes > demo_audio_allowance(elapsed) {
                                demo_audio_bytes -= raw.len() as u64;
                                continue;
                            }
                        }
                        if audio_tx.send(raw).await.is_err() {
                            tracing::error!("Speech audio channel closed");
                            break;
                        }
                    }
                    twilio_msg::TwilioInbound::Stop { .. } => {
                        tracing::info!("Twilio stream stopped");
                        break;
                    }
                    // Twilio (or a harness) reached a mark: that reply has fully played.
                    twilio_msg::TwilioInbound::Mark { mark } => {
                        if let Some(p) = playback.lock().await.as_mut()
                            && p.mark == mark.name
                        {
                            p.done = true;
                        }
                    }
                    // Only a harness may put words in Steve's mouth: not a
                    // phone call, and not the page of a demo call.
                    twilio_msg::TwilioInbound::Say {
                        text,
                        interrupt,
                        end_call,
                    } => {
                        if eval.get().is_some_and(|b| b.demo.is_none()) && !text.trim().is_empty() {
                            let _ = say_tx_inbound.try_send(SayRequest {
                                text,
                                interrupt,
                                end_call,
                            });
                        } else {
                            tracing::warn!("Ignoring a say event outside evaluation mode");
                        }
                    }
                    twilio_msg::TwilioInbound::ToolResult { id, result } => match eval.get() {
                        Some(bridge) => bridge.resolve(&id, result).await,
                        None => tracing::warn!("Ignoring tool_result outside evaluation mode"),
                    },
                    twilio_msg::TwilioInbound::Unknown => {}
                }
            }
        }
    };

    // Task B: the turn manager. Speech events → turns (LLM → ElevenLabs →
    // Twilio), with barge-in and backchannel handling (services/turn_taking.rs).
    let speech_task = {
        let ctx = CallCtx {
            state: state.clone(),
            sink: twilio_sink.clone(),
            stream_sid: stream_sid.clone(),
            call_sid: call_sid.clone(),
            caller_phone: caller_phone.clone(),
            caller_name: caller_name.clone(),
            system_prompt: system_prompt.clone(),
            conversation: conversation.clone(),
            name_lookup_inflight: name_lookup_inflight.clone(),
            call_profile: call_profile.clone(),
            org: org.clone(),
            eval: eval.clone(),
            playback: playback.clone(),
            user_speaking: Arc::new(AtomicBool::new(false)),
            consecutive_farewells: Arc::new(AtomicU32::new(0)),
            consecutive_failures: Arc::new(AtomicU32::new(0)),
            say_tx: say_tx.clone(),
        };
        async move { run_turn_manager(ctx, speech_rx, say_rx).await }
    };

    let max_call = call_control::max_call_duration();
    let demo_max_call = state.demo.as_ref().map_or(max_call, |g| g.limits.max_call);
    // A demo call's clock: its limit, then, when an onboarding call is
    // offered, the extra time for that. Completes when the call must end.
    let demo_clock = async {
        demo_started.notified().await;
        tokio::time::sleep(demo_max_call).await;
        let Some(call) = eval.get().and_then(|bridge| bridge.demo.clone()) else {
            return;
        };
        let more = match call.at_time_limit(std::time::Instant::now()) {
            demo::AtTimeLimit::End => return,
            demo::AtTimeLimit::Offer(more) => {
                tracing::info!(
                    "Demo call {} reached its limit; offering onboarding",
                    call.id
                );
                let _ = say_tx.try_send(SayRequest::interrupting(demo::ONBOARDING_HANDOFF));
                more
            }
            demo::AtTimeLimit::Extend(more) => more,
        };
        let sid = stream_sid.lock().await.clone().unwrap_or_default();
        EvalBridge::emit(
            &twilio_sink,
            &sid,
            "demo_extended",
            json!({ "seconds": more.as_secs() }),
        )
        .await;
        tokio::time::sleep(more).await;
    };
    tokio::select! {
        _ = twilio_task => tracing::info!("Twilio task ended"),
        _ = speech_task => tracing::info!("Speech task ended"),
        // A demo call that reaches its limit: say so, then end it here. The
        // stream is not read again, so a page that ignores the close cannot
        // keep the call going.
        _ = demo_clock => {
            tracing::info!("Demo call reached its time limit; ending it");
            let sid = stream_sid.lock().await.clone().unwrap_or_default();
            playback.lock().await.take();
            let clear = serde_json::to_string(&twilio_msg::ClearMessage::new(sid.clone()))
                .expect("serializable");
            let _ = twilio_sink.lock().await.send(Message::Text(clear.into())).await;
            // Cut off in the middle of the onboarding offer, the caller is
            // told where to write instead.
            let farewell = match eval.get().and_then(|bridge| bridge.demo.as_ref()) {
                Some(call) if call.onboarding_offered() && !call.onboarding_requested() => {
                    demo::TIME_LIMIT_FAREWELL_ONBOARDING
                }
                _ => demo::TIME_LIMIT_FAREWELL,
            };
            EvalBridge::emit(&twilio_sink, &sid, "demo_ended", json!({ "reason": "time_limit" })).await;
            EvalBridge::emit(
                &twilio_sink,
                &sid,
                "assistant_text",
                json!({ "text": farewell }),
            )
            .await;
            let profile = call_profile.lock().await.clone();
            match speak(&state, &profile, &twilio_sink, &sid, farewell).await {
                Ok(bytes) => tokio::time::sleep(call_control::playout_delay(bytes)).await,
                Err(e) => tracing::warn!("Demo farewell TTS error: {e}"),
            }
            let _ = twilio_sink.lock().await.send(Message::Close(None)).await;
        }
        _ = tokio::time::sleep(max_call) => {
            tracing::warn!("Call exceeded MAX_CALL_SECONDS ({}s); ending it", max_call.as_secs());
            let mut sink = twilio_sink.lock().await;
            let _ = sink.send(Message::Close(None)).await;
            if let Some(csid) = call_sid.lock().await.clone()
                && call_control::is_twilio_call(&csid)
            {
                let (acct, tok) = (state.twilio_account_sid.clone(), state.twilio_auth_token.clone());
                tokio::spawn(async move {
                    if let Err(e) = call_control::twilio_hangup(&acct, &tok, &csid).await {
                        tracing::warn!("Twilio hangup for {csid} failed: {e}");
                    }
                });
            }
        }
    }

    // Evaluation calls leave no trace: no metering, no summary, no memories.
    // One that is recorded gets its call-log entry closed, with a summary.
    if let Some(bridge) = eval.get() {
        match &bridge.demo {
            // Frees the demo line and counts the call against the limits.
            Some(call) => call.finish(),
            None => tracing::info!("Evaluation call ended"),
        }
        if bridge.records()
            && let (Some(csid), Some(odb)) = (call_sid.lock().await.clone(), org.get().cloned())
        {
            let conv = conversation.lock().await.clone();
            let state = state.clone();
            tokio::spawn(async move {
                let summary = if conv.len() < 2 {
                    None
                } else {
                    assistant::generate_summary(state.llm.as_ref(), &conv)
                        .await
                        .map_err(|e| tracing::error!("Failed to generate summary: {e}"))
                        .ok()
                };
                if let Err(e) = db::end_session(&odb, &csid, None, summary.as_deref()).await {
                    tracing::error!("Failed to end session: {e}");
                }
            });
        }
        return;
    }

    // Meter the call, whether or not there is anything to summarize.
    if let (Some(odb), Some(started)) = (org.get().cloned(), call_started.get()) {
        let seconds = started.elapsed().as_secs();
        let state = state.clone();
        tokio::spawn(async move { billing::record_call(&state, &odb, seconds).await });
    }

    // End-of-call processing
    let csid = call_sid.lock().await.clone();
    let phone = caller_phone.lock().await.clone();
    let name = caller_name.lock().await.clone();
    let conv = conversation.lock().await.clone();
    let was_outbound = *is_outbound_call.lock().await;

    if let (Some(csid), Some(phone), Some(odb)) = (csid, phone, org.get().cloned()) {
        let state = state.clone();
        tokio::spawn(async move {
            tracing::info!("Starting end-of-call processing for {csid}");

            if conv.len() < 2 {
                // Too short to summarize
                if let Err(e) = db::end_session(&odb, &csid, name.as_deref(), None).await {
                    tracing::error!("Failed to end session: {e}");
                }
                return;
            }

            // Generate summary
            let summary = match assistant::generate_summary(state.llm.as_ref(), &conv).await {
                Ok(s) => {
                    tracing::info!("Call summary: {s}");
                    Some(s)
                }
                Err(e) => {
                    tracing::error!("Failed to generate summary: {e}");
                    None
                }
            };

            // End session with summary
            if let Err(e) = db::end_session(&odb, &csid, name.as_deref(), summary.as_deref()).await
            {
                tracing::error!("Failed to end session: {e}");
            }

            // Extract and save memories
            match assistant::extract_memories(state.llm.as_ref(), &conv).await {
                Ok(facts) => {
                    for fact in facts {
                        if let Err(e) = db::save_memory(&odb, &phone, &csid, &fact).await {
                            tracing::error!("Failed to save memory: {e}");
                        }
                    }
                    tracing::info!("Memories saved for {csid}");
                }
                Err(e) => {
                    tracing::error!("Failed to extract memories: {e}");
                }
            }

            // Update caller's last_seen
            if let Err(e) = db::update_caller_last_seen(&odb, &phone).await {
                tracing::error!("Failed to update caller last_seen: {e}");
            }

            // Bot-call classification: only for inbound calls. Looks at the
            // conversation, decides if the caller was a recognizable bot, and
            // either creates a new bot group or appends to an existing one.
            if !was_outbound {
                classify_and_record_bot_call(
                    &state,
                    &odb,
                    &csid,
                    &phone,
                    &conv,
                    summary.as_deref(),
                )
                .await;
            }
        });
    }

    tracing::info!("Call session ended");
}

/// Run the bot classifier against a finished call. If it identifies a known bot,
/// either append the caller phone to the matching group or create a new group.
/// Logs and swallows all errors — never propagates.
async fn classify_and_record_bot_call(
    state: &Arc<AppState>,
    odb: &OrgDb,
    call_sid: &str,
    phone: &str,
    conversation: &[llm::Message],
    summary: Option<&str>,
) {
    let existing = match db::list_bot_groups(odb).await {
        Ok(groups) => groups,
        Err(e) => {
            tracing::error!("Bot classify: failed to list existing groups: {e}");
            Vec::new()
        }
    };
    let id_name_pairs: Vec<(String, String)> = existing
        .iter()
        .map(|g| (g.id.clone(), g.name.clone()))
        .collect();

    let classification = match assistant::classify_bot_call(
        state.llm.as_ref(),
        conversation,
        &id_name_pairs,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Bot classify: LLM call failed: {e}");
            return;
        }
    };

    let now = chrono::Utc::now();
    match classification {
        assistant::BotClassification::Skip => {
            tracing::info!("Bot classify: call {call_sid} skipped (human or unidentifiable bot)");
        }
        assistant::BotClassification::MatchExisting(group_id) => {
            let Some(mut group) = existing.into_iter().find(|g| g.id == group_id) else {
                tracing::warn!(
                    "Bot classify: classifier returned group_id={group_id} that no longer exists"
                );
                return;
            };
            if !group.phone_numbers.iter().any(|p| p == phone) {
                group.phone_numbers.push(phone.to_string());
            }
            if let Some(s) = summary {
                group.latest_summary = Some(s.to_string());
            }
            group.latest_call_sid = Some(call_sid.to_string());
            group.latest_call_at = now;
            group.call_count = group.call_count.saturating_add(1);
            let id = group.id.clone();
            if let Err(e) = db::update_bot_group(odb, &id, &group).await {
                tracing::error!("Bot classify: failed to update group {id}: {e}");
            } else {
                tracing::info!(
                    "Bot classify: appended {phone} to group '{}' ({id})",
                    group.name
                );
            }
        }
        assistant::BotClassification::NewGroup(name) => {
            let group = db::BotCallGroup {
                id: String::new(),
                name: name.clone(),
                phone_numbers: vec![phone.to_string()],
                latest_summary: summary.map(|s| s.to_string()),
                latest_call_sid: Some(call_sid.to_string()),
                latest_call_at: now,
                call_count: 1,
                created_at: now,
            };
            match db::create_bot_group(odb, &group).await {
                Ok(id) => {
                    tracing::info!("Bot classify: created new group '{name}' ({id}) with {phone}")
                }
                Err(e) => tracing::error!("Bot classify: failed to create group '{name}': {e}"),
            }
        }
    }
}

/// The text up to and including its first sentence-ending punctuation mark.
fn first_sentence(text: &str) -> &str {
    let text = text.trim();
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let ends_here = chars.peek().is_none_or(|(_, next)| next.is_whitespace());
        if matches!(c, '.' | '!' | '?') && ends_here {
            return &text[..i + c.len_utf8()];
        }
    }
    text
}

/// What a media stream proved to be.
enum StreamAuth {
    /// A call of an organization, and the profile its number is routed to.
    Org(OrgDb, Option<String>),
    /// A public demo call (`services/demo.rs`), which has no organization.
    Demo(Arc<demo::DemoCall>),
}

/// Audio a demo call may have sent `elapsed_secs` into the call: real time
/// (8000 μ-law bytes per second) plus a quarter, and three seconds of slack
/// for a browser that delivers in bursts.
fn demo_audio_allowance(elapsed_secs: u64) -> u64 {
    (elapsed_secs + 3) * 10_000
}

/// Work out which organization a media stream belongs to, from a token this
/// server signed. Twilio streams carry the `streamToken` their webhook put in
/// the TwiML, bound to the call sid and short-lived. Other clients (the
/// Bluetooth bridge, the e2e harness) carry an organization API token, which
/// must still be on record and not revoked. A landing-page demo carries a
/// demo token instead and belongs to no organization.
async fn authorize_stream(
    state: &AppState,
    start: &twilio_msg::StartMeta,
    origin: Option<&str>,
) -> Result<StreamAuth, String> {
    let params = &start.custom_parameters;

    if let Some(token) = params.get("streamToken") {
        return match state.signer.verify(token) {
            Some(Claims::Stream {
                call_sid,
                org_id,
                profile_id,
                exp,
            }) => {
                if call_sid != start.call_sid {
                    return Err("stream token was issued for another call".into());
                }
                if exp < chrono::Utc::now().timestamp() {
                    return Err("stream token has expired".into());
                }
                let odb = state.org_db(&org_id).map_err(|e| e.to_string())?;
                Ok(StreamAuth::Org(odb, profile_id))
            }
            _ => Err("invalid stream token".into()),
        };
    }

    // A demo call from the landing page: no organization, and every other
    // parameter of the stream is ignored.
    if let Some(token) = params.get(demo::TOKEN_PARAM) {
        let Some(guard) = state.demo.as_ref() else {
            return Err("demo calls are off".into());
        };
        if !guard.origin_allowed(origin) {
            return Err(format!("demo call from origin {origin:?}"));
        }
        let Some(Claims::Demo { call_id, exp }) = state.signer.verify(token) else {
            return Err("invalid demo token".into());
        };
        if exp < chrono::Utc::now().timestamp() {
            return Err("demo token has expired".into());
        }
        return match guard.begin(&call_id, Instant::now()) {
            Some(call) => Ok(StreamAuth::Demo(Arc::new(call))),
            None => Err(format!("demo call {call_id} was already used or expired")),
        };
    }

    if let Some(token) = params.get("token") {
        let Some(Claims::Api { org_id, token_id }) = state.signer.verify(token) else {
            return Err("invalid API token".into());
        };
        let odb = state.org_db(&org_id).map_err(|e| e.to_string())?;
        return match db::get_api_token(&odb, &token_id).await {
            Ok(Some(record)) if !record.revoked => Ok(StreamAuth::Org(odb, None)),
            Ok(_) => Err(format!("API token {token_id} is revoked or unknown")),
            Err(e) => Err(format!("API token lookup failed: {e}")),
        };
    }

    Err("no stream token or API token".into())
}

/// The latest copy of an agent profile for a call, falling back to the
/// built-in template when the organization has no such profile or Firestore
/// cannot be reached.
async fn load_call_profile(state: &AppState, odb: &OrgDb, profile_id: &str) -> Arc<AgentProfile> {
    match db::get_agent_profile(odb, profile_id).await {
        Ok(Some(profile)) => Arc::new(profile),
        Ok(None) => {
            tracing::warn!("Agent profile {profile_id} not found; using the template profile");
            Arc::new(state.template_profile(""))
        }
        Err(e) => {
            tracing::error!(
                "Failed to load agent profile {profile_id}: {e}; using the template profile"
            );
            Arc::new(state.template_profile(""))
        }
    }
}

/// The ElevenLabs voice for a call: the profile's, or the server default
/// (`ELEVENLABS_VOICE_ID`) when the profile leaves it empty.
fn active_voice(profile: &AgentProfile, default_voice: &str) -> String {
    profile
        .voice_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(default_voice)
        .to_string()
}

/// Strip markdown formatting that would be spoken literally by TTS.
/// Handles: **bold**, *italic*, _underscore_, `code`, # headings, - / * / +
/// and `1.` / `1)` list lines, and the dash in a time or number range
/// ("9:30 AM - 10:00 AM" is read as "9:30 AM to 10:00 AM").
fn strip_markdown(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.lines() {
        let mut trimmed = line.trim_start();
        // Strip leading heading hashes
        while trimmed.starts_with('#') {
            trimmed = &trimmed[1..];
        }
        // Strip leading bullet markers
        if let Some(rest) = trimmed.strip_prefix("- ") {
            trimmed = rest;
        } else if let Some(rest) = trimmed.strip_prefix("* ") {
            trimmed = rest;
        } else if let Some(rest) = trimmed.strip_prefix("+ ") {
            trimmed = rest;
        } else if let Some(rest) = trimmed
            .strip_prefix("• ")
            .or_else(|| trimmed.strip_prefix("· "))
        {
            trimmed = rest;
        } else {
            trimmed = strip_list_number(trimmed);
        }
        let trimmed = trimmed.trim_start();

        // Remove inline markers. We just drop *, _, `, and ~ characters —
        // acceptable for spoken output and much simpler than a real parser.
        for ch in trimmed.chars() {
            match ch {
                '*' | '_' | '`' | '~' => {}
                _ => out.push(ch),
            }
        }
        out.push('\n');
    }
    // Collapse trailing whitespace/newlines
    spell_out_ranges(out.trim_end())
}

/// "1. text" / "12) text" -> "text". A number followed by a space (a time, a
/// price) is left alone, so "3. " is only a marker when the dot or paren
/// comes right after the digits.
fn strip_list_number(line: &str) -> &str {
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return line;
    }
    let rest = &line[digits..];
    rest.strip_prefix(". ")
        .or_else(|| rest.strip_prefix(") "))
        .unwrap_or(line)
}

/// Replace a hyphen or en dash between two times or numbers with "to", so a
/// slot like "9:30 AM - 10:00 AM" or "9–10" is spoken as a range. A dash with
/// a word on either side ("Sure - one moment") is left as it is.
fn spell_out_ranges(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '-' || c == '–' {
            // The word before the dash: a number/time, or an AM/PM suffix.
            let before: String = chars[..i]
                .iter()
                .rev()
                .skip_while(|c| c.is_whitespace())
                .take_while(|c| !c.is_whitespace())
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let after = chars[i + 1..].iter().find(|c| !c.is_whitespace());
            let lhs_ok = before.ends_with(|c: char| c.is_ascii_digit())
                || matches!(
                    before.to_ascii_lowercase().as_str(),
                    "am" | "pm" | "a.m." | "p.m."
                );
            let rhs_ok = after.is_some_and(|c| c.is_ascii_digit());
            if lhs_ok && rhs_ok {
                // Drop the spaces around the dash so the spacing is uniform.
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push_str(" to ");
                i += 1;
                while i < chars.len() && chars[i].is_whitespace() {
                    i += 1;
                }
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Result of one assistant turn: the spoken text plus accounting for metrics.
struct TurnOutput {
    text: String,
    /// The model called `end_call`: hang up once this turn's audio has played.
    hang_up: bool,
    input_tokens: u32,
    output_tokens: u32,
    tool_rounds: u32,
    /// The turn was cancelled (the caller kept talking) before it finished.
    cancelled: bool,
}

/// Everything the turn manager and its turns share for one call.
#[derive(Clone)]
struct CallCtx {
    state: Arc<AppState>,
    sink: WsSink,
    stream_sid: Arc<Mutex<Option<String>>>,
    call_sid: Arc<Mutex<Option<String>>>,
    caller_phone: Arc<Mutex<Option<String>>>,
    caller_name: Arc<Mutex<Option<String>>>,
    system_prompt: Arc<Mutex<String>>,
    conversation: Arc<Mutex<Vec<llm::Message>>>,
    name_lookup_inflight: Arc<Mutex<bool>>,
    call_profile: Arc<Mutex<Arc<AgentProfile>>>,
    org: Arc<OnceLock<OrgDb>>,
    eval: Arc<OnceLock<Arc<EvalBridge>>>,
    playback: Arc<Mutex<Option<Playback>>>,
    /// The caller is mid-turn (between StartOfTurn and EndOfTurn). A reply
    /// that is ready waits rather than talk over them.
    user_speaking: Arc<AtomicBool>,
    consecutive_farewells: Arc<AtomicU32>,
    /// Turns in a row the model could not answer (see `apologize_for_failure`).
    consecutive_failures: Arc<AtomicU32>,
    /// Lines for the turn manager to speak as replies: an evaluation
    /// client's `say` events, and the onboarding offer of a demo call that
    /// the model did not make itself.
    say_tx: tokio::sync::mpsc::Sender<SayRequest>,
}

/// A line to speak as if it were the model's reply.
#[derive(Debug, Clone)]
struct SayRequest {
    text: String,
    /// Take the floor: drop a reply being prepared and cut short one being
    /// spoken. Otherwise the line waits until Steve has finished speaking.
    interrupt: bool,
    /// End the call once the line has played.
    end_call: bool,
}

impl SayRequest {
    fn interrupting(text: &str) -> Self {
        Self {
            text: text.to_string(),
            interrupt: true,
            end_call: false,
        }
    }
    fn after_the_reply(text: &str) -> Self {
        Self {
            interrupt: false,
            ..Self::interrupting(text)
        }
    }
}

/// Said when the model could not answer a turn, so the caller is not left in
/// silence.
const FAILURE_RETRY: &str = "Sorry, I had a problem on my end. Could you say that again?";
/// Said when it could not answer the next turn either; the call then ends.
const FAILURE_GOODBYE: &str =
    "I'm sorry, I'm having technical problems right now. Please try again a little later. Goodbye.";
/// Failed turns in a row after which the call is ended.
const MAX_CONSECUTIVE_FAILURES: u32 = 2;

/// A turn's lifecycle, decided once: it either starts speaking or is cancelled.
const TURN_THINKING: u8 = 0;
const TURN_SPEAKING: u8 = 1;
const TURN_CANCELLED: u8 = 2;

/// Longest a ready reply waits for the caller to finish a turn.
const MAX_HOLD_FOR_CALLER: Duration = Duration::from_secs(8);

struct TurnHandle {
    phase: Arc<AtomicU8>,
    join: tokio::task::JoinHandle<bool>,
}

impl TurnHandle {
    /// Cancel the turn if it has not started speaking. True if cancelled.
    fn try_cancel(&self) -> bool {
        self.phase
            .compare_exchange(
                TURN_THINKING,
                TURN_CANCELLED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }
}

impl CallCtx {
    async fn is_playing(&self) -> bool {
        self.playback
            .lock()
            .await
            .as_ref()
            .is_some_and(|p| p.is_playing(Instant::now()))
    }

    /// Barge-in: stop Steve's audio at the caller's end and record in the
    /// history what the caller actually heard of the reply.
    async fn interrupt(&self) {
        let now = Instant::now();
        let Some(p) = self.playback.lock().await.take() else {
            return;
        };
        if !p.is_playing(now) {
            return;
        }
        let heard = p.heard_text(now);
        let sid = self.stream_sid.lock().await.clone().unwrap_or_default();
        let clear = serde_json::to_string(&twilio_msg::ClearMessage::new(sid.clone()))
            .expect("serializable");
        if let Err(e) = self
            .sink
            .lock()
            .await
            .send(Message::Text(clear.into()))
            .await
        {
            tracing::warn!("Failed to send clear on barge-in: {e}");
        }
        {
            let mut conv = self.conversation.lock().await;
            for m in conv.iter_mut().rev() {
                match m {
                    llm::Message::Assistant(text) => {
                        *text = turn_taking::interrupted_reply(&heard);
                        break;
                    }
                    llm::Message::User(_) => break,
                    _ => {}
                }
            }
        }
        let csid = self.call_sid.lock().await.clone().unwrap_or_default();
        tracing::info!(
            target: "steve_assist::metrics",
            "barge_in call_sid={csid} heard_ms={} reply_ms={} heard_chars={} reply_chars={}",
            now.saturating_duration_since(p.started).as_millis(),
            p.duration.as_millis(),
            heard.chars().count(),
            p.text.chars().count()
        );
        if self.eval.get().is_some() {
            EvalBridge::emit(
                &self.sink,
                &sid,
                "assistant_interrupted",
                json!({ "heardText": heard }),
            )
            .await;
        }
    }
}

/// Add the caller's words to the history. If the last message is already the
/// caller's (their previous words were never answered), the two are joined
/// into one turn.
async fn push_user_text(conversation: &Mutex<Vec<llm::Message>>, text: &str) {
    // The model sees spelled-out codes with their characters worked out; the
    // stored transcript keeps the caller's words as recognized.
    let text = &crate::services::spelling::annotate(text);
    let mut conv = conversation.lock().await;
    if let Some(llm::Message::User(prev)) = conv.last_mut() {
        prev.push(' ');
        prev.push_str(text);
    } else {
        conv.push(llm::Message::user_text(text.to_string()));
    }
}

/// The turn manager: reads speech events, decides when the caller has the
/// floor, and starts one turn at a time. Returns when the call should end.
async fn run_turn_manager(
    ctx: CallCtx,
    mut speech_rx: tokio::sync::mpsc::Receiver<SpeechEvent>,
    mut say_rx: tokio::sync::mpsc::Receiver<SayRequest>,
) {
    let mut current: Option<TurnHandle> = None;
    let mut caller = CallerTurn::default();
    let mut turn_index: u32 = 0;

    loop {
        let event = tokio::select! {
            event = speech_rx.recv() => match event {
                Some(e) => e,
                None => break,
            },
            hang_up = async { (&mut current.as_mut().expect("guarded by if").join).await },
                if current.is_some() =>
            {
                current = None;
                if matches!(hang_up, Ok(true)) {
                    break;
                }
                continue;
            }
            // A line to speak as a reply (see `SayRequest`). One that takes
            // the floor drops a reply still being prepared and cuts short one
            // being spoken, like a barge-in; one that does not lets the
            // current reply finish first.
            Some(request) = say_rx.recv() => {
                if let Some(prev) = current.take() {
                    if request.interrupt {
                        prev.try_cancel();
                    }
                    if matches!(prev.join.await, Ok(true)) {
                        break;
                    }
                }
                if request.interrupt {
                    ctx.interrupt().await;
                }
                turn_index += 1;
                let phase = Arc::new(AtomicU8::new(TURN_SPEAKING));
                let join = tokio::spawn(say_as_turn(ctx.clone(), request, turn_index));
                current = Some(TurnHandle { phase, join });
                continue;
            }
        };
        // Speech can only be acted on once the stream is authorized.
        if ctx.org.get().is_none() {
            continue;
        }

        match &event {
            SpeechEvent::TurnStarted(_) => ctx.user_speaking.store(true, Ordering::SeqCst),
            SpeechEvent::TurnEnded(_) => ctx.user_speaking.store(false, Ordering::SeqCst),
            SpeechEvent::Partial(_) => {}
        }
        let decision = turn_taking::decide(&mut caller, &event, ctx.is_playing().await);
        if decision.interrupt {
            ctx.interrupt().await;
        }
        if decision.ignored_backchannel {
            tracing::info!("Backchannel while speaking, not answered: {event:?}");
        }
        if decision.answer {
            let SpeechEvent::TurnEnded(words) = event else {
                continue;
            };
            // A reply still being prepared for the caller's previous words is
            // dropped; the history joins both into one turn and it is answered
            // once. A reply already speaking is left to the barge-in logic.
            if let Some(prev) = current.take() {
                if prev.try_cancel() {
                    tracing::info!("Caller kept talking; reworking the reply with: {words}");
                }
                if matches!(prev.join.await, Ok(true)) {
                    break;
                }
            }
            turn_index += 1;
            let phase = Arc::new(AtomicU8::new(TURN_THINKING));
            let join = tokio::spawn(run_turn(ctx.clone(), words, turn_index, phase.clone()));
            current = Some(TurnHandle { phase, join });
        }
    }
    if let Some(cur) = current {
        let _ = cur.join.await;
    }
}

/// One turn: record the caller's words, run the model and its tools, then
/// speak the reply unless the turn was cancelled first. Returns true when the
/// call has ended (the reply was a farewell and the stream is closed).
async fn run_turn(ctx: CallCtx, transcript: String, turn_index: u32, phase: Arc<AtomicU8>) -> bool {
    let state = &ctx.state;
    let Some(odb) = ctx.org.get().cloned() else {
        return false;
    };
    let turn_started = Instant::now();
    let csid = ctx.call_sid.lock().await.clone().unwrap_or_default();
    let profile = ctx.call_profile.lock().await.clone();
    let eval_bridge = ctx.eval.get().cloned();
    let sid = ctx.stream_sid.lock().await.clone().unwrap_or_default();

    if eval_bridge.is_some() {
        EvalBridge::emit(&ctx.sink, &sid, "transcript", json!({ "text": transcript })).await;
    }
    push_user_text(&ctx.conversation, &transcript).await;

    // Save user message (fire-and-forget)
    let recorded = eval_bridge.as_ref().is_none_or(|bridge| bridge.records());
    if recorded {
        let db = odb.clone();
        let csid = csid.clone();
        let t = transcript.clone();
        tokio::spawn(async move {
            if let Err(e) = db::save_message(&db, &csid, "user", &t).await {
                tracing::error!("Failed to save user message: {e}");
            }
        });
    }

    // For an unknown caller, try to extract a name from each turn until
    // one is found. Callers often open with "hello" and give their name
    // a turn or two later, so this can't be limited to the first exchange.
    let unknown_caller = eval_bridge.is_none() && ctx.caller_name.lock().await.is_none();
    if unknown_caller {
        let mut inflight = ctx.name_lookup_inflight.lock().await;
        if !*inflight {
            *inflight = true;
            drop(inflight);
            let llm = state.llm.clone();
            let t = transcript.clone();
            let cn = ctx.caller_name.clone();
            let cp = ctx.caller_phone.clone();
            let sp = ctx.system_prompt.clone();
            let db = odb.clone();
            let md = state.memory_depth;
            let profile = profile.clone();
            let inflight_flag = ctx.name_lookup_inflight.clone();
            tokio::spawn(async move {
                match assistant::extract_name(llm.as_ref(), &t, &profile.agent_name).await {
                    Ok(Some(name)) => {
                        tracing::info!("Extracted caller name: {name}");
                        *cn.lock().await = Some(name.clone());
                        let phone = cp.lock().await.clone().unwrap_or_default();
                        if !phone.is_empty() {
                            if let Err(e) = db::upsert_caller(&db, &phone, &name).await {
                                tracing::error!("Failed to save caller: {e}");
                            }
                            let memories =
                                db::get_memories(&db, &phone, md).await.unwrap_or_default();
                            *sp.lock().await = assistant::build_system_prompt(
                                &profile,
                                &phone,
                                Some(&name),
                                &memories,
                            );
                        }
                        // Leave inflight = true: name found, no more attempts needed.
                    }
                    _ => {
                        // No name this turn; allow the next turn to retry.
                        *inflight_flag.lock().await = false;
                    }
                }
            });
        }
    }

    // Tool-use loop: ask the LLM, execute any tool calls, loop until only text
    let current_prompt = ctx.system_prompt.lock().await.clone();
    let mut tools = match &eval_bridge {
        Some(bridge) => bridge.session.llm_tools(),
        None => calendar_tools::available_tools(state, &odb).await,
    };
    tools.push(call_control::end_call_tool());
    let phone_for_tools = ctx.caller_phone.lock().await.clone().unwrap_or_default();
    let eval_ctx = eval_bridge.as_deref().map(|bridge| EvalCtx {
        bridge,
        sink: &ctx.sink,
        stream_sid: &sid,
    });
    let turn = match run_tool_loop(
        state,
        &odb,
        &profile,
        &current_prompt,
        &ctx.conversation,
        &tools,
        &csid,
        &phone_for_tools,
        eval_ctx,
        &phase,
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("LLM tool loop error: {e}");
            return apologize_for_failure(&ctx, &profile, &sid, &csid, &phase).await;
        }
    };
    if turn.cancelled {
        tracing::info!("Turn {turn_index} of {csid} cancelled before speaking");
        return false;
    }
    let llm_ms = turn_started.elapsed().as_millis();
    let ai_response = turn.text.clone();
    if ai_response.is_empty() {
        tracing::warn!("LLM returned empty final response");
        return apologize_for_failure(&ctx, &profile, &sid, &csid, &phase).await;
    }
    ctx.consecutive_failures.store(0, Ordering::SeqCst);
    tracing::info!("Assistant: {ai_response}");

    // Hang-up decision: the tool, or (fallbacks for models that end the
    // call in words) a verbal hang-up marker, or two farewells in a row.
    let verbal_hangup = call_control::text_signals_hangup(&ai_response);
    let farewells = if call_control::is_farewell(&ai_response) || verbal_hangup {
        ctx.consecutive_farewells.fetch_add(1, Ordering::SeqCst) + 1
    } else {
        ctx.consecutive_farewells.store(0, Ordering::SeqCst);
        0
    };
    let hang_up = turn.hang_up || verbal_hangup || farewells >= 2;
    if hang_up && !turn.hang_up {
        tracing::info!(
            "Hang-up fallback for {csid}: verbal_marker={verbal_hangup} consecutive_farewells={farewells}"
        );
    }
    // A demo call does not end before the caller has heard the onboarding
    // offer: a goodbye that comes first is followed by it.
    let before_hang_up = match eval_bridge.as_ref().and_then(|b| b.demo.as_ref()) {
        Some(call) if hang_up => call.before_hang_up(&ai_response, Instant::now()),
        _ => demo::BeforeHangUp::Allow,
    };
    let hang_up = hang_up && before_hang_up == demo::BeforeHangUp::Allow;
    if before_hang_up != demo::BeforeHangUp::Allow {
        tracing::info!("Demo call {csid} stays on the line for the onboarding offer");
        ctx.consecutive_farewells.store(0, Ordering::SeqCst);
    }
    // An evaluation client that asked to be consulted may keep the call going.
    let hang_up = match &eval_bridge {
        Some(bridge) if hang_up => {
            let allowed = bridge.may_end_call(&ctx.sink, &sid, &ai_response).await;
            if !allowed {
                tracing::info!("The evaluation client keeps call {csid} on the line");
                ctx.consecutive_farewells.store(0, Ordering::SeqCst);
            }
            allowed
        }
        _ => hang_up,
    };
    let ai_response = if verbal_hangup {
        call_control::strip_hangup_markers(&ai_response)
    } else {
        ai_response
    };
    let (spoken_text, dtmf_commands) = dtmf::extract_dtmf_commands(&ai_response);
    if !dtmf_commands.is_empty() {
        tracing::info!("DTMF commands detected: {:?}", dtmf_commands);
    }
    // Strip markdown before TTS — ElevenLabs reads asterisks, underscores,
    // hash marks, and list bullets literally.
    let spoken_text = strip_markdown(&spoken_text);

    // Synthesize before committing, so a caller who keeps talking can still
    // cancel the reply while it is being prepared.
    let mut tts_ms: u128 = 0;
    let mut tts_audio: Vec<u8> = Vec::new();
    if !spoken_text.is_empty() {
        let voice = active_voice(&profile, &state.elevenlabs_voice_id);
        let tts_started = Instant::now();
        match elevenlabs::text_to_speech(&state.elevenlabs_api_key, &voice, &spoken_text).await {
            Ok(a) => {
                tts_ms = tts_started.elapsed().as_millis();
                tts_audio = a;
            }
            Err(e) => tracing::error!("ElevenLabs TTS error: {e}"),
        }
    }

    // Never talk over a caller who is mid-sentence: wait for their turn to end
    // (the manager then cancels this reply and answers both parts together).
    let hold_started = Instant::now();
    while ctx.user_speaking.load(Ordering::SeqCst)
        && phase.load(Ordering::SeqCst) == TURN_THINKING
        && hold_started.elapsed() < MAX_HOLD_FOR_CALLER
    {
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    if phase
        .compare_exchange(
            TURN_THINKING,
            TURN_SPEAKING,
            Ordering::SeqCst,
            Ordering::SeqCst,
        )
        .is_err()
    {
        tracing::info!("Turn {turn_index} of {csid} cancelled before speaking");
        return false;
    }

    // Committed: the reply enters the history and goes out.
    ctx.conversation
        .lock()
        .await
        .push(llm::Message::assistant_text(turn.text.clone()));
    if let Some(bridge) = &eval_bridge {
        // A harness gets the accounting; a demo page only the words.
        let body = if let Some(call) = &bridge.demo {
            call.note_reply(&spoken_text, Instant::now());
            json!({ "text": spoken_text })
        } else {
            json!({
                "text": spoken_text,
                "model": profile.model,
                "usage": {
                    "inputTokens": turn.input_tokens,
                    "outputTokens": turn.output_tokens,
                    "toolRounds": turn.tool_rounds,
                    "llmMs": llm_ms as u64,
                },
            })
        };
        EvalBridge::emit(&ctx.sink, &sid, "assistant_text", body).await;
    }
    if recorded {
        let db = odb.clone();
        let csid = csid.clone();
        let r = ai_response.clone();
        tokio::spawn(async move {
            if let Err(e) = db::save_message(&db, &csid, "assistant", &r).await {
                tracing::error!("Failed to save assistant message: {e}");
            }
        });
    }

    let send_started = Instant::now();
    let audio_bytes = tts_audio.len();
    {
        let mut sink = ctx.sink.lock().await;
        // Drop anything still buffered from an earlier reply.
        let clear = serde_json::to_string(&twilio_msg::ClearMessage::new(sid.clone()))
            .expect("serializable");
        if let Err(e) = sink.send(Message::Text(clear.into())).await {
            tracing::error!("Failed to send clear: {e}");
            return true;
        }
        for chunk in audio::chunk_audio(&tts_audio) {
            let media = twilio_msg::OutboundMedia::new(sid.clone(), audio::encode_payload(chunk));
            let json = serde_json::to_string(&media).expect("serializable");
            if let Err(e) = sink.send(Message::Text(json.into())).await {
                tracing::error!("Failed to send audio chunk: {e}");
                break;
            }
        }
        for keys in &dtmf_commands {
            tracing::info!("Sending DTMF: {keys}");
            let tone_audio = dtmf::generate_dtmf_sequence(keys);
            for chunk in audio::chunk_audio(&tone_audio) {
                let media =
                    twilio_msg::OutboundMedia::new(sid.clone(), audio::encode_payload(chunk));
                let json = serde_json::to_string(&media).expect("serializable");
                if let Err(e) = sink.send(Message::Text(json.into())).await {
                    tracing::error!("Failed to send DTMF chunk: {e}");
                    break;
                }
            }
        }
        // Twilio echoes this mark once everything before it has played.
        let mark_name = format!("reply-{turn_index}");
        if audio_bytes > 0 {
            let mark = twilio_msg::MarkMessage::new(sid.clone(), mark_name.clone());
            let json = serde_json::to_string(&mark).expect("serializable");
            if let Err(e) = sink.send(Message::Text(json.into())).await {
                tracing::warn!("Failed to send mark: {e}");
            }
            *ctx.playback.lock().await = Some(Playback::new(
                spoken_text.clone(),
                mark_name,
                audio_bytes,
                send_started,
            ));
        }
    }
    let send_ms = send_started.elapsed().as_millis();

    tracing::info!(
        target: "steve_assist::metrics",
        "turn call_sid={csid} turn={turn_index} llm_ms={llm_ms} tts_ms={tts_ms} send_ms={send_ms} total_ms={} audio_ms={} in_tokens={} out_tokens={} tool_rounds={}",
        turn_started.elapsed().as_millis(),
        audio_bytes / 8,
        turn.input_tokens,
        turn.output_tokens,
        turn.tool_rounds
    );

    // The model ended the call: let the farewell play out, then close
    // the stream. Closing ends a <Connect><Stream> call on Twilio and
    // makes the Bluetooth bridge hang up; for Twilio also ask the REST
    // API, so the call cannot linger if the stream close is missed.
    if hang_up {
        close_call(&ctx, &csid, audio_bytes).await;
        return true;
    }
    if before_hang_up == demo::BeforeHangUp::OfferFirst {
        // The turn manager makes the offer once the goodbye has played.
        let _ = ctx
            .say_tx
            .try_send(SayRequest::after_the_reply(demo::ONBOARDING_HANDOFF));
    }
    false
}

/// Speak a line the server or an evaluation client wrote as if it were the
/// model's reply: it enters the history, is reported to an evaluation client
/// and can be interrupted like any other reply. Returns true when the call
/// was ended after it (`end_call`).
async fn say_as_turn(ctx: CallCtx, request: SayRequest, turn_index: u32) -> bool {
    let SayRequest {
        text,
        interrupt,
        end_call,
    } = request;
    // A line that does not take the floor waits for the reply before it.
    while !interrupt && ctx.is_playing().await {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sid = ctx.stream_sid.lock().await.clone().unwrap_or_default();
    let csid = ctx.call_sid.lock().await.clone().unwrap_or_default();
    let profile = ctx.call_profile.lock().await.clone();
    let voice = active_voice(&profile, &ctx.state.elevenlabs_voice_id);
    let spoken = strip_markdown(&text);
    let tts_audio =
        match elevenlabs::text_to_speech(&ctx.state.elevenlabs_api_key, &voice, &spoken).await {
            Ok(audio) => audio,
            Err(e) => {
                tracing::error!("ElevenLabs TTS error: {e}");
                Vec::new()
            }
        };
    ctx.conversation
        .lock()
        .await
        .push(llm::Message::assistant_text(text.clone()));
    if ctx.eval.get().is_some() {
        EvalBridge::emit(&ctx.sink, &sid, "assistant_text", json!({ "text": spoken })).await;
    }
    if ctx.eval.get().is_some_and(|bridge| bridge.records())
        && let Some(db) = ctx.org.get().cloned()
    {
        let (csid, line) = (csid.clone(), text.clone());
        tokio::spawn(async move {
            if let Err(e) = db::save_message(&db, &csid, "assistant", &line).await {
                tracing::error!("Failed to save assistant message: {e}");
            }
        });
    }
    if !tts_audio.is_empty() {
        let started = Instant::now();
        let mut sink = ctx.sink.lock().await;
        let clear = serde_json::to_string(&twilio_msg::ClearMessage::new(sid.clone()))
            .expect("serializable");
        if let Err(e) = sink.send(Message::Text(clear.into())).await {
            tracing::error!("Failed to send clear: {e}");
            return end_call;
        }
        for chunk in audio::chunk_audio(&tts_audio) {
            let media = twilio_msg::OutboundMedia::new(sid.clone(), audio::encode_payload(chunk));
            let json = serde_json::to_string(&media).expect("serializable");
            if let Err(e) = sink.send(Message::Text(json.into())).await {
                tracing::error!("Failed to send audio chunk: {e}");
                return end_call;
            }
        }
        let mark_name = format!("reply-{turn_index}");
        let mark = twilio_msg::MarkMessage::new(sid.clone(), mark_name.clone());
        let json = serde_json::to_string(&mark).expect("serializable");
        if let Err(e) = sink.send(Message::Text(json.into())).await {
            tracing::warn!("Failed to send mark: {e}");
        }
        *ctx.playback.lock().await =
            Some(Playback::new(spoken, mark_name, tts_audio.len(), started));
    }
    if end_call {
        close_call(&ctx, &csid, tts_audio.len()).await;
    }
    end_call
}

/// End the call once `audio_bytes` of a last reply have played: close the
/// stream, and for a Twilio call also complete it through the REST API.
async fn close_call(ctx: &CallCtx, csid: &str, audio_bytes: usize) {
    let delay = call_control::playout_delay(audio_bytes);
    tracing::info!(
        "Ending call {csid} after farewell ({} ms playout)",
        delay.as_millis()
    );
    tokio::time::sleep(delay).await;
    if let Err(e) = ctx.sink.lock().await.send(Message::Close(None)).await {
        tracing::warn!("Failed to close stream: {e}");
    }
    if call_control::is_twilio_call(csid) {
        let (sid_acct, tok) = (
            ctx.state.twilio_account_sid.clone(),
            ctx.state.twilio_auth_token.clone(),
        );
        let csid = csid.to_string();
        tokio::spawn(async move {
            if let Err(e) = call_control::twilio_hangup(&sid_acct, &tok, &csid).await {
                tracing::warn!("Twilio hangup for {csid} failed: {e}");
            }
        });
    }
}

/// The model could not answer a turn (a provider error, or an empty reply).
/// The caller is not left in silence: they are asked to repeat, and when the
/// next turn fails too they are told so and the call ends. The apology stays
/// out of the history, so the caller's unanswered words are joined with what
/// they say next. Returns whether the call was ended.
async fn apologize_for_failure(
    ctx: &CallCtx,
    profile: &AgentProfile,
    sid: &str,
    csid: &str,
    phase: &AtomicU8,
) -> bool {
    // As for any reply: not if the caller has already said more.
    if phase
        .compare_exchange(
            TURN_THINKING,
            TURN_SPEAKING,
            Ordering::SeqCst,
            Ordering::SeqCst,
        )
        .is_err()
    {
        return false;
    }
    let failures = ctx.consecutive_failures.fetch_add(1, Ordering::SeqCst) + 1;
    let give_up = failures >= MAX_CONSECUTIVE_FAILURES;
    let text = if give_up {
        FAILURE_GOODBYE
    } else {
        FAILURE_RETRY
    };
    tracing::warn!("Turn of {csid} failed ({failures} in a row); saying: {text}");
    if ctx.eval.get().is_some() {
        EvalBridge::emit(&ctx.sink, sid, "assistant_text", json!({ "text": text })).await;
    }
    let audio_bytes = match speak(&ctx.state, profile, &ctx.sink, sid, text).await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::error!("ElevenLabs TTS error: {e}");
            0
        }
    };
    if give_up {
        close_call(ctx, csid, audio_bytes).await;
    }
    give_up
}

/// Where an evaluation call's tool calls go: back to the harness over the
/// call's own WebSocket.
#[derive(Clone, Copy)]
struct EvalCtx<'a> {
    bridge: &'a EvalBridge,
    sink: &'a WsSink,
    stream_sid: &'a str,
}

/// Speak `text` on the stream: ElevenLabs TTS, then the μ-law chunks.
/// Returns the number of audio bytes sent.
async fn speak(
    state: &AppState,
    profile: &AgentProfile,
    sink: &WsSink,
    stream_sid: &str,
    text: &str,
) -> Result<usize, String> {
    let voice = active_voice(profile, &state.elevenlabs_voice_id);
    let tts_audio =
        elevenlabs::text_to_speech(&state.elevenlabs_api_key, &voice, &strip_markdown(text))
            .await
            .map_err(|e| e.to_string())?;
    let mut sink = sink.lock().await;
    for chunk in audio::chunk_audio(&tts_audio) {
        let media =
            twilio_msg::OutboundMedia::new(stream_sid.to_string(), audio::encode_payload(chunk));
        let json = serde_json::to_string(&media).map_err(|e| e.to_string())?;
        sink.send(Message::Text(json.into()))
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(tts_audio.len())
}

/// Run one assistant turn with tool-use support. Tool traffic goes into the
/// shared conversation as it happens; the final text is returned, not added. Handles up to 4 tool-execution rounds.
#[allow(clippy::too_many_arguments)]
async fn run_tool_loop(
    state: &Arc<AppState>,
    org: &OrgDb,
    profile: &AgentProfile,
    system_prompt: &str,
    conversation: &Arc<Mutex<Vec<llm::Message>>>,
    tools: &[llm::Tool],
    call_sid: &str,
    caller_phone: &str,
    eval: Option<EvalCtx<'_>>,
    phase: &AtomicU8,
) -> Result<TurnOutput, Box<dyn std::error::Error + Send + Sync>> {
    const MAX_ROUNDS: usize = 4;
    let mut input_tokens = 0u32;
    let mut output_tokens = 0u32;
    let mut hang_up = false;
    // Cancellation is cooperative: checked before each model call and before
    // tools run, so a tool is never cut off half-way and the history never
    // holds a tool call without its result.
    let cancelled = |input_tokens, output_tokens, round: usize| TurnOutput {
        text: String::new(),
        hang_up: false,
        input_tokens,
        output_tokens,
        tool_rounds: round as u32,
        cancelled: true,
    };

    for round in 0..MAX_ROUNDS {
        if phase.load(Ordering::SeqCst) == TURN_CANCELLED {
            return Ok(cancelled(input_tokens, output_tokens, round));
        }
        let conv_snapshot = conversation.lock().await.clone();
        let ctx = calendar_tools::ToolContext {
            state,
            org,
            profile,
            call_sid,
            caller_phone,
            history: &conv_snapshot,
        };

        let mut completion = assistant::respond_with_tools(
            state.llm.as_ref(),
            system_prompt,
            &conv_snapshot,
            profile,
            tools,
        )
        .await?;
        if let Some(u) = completion.usage {
            input_tokens += u.input_tokens;
            output_tokens += u.output_tokens;
        }

        // A reply that runs into max_tokens without a tool call is the model
        // thinking out loud (it never got as far as the call), not something
        // to read to the caller. Ask once more for just the call or a short
        // answer; if that runs away too, speak only its opening sentence.
        if completion.truncated && completion.tool_calls.is_empty() {
            tracing::warn!(
                "LLM reply for {call_sid} hit max_tokens with no tool call, retrying: {}",
                completion.text
            );
            let retry_prompt = format!("{system_prompt}{}", assistant::NO_NARRATION_RETRY);
            completion = assistant::respond_with_tools(
                state.llm.as_ref(),
                &retry_prompt,
                &conv_snapshot,
                profile,
                tools,
            )
            .await?;
            if let Some(u) = completion.usage {
                input_tokens += u.input_tokens;
                output_tokens += u.output_tokens;
            }
            if completion.truncated && completion.tool_calls.is_empty() {
                tracing::warn!("Retry for {call_sid} was cut off too, speaking its first sentence");
                completion.text = first_sentence(&completion.text).to_string();
            }
        }

        if completion.tool_calls.is_empty() {
            // Terminal text response. The caller adds it to the history once
            // it is actually spoken.
            return Ok(TurnOutput {
                text: completion.text,
                hang_up,
                input_tokens,
                output_tokens,
                tool_rounds: round as u32,
                cancelled: false,
            });
        }
        if phase.load(Ordering::SeqCst) == TURN_CANCELLED {
            return Ok(cancelled(input_tokens, output_tokens, round));
        }

        // Execute each tool, then record the request and its results in history
        let mut results = Vec::with_capacity(completion.tool_calls.len());
        for call in &completion.tool_calls {
            tracing::info!("Executing tool: {} input={}", call.name, call.input);
            let output = if call.name == call_control::END_CALL_TOOL {
                tracing::info!(
                    "Model requested end of call {call_sid}: {}",
                    call_control::end_call_reason(&call.input)
                );
                hang_up = true;
                call_control::end_call_result()
            } else if let Some(ev) = &eval {
                ev.bridge.call_tool(ev.sink, ev.stream_sid, call).await
            } else {
                calendar_tools::dispatch(&ctx, &call.name, &call.input).await
            };
            results.push(llm::ToolResult {
                call_id: call.id.clone(),
                name: call.name.clone(),
                content: output.to_string(),
            });
        }

        let mut conv = conversation.lock().await;
        conv.push(llm::Message::ToolCalls {
            text: completion.text,
            calls: completion.tool_calls,
        });
        conv.push(llm::Message::ToolResults(results));
    }

    // Out of tool rounds (seen when the model probes free slots one by one).
    // Rather than leave the caller in silence, ask for a spoken answer from
    // what the tools returned so far, with no tools on offer this time.
    tracing::warn!("Call {call_sid} used all {MAX_ROUNDS} tool rounds; asking for a spoken answer");
    let conv_snapshot = conversation.lock().await.clone();
    let wrap_up_prompt = format!("{system_prompt}{}", assistant::OUT_OF_TOOL_ROUNDS);
    let mut completion = assistant::respond_with_tools(
        state.llm.as_ref(),
        &wrap_up_prompt,
        &conv_snapshot,
        profile,
        &[],
    )
    .await?;
    if let Some(u) = completion.usage {
        input_tokens += u.input_tokens;
        output_tokens += u.output_tokens;
    }
    if completion.truncated {
        completion.text = first_sentence(&completion.text).to_string();
    }
    Ok(TurnOutput {
        text: completion.text,
        hang_up,
        input_tokens,
        output_tokens,
        tool_rounds: MAX_ROUNDS as u32,
        cancelled: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_sentence_stops_at_the_first_full_stop() {
        assert_eq!(
            first_sentence("I'll check if 2:00 PM on Friday is free. Let me verify. Today is"),
            "I'll check if 2:00 PM on Friday is free."
        );
        assert_eq!(first_sentence("  Sure! What time?  "), "Sure!");
        assert_eq!(
            first_sentence("It costs 3.50 dollars"),
            "It costs 3.50 dollars"
        );
        assert_eq!(first_sentence(""), "");
    }

    #[test]
    fn active_voice_prefers_the_profile_and_falls_back_to_the_server_default() {
        let mut profile: AgentProfile = serde_json::from_value(serde_json::json!({
            "base_prompt": "x", "new_caller_prompt": "x", "returning_caller_prompt": "x",
            "memory_prompt": "x", "model": "m", "max_tokens": 10
        }))
        .unwrap();
        assert_eq!(active_voice(&profile, "env-voice"), "env-voice");
        profile.voice_id = Some("  ".into());
        assert_eq!(active_voice(&profile, "env-voice"), "env-voice");
        profile.voice_id = Some(" profile-voice ".into());
        assert_eq!(active_voice(&profile, "env-voice"), "profile-voice");
    }

    #[test]
    fn strip_markdown_turns_a_slot_list_into_spoken_ranges() {
        let reply = "Here are some slots **this Friday**:\n\
                     - 9:30 AM - 10:00 AM\n\
                     • 11:45 AM – 12:15 PM\n\
                     1. 12:45 PM - 1:15 PM\n\
                     2) 9–10\n\n\
                     Which works?";
        assert_eq!(
            strip_markdown(reply),
            "Here are some slots this Friday:\n\
             9:30 AM to 10:00 AM\n\
             11:45 AM to 12:15 PM\n\
             12:45 PM to 1:15 PM\n\
             9 to 10\n\n\
             Which works?"
        );
    }

    #[test]
    fn strip_markdown_leaves_ordinary_dashes_and_numbers_alone() {
        assert_eq!(
            strip_markdown("Sure - one moment. Room - 3 people. It is 3. Then 4 - five."),
            "Sure - one moment. Room - 3 people. It is 3. Then 4 - five."
        );
        assert_eq!(strip_markdown("3. 50 dollars"), "50 dollars");
        assert_eq!(strip_markdown("3.50 dollars"), "3.50 dollars");
        assert_eq!(strip_markdown("## Hi `there`_!_"), "Hi there!");
        assert_eq!(strip_markdown("a - 1"), "a - 1");
    }
}

/// Turn-taking end to end: the real turn manager, turn tasks and barge-in code
/// on a real WebSocket, with a fake model, a fake ElevenLabs and a scripted
/// "Twilio" client. Firestore is a client pointed at a socket that never
/// answers, which an evaluation call never touches.
#[cfg(test)]
mod turn_taking_e2e {
    use super::*;
    use async_trait::async_trait;
    use axum::extract::ws::WebSocketUpgrade;
    use axum::routing::{get, post};
    use std::collections::VecDeque;
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    use crate::services::eval_mode::EvalSession;
    use crate::services::llm::{Completion, CompletionRequest, LlmError, LlmProvider};
    use crate::services::tokens::Signer;

    /// Replies in order, each after a delay; records every request's history.
    struct FakeLlm {
        replies: std::sync::Mutex<VecDeque<(u64, String)>>,
        seen: std::sync::Mutex<Vec<Vec<llm::Message>>>,
    }

    #[async_trait]
    impl LlmProvider for FakeLlm {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn default_model(&self) -> &str {
            "fake-model"
        }
        async fn complete(&self, req: CompletionRequest<'_>) -> Result<Completion, LlmError> {
            self.seen.lock().unwrap().push(req.messages.to_vec());
            let (delay, text) = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((0, "Okay.".into()));
            tokio::time::sleep(Duration::from_millis(delay)).await;
            if text == "!fail" {
                return Err("the provider is down".into());
            }
            Ok(Completion {
                text,
                ..Default::default()
            })
        }
    }

    /// Fake ElevenLabs: 50 ms of mu-law silence per character of text.
    async fn start_fake_tts() -> String {
        let app = axum::Router::new().route(
            "/v1/text-to-speech/:voice",
            post(|body: axum::Json<serde_json::Value>| async move {
                let n = body["text"].as_str().unwrap_or("").chars().count() * 400;
                vec![0xFFu8; n]
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}")
    }

    async fn offline_firestore() -> firestore::FirestoreDb {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = l.accept().await {
                held.push(s);
            }
        });
        let key = std::env::temp_dir().join("steve-turn-test-sa.json");
        std::fs::write(&key, TEST_SERVICE_ACCOUNT).unwrap();
        // SAFETY: set once, before any other thread of this test reads them.
        unsafe {
            std::env::set_var("FIRESTORE_EMULATOR_HOST", addr.to_string());
            std::env::set_var("GOOGLE_APPLICATION_CREDENTIALS", &key);
        }
        db::init("demo-turn-test").await.expect("offline firestore")
    }

    struct Harness {
        speech: mpsc::Sender<SpeechEvent>,
        client: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        llm: Arc<FakeLlm>,
        conversation: Arc<Mutex<Vec<llm::Message>>>,
        /// Lines for the turn manager to speak, as a demo call's clock sends.
        say: mpsc::Sender<SayRequest>,
    }

    async fn harness(fs: &firestore::FirestoreDb, replies: Vec<(u64, &str)>) -> Harness {
        harness_for(fs, replies, None).await
    }

    /// A demo call on which an onboarding call is offered. Its mail server
    /// does not exist; these scenarios never send a request.
    fn onboarding_demo_call() -> Arc<demo::DemoCall> {
        use crate::services::leads::LeadMailer;
        let mailer = LeadMailer::unencrypted("127.0.0.1", 1, "a@example.test", "b@example.test");
        let guard = demo::DemoGuard::new(
            demo::DemoLimits {
                origins: vec!["https://example.test".into()],
                ..Default::default()
            },
            Some(Arc::new(mailer)),
        );
        let now = Instant::now();
        let id = guard
            .admit("1.1.1.1", demo::role("dental").unwrap(), now)
            .unwrap();
        Arc::new(guard.begin(&id, now).unwrap())
    }

    /// With `demo`, the call is that demo call instead of a harness's.
    async fn harness_for(
        fs: &firestore::FirestoreDb,
        replies: Vec<(u64, &str)>,
        demo: Option<Arc<demo::DemoCall>>,
    ) -> Harness {
        // A scenario whose replies carry this tag confirms hang-ups.
        let confirm_end_call = replies.iter().any(|(_, t)| t.contains("[confirm]"));
        let llm = Arc::new(FakeLlm {
            replies: std::sync::Mutex::new(
                replies
                    .into_iter()
                    .map(|(d, t)| (d, t.to_string()))
                    .collect(),
            ),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let state = Arc::new(AppState {
            llm: llm.clone(),
            elevenlabs_api_key: "test".into(),
            elevenlabs_voice_id: "voice".into(),
            server_port: 0,
            firestore_db: fs.clone(),
            memory_depth: 5,
            deepgram_api_key: None,
            platform_admins: vec![],
            open_signup: false,
            default_org_id: None,
            signer: Signer::new(b"test-secret"),
            twilio_account_sid: "AC".into(),
            twilio_auth_token: "tok".into(),
            twilio_phone_number: "+15550000000".into(),
            server_host: "localhost".into(),
            google_oauth: None,
            dashboard_origin: "http://localhost".into(),
            stripe: None,
            demo: None,
        });
        let conversation: Arc<Mutex<Vec<llm::Message>>> = Arc::new(Mutex::new(Vec::new()));
        let (speech_tx, speech_rx) = mpsc::channel::<SpeechEvent>(64);
        let speech_rx = Arc::new(Mutex::new(Some(speech_rx)));
        let odb = OrgDb::new(fs, "org1").unwrap();

        let conv = conversation.clone();
        let (say, say_rx) = mpsc::channel::<SayRequest>(8);
        let say_rx = Arc::new(Mutex::new(Some(say_rx)));
        let say_tx = say.clone();
        let app = axum::Router::new().route(
            "/ws",
            get(move |ws: WebSocketUpgrade| {
                let (state, conv, speech_rx, odb) =
                    (state.clone(), conv.clone(), speech_rx.clone(), odb.clone());
                let (demo, say_tx, say_rx) = (demo.clone(), say_tx.clone(), say_rx.clone());
                async move {
                    ws.on_upgrade(move |socket| async move {
                        let (sink, mut stream) = socket.split();
                        let org = Arc::new(OnceLock::new());
                        let _ = org.set(odb);
                        let eval = Arc::new(OnceLock::new());
                        let _ = eval.set(Arc::new(match demo {
                            Some(call) => EvalBridge::for_demo(call),
                            None => EvalBridge::new(EvalSession {
                                system_prompt: "You are a receptionist.".into(),
                                current_date_time: "2026-06-10 09:30".into(),
                                tools: vec![],
                                greeting: None,
                                model: None,
                                voice_id: None,
                                confirm_end_call,
                                record: false,
                            }),
                        }));
                        let ctx = CallCtx {
                            state: state.clone(),
                            sink: Arc::new(Mutex::new(sink)),
                            stream_sid: Arc::new(Mutex::new(Some("MZtest".into()))),
                            call_sid: Arc::new(Mutex::new(Some("EVAtest".into()))),
                            caller_phone: Arc::new(Mutex::new(Some("+15550100000".into()))),
                            caller_name: Arc::new(Mutex::new(None)),
                            system_prompt: Arc::new(Mutex::new("prompt".into())),
                            conversation: conv,
                            name_lookup_inflight: Arc::new(Mutex::new(false)),
                            call_profile: Arc::new(Mutex::new(Arc::new(
                                state.template_profile(""),
                            ))),
                            org,
                            eval,
                            playback: Arc::new(Mutex::new(None)),
                            user_speaking: Arc::new(AtomicBool::new(false)),
                            consecutive_farewells: Arc::new(AtomicU32::new(0)),
                            say_tx: say_tx.clone(),
                            consecutive_failures: Arc::new(AtomicU32::new(0)),
                        };
                        // Inbound side, as in the Twilio task: mark echoes,
                        // and an evaluation client's answers and lines.
                        let playback = ctx.playback.clone();
                        let bridge = ctx.eval.get().cloned().unwrap();
                        tokio::spawn(async move {
                            while let Some(Ok(Message::Text(t))) = stream.next().await {
                                match serde_json::from_str(&t) {
                                    Ok(twilio_msg::TwilioInbound::Mark { mark }) => {
                                        if let Some(p) = playback.lock().await.as_mut()
                                            && p.mark == mark.name
                                        {
                                            p.done = true;
                                        }
                                    }
                                    Ok(twilio_msg::TwilioInbound::ToolResult { id, result }) => {
                                        bridge.resolve(&id, result).await
                                    }
                                    Ok(twilio_msg::TwilioInbound::Say {
                                        text,
                                        interrupt,
                                        end_call,
                                    }) => {
                                        let _ = say_tx.try_send(SayRequest {
                                            text,
                                            interrupt,
                                            end_call,
                                        });
                                    }
                                    _ => {}
                                }
                            }
                        });
                        let rx = speech_rx.lock().await.take().unwrap();
                        let say_rx = say_rx.lock().await.take().unwrap();
                        run_turn_manager(ctx, rx, say_rx).await;
                    })
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let (client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
            .await
            .unwrap();
        Harness {
            speech: speech_tx,
            client,
            llm,
            conversation,
            say,
        }
    }

    impl Harness {
        async fn say(&self, e: SpeechEvent) {
            self.speech.send(e).await.unwrap();
        }
        /// Events (other than media) received within `ms`, plus the media count.
        async fn collect(&mut self, ms: u64) -> (Vec<serde_json::Value>, usize) {
            let deadline = Instant::now() + Duration::from_millis(ms);
            let (mut events, mut media) = (Vec::new(), 0);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                match tokio::time::timeout(left, self.client.next()).await {
                    Ok(Some(Ok(WsMsg::Text(t)))) => {
                        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                        if v["event"] == "media" {
                            media += 1;
                        } else {
                            events.push(v);
                        }
                    }
                    Ok(Some(Ok(_))) => {}
                    _ => break,
                }
            }
            (events, media)
        }
        async fn echo_mark(&mut self, name: &str) {
            self.client
                .send(WsMsg::Text(
                    json!({"event":"mark","streamSid":"MZtest","mark":{"name":name}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        }
        /// Send an event as the evaluation client.
        async fn send_json(&mut self, v: serde_json::Value) {
            self.client
                .send(WsMsg::Text(v.to_string().into()))
                .await
                .unwrap();
        }
        fn llm_calls(&self) -> usize {
            self.llm.seen.lock().unwrap().len()
        }
    }

    fn kinds(events: &[serde_json::Value]) -> Vec<String> {
        events
            .iter()
            .map(|e| e["event"].as_str().unwrap_or("").to_string())
            .collect()
    }

    const LONG: &str = "We are open Monday to Friday from nine in the morning until six in the evening, and on Saturdays until noon.";

    #[tokio::test]
    async fn turn_taking_scenarios() {
        let tts = start_fake_tts().await;
        // SAFETY: single test function; nothing else reads this concurrently.
        unsafe { std::env::set_var("ELEVENLABS_BASE_URL", &tts) };
        let fs = offline_firestore().await;

        // 1. Barge-in: the caller talks over a long reply. Steve clears its
        //    audio, and the history keeps only what the caller heard.
        let mut h = harness(&fs, vec![(0, LONG), (0, "Yes, Sunday from ten to two.")]).await;
        h.say(SpeechEvent::TurnEnded("What are your hours?".into()))
            .await;
        let (ev, media) = h.collect(600).await;
        assert_eq!(
            kinds(&ev),
            ["transcript", "assistant_text", "clear", "mark"]
        );
        assert!(media > 0);
        h.say(SpeechEvent::TurnStarted("Actually wait".into()))
            .await;
        let (ev, _) = h.collect(300).await;
        assert_eq!(kinds(&ev), ["clear", "assistant_interrupted"], "barge-in");
        let heard = ev[1]["heardText"].as_str().unwrap().to_string();
        assert!(
            !heard.is_empty() && heard.len() < LONG.len(),
            "heard: {heard}"
        );
        h.say(SpeechEvent::TurnEnded(
            "Actually wait, are you open on Sunday?".into(),
        ))
        .await;
        let (ev, _) = h.collect(600).await;
        assert!(kinds(&ev).contains(&"assistant_text".to_string()));
        let second = h.llm.seen.lock().unwrap()[1].clone();
        let llm::Message::Assistant(cut) = &second[1] else {
            panic!("history: {second:?}")
        };
        assert_eq!(cut, &format!("{heard}... [interrupted by the caller]"));
        assert!(
            matches!(&second[2], llm::Message::User(t) if t == "Actually wait, are you open on Sunday?")
        );

        // 2. A backchannel over Steve's speech: no interruption, no answer.
        let mut h = harness(&fs, vec![(0, LONG)]).await;
        h.say(SpeechEvent::TurnEnded("What are your hours?".into()))
            .await;
        h.collect(500).await;
        h.say(SpeechEvent::TurnStarted("uh-huh".into())).await;
        h.say(SpeechEvent::Partial("uh-huh".into())).await;
        h.say(SpeechEvent::TurnEnded("Uh-huh.".into())).await;
        let (ev, _) = h.collect(500).await;
        assert!(kinds(&ev).is_empty(), "backchannel caused {:?}", kinds(&ev));
        assert_eq!(h.llm_calls(), 1);

        // 3. The caller keeps talking while Steve is still thinking: the
        //    unspoken reply is dropped and both parts are answered once.
        let mut h = harness(
            &fs,
            vec![(500, "Sure, what day?"), (0, "Tuesday morning works.")],
        )
        .await;
        h.say(SpeechEvent::TurnEnded(
            "I'd like to book an appointment".into(),
        ))
        .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        h.say(SpeechEvent::TurnStarted("for".into())).await;
        h.say(SpeechEvent::TurnEnded("for Tuesday morning".into()))
            .await;
        let (ev, _) = h.collect(1500).await;
        let spoken: Vec<_> = ev
            .iter()
            .filter(|e| e["event"] == "assistant_text")
            .map(|e| e["text"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(spoken, ["Tuesday morning works."]);
        let last = h.llm.seen.lock().unwrap().last().unwrap().clone();
        assert!(
            matches!(last.as_slice(), [llm::Message::User(t)] if t == "I'd like to book an appointment for Tuesday morning"),
            "{last:?}"
        );

        // 4. A reply ready while the caller is mid-sentence waits for them.
        let mut h = harness(&fs, vec![(100, "First thoughts."), (0, "Got it, Friday.")]).await;
        h.say(SpeechEvent::TurnEnded(
            "Hi, I need to move my appointment".into(),
        ))
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        h.say(SpeechEvent::TurnStarted("to".into())).await;
        let (ev, media) = h.collect(700).await;
        assert!(
            !kinds(&ev).contains(&"assistant_text".to_string()) && media == 0,
            "talked over the caller: {:?}",
            kinds(&ev)
        );
        h.say(SpeechEvent::TurnEnded("to Friday".into())).await;
        let (ev, _) = h.collect(700).await;
        let spoken: Vec<_> = ev
            .iter()
            .filter(|e| e["event"] == "assistant_text")
            .map(|e| e["text"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(spoken, ["Got it, Friday."]);

        // 5. Once the mark comes back the reply has played: speaking is not a barge-in.
        let mut h = harness(&fs, vec![(0, "Hello!"), (0, "Hi again.")]).await;
        h.say(SpeechEvent::TurnEnded("Hello?".into())).await;
        let (ev, _) = h.collect(300).await;
        let mark = ev.iter().find(|e| e["event"] == "mark").unwrap()["mark"]["name"]
            .as_str()
            .unwrap()
            .to_string();
        h.echo_mark(&mark).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        h.say(SpeechEvent::TurnStarted("Are you".into())).await;
        h.say(SpeechEvent::TurnEnded("Are you there?".into())).await;
        let (ev, _) = h.collect(500).await;
        assert!(!kinds(&ev).contains(&"assistant_interrupted".to_string()));
        let conv = h.conversation.lock().await.clone();
        assert!(
            matches!(&conv[1], llm::Message::Assistant(t) if t == "Hello!"),
            "{conv:?}"
        );

        // 6. A model failure is not silence: the caller is asked to repeat and
        //    the next answer covers both things they said. A second failure
        //    in a row ends the call with an explanation.
        let spoken = |ev: &[serde_json::Value]| -> Vec<String> {
            ev.iter()
                .filter(|e| e["event"] == "assistant_text")
                .map(|e| e["text"].as_str().unwrap().to_string())
                .collect()
        };
        let mut h = harness(
            &fs,
            vec![
                (0, "!fail"),
                (0, "Sure, Friday."),
                (0, "!fail"),
                (0, "!fail"),
            ],
        )
        .await;
        h.say(SpeechEvent::TurnEnded("Can I come on Friday?".into()))
            .await;
        let (ev, media) = h.collect(400).await;
        assert_eq!(spoken(&ev), [FAILURE_RETRY]);
        assert!(media > 0, "the apology is spoken");
        h.say(SpeechEvent::TurnEnded("I asked about Friday.".into()))
            .await;
        let (ev, _) = h.collect(1200).await;
        assert_eq!(spoken(&ev), ["Sure, Friday."]);
        let second = h.llm.seen.lock().unwrap()[1].clone();
        assert!(
            matches!(second.last(), Some(llm::Message::User(t))
                if t.contains("Can I come on Friday?") && t.contains("I asked about Friday.")),
            "{second:?}"
        );
        h.say(SpeechEvent::TurnEnded("And on Monday?".into())).await;
        let (ev, _) = h.collect(400).await;
        assert_eq!(spoken(&ev), [FAILURE_RETRY], "the count starts again");
        h.say(SpeechEvent::TurnEnded("Hello?".into())).await;
        let (ev, _) = h.collect(400).await;
        assert_eq!(spoken(&ev), [FAILURE_GOODBYE]);

        // 7. A demo call runs out of time before the onboarding offer was
        //    made. The offer takes the floor: a reply that is playing is cut
        //    short, and the model answers the caller with the offer in its
        //    history.
        let mut h = harness(&fs, vec![(0, LONG), (0, "Great, what is your name?")]).await;
        h.say(SpeechEvent::TurnEnded("What are your hours?".into()))
            .await;
        h.collect(500).await;
        h.say
            .send(SayRequest::interrupting(demo::ONBOARDING_HANDOFF))
            .await
            .unwrap();
        let (ev, media) = h.collect(600).await;
        assert_eq!(
            kinds(&ev),
            [
                "clear",
                "assistant_interrupted",
                "assistant_text",
                "clear",
                "mark"
            ],
        );
        assert_eq!(spoken(&ev), [demo::ONBOARDING_HANDOFF]);
        assert!(media > 0, "the offer is spoken");
        h.say(SpeechEvent::TurnStarted("Yes".into())).await;
        h.say(SpeechEvent::TurnEnded("Yes, please.".into())).await;
        let (ev, _) = h.collect(600).await;
        assert_eq!(spoken(&ev), ["Great, what is your name?"]);
        let last = h.llm.seen.lock().unwrap().last().unwrap().clone();
        assert!(
            matches!(&last[last.len() - 2..], [llm::Message::Assistant(offer), llm::Message::User(yes)]
                if offer.starts_with("That's the end of the demo") && yes == "Yes, please."),
            "{last:?}"
        );

        //    A reply still being prepared at that moment is dropped for it.
        let mut h = harness(&fs, vec![(400, "We open at nine.")]).await;
        h.say(SpeechEvent::TurnEnded("When do you open?".into()))
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        h.say
            .send(SayRequest::interrupting(demo::ONBOARDING_HANDOFF))
            .await
            .unwrap();
        let (ev, _) = h.collect(1200).await;
        assert_eq!(spoken(&ev), [demo::ONBOARDING_HANDOFF]);

        // 8. A demo call whose model says goodbye without having made the
        //    offer does not end: the offer follows the goodbye, and only the
        //    goodbye after it hangs up.
        let call = onboarding_demo_call();
        let mut h = harness_for(
            &fs,
            vec![
                (0, "You're all set. Goodbye! (end_call)"),
                (0, "No problem. Goodbye! (end_call)"),
            ],
            Some(call.clone()),
        )
        .await;
        h.say(SpeechEvent::TurnEnded("That's all, thanks.".into()))
            .await;
        let (ev, _) = h.collect(3200).await;
        assert_eq!(
            spoken(&ev),
            ["You're all set. Goodbye!", demo::ONBOARDING_HANDOFF]
        );
        assert!(call.onboarding_offered());
        h.say(SpeechEvent::TurnStarted("No".into())).await;
        h.say(SpeechEvent::TurnEnded("No, thank you.".into())).await;
        let (ev, _) = h.collect(600).await;
        assert_eq!(spoken(&ev), ["No problem. Goodbye!"]);
        // This time the stream is closed once the goodbye has played.
        h.collect(2500).await;
        assert!(
            !matches!(h.client.next().await, Some(Ok(WsMsg::Text(_)))),
            "the call ended"
        );

        //    A model that makes the offer itself is left to it.
        let call = onboarding_demo_call();
        let mut h = harness_for(
            &fs,
            vec![(0, "That was the demo. Would you like an onboarding call?")],
            Some(call.clone()),
        )
        .await;
        h.say(SpeechEvent::TurnEnded("That's all, thanks.".into()))
            .await;
        let (ev, _) = h.collect(500).await;
        assert_eq!(spoken(&ev).len(), 1);
        assert!(call.onboarding_offered());
        assert!(
            matches!(
                call.at_time_limit(Instant::now()),
                demo::AtTimeLimit::Extend(_)
            ),
            "no second offer at the time limit"
        );

        // 9. An evaluation client that asked to confirm hang-ups keeps the
        //    call going, and has Steve say a line of its own once the goodbye
        //    has played. The line is a reply like any other: it is in the
        //    history the model sees next.
        let mut h = harness(
            &fs,
            vec![
                (0, "All done. Goodbye! (end_call) [confirm]"),
                (0, "Sure, go ahead."),
                (0, "Thanks. Goodbye! (end_call)"),
            ],
        )
        .await;
        h.say(SpeechEvent::TurnEnded("That's all, thanks.".into()))
            .await;
        let (ev, _) = h.collect(300).await;
        let ask = ev
            .iter()
            .find(|e| e["event"] == "tool_call")
            .expect("asked before hanging up");
        assert_eq!(ask["toolCall"]["name"], "end_call");
        assert!(
            ask["toolCall"]["arguments"]["reply"]
                .as_str()
                .unwrap()
                .contains("All done.")
        );
        let id = ask["toolCall"]["id"].clone();
        h.send_json(json!({ "event": "tool_result", "id": id, "result": { "allow": false } }))
            .await;
        h.send_json(
            json!({ "event": "say", "text": "One more thing before you go.", "interrupt": false }),
        )
        .await;
        let (ev, _) = h.collect(3500).await;
        let lines = spoken(&ev);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("All done. Goodbye!"), "{lines:?}");
        assert_eq!(lines[1], "One more thing before you go.");
        // The goodbye was not cut short by the line that followed it.
        assert!(!kinds(&ev).contains(&"assistant_interrupted".to_string()));
        h.say(SpeechEvent::TurnStarted("Okay".into())).await;
        h.say(SpeechEvent::TurnEnded("Okay, what is it?".into()))
            .await;
        let (ev, _) = h.collect(600).await;
        assert_eq!(spoken(&ev), ["Sure, go ahead."]);
        let last = h.llm.seen.lock().unwrap().last().unwrap().clone();
        assert!(
            last.iter().any(
                |m| matches!(m, llm::Message::Assistant(t) if t == "One more thing before you go.")
            ),
            "{last:?}"
        );

        //    A line sent with endCall ends the call once it has played, and
        //    a client that allows the hang-up gets it.
        h.send_json(json!({ "event": "say", "text": "Time is up. Goodbye!", "endCall": true }))
            .await;
        let (ev, _) = h.collect(400).await;
        assert_eq!(spoken(&ev), ["Time is up. Goodbye!"]);
        h.collect(2500).await;
        assert!(
            !matches!(h.client.next().await, Some(Ok(WsMsg::Text(_)))),
            "the call ended"
        );
    }

    /// Throwaway credentials for the offline Firestore client; never used to
    /// sign anything that leaves the test.
    const TEST_SERVICE_ACCOUNT: &str = r#"{"type":"service_account","project_id":"demo-turn-test","private_key_id":"test","private_key":"-----BEGIN PRIVATE KEY-----\nnot-a-real-key\n-----END PRIVATE KEY-----\n","client_email":"test@demo-turn-test.iam.gserviceaccount.com","client_id":"1","token_uri":"http://127.0.0.1:1/token"}"#;
}

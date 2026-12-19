use std::sync::{Arc, OnceLock};

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::Mutex;

use crate::services::db::{AgentProfile, OrgDb};
use crate::services::eval_mode::{self, EvalBridge, WsSink};
use crate::services::tokens::Claims;
use crate::services::{
    assistant, billing, calendar_tools, call_control, db, elevenlabs, llm, speech,
};
use crate::state::AppState;
use crate::twilio::{audio, dtmf, messages as twilio_msg};

pub async fn media_stream(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    ws.on_upgrade(|socket| handle_connection(socket, state))
}

async fn handle_connection(socket: WebSocket, state: Arc<AppState>) {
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

    // Create audio channel upfront
    let (audio_tx, audio_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(100);
    let (transcript_tx, mut transcript_rx) = tokio::sync::mpsc::channel::<String>(32);

    // Spawn Speech session setup in background
    let state_for_speech = state.clone();
    tokio::spawn(async move {
        if let Err(e) = speech::start_session(&state_for_speech, audio_rx, transcript_tx).await {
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
        let state = state.clone();
        async move {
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
                        let (odb, token_profile_id) = match authorize_stream(&state, &start).await {
                            Ok(auth) => auth,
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
                        let eval_session = match eval_mode::from_params(&start.custom_parameters) {
                            Ok(session) => session,
                            Err(reason) => {
                                tracing::warn!(
                                    "Rejected evaluation stream for call {}: {reason}",
                                    start.call_sid
                                );
                                let _ = twilio_sink.lock().await.send(Message::Close(None)).await;
                                break;
                            }
                        };
                        if let Some(session) = eval_session {
                            let profile_id = token_profile_id
                                .as_deref()
                                .unwrap_or(db::DEFAULT_PROFILE_ID);
                            let mut profile = load_call_profile(&state, &odb, profile_id).await;
                            if let Some(model) = session.model.clone().filter(|m| !m.is_empty()) {
                                let mut p = (*profile).clone();
                                p.model = model;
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
                                "Evaluation call {}: {} scenario tools, model {}",
                                start.call_sid,
                                session.tools.len(),
                                profile.model
                            );
                            let fixed_greeting =
                                session.greeting.clone().filter(|g| !g.trim().is_empty());
                            let bridge = Arc::new(EvalBridge::new(session));
                            let _ = eval.set(bridge);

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
                        if audio_tx.send(raw).await.is_err() {
                            tracing::error!("Speech audio channel closed");
                            break;
                        }
                    }
                    twilio_msg::TwilioInbound::Stop { .. } => {
                        tracing::info!("Twilio stream stopped");
                        break;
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

    // Task B: Speech transcripts → LLM → ElevenLabs → Twilio
    let speech_task = {
        let twilio_sink = twilio_sink.clone();
        let stream_sid = stream_sid.clone();
        let call_sid = call_sid.clone();
        let caller_phone = caller_phone.clone();
        let caller_name = caller_name.clone();
        let system_prompt = system_prompt.clone();
        let conversation = conversation.clone();
        let name_lookup_inflight = name_lookup_inflight.clone();
        let call_profile = call_profile.clone();
        let org = org.clone();
        let eval = eval.clone();
        let state = state.clone();
        async move {
            let mut turn_index: u32 = 0;
            let mut consecutive_farewells: u32 = 0;
            while let Some(transcript) = transcript_rx.recv().await {
                // Speech can only be acted on once the stream is authorized.
                let Some(odb) = org.get().cloned() else {
                    continue;
                };
                let turn_started = std::time::Instant::now();
                turn_index += 1;
                let current_prompt = system_prompt.lock().await.clone();
                let csid = call_sid.lock().await.clone().unwrap_or_default();
                let profile = call_profile.lock().await.clone();
                let eval_bridge = eval.get().cloned();
                let eval_sid = stream_sid.lock().await.clone().unwrap_or_default();

                if eval_bridge.is_some() {
                    EvalBridge::emit(
                        &twilio_sink,
                        &eval_sid,
                        "transcript",
                        json!({ "text": transcript }),
                    )
                    .await;
                }

                // Add user message to conversation
                {
                    let mut conv = conversation.lock().await;
                    conv.push(llm::Message::user_text(transcript.clone()));
                }

                // Save user message (fire-and-forget)
                if eval_bridge.is_none() {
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
                let unknown_caller = eval_bridge.is_none() && caller_name.lock().await.is_none();
                if unknown_caller {
                    let mut inflight = name_lookup_inflight.lock().await;
                    if !*inflight {
                        *inflight = true;
                        drop(inflight);
                        let llm = state.llm.clone();
                        let t = transcript.clone();
                        let cn = caller_name.clone();
                        let cp = caller_phone.clone();
                        let sp = system_prompt.clone();
                        let db = odb.clone();
                        let md = state.memory_depth;
                        let profile = profile.clone();
                        let inflight_flag = name_lookup_inflight.clone();
                        tokio::spawn(async move {
                            match assistant::extract_name(llm.as_ref(), &t, &profile.agent_name)
                                .await
                            {
                                Ok(Some(name)) => {
                                    tracing::info!("Extracted caller name: {name}");
                                    *cn.lock().await = Some(name.clone());

                                    let phone = cp.lock().await.clone().unwrap_or_default();
                                    if !phone.is_empty() {
                                        if let Err(e) = db::upsert_caller(&db, &phone, &name).await
                                        {
                                            tracing::error!("Failed to save caller: {e}");
                                        }

                                        let memories = db::get_memories(&db, &phone, md)
                                            .await
                                            .unwrap_or_default();
                                        let new_prompt = assistant::build_system_prompt(
                                            &profile,
                                            &phone,
                                            Some(&name),
                                            &memories,
                                        );
                                        *sp.lock().await = new_prompt;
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
                let mut tools = match &eval_bridge {
                    Some(bridge) => bridge.session.llm_tools(),
                    None => calendar_tools::available_tools(&state, &odb).await,
                };
                tools.push(call_control::end_call_tool());
                let phone_for_tools = caller_phone.lock().await.clone().unwrap_or_default();
                let eval_ctx = eval_bridge.as_deref().map(|bridge| EvalCtx {
                    bridge,
                    sink: &twilio_sink,
                    stream_sid: &eval_sid,
                });

                let turn = match run_tool_loop(
                    &state,
                    &odb,
                    &profile,
                    &current_prompt,
                    &conversation,
                    &tools,
                    &csid,
                    &phone_for_tools,
                    eval_ctx,
                )
                .await
                {
                    Ok(t) => t,
                    Err(e) => {
                        tracing::error!("LLM tool loop error: {e}");
                        continue;
                    }
                };
                let llm_ms = turn_started.elapsed().as_millis();
                let ai_response = turn.text;

                if ai_response.is_empty() {
                    tracing::warn!("LLM returned empty final response");
                    continue;
                }

                tracing::info!("Assistant: {ai_response}");

                // Extract DTMF commands from response
                // Hang-up decision: the tool, or (fallbacks for models that end the
                // call in words) a verbal hang-up marker, or two farewells in a row.
                let verbal_hangup = call_control::text_signals_hangup(&ai_response);
                if call_control::is_farewell(&ai_response) || verbal_hangup {
                    consecutive_farewells += 1;
                } else {
                    consecutive_farewells = 0;
                }
                let hang_up = turn.hang_up || verbal_hangup || consecutive_farewells >= 2;
                if hang_up && !turn.hang_up {
                    tracing::info!(
                        "Hang-up fallback for {csid}: verbal_marker={verbal_hangup} consecutive_farewells={consecutive_farewells}"
                    );
                }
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

                if eval_bridge.is_some() {
                    EvalBridge::emit(
                        &twilio_sink,
                        &eval_sid,
                        "assistant_text",
                        json!({
                            "text": spoken_text,
                            "model": profile.model,
                            "usage": {
                                "inputTokens": turn.input_tokens,
                                "outputTokens": turn.output_tokens,
                                "toolRounds": turn.tool_rounds,
                                "llmMs": llm_ms as u64,
                            },
                        }),
                    )
                    .await;
                }

                // Save assistant message (fire-and-forget)
                if eval_bridge.is_none() {
                    let db = odb.clone();
                    let csid = csid.clone();
                    let r = ai_response.clone();
                    tokio::spawn(async move {
                        if let Err(e) = db::save_message(&db, &csid, "assistant", &r).await {
                            tracing::error!("Failed to save assistant message: {e}");
                        }
                    });
                }

                let sid = stream_sid.lock().await.clone();
                let Some(sid) = sid else {
                    tracing::warn!("No stream_sid available, cannot send audio");
                    continue;
                };

                let mut sink = twilio_sink.lock().await;

                // Clear any buffered audio first
                let clear = twilio_msg::ClearMessage::new(sid.clone());
                let clear_json = serde_json::to_string(&clear).unwrap();
                if let Err(e) = sink.send(Message::Text(clear_json.into())).await {
                    tracing::error!("Failed to send clear: {e}");
                    break;
                }

                // Send spoken text as TTS if there's any
                let mut tts_ms: u128 = 0;
                let mut send_ms: u128 = 0;
                let mut audio_bytes: usize = 0;
                if !spoken_text.is_empty() {
                    let active_voice = active_voice(&profile, &state.elevenlabs_voice_id);
                    let tts_started = std::time::Instant::now();
                    match elevenlabs::text_to_speech(
                        &state.elevenlabs_api_key,
                        &active_voice,
                        &spoken_text,
                    )
                    .await
                    {
                        Ok(tts_audio) => {
                            tts_ms = tts_started.elapsed().as_millis();
                            audio_bytes = tts_audio.len();
                            let send_started = std::time::Instant::now();
                            for chunk in audio::chunk_audio(&tts_audio) {
                                let payload = audio::encode_payload(chunk);
                                let media = twilio_msg::OutboundMedia::new(sid.clone(), payload);
                                let json = serde_json::to_string(&media).unwrap();
                                if let Err(e) = sink.send(Message::Text(json.into())).await {
                                    tracing::error!("Failed to send audio chunk: {e}");
                                    break;
                                }
                            }
                            send_ms = send_started.elapsed().as_millis();
                        }
                        Err(e) => {
                            tracing::error!("ElevenLabs TTS error: {e}");
                        }
                    }
                }

                tracing::info!(
                    target: "steve_assist::metrics",
                    "turn call_sid={csid} turn={turn_index} llm_ms={llm_ms} tts_ms={tts_ms} send_ms={send_ms} total_ms={} audio_ms={} in_tokens={} out_tokens={} tool_rounds={}",
                    turn_started.elapsed().as_millis(),
                    audio_bytes / 8,
                    turn.input_tokens,
                    turn.output_tokens,
                    turn.tool_rounds
                );

                // Send DTMF tones
                for keys in &dtmf_commands {
                    tracing::info!("Sending DTMF: {keys}");
                    let tone_audio = dtmf::generate_dtmf_sequence(keys);
                    for chunk in audio::chunk_audio(&tone_audio) {
                        let payload = audio::encode_payload(chunk);
                        let media = twilio_msg::OutboundMedia::new(sid.clone(), payload);
                        let json = serde_json::to_string(&media).unwrap();
                        if let Err(e) = sink.send(Message::Text(json.into())).await {
                            tracing::error!("Failed to send DTMF chunk: {e}");
                            break;
                        }
                    }
                }

                // The model ended the call: let the farewell play out, then close
                // the stream. Closing ends a <Connect><Stream> call on Twilio and
                // makes the Bluetooth bridge hang up; for Twilio also ask the REST
                // API, so the call cannot linger if the stream close is missed.
                if hang_up {
                    let delay = call_control::playout_delay(audio_bytes);
                    tracing::info!(
                        "Ending call {csid} after farewell ({} ms playout)",
                        delay.as_millis()
                    );
                    tokio::time::sleep(delay).await;
                    if let Err(e) = sink.send(Message::Close(None)).await {
                        tracing::warn!("Failed to close stream: {e}");
                    }
                    if call_control::is_twilio_call(&csid) {
                        let (sid_acct, tok) = (
                            state.twilio_account_sid.clone(),
                            state.twilio_auth_token.clone(),
                        );
                        let csid = csid.clone();
                        tokio::spawn(async move {
                            if let Err(e) =
                                call_control::twilio_hangup(&sid_acct, &tok, &csid).await
                            {
                                tracing::warn!("Twilio hangup for {csid} failed: {e}");
                            }
                        });
                    }
                    break;
                }
            }
        }
    };

    let max_call = call_control::max_call_duration();
    tokio::select! {
        _ = twilio_task => tracing::info!("Twilio task ended"),
        _ = speech_task => tracing::info!("Speech task ended"),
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
    if eval.get().is_some() {
        tracing::info!("Evaluation call ended");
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

/// Work out which organization a media stream belongs to, from a token this
/// server signed. Twilio streams carry the `streamToken` their webhook put in
/// the TwiML, bound to the call sid and short-lived. Other clients (the
/// Bluetooth bridge, the e2e harness) carry an organization API token, which
/// must still be on record and not revoked. Returns the organization and the
/// profile the phone number is routed to, if any.
async fn authorize_stream(
    state: &AppState,
    start: &twilio_msg::StartMeta,
) -> Result<(OrgDb, Option<String>), String> {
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
                Ok((odb, profile_id))
            }
            _ => Err("invalid stream token".into()),
        };
    }

    if let Some(token) = params.get("token") {
        let Some(Claims::Api { org_id, token_id }) = state.signer.verify(token) else {
            return Err("invalid API token".into());
        };
        let odb = state.org_db(&org_id).map_err(|e| e.to_string())?;
        return match db::get_api_token(&odb, &token_id).await {
            Ok(Some(record)) if !record.revoked => Ok((odb, None)),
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

/// Run one assistant turn with tool-use support. Appends the final assistant
/// text to the shared conversation and returns it. Handles up to 4 tool-execution rounds.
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
) -> Result<TurnOutput, Box<dyn std::error::Error + Send + Sync>> {
    const MAX_ROUNDS: usize = 4;
    let mut input_tokens = 0u32;
    let mut output_tokens = 0u32;
    let mut hang_up = false;

    for round in 0..MAX_ROUNDS {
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
            // Terminal text response
            conversation
                .lock()
                .await
                .push(llm::Message::assistant_text(completion.text.clone()));
            return Ok(TurnOutput {
                text: completion.text,
                hang_up,
                input_tokens,
                output_tokens,
                tool_rounds: round as u32,
            });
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
    conversation
        .lock()
        .await
        .push(llm::Message::assistant_text(completion.text.clone()));
    Ok(TurnOutput {
        text: completion.text,
        hang_up,
        input_tokens,
        output_tokens,
        tool_rounds: MAX_ROUNDS as u32,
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

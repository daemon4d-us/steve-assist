# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Rust AI voice bot ("Steve") that answers inbound phone calls via Twilio, transcribes speech with Google Cloud Speech-to-Text, generates responses with Claude, and speaks back via ElevenLabs TTS. Persists call sessions and cross-call memory in Firestore.

## Build & Run Commands

```bash
cargo build          # Build the project
cargo run            # Run the server (requires .env with API keys)
cargo test           # Run Steve's tests (--workspace adds the landing service's)
cargo test <name>    # Run a single test by name
cargo clippy         # Lint
cargo fmt            # Format code
cargo fmt -- --check # Check formatting without modifying
```

Requires a `.env` file with: `TWILIO_ACCOUNT_SID`, `TWILIO_AUTH_TOKEN`, `TWILIO_PHONE_NUMBER`, `GOOGLE_APPLICATION_CREDENTIALS` (path to service account JSON), `GCP_PROJECT_ID`, `LLM_PROVIDER` (`claude` or `nemotron`) with the matching `ANTHROPIC_API_KEY` or `NEBIUS_API_KEY`, `ELEVENLABS_API_KEY`, `ELEVENLABS_VOICE_ID`, `SERVER_PORT` (default 8080), `MEMORY_DEPTH` (default 5). Multi-tenancy settings: `ALLOWED_EMAILS` (platform admins, who may create organizations), `OPEN_SIGNUP` (anyone may create one), `DEFAULT_ORG_ID` (answers numbers that have no `phone_numbers` entry), `APP_SECRET` (token signing key; derived from `TWILIO_AUTH_TOKEN` when unset). Demo onboarding email, optional: `SMTP_HOST`, `SMTP_PORT`, `SMTP_USERNAME`, `SMTP_PASSWORD`, `LEADS_EMAIL_FROM`, `LEADS_EMAIL_TO`. Billing settings, all optional: `STRIPE_API_KEY` (restricted key; unset means billing is off and nothing is limited), `STRIPE_PRICE_ID`, `STRIPE_WEBHOOK_SECRET`.

Production runs in a Nebius Kubernetes cluster that is defined in a separate repository; read `docs/deployment.md` before any deployment work. Deploy from that repository with `infra/k8s/steve.sh build` and then `infra/k8s/steve.sh deploy` (`status` health-checks both hosts). `deploy/nebius/redeploy.sh` targets the old VM, which is stopped; do not use it.

For local dev, use `ngrok http 8080` and set the Twilio webhook to `https://<ngrok-id>.ngrok.io/incoming-call`.

## Architecture

```
Caller → Twilio (PSTN) → Axum Server (Rust/Tokio)
                              ├── POST /incoming-call → routes the dialed number to an organization,
                              │                         TwiML <Connect><Stream> + caller phone + signed stream token
                              ├── POST /demo/session → landing-page demo: limits by address, signed demo token
                              ├── POST /demo/onboarding → landing-page request form: emails the team
                              └── WS /media-stream → verifies the token, then bidirectional audio
                                    ├── Deepgram Flux STT (turn events, μ-law 8kHz); Nova or GCP STT as fallbacks
                                    ├── Firestore (caller lookup, session/message persistence, memories)
                                    ├── LLM provider (Claude API or Nemotron via Nebius Token Factory)
                                    └── ElevenLabs TTS (text → μ-law 8kHz audio)
```

Each inbound call gets its own Tokio task with isolated conversation state.

## Multi-tenancy

The service is multi-tenant: every caller, session, memory, profile, assignment and calendar belongs to one organization. `docs/plans/multitenancy.md` is the plan; phases 1 (trust), 2 (tenancy core), 3 (billing) and 7 (migration tool) are implemented, as is call-minute metering from phase 4; self-serve number provisioning is not.

- **Tenant data is only reachable through `db::OrgDb`**, a Firestore handle scoped to `orgs/{org_id}`. Every tenant function in `services/db.rs` takes one; only the platform collections (`users`, `orgs`, `invites`, `phone_numbers`) take the bare `FirestoreDb`. Never add a tenant query that takes `FirestoreDb`.
- **Dashboard API** lives under `/api/orgs/:org_id/...`. Handlers take the `OrgContext` extractor (`handlers/auth.rs`), which checks that the signed-in Google user is a member and yields the `OrgDb`. Owner-only actions call `ctx.require_owner()`. `/api/me`, `POST /api/orgs` and `/api/invites/:token[/accept]` are the only endpoints outside an organization (`handlers/orgs.rs`).
- **Users** are keyed by Google `sub`. People join an organization by creating it or by accepting an invite link bound to their email address.
- **Twilio webhooks** (`/incoming-call`, `/outbound-call`, `/outbound-call-status`) require a valid `X-Twilio-Signature` (`twilio/signature.rs`).
- **`/media-stream` trusts nothing in `customParameters` for identity.** The organization comes from a token the server signed (`services/tokens.rs`): the `streamToken` a Twilio webhook put in the TwiML (bound to the call sid, 120 s), or for the Bluetooth bridge and `steve-e2e` an organization API token in `token` (`BRIDGE_TOKEN`), revocable via `orgs/{org}/api_tokens`. A stream without one is closed before any audio is transcribed.
- **Inbound routing**: `phone_numbers/{e164}` maps the dialed `To` number to an organization and optionally a profile; unmapped numbers go to `DEFAULT_ORG_ID` or are told the number is not in service. Outbound assignments dial from the organization's first number, falling back to `TWILIO_PHONE_NUMBER`.
- **Google Calendar OAuth** `state` is a signed `{org, label}` token; `/auth/google/start` needs `org=<org-id>` next to `label` and `secret`.

## Billing

Stripe subscriptions, one per organization: 100 USD/month after a 7-day trial with the card collected up front. Off unless `STRIPE_API_KEY` is set.

- `services/stripe.rs` is a small `reqwest` client (customers, Checkout and Customer Portal sessions, subscription lookup, webhook signature check) pinned to one API version. `payment_method_types` is never sent.
- `services/billing.rs` holds the entitlement table (`entitlement()`): what an organization may do for each subscription status. It is read in three places: `/incoming-call` (no subscription → "not in service"), the scheduler (no outbound calls), and the `OrgContext` extractor (dashboard is read-only, 402 on writes, except the two billing hand-offs). Organizations with `billing.exempt` are never limited.
- **Stripe is the authority.** `orgs/{id}.billing` is a copy. Every webhook event, and the dashboard on return from Checkout, only triggers `billing::sync_org`, which re-reads the customer's subscription from Stripe; nothing is taken from the event payload except the customer or charge id. Never write `billing.status` from anywhere else.
- `POST /stripe/webhook` verifies `Stripe-Signature` over the raw body, deduplicates through `stripe_events/{event_id}`, and maps the event to an organization through `stripe_customers/{customer_id}`, not through metadata. It answers 200 only after the event was acted on.
- Dashboard endpoints (`handlers/billing.rs`): `GET /billing`, owner-only `POST /billing/checkout` and `POST /billing/portal`, each returning a Stripe URL to redirect to, and `GET /billing/usage`, the call time of every metering period (newest first, the current one always present). The dashboard's Billing & Usage tab (`BillingUsage.tsx`) shows the plan, this period's minutes against the cap and the period history; it is shown to every organization, including exempt ones and deployments without Stripe, where it is usage only. The banner and the tab share `useBilling` and `billingSummary` (`frontend/src/billing.ts`).
- **Call minutes are metered** against the entitlement's cap (60 in trial, 500 per paid period). When a media stream ends, `billing::record_call` adds its length to `orgs/{org}/usage/{period}` with Firestore increments; every stream counts (inbound, outbound, bridge). The period (`billing::usage_period`) is named by the subscription's `current_period_end`, so usage starts from zero when Stripe moves to the next period; organizations without a subscription are recorded per calendar month. `billing::Allowance` (entitlement plus usage) is what `/incoming-call` and the scheduler check: at the cap, callers hear "cannot take calls right now" and assignments wait. A call in progress is never cut off, so a period can overrun by one call (at most `MAX_CALL_SECONDS`). The dashboard banner shows minutes used, warns from 80% and explains the block at 100%.

## Conversation Loop (media_stream handler)

1. On `Start` event: verify the stream or API token to learn the organization, extract caller phone from TwiML custom parameters, look up caller in Firestore, load memories, build dynamic system prompt
2. Receive Twilio `media` events → decode base64 μ-law → forward to the recognizer (`speech::start_session`), which reports `SpeechEvent`s: `TurnStarted`, `Partial`, `TurnEnded`
3. The turn manager (`run_turn_manager`) applies the turn-taking rules (below) and, for each finished caller turn, spawns one turn task (`run_turn`): LLM tool loop → ElevenLabs TTS → `clear`, the μ-law chunks and a `mark` to Twilio
4. For unknown callers: extract name from first transcript via the LLM, save to Firestore
5. Each message pair saved to Firestore (fire-and-forget)
6. On call end: generate summary + extract memories via the LLM, save to Firestore

## Turn-Taking

Rules in `services/turn_taking.rs` (`decide`, a pure function with unit tests); the async side is `run_turn_manager`, `run_turn` and `CallCtx::interrupt` in `media_stream.rs`, covered end to end by the `turn_taking_e2e` test (fake LLM, fake ElevenLabs, offline Firestore client).

- **End of turn: Deepgram Flux** (`services/deepgram_flux.rs`, the default with `DEEPGRAM_API_KEY`) decides a turn is over from what was said as well as silence, so a caller who pauses mid-sentence is not answered half-way. `FLUX_EOT_THRESHOLD` / `FLUX_EOT_TIMEOUT_MS` tune it. `DEEPGRAM_MODEL=nova-3` or no Deepgram key (Google STT) fall back to final transcripts, each treated as a finished turn, with no barge-in signal before it.
- **Barge-in:** a caller turn that starts while Steve's audio is playing interrupts it: `clear` flushes Twilio's buffer and the last assistant message in the history is rewritten to what was heard plus `... [interrupted by the caller]`. What was heard is estimated from playback time (8000 μ-law bytes per second since the burst was sent); the `mark` Twilio echoes at the end of playback marks a reply as fully played.
- **Backchannels** ("uh-huh", "okay", "got it", `is_backchannel`) said over Steve neither interrupt nor get an answer, unless the turn grows into a real sentence. Said after Steve has finished, they are ordinary answers.
- **One reply at a time:** a reply is added to the history only when it starts playing. A turn has three phases (`TURN_THINKING`, `TURN_SPEAKING`, `TURN_CANCELLED`); if the caller finishes another turn while one is still thinking, it is cancelled and the caller's two turns are joined into one user message (`push_user_text`) and answered once. Cancellation is checked only before model calls and before tools run, so a tool is never cut off and the history never holds a tool call without its result. A reply that is ready while the caller is mid-turn waits (up to 8 s) instead of talking over them.

## Evaluation Mode (benchmarks and the landing service)

`services/eval_mode.rs`: a stream authorized by an organization API token (never a Twilio `streamToken`) may carry an `eval` custom parameter (JSON: `systemPrompt`, `currentDateTime`, `tools`, optional `greeting`, `model`, `voiceId` and `confirmEndCall`). Steve then builds its prompt with `assistant::build_eval_prompt`, offers the scenario's tools plus `end_call`, sends each tool call to the client as a `tool_call` event and waits for its `tool_result`, reports `transcript` and `assistant_text` events, and writes nothing to Firestore (no metering, summary or memories). The EVA-Bench harness in `eval/eva-bench/` uses it; `steve-eval-token` issues its API token (`--name <id>` for a separately revocable one).

Two things let a client steer a call, and the landing service is built on them:

- A `say` event (`text`, optional `interrupt: false`, `endCall: true`) makes Steve speak the client's line as its own reply (`say_as_turn`): it enters the history and can be interrupted. By default it takes the floor like a barge-in; with `interrupt: false` it waits until Steve has finished speaking; with `endCall` the call ends once it has played. Ignored outside evaluation mode.
- With `record`, the call is kept in the organization's call log: `call_sessions/{call_sid}` under the `callerPhone` the client gave, its messages and an end-of-call summary. Still no caller profile, memories or metering. The landing service sets it (`DEMO_RECORD_CALLS`, on by default), so demo calls show up in the dashboard of the organization whose API token it uses, as "Demo: <business>".
- With `confirmEndCall`, Steve asks before hanging up (`EvalBridge::may_end_call`): an `end_call` tool call carrying the reply, answered with `{"allow": false}` to keep the call going. No answer within 3 s means yes.

## Landing Service (`crates/steve-landing`)

The repository is a Cargo workspace: the root package is Steve, `crates/steve-landing` is a second service that owns everything the landing page talks to. It shares no code with Steve and is built into its own image (`Dockerfile.landing`).

- `POST /demo/session` and `POST /demo/onboarding` (`handlers.rs`) are what they were in Steve. `GET /demo/stream` (`relay.rs`) is the demo call: the browser's media stream on one side, an evaluation call on Steve's `/media-stream` on the other (`STEVE_STREAM_URL`, `STEVE_API_TOKEN`).
- **Nothing the browser sends reaches Steve except audio and mark echoes.** The scenario, the tool results and every `say` are the service's own; the relay drops everything else, including a page's own `say` or `tool_result`.
- The service, not Steve, runs a demo call's clock and limits (`demo.rs`, `DemoGuard`), answers the canned tools, and guarantees the onboarding offer: it vetoes an early hang-up (`confirmEndCall`) and sends the offer or the goodbye as `say` events.
- `leads.rs`: `LeadMailer` emails a request and, with a `LeadStore`, records it. `FirestoreLeads` writes `leads/{auto_id}` (name, email, phone, company, business_type, source, demo_business, call_id, emailed, status, created_at) when `GCP_PROJECT_ID` is set. A request is recorded even when its email failed (`emailed: false`). This is where leads tracking grows.
- Tests: `cargo test -p steve-landing` (the relay runs against a pretend Steve and a pretend page). `cargo test` at the root tests Steve only; `cargo test --workspace` both.
- Steve still contains its own copy of the demo (`services/demo.rs`, `services/leads.rs`, `handlers/demo.rs`, the `Demo` token and the demo branches of `media_stream.rs`). Production no longer routes to it once `/demo/*` goes to the landing service; it is to be removed after that is verified. Until then a change to the demo belongs in `crates/steve-landing`.

## Public Demo (landing page)

What follows describes the demo as both copies implement it; the one that serves production is the landing service above.

Visitors of the landing page (`landing/public/index.html`, Firebase Hosting, `pickupofficer.ai`) can talk to the agent from the browser without an account. Off unless `DEMO_ORIGINS` lists the pages allowed to use it.

- `POST /demo/session {role}` (`handlers/demo.rs`) is the only public endpoint that leads to a conversation. It returns a `Claims::Demo` token (60 s, one stream) that the page sends as the `demoToken` custom parameter of `/media-stream`. The page speaks the same protocol as Twilio: μ-law 8 kHz in JSON frames, `clear`, `mark`.
- A demo call is an evaluation-mode call whose scenario the server picks (`services/demo.rs`): four roles (`dental`, `plumbing`, `mechanic`, `restaurant`), each with its own prompt, fixed greeting and two canned tools answered in-process (`DemoCall::run_tool`). **Nothing in a demo call may come from the browser** except the role id and audio; never let a demo stream supply a prompt, tools, a model or a call sid. It has no organization (the `OrgDb` it carries is a placeholder, `_demo`), touches no Firestore and is not metered.
- **Limits** (`DemoGuard`, all `DEMO_*` variables, see `.env.example`): 180 s per call (plus the onboarding offer's time, below), enforced server-side with a spoken goodbye; 3 calls an hour, 6 calls and 600 s a day per address (IPv6 by /64); 4 calls at once; 7200 s a day for all visitors together; inbound audio held to real time. Refusals are 429 (`rate_limited`) or 503 (`busy`, `budget_spent`) with a message the page shows. The limits are in memory: per process, reset on restart.
- The visitor's address is the entry `DEMO_PROXY_HOPS` from the end of `X-Forwarded-For` (1 = the edge Caddy); anything further left is client-supplied and ignored. Both the session request and the WebSocket must carry an allowed `Origin`.
- The route has its own CORS layer for `DEMO_ORIGINS`; the dashboard's CORS layer does not cover it.
- **Onboarding offer** (off unless `SMTP_HOST` is set): the agent ends each demo call by stepping out of the role and offering an onboarding call with the team. It collects a name, an email address or phone number, the company and the type of business, and the `request_onboarding_call` tool (`DemoCall::request_onboarding`) emails them to `LEADS_EMAIL_TO` (default `hello@creativecaptains.com`) over SMTP (`services/leads.rs`, `LeadMailer`). The email is the only record; a request that could not be sent is logged in full and the caller is told to write in. The server, not the model, guarantees the offer: a goodbye before it is followed by a fixed line (`ONBOARDING_HANDOFF`, `DemoCall::before_hang_up`), and a call that reaches its time limit without it gets that line and up to `DEMO_ONBOARDING_SECONDS` (120) more (`DemoCall::at_time_limit`; the page is sent `demo_extended`). So a call can last `DemoGuard::longest_call()`, which is what the daily budget reserves per line.
- **Request form**: the page's "Request access" links open a form (a `<dialog>`; without JavaScript they remain `mailto:` links) that posts the same fields to `POST /demo/onboarding` (`handlers/demo.rs`), which sends the same email through the same `LeadMailer` (`LeadSource::Form`). It is the second public endpoint and shares the demo's origin check, CORS layer and address rule, with limits of its own (`DemoGuard::admit_request`): 3 requests an hour per address and 100 a day for all visitors, counted only for requests that pass validation. A hidden `website` field catches bots: a request that fills it in is answered as sent and dropped. `Lead::parse` validates both the form and the agent's tool input; `LeadError` words the problem for the model or for the visitor.

## Firestore Data Model

Platform collections:

- **`users/{google_sub}`** — email, name, `org_ids` (an index; membership documents are the authority)
- **`orgs/{org_id}`** — name, timezone, created_by, `billing` (exempt, Stripe ids, status, trial_end, current_period_end)
- **`invites/{token}`** — org_id, email, role, expires_at, accepted_at
- **`phone_numbers/{e164}`** — org_id, optional profile_id (inbound routing)
- **`stripe_customers/{customer_id}`** — org_id (webhook → organization lookup)
- **`stripe_events/{event_id}`** — processed webhook events (idempotency)

Everything else is under `orgs/{org_id}/`:

- **`members/{google_sub}`** — email, role (`owner` or `member`)
- **`api_tokens/{id}`** — name, revoked (tokens for the bridge and e2e harness)
- **`agent_profiles/{id}`** — prompts, model, voice; `default` is created with the organization
- **`callers/{phone}`** — caller profiles (name, first_seen, last_seen, call_count)
- **`call_sessions/{call_sid}`** — session records (caller_phone, caller_name, started_at, ended_at, summary)
- **`call_sessions/{call_sid}/messages/{id}`** — individual messages (role, content, timestamp)
- **`memories/{auto_id}`** — distilled facts from past conversations (caller_phone, call_sid, content, active)
- **`usage/{period}`** — seconds, calls (call time metered per billing period)
- **`assignments`, `calendar_tokens`, `bookings`, `bot_call_groups`**

The pre-tenancy top-level collections (`callers`, `call_sessions`, `memories`, `agent_profiles`, ...) are no longer read. `steve-migrate` (`src/bin/steve_migrate.rs`) copies them under an organization: `cargo run --bin steve-migrate -- --org-name "<name>" --owner <email> --phone <e164>` is a dry run, `--apply` performs it. It only adds (existing destination documents are skipped, the old collections are untouched), so it can be re-run. It is the one place that reads tenant collections through a bare `FirestoreDb`.

## Caller Identification Flow

- New callers: system prompt instructs Steve to ask for name with varied phrases. Name extracted via Claude after first transcript, saved to `callers` collection.
- Returning callers: system prompt includes name and past memories, instructs Steve to confirm identity with natural varied greetings.

## Audio Format

All audio is **μ-law (PCMU), 8000 Hz, mono**, transported as base64-encoded chunks in WebSocket JSON messages. GCP Speech-to-Text accepts MULAW encoding directly — no re-encoding needed.

## Tech Stack

- **Rust (stable)** with **Tokio** async runtime
- **Axum 0.7** web framework (built-in WebSocket for Twilio)
- **tonic** + **googleapis-tonic-google-cloud-speech-v1** for GCP Speech-to-Text gRPC streaming
- **firestore** crate for Firestore persistence (uses `GOOGLE_APPLICATION_CREDENTIALS`)
- **gcp_auth** for GCP service account authentication
- **reqwest** for HTTP API calls (LLM providers, ElevenLabs)
- **async-trait** for the object-safe `LlmProvider` trait
- **serde/serde_json** for JSON serialization
- **tracing** for logging
- **dotenvy** for .env loading

## Key Design Decisions

- All Firestore writes are fire-and-forget (`tokio::spawn`) — DB failures never block the call
- A turn the model cannot answer (provider error or empty reply) is never silence: `apologize_for_failure` in `media_stream.rs` asks the caller to repeat, and after two failed turns in a row says so and ends the call
- ElevenLabs `eleven_turbo_v2` model for lowest TTS latency
- Dynamic system prompt composed from: base persona + caller identity layer + memory layer
- End-of-call processing spawns background tasks for summary generation and memory extraction
- Caller phone passed from `/incoming-call` to `/media-stream` via TwiML `<Parameter>` (stateless, no shared HashMap needed)
- Model per agent profile (`agent_profiles.{id}.model`, currently `claude-sonnet-4-6`) with max_tokens=300 for concise spoken responses
- The organization's agent profile is re-read from Firestore at the start of every call (`load_call_profile` in `media_stream.rs`), so dashboard edits to prompts, model, name or voice apply to the next call without a restart; the built-in template (`AgentProfile::template`, also the starting profile of a new organization) is the fallback
- `agent_profiles.{id}.agent_name` is the name the agent introduces itself with. Every prompt field may use `{agent_name}`; if the base prompt doesn't, the server prepends an identity line. It is also passed to caller-name extraction so "Hi Susan" is never filed as the caller's name
- `agent_profiles.{id}.voice_id` picks the ElevenLabs voice per profile; `ELEVENLABS_VOICE_ID` is only the fallback. The dashboard's voice picker is fed by `GET /api/voices`, which proxies the ElevenLabs voice list

## LLM Provider Layer (`src/services/llm/`)

- `llm/mod.rs` — provider-neutral `Message`, `Tool`, `ToolCall`, `ToolResult`, `Completion`, the `LlmProvider` trait, and `from_env()` which picks the provider from `LLM_PROVIDER`
- `llm/claude.rs` — Anthropic Messages API (`ANTHROPIC_API_KEY`)
- `llm/openai_compat.rs` — OpenAI-compatible chat completions; used for NVIDIA Nemotron on Nebius Token Factory (`NEBIUS_API_KEY`, optional `LLM_BASE_URL`). Sends `chat_template_kwargs.enable_thinking=false` by default (`LLM_THINKING=on` to re-enable) because Nemotron 3 otherwise spends the whole `max_tokens` budget on `reasoning_content` and returns empty text; also strips `<think>` blocks so reasoning never reaches TTS
- `services/assistant.rs` — prompt composition and the LLM-backed tasks (respond, extract_name, generate_summary, classify_bot_call, extract_memories). Handlers call this, never a provider directly
- `services/call_control.rs` — the `end_call` tool. It is always offered next to the calendar tools; when the model calls it, the stream handler lets the farewell play out, closes the media stream (which ends a `<Connect><Stream>` call and makes the Bluetooth bridge hang up) and, for Twilio call sids, also completes the call via the REST API. The system prompt (both builders) tells the model to use it once a conversation is over, and includes the current date/time in the profile's time zone. Because Nemotron sometimes ends a call in words instead of calling the tool, the handler also hangs up on a verbal hang-up marker in the reply (stripped before TTS), on two consecutive farewell turns, and when a call exceeds `MAX_CALL_SECONDS` (default 900)
- Conversation turns use the profile's `model`; utility tasks use the provider default (`LLM_MODEL` or built-in). When switching providers, update each profile's `model` in Firestore to an id the new provider serves
- A `start` event whose custom parameters carry `objective` (with `contactPhone`, optional `contactName`/`profileId`) is treated as an outbound call exactly like a scheduler assignment; the Bluetooth bridge uses this for calls the phone places (`steve-bridge dial`) or that the user dialed with an objective file set
- History is stored as `llm::Message` variants (`User`, `Assistant`, `ToolCalls`, `ToolResults`); each provider translates to its own wire format, so the tool loop in `media_stream.rs` has no provider-specific code

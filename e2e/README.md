# Steve end-to-end tests

`steve-e2e` places scripted calls against a running Steve server, measures how
fast Steve answers each turn, and asserts the functional outcomes in Firestore.

## Running (direct WebSocket — no phone network)

1. Start the server locally (`.env` with `GCP_PROJECT_ID`, `ELEVENLABS_*`,
   the LLM provider key, and Deepgram or Google STT).
2. In another shell:

   ```bash
   cargo run --bin steve-e2e -- --scenarios e2e/scenarios --org <org-id>
   ```

   The calls run inside one organization: `--org`, or `E2E_ORG_ID`, or the
   server's `DEFAULT_ORG_ID`. The harness must share the server's `.env`
   (`APP_SECRET` / `TWILIO_AUTH_TOKEN`), because it issues itself an API token
   for that organization, which the server checks on every stream.

Reports are written to `e2e-report/results.json` and `e2e-report/report.md`.
The process exits non-zero if any assertion fails, so it works as a CI gate.

To compare providers, run the server once per provider (set `LLM_PROVIDER`) and
keep each run's `report.md`; the provider is labeled in every row.

The direct-WebSocket caller behaves like a phone: it keeps the line alive with
silence until Steve answers, waits for each reply to finish playing (at
8000 bytes per second) and echoes Steve's `mark`, so Steve's barge-in logic
does not take the next scripted line for an interruption.

## What it measures

- **Non-functional:** greeting latency, and per-turn time-to-first-audio
  (p50/p95) — the delay a caller actually hears. The server also emits a
  `steve_assist::metrics` log line per turn breaking the number into
  LLM / TTS / send time and token counts.
- **Functional:** greeting content, caller profile creation, returning-caller
  recognition, end-of-call summary, memory extraction, calendar bookings.

## Scenario format

One JSON file per scenario (see `scenarios/`). `reset_caller` wipes the number's
caller profile and memories first, for deterministic new-caller runs. A turn's
`reply_contains` asserts on Steve's reply to that turn.

`03-booking-weekday` asks for "this coming Friday" and expects Steve to confirm
a Friday and record a booking, which guards the weekday check in
`calendar_tools::check_weekday`. It books a real event titled "E2E test meeting"
on the profile's calendar, so delete it afterwards.

## PSTN transport (second Twilio number)

The `Caller` trait in `src/bin/steve_e2e/caller.rs` abstracts the transport.
The direct-WebSocket caller is implemented; a PSTN caller that dials Steve from
a dedicated Twilio test number over a `<Connect><Stream>` leg implements the
same trait, so scenarios and grading are unchanged. Fill it in once the test
number is provisioned.

# Benchmarking Steve with EVA-Bench

[EVA-Bench](https://github.com/ServiceNow/eva) (ServiceNow, MIT) evaluates voice agents end to end: a simulated caller phones the agent, the agent works through a realistic task with real tools against a scenario database, and judges score the whole call. It reports two composites:

- **EVA-A (accuracy):** task completion (checked deterministically against the final database), faithfulness to policy, agent speech fidelity.
- **EVA-X (experience):** turn taking, conciseness, conversation progression.

It also publishes a leaderboard of 22 systems (cascade pipelines, ElevenLabs and Cartesia managed agents, realtime speech-to-speech models). `leaderboard.json` holds their clean-audio scores, and `summarize.py` ranks Steve among them.

## How Steve plugs in

```
EVA caller (ElevenLabs agent) ──Twilio frames──► steve_server.py (bridge) ──Twilio frames──► Steve /media-stream
                                                      ▲            │                         Deepgram → LLM → ElevenLabs
                                     EVA ToolExecutor ┘            └ audit log, recordings, latency
```

Steve already speaks Twilio Media Streams, the framing EVA's caller uses, so the bridge is thin. It opens the call in Steve's **evaluation mode** (`src/services/eval_mode.rs`):

- The `start` event carries an `eval` parameter: EVA's instructions for the domain, the scenario's date and time, the domain's tool schemas, EVA's fixed greeting and the model to use.
- Steve adds its own production rules (spoken-only replies, the `end_call` tool) and runs its normal turn loop: Deepgram, the LLM tool loop (4 rounds per turn), ElevenLabs.
- Tool calls go back to the bridge as `tool_call` events and are executed by EVA's `ToolExecutor`, so the scenario database is scored exactly as for every other system.
- Steve reports `transcript` and `assistant_text` events, so the audit log has exact text.
- Evaluation calls skip caller identity, memories, Firestore writes, summaries and minute metering. Only API-token streams can ask for this mode; a Twilio call never can.

## What you need

| For | Keys |
| --- | --- |
| Steve (both providers) | Steve's usual `.env` (Twilio, GCP/Firestore, ElevenLabs) plus `DEEPGRAM_API_KEY`, `NEBIUS_API_KEY` and `ANTHROPIC_API_KEY` |
| Simulated caller | `ELEVENLABS_API_KEY` and 2 ElevenLabs agents (English female and male), configured as in `eva/docs/experiment_setup.md` under "ElevenLabs User Simulator" |
| Judges | `OPENAI_API_KEY` (gpt-5.2) and Vertex AI access for `gemini-3.8-flash` (`GOOGLE_APPLICATION_CREDENTIALS`) |

The leaderboard was produced with the ElevenLabs agent caller. Use the same caller, so Steve's numbers can be compared with it.

## Steps

```bash
cd eval/eva-bench
./setup.sh                                   # clones EVA at a pinned commit, applies the patch, installs
# fill in eva.env (created from eva.env.example)

# from the repo root, with Steve's .env: issue the harness's API token, paste it into eva.env
cargo run --bin steve-eval-token

# two terminals: one Steve per LLM provider
./start-steve.sh nemotron      # :8080
./start-steve.sh claude        # :8081

# pilot: 2 scenarios, 1 trial, check the transcripts in eva/output/<run_id>/records/
./run.sh nemotron airline 1 1.1.2,1.2.1

# full runs (50 airline scenarios); 3 trials gives pass^k like the leaderboard
./run.sh nemotron airline 3
./run.sh claude   airline 3

python3 summarize.py eva/output/steve-nemotron-airline-* eva/output/steve-claude-airline-* --json results.json
```

`medical_hr` (83 scenarios: identity checks, scheduling, leave) is the domain closest to a receptionist's work; `itsm` (80) is IT help desk. Run them the same way.

## Reading the results fairly

- **Steve is tested as deployed:** its own STT, endpointing (Deepgram, 300 ms), TTS voice and guards. The only differences from a real call are EVA's fixed greeting and the domain instructions in place of a business profile.
- **Barge-in:** Steve stops speaking when the caller talks over it (Deepgram Flux turn events), ignores backchannels such as "uh-huh", and the bridge echoes Twilio marks so Steve knows what was heard. Interrupted replies are logged EVA's way, as the heard part plus ` [interrupted]`. Running with `DEEPGRAM_MODEL=nova-3` turns barge-in off, which makes a useful before/after comparison on EVA's turn-taking metric.
- **Latency:** the bridge measures from the end of the caller's speech (the simulator's VAD) to Steve's first audio, as for the other systems. The PSTN leg is not included, and neither is it for anyone else.
- **Only compare runs that used the same caller and clean audio.** EVA's noise and accent perturbations are available (`EVA_PERTURBATION__*`) for a robustness section later.

## Rough usage per run

One airline pass (50 calls of about 2 to 5 minutes each) is roughly 100 to 250 call minutes. Each minute uses ElevenLabs caller-agent time, Deepgram time and Steve's ElevenLabs TTS, plus LLM tokens (about 2 to 7 thousand input tokens per turn) and judge calls afterwards. 3 trials per provider is 6 such passes for airline. Check current pricing on your plans before the full runs, and run the pilot first.

## Files

| File | What |
| --- | --- |
| `steve_server.py` | The EVA assistant server for Steve (copied into EVA by `setup.sh`) |
| `eva-steve.patch` | Registers `framework: steve` in EVA (worker registry, config literal, cascade pipeline type) |
| `setup.sh`, `start-steve.sh`, `run.sh` | Install, start Steve per provider, run a domain |
| `summarize.py` | Steve's runs ranked among the leaderboard systems, Markdown and JSON |
| `leaderboard.json` | EVA's published clean-audio scores (from the EVA repo's site bundle, commit `185a56bc`) |

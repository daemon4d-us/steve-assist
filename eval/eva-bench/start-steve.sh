#!/usr/bin/env bash
# Start a local Steve server for benchmarking with one LLM provider.
# Usage: ./start-steve.sh <nemotron|claude> [port]
# Uses Steve's own .env (repo root) for Twilio/GCP/Deepgram/ElevenLabs/LLM keys;
# only LLM_PROVIDER and SERVER_PORT are overridden here.
set -euo pipefail
PROVIDER="${1:?usage: start-steve.sh <nemotron|claude> [port]}"
case "$PROVIDER" in
  nemotron) PORT="${2:-8080}" ;;
  claude)   PORT="${2:-8081}" ;;
  *) echo "provider must be nemotron or claude"; exit 2 ;;
esac
REPO="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO"
grep -q '^DEEPGRAM_API_KEY=.\+' .env 2>/dev/null || echo "warning: DEEPGRAM_API_KEY not set in .env; Steve will fall back to Google STT"
# The benchmark server shares Firestore with production, so it must not run
# the assignment scheduler (it would place the same outbound calls).
LLM_PROVIDER="$PROVIDER" SERVER_PORT="$PORT" RUST_LOG="${RUST_LOG:-info}" SCHEDULER=off \
  TWILIO_PHONE_NUMBER="${TWILIO_PHONE_NUMBER:-+10000000000}" \
  exec cargo run --release --bin steve-assist

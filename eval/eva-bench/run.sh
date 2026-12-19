#!/usr/bin/env bash
# Run EVA-Bench against Steve.
# Usage: ./run.sh <nemotron|claude> <airline|medical_hr|itsm> [trials] [record_ids]
#   ./run.sh nemotron airline 1 1.1.2,1.2.1   # pilot: two scenarios, one trial
#   ./run.sh claude airline 3                 # full domain, 3 trials (pass^k)
set -euo pipefail
PROVIDER="${1:?provider: nemotron|claude}"
DOMAIN="${2:?domain: airline|medical_hr|itsm}"
TRIALS="${3:-1}"
RECORDS="${4:-}"
HERE="$(cd "$(dirname "$0")" && pwd)"
EVA_DIR="${EVA_DIR:-$HERE/eva}"

set -a; source "$HERE/eva.env"; set +a
: "${STEVE_API_TOKEN:?set STEVE_API_TOKEN in eva.env (output of: cargo run --bin steve-eval-token)}"

case "$PROVIDER" in
  nemotron) URL="${STEVE_NEMOTRON_URL:-ws://127.0.0.1:8080/media-stream}"; MODEL="${NEMOTRON_MODEL:-nvidia/nemotron-3-super-120b-a12b}"; ALIAS=nemotron-3-super ;;
  claude)   URL="${STEVE_CLAUDE_URL:-ws://127.0.0.1:8081/media-stream}";   MODEL="${CLAUDE_MODEL:-claude-sonnet-5-5}";                  ALIAS="$MODEL" ;;
  *) echo "provider must be nemotron or claude"; exit 2 ;;
esac

export EVA_FRAMEWORK=steve
export EVA_MODEL__S2S=steve
export EVA_MODEL__S2S_PARAMS
EVA_MODEL__S2S_PARAMS="$(URL="$URL" MODEL="$MODEL" ALIAS="$ALIAS" python3 -c 'import json,os; print(json.dumps({"url":os.environ["URL"],"api_key":os.environ["STEVE_API_TOKEN"],"model":os.environ["MODEL"],"alias":os.environ["ALIAS"]}))')"
export EVA_DOMAIN="$DOMAIN"
export EVA_NUM_TRIALS="$TRIALS"
export EVA_RUN_ID="steve-${PROVIDER}-${DOMAIN}-t${TRIALS}-$(date +%Y%m%d-%H%M)"
if [ -n "$RECORDS" ]; then export EVA_RECORD_IDS="$RECORDS"; else unset EVA_RECORD_IDS || true; fi
unset EVA_MODEL__LLM EVA_MODEL__STT EVA_MODEL__TTS || true

cd "$EVA_DIR"
echo "Run $EVA_RUN_ID -> $URL (model $MODEL)"
uv run eva
echo
echo "Results: $EVA_DIR/output/$EVA_RUN_ID"
echo "Summary: python3 $HERE/summarize.py $EVA_DIR/output/$EVA_RUN_ID"

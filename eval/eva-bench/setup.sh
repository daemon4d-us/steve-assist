#!/usr/bin/env bash
# Install EVA-Bench (pinned) with the Steve assistant server.
# Usage: ./setup.sh [eva-dir]   (default: ./eva next to this script)
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
EVA_DIR="${1:-$HERE/eva}"
EVA_COMMIT=185a56bc650b727af28f54ed4f455365969d3d14

if [ ! -d "$EVA_DIR/.git" ]; then
  git clone https://github.com/ServiceNow/eva "$EVA_DIR"
fi
cd "$EVA_DIR"
git fetch --quiet origin "$EVA_COMMIT" 2>/dev/null || true
git checkout --quiet "$EVA_COMMIT"
if git apply --check "$HERE/eva-steve.patch" 2>/dev/null; then
  git apply "$HERE/eva-steve.patch"
else
  echo "eva-steve.patch already applied (or does not apply cleanly); skipping"
fi
cp "$HERE/steve_server.py" src/eva/assistant/steve_server.py
command -v uv >/dev/null || { echo "Install uv first: https://docs.astral.sh/uv/"; exit 1; }
uv sync --all-extras
[ -f "$HERE/eva.env" ] || cp "$HERE/eva.env.example" "$HERE/eva.env"
echo
echo "EVA installed at $EVA_DIR with framework 'steve'."
echo "Next: fill in $HERE/eva.env, start Steve (./start-steve.sh), then ./run.sh."

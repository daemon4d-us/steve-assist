#!/usr/bin/env python3
"""Summarize EVA-Bench runs of Steve and place them on the published leaderboard.

Usage:
    python3 summarize.py <run-dir> [<run-dir> ...] [--json out.json]

Each <run-dir> is eva/output/<run_id> (it holds config.json and
metrics_summary.json). Prints a Markdown table per domain with Steve's runs
ranked among the leaderboard systems (leaderboard.json, clean audio), and
optionally writes everything as JSON for charts.

Only the standard library is used.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
METRICS = [
    "task_completion",
    "faithfulness",
    "agent_speech_fidelity",
    "turn_taking",
    "conciseness",
    "conversation_progression",
    "response_speed",
]


def load_run(run_dir: Path) -> dict:
    config = json.loads((run_dir / "config.json").read_text())
    summary = json.loads((run_dir / "metrics_summary.json").read_text())
    overall = summary.get("overall_scores", {})
    per_metric = summary.get("per_metric", {})
    params = (config.get("model") or {}).get("s2s_params") or {}
    run = {
        "run_id": run_dir.name,
        "domain": config.get("domain"),
        "name": f"Steve Assist ({params.get('alias') or params.get('model') or 'profile model'})",
        "model": params.get("model"),
        "trials": config.get("num_trials", 1),
        "records": summary.get("total_records"),
        "EVA-A_mean": (overall.get("EVA-A_mean") or {}).get("mean"),
        "EVA-X_mean": (overall.get("EVA-X_mean") or {}).get("mean"),
        "EVA-A_ci": [(overall.get("EVA-A_mean") or {}).get(k) for k in ("ci_lower", "ci_upper")],
        "EVA-X_ci": [(overall.get("EVA-X_mean") or {}).get(k) for k in ("ci_lower", "ci_upper")],
        "EVA-A_pass": (overall.get("EVA-A_pass") or {}).get("mean"),
        "metric_errors": summary.get("metric_errors") or {},
    }
    for m in METRICS:
        entry = per_metric.get(m) or {}
        run[m] = entry.get("mean") if isinstance(entry, dict) else None
    return run


def fmt(v, digits=3) -> str:
    return "-" if v is None else f"{v:.{digits}f}"


def domain_table(domain: str, runs: list[dict], board: list[dict]) -> str:
    rows = []
    for s in board:
        a, x = s.get(f"EVA-A_mean_{domain}"), s.get(f"EVA-X_mean_{domain}")
        if a is None:
            continue
        rows.append({"name": s["name"], "type": s["type"], "a": a, "x": x,
                     "tc": s.get(f"task_completion_{domain}"), "steve": False})
    for r in runs:
        rows.append({"name": f"**{r['name']}**", "type": "cascade (Steve)", "a": r["EVA-A_mean"],
                     "x": r["EVA-X_mean"], "tc": r.get("task_completion"), "steve": True})
    rows.sort(key=lambda r: -(r["a"] if r["a"] is not None else -1))
    out = [f"### {domain}: ranked by EVA-A (accuracy)", "",
           "| # | System | Type | EVA-A | EVA-X | Task completion |", "|---|---|---|---|---|---|"]
    for i, r in enumerate(rows, 1):
        out.append(f"| {i} | {r['name']} | {r['type']} | {fmt(r['a'])} | {fmt(r['x'])} | {fmt(r['tc'])} |")
    return "\n".join(out)


def main(argv: list[str]) -> int:
    json_out = None
    if "--json" in argv:
        i = argv.index("--json")
        json_out = Path(argv[i + 1])
        argv = argv[:i] + argv[i + 2 :]
    if not argv:
        print(__doc__)
        return 2
    runs = [load_run(Path(a)) for a in argv]
    board = json.loads((HERE / "leaderboard.json").read_text())["systems"]

    print("## Steve Assist on EVA-Bench\n")
    print("| Run | Domain | Model | Trials | Records | EVA-A | EVA-X | " + " | ".join(METRICS) + " |")
    print("|---" * (7 + len(METRICS)) + "|")
    for r in runs:
        print(f"| {r['run_id']} | {r['domain']} | {r['model']} | {r['trials']} | {r['records']} | "
              f"{fmt(r['EVA-A_mean'])} | {fmt(r['EVA-X_mean'])} | " + " | ".join(fmt(r[m]) for m in METRICS) + " |")
        if r["metric_errors"]:
            print(f"\n> {r['run_id']}: some metrics failed on some records: "
                  + ", ".join(f"{k} ({v.get('failed_count')}/{v.get('total_count')})" for k, v in r["metric_errors"].items()))
    for domain in sorted({r["domain"] for r in runs}):
        print()
        print(domain_table(domain, [r for r in runs if r["domain"] == domain], board))
    print("\nLeaderboard: EVA-Bench published results, clean audio, ElevenLabs Agents caller. "
          "Compare only runs that used the same caller.")
    if json_out:
        json_out.write_text(json.dumps({"runs": runs, "leaderboard": board}, indent=1))
        print(f"\nWrote {json_out}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

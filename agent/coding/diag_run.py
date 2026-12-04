"""Run a handful of problems through the coder agent and keep every token it produced.

The point is diagnosis, not scoring: the transcripts hold the thinking, the tool calls, what
Magnet returned and how big the context got on each turn, so a failure can be read rather than
guessed. No uv envs are needed; it reports the checks that work without them (syntax, and the
API/mypy checks when the env exists).

    cd agent && python coding/diag_run.py --ids 26,69,63,113,177
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

from coding.agent_code import CheckUnavailable, Coder, check_all, task_text  # noqa: E402
from coding.harness import Harness  # noqa: E402

DATA = os.path.join(os.path.dirname(os.path.abspath(__file__)), "data", "gitchameleon.jsonl")
OUT = os.path.join(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))), "target", "diag")


def load() -> dict[str, dict]:
    with open(DATA, encoding="utf-8") as f:
        return {str(r["example_id"]): r for r in (json.loads(line) for line in f if line.strip())}


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--ids", default="26,69,63,113,177")
    ap.add_argument("--turns", type=int, default=8)
    ap.add_argument("--repairs", type=int, default=2)
    ap.add_argument("--tag", default="run1")
    ap.add_argument("--no-thinking", action="store_true")
    args = ap.parse_args()

    problems = load()
    ids = [i.strip() for i in args.ids.split(",") if i.strip()]
    os.makedirs(OUT, exist_ok=True)
    model = "granite4.2-3b" + ("" if args.no_thinking else "-think")
    coder = Coder(model)
    print(f"backend={os.environ.get('LLM_BACKEND', 'llamacpp')} model={model} "
          f"server={os.environ.get('LLAMA_SERVER_URL', 'http://127.0.0.1:8080')}", flush=True)
    harness = Harness(coder.engine, coder.prompter.t, max_turns=args.turns,
                      think_tokens=coder.max_tokens, repairs=args.repairs)

    summary = []
    for pid in ids:
        p = problems[pid]
        t0 = time.time()
        checked = True
        try:
            out = harness.solve(p, task_text(p).replace(" and nothing else", ""))
        except Exception as e:  # a crashed run is a diagnosis too
            out, checked = {"code": "", "turns": 0, "tools": [], "transcript": [], "completion_tokens": 0,
                            "llm_s": 0.0, "searches": 0}, False
            issues = [f"harness crashed: {e!r}"]
        else:
            try:
                issues = check_all(p, out["code"])
            except CheckUnavailable as e:
                issues, checked = [f"not checked: {e}"], False
        rec = {
            "id": pid, "library": p["library"], "version": p["version"], "type_of_change": p["type_of_change"],
            "problem": p["problem"], "starting_code": p["starting_code"], "docs": p.get("docs"),
            "wall_s": round(time.time() - t0, 1), "issues": issues, "checked": checked, **out,
        }
        path = os.path.join(OUT, f"{args.tag}-{pid}.json")
        with open(path, "w", encoding="utf-8") as f:
            json.dump(rec, f, indent=1)
        ctx = [t.get("context_tokens") for t in out.get("transcript", [])]
        tools_used = [t.get("tool") for t in out.get("tools", []) if t.get("tool")]
        print(f"[{pid}] {p['library']}=={p['version']}: turns={out['turns']} tools={tools_used} "
              f"tokens={out['completion_tokens']} ctx={ctx} wall={rec['wall_s']}s "
              f"checked={checked} issues={len(issues)} -> {path}", flush=True)
        summary.append(rec)

    with open(os.path.join(OUT, f"{args.tag}-summary.json"), "w", encoding="utf-8") as f:
        json.dump([{k: r[k] for k in ("id", "library", "version", "type_of_change", "turns", "searches",
                                     "completion_tokens", "wall_s", "checked", "issues")} for r in summary], f, indent=1)
    print(f"\nwrote {len(summary)} runs to {OUT}")


if __name__ == "__main__":
    main()

"""Run model x strategy conditions over the QA sets. Resumable: one JSONL per
(condition, dataset) under results/raw/, finished ids are skipped.

  python bench.py --datasets popqa,nq,hotpotqa --limit 60 \
      --conditions gemma2-2b:closed_book,gemma2-2b:magnet_agent,qwen2.5-14b:closed_book
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import time

import agent
import datasets_
import llm as llm_mod
import magnet_client as magnet
import scoring

HERE = os.path.dirname(os.path.abspath(__file__))
RAW = os.path.join(HERE, "results", "raw")

DEFAULT_CONDITIONS = [
    "gemma2-2b:closed_book",
    "gemma2-2b:naive_rag",
    "gemma2-2b:magnet_agent",
    "qwen2.5-7b:closed_book",
    "qwen2.5-14b:closed_book",
]


def done_ids(path: str) -> set[str]:
    if not os.path.exists(path):
        return set()
    with open(path) as f:
        return {json.loads(l)["id"] for l in f if l.strip()}


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--datasets", default="popqa,nq,hotpotqa")
    ap.add_argument("--limit", type=int, default=60)
    ap.add_argument("--conditions", default=",".join(DEFAULT_CONDITIONS))
    args = ap.parse_args()

    conds = [c.split(":") for c in args.conditions.split(",")]
    if any(s != "closed_book" for _, s in conds):
        magnet.ensure_server()
        magnet.check_fetch_route()
    os.makedirs(RAW, exist_ok=True)

    # group by model so each GGUF is loaded once
    for model in dict.fromkeys(m for m, _ in conds):
        llm = None
        for m, strat in conds:
            if m != model:
                continue
            fn = agent.STRATEGIES[strat]
            for ds in args.datasets.split(","):
                items = datasets_.load(ds, args.limit)
                path = os.path.join(RAW, f"{model}__{strat}__{ds}.jsonl")
                todo = [it for it in items if it["id"] not in done_ids(path)]
                if not todo:
                    continue
                llm = llm or llm_mod.get(model)
                print(f"== {model}:{strat} on {ds}: {len(todo)} to go", flush=True)
                with open(path, "a") as f:
                    for n, it in enumerate(todo, 1):
                        t = time.time()
                        try:
                            pred, tr = fn(llm, it["question"])
                        except Exception as e:  # keep going; record the failure
                            pred, tr = "", agent.new_trace() | {"error": repr(e)}
                        tr["wall_s"] = time.time() - t
                        rec = {
                            "id": it["id"], "dataset": ds, "model": model, "strategy": strat,
                            "params_b": llm.params_b, "model_gb": round(llm.file_gb, 2),
                            "slice": it.get("slice"), "question": it["question"], "answers": it["answers"],
                            "pred": pred, "correct": scoring.accuracy(pred, it["answers"]),
                            "f1": scoring.f1(pred, it["answers"]),
                            "ctx_has_answer": scoring.context_has_answer(tr.get("context", ""), it["answers"])
                            if strat != "closed_book" else None,
                            **tr,
                        }
                        f.write(json.dumps(rec, ensure_ascii=False) + "\n")
                        f.flush()
                        mark = "✓" if rec["correct"] else "✗"
                        print(f"  [{n}/{len(todo)}] {mark} {tr['wall_s']:.1f}s  {it['question'][:60]!r} -> {pred[:50]!r}",
                              flush=True)


if __name__ == "__main__":
    sys.exit(main())

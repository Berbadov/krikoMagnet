"""Run coding strategies over a seeded, library-stratified GitChameleon sample.

  python -m coding.bench_code --n 100 --conditions granite4.2-3b-think:closed,granite4.2-3b:rag_text,...
(`-think`: thinking on, the default; plain `granite4.2-3b`: thinking off)
Resumable: results/raw/<model>__<strategy>.jsonl, finished ids skipped.
"""
from __future__ import annotations

import argparse
import json
import os
import random
import time
from collections import defaultdict

HERE = os.path.dirname(os.path.abspath(__file__))
RAW = os.environ.get("CODE_RAW", os.path.join(HERE, "results", "raw"))
DEFAULT = ",".join(f"granite4.2-3b-think:{s}" for s in ("closed", "repair", "rag_text", "rag_kv", "agent",
                                                                 "oracle"))


def sample(n: int, seed: int = 11) -> list[dict]:
    probs = [json.loads(l) for l in open(os.path.join(HERE, "data", "gitchameleon.jsonl"))]
    by = defaultdict(list)
    for p in probs:
        by[p["library"]].append(p)
    rng = random.Random(seed)
    for v in by.values():
        rng.shuffle(v)
    # proportional allocation, at least one per library
    total = len(probs)
    quota = {k: max(1, round(n * len(v) / total)) for k, v in by.items()}
    while sum(quota.values()) > n:
        quota[max(quota, key=quota.get)] -= 1
    while sum(quota.values()) < n:
        quota[max(by, key=lambda k: len(by[k]) - quota[k])] += 1
    out = [p for k in sorted(by) for p in by[k][:quota[k]]]
    return sorted(out, key=lambda p: int(p["example_id"]))


def load(path: str) -> dict:
    if not os.path.exists(path):
        return {}
    return {json.loads(l)["id"]: json.loads(l) for l in open(path) if l.strip()}


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--n", type=int, default=100)
    ap.add_argument("--conditions", default=DEFAULT)
    ap.add_argument("--ids", default="", help="comma-separated example ids: run only these from the sample")
    args = ap.parse_args()
    import magnet_client as magnet
    from coding.agent_code import Coder

    conds = [c.split(":") for c in args.conditions.split(",")]
    if any(s != "closed" for _, s in conds):
        magnet.ensure_server()
        magnet.check_fetch_route()
    os.makedirs(RAW, exist_ok=True)
    probs = sample(args.n)
    if args.ids:
        probs = [p for p in probs if str(p["example_id"]) in set(args.ids.split(","))]
    for model in dict.fromkeys(m for m, _ in conds):
        coder = None
        for m, strat in conds:
            if m != model:
                continue
            path = os.path.join(RAW, f"{model}__{strat}.jsonl")
            done = load(path)
            todo = [p for p in probs if str(p["example_id"]) not in done]
            if not todo:
                continue
            coder = coder or Coder(model)
            src = {"agent": "rag_text", "repair": "closed", "verify": "closed"}.get(strat)
            drafts = load(os.path.join(RAW, f"{model}__{src}.jsonl")) if src else {}
            print(f"== {model}:{strat}: {len(todo)} to go", flush=True)
            with open(path, "a") as f:
                for i, p in enumerate(todo, 1):
                    pid = str(p["example_id"])
                    try:
                        rec = coder.run(strat, p, draft=drafts.get(pid))
                    except Exception as e:
                        rec = {"passed": False, "error": f"harness: {e!r}", "wall_s": 0.0, "llm_s": 0.0,
                               "retrieval_s": 0.0}
                    rec.update(id=pid, model=model, strategy=strat, library=p["library"], version=p["version"],
                               type_of_change=p["type_of_change"])
                    f.write(json.dumps(rec) + "\n")
                    f.flush()
                    print(f"  [{i}/{len(todo)}] {'PASS' if rec['passed'] else 'fail'} {rec.get('wall_s', 0):5.1f}s "
                          f"{p['library']}=={p['version']} #{pid}"
                          + (f" issues={len(rec.get('issues', []))}" if strat in ('agent', 'repair', 'verify') else "")
                          + (f" turns={rec.get('turns')} searches={rec.get('searches')}" if strat == 'harness' else ""),
                          flush=True)


if __name__ == "__main__":
    main()

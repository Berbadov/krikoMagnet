"""Fixed, seeded QA samples written to agent/data/*.jsonl (committed for reproducibility).

popqa    - long-tail entity facts (Mallen et al. 2023); stratified by subject popularity
nq       - Natural Questions open (head knowledge, Google queries)
hotpotqa - multi-hop questions (bridge + comparison), distractor dev set
"""
from __future__ import annotations

import json
import os
import random

DATA = os.path.join(os.path.dirname(os.path.abspath(__file__)), "data")


def pop_bucket(p: int) -> str:
    return "tail(<1k)" if p < 1000 else ("torso(1k-10k)" if p < 10000 else "head(>10k)")


def build(n: int, seed: int = 7) -> None:
    from datasets import load_dataset

    os.makedirs(DATA, exist_ok=True)
    rng = random.Random(seed)

    ds = load_dataset("akariasai/PopQA", split="test")
    buckets: dict[str, list] = {}
    for row in ds:
        buckets.setdefault(pop_bucket(row["s_pop"]), []).append(row)
    per = n // 3
    items = []
    for b in sorted(buckets):
        for row in rng.sample(buckets[b], per):
            items.append({"id": f"popqa-{row['id']}", "question": row["question"],
                          "answers": json.loads(row["possible_answers"]),
                          "pop": row["s_pop"], "slice": b, "prop": row["prop"]})
    _write("popqa", items)

    ds = load_dataset("google-research-datasets/nq_open", "nq_open", split="validation")
    idx = rng.sample(range(len(ds)), n)
    _write("nq", [{"id": f"nq-{i}", "question": ds[i]["question"], "answers": ds[i]["answer"], "slice": "all"} for i in idx])

    ds = load_dataset("hotpotqa/hotpot_qa", "distractor", split="validation")
    idx = rng.sample(range(len(ds)), n)
    _write("hotpotqa", [{"id": f"hp-{ds[i]['id']}", "question": ds[i]["question"], "answers": [ds[i]["answer"]],
                         "slice": ds[i]["type"]} for i in idx])


def _write(name: str, items: list) -> None:
    with open(os.path.join(DATA, f"{name}.jsonl"), "w") as f:
        for it in items:
            f.write(json.dumps(it, ensure_ascii=False) + "\n")
    print(f"wrote {len(items)} -> data/{name}.jsonl")


def load(name: str, limit: int | None = None) -> list[dict]:
    with open(os.path.join(DATA, f"{name}.jsonl")) as f:
        items = [json.loads(l) for l in f]
    if limit and limit < len(items):
        if name == "popqa":  # keep the popularity strata balanced when truncating
            by: dict[str, list] = {}
            for it in items:
                by.setdefault(it["slice"], []).append(it)
            per = max(1, limit // len(by))
            items = [it for b in sorted(by) for it in by[b][:per]]
        else:
            items = items[:limit]
    return items


if __name__ == "__main__":
    import sys

    build(int(sys.argv[1]) if len(sys.argv) > 1 else 150)

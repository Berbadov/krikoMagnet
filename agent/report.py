"""Aggregate results/raw/*.jsonl into results/REPORT.md and results/summary.json."""
from __future__ import annotations

import glob
import json
import os
import random
import statistics as st
from collections import defaultdict

import scoring

HERE = os.path.dirname(os.path.abspath(__file__))
RES = os.path.join(HERE, "results")

LABEL = {
    ("gemma2-2b", "closed_book"): "Gemma-2 2B, no retrieval",
    ("gemma2-2b", "naive_rag"): "Gemma-2 2B + naive Magnet (1 search, top-3 pages)",
    ("gemma2-2b", "magnet_agent"): "**Gemma-2 2B + Magnet agent (heavy retrieval)**",
    ("qwen2.5-7b", "closed_book"): "Qwen2.5 7B, no retrieval",
    ("qwen2.5-14b", "closed_book"): "Qwen2.5 14B, no retrieval",
    ("qwen2.5-7b", "magnet_agent"): "Qwen2.5 7B + Magnet agent",
}
ORDER = list(LABEL)


def ci(xs: list[float], iters: int = 2000, seed: int = 0) -> tuple[float, float]:
    if not xs:
        return (0.0, 0.0)
    rng = random.Random(seed)
    n = len(xs)
    means = sorted(sum(rng.choice(xs) for _ in range(n)) / n for _ in range(iters))
    return means[int(0.025 * iters)], means[int(0.975 * iters)]


def pct(xs: list[float], q: float) -> float:
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(q * len(xs)))] if xs else 0.0


def load() -> dict:
    rows = defaultdict(list)
    for p in glob.glob(os.path.join(RES, "raw", "*.jsonl")):
        with open(p) as f:
            for l in f:
                if l.strip():
                    r = json.loads(l)
                    # re-score from the saved prediction so every condition uses the same scorer
                    r["correct"] = scoring.accuracy(r["pred"], r["answers"])
                    r["f1"] = scoring.f1(r["pred"], r["answers"])
                    if r["strategy"] != "closed_book":
                        r["ctx_has_answer"] = scoring.context_has_answer(r.get("context", ""), r["answers"])
                    rows[(r["model"], r["strategy"], r["dataset"])].append(r)
    return rows


def paired_delta(a: list[dict], b: list[dict]) -> tuple[float, float, float, int]:
    """Accuracy of a minus b on shared ids, with a paired bootstrap CI."""
    bi = {r["id"]: r for r in b}
    pairs = [(float(r["correct"]), float(bi[r["id"]]["correct"])) for r in a if r["id"] in bi]
    if not pairs:
        return 0, 0, 0, 0
    d = [x - y for x, y in pairs]
    lo, hi = ci(d)
    return sum(d) / len(d), lo, hi, len(d)


def main() -> None:
    rows = load()
    datasets = [d for d in ["popqa", "nq", "hotpotqa"] if any(k[2] == d for k in rows)]
    conds = [c for c in ORDER if any((c[0], c[1], d) in rows for d in datasets)]
    conds += sorted({(k[0], k[1]) for k in rows} - set(conds))
    summary: dict = {}
    md = ["# Small model + heavy retrieval: benchmark report", ""]

    # ---- headline accuracy table
    md += ["## Accuracy (answer-in-prediction, 95% bootstrap CI)", "",
           "| System | Params | " + " | ".join(datasets) + " | Avg |",
           "|---|---|" + "---|" * (len(datasets) + 1)]
    for c in conds:
        cells, accs = [], []
        params = None
        for d in datasets:
            rs = rows.get((c[0], c[1], d), [])
            if not rs:
                cells.append("–")
                continue
            params = rs[0]["params_b"]
            xs = [float(r["correct"]) for r in rs]
            a = sum(xs) / len(xs)
            lo, hi = ci(xs)
            accs.append(a)
            cells.append(f"{a:.1%} [{lo:.0%}–{hi:.0%}] (n={len(xs)})")
            summary.setdefault(f"{c[0]}:{c[1]}", {})[d] = {
                "acc": a, "ci": [lo, hi], "n": len(xs),
                "f1": st.mean(r["f1"] for r in rs),
            }
        avg = f"{st.mean(accs):.1%}" if len(accs) == len(datasets) else "–"
        md.append(f"| {LABEL.get(c, c[0] + ' ' + c[1])} | {params}B | " + " | ".join(cells) + f" | {avg} |")

    # ---- paired comparisons vs the agent
    agent_key = ("gemma2-2b", "magnet_agent")
    md += ["", "## Paired difference: 2B + Magnet agent minus each baseline", "",
           "Same questions, paired bootstrap 95% CI. Positive = the small retrieval agent wins.", "",
           "| Baseline | " + " | ".join(datasets) + " |", "|---|" + "---|" * len(datasets)]
    for c in conds:
        if c == agent_key:
            continue
        cells = []
        for d in datasets:
            a, b = rows.get(agent_key + (d,), []), rows.get(c + (d,), [])
            m, lo, hi, n = paired_delta(a, b)
            cells.append(f"{m:+.1%} [{lo:+.0%}, {hi:+.0%}]" if n else "–")
        md.append(f"| {LABEL.get(c, str(c))} | " + " | ".join(cells) + " |")

    # ---- slices
    md += ["", "## Slices", ""]
    for d, title in [("popqa", "PopQA by subject popularity (Wikipedia page views/month)"),
                     ("hotpotqa", "HotpotQA by question type")]:
        if d not in datasets:
            continue
        slices = sorted({r["slice"] for c in conds for r in rows.get(c + (d,), [])})
        md += [f"### {title}", "", "| System | " + " | ".join(slices) + " |", "|---|" + "---|" * len(slices)]
        for c in conds:
            rs = rows.get(c + (d,), [])
            if not rs:
                continue
            cells = []
            for s in slices:
                xs = [float(r["correct"]) for r in rs if r["slice"] == s]
                cells.append(f"{sum(xs)/len(xs):.0%} (n={len(xs)})" if xs else "–")
            md.append(f"| {LABEL.get(c, str(c))} | " + " | ".join(cells) + " |")
        md.append("")

    # ---- retrieval diagnostics
    md += ["## Retrieval diagnostics", "",
           "*Answer in context* = a gold answer string appears verbatim in the passages given to the "
           "reader (yes/no questions excluded). *Reader yield* = accuracy on those questions: how often "
           "the 2B reader turns good evidence into the right answer.", "",
           "| System | Dataset | Answer in context | Reader yield | Accuracy when not in context | Magnet searches / q | Follow-up rate |",
           "|---|---|---|---|---|---|---|"]
    for c in conds:
        if c[1] == "closed_book":
            continue
        for d in datasets:
            rs = rows.get(c + (d,), [])
            if not rs:
                continue
            judged = [r for r in rs if r["ctx_has_answer"] is not None]
            hit = [r for r in judged if r["ctx_has_answer"]]
            miss = [r for r in judged if not r["ctx_has_answer"]]
            rec = len(hit) / len(judged) if judged else 0
            yld = sum(r["correct"] for r in hit) / len(hit) if hit else 0
            mis = sum(r["correct"] for r in miss) / len(miss) if miss else 0
            ns = st.mean(len(r["searches"]) for r in rs)
            fu = sum(1 for r in rs if r.get("follow_up")) / len(rs)
            md.append(f"| {LABEL.get(c, str(c))} | {d} | {rec:.0%} | {yld:.0%} | {mis:.0%} | {ns:.1f} | {fu:.0%} |")
            summary.setdefault(f"{c[0]}:{c[1]}", {}).setdefault(d, {})["ctx_recall"] = rec

    # ---- cost / latency
    md += ["", "## Cost and latency per question (this machine: 4 vCPU, no GPU)", "",
           "| System | Model file | Wall p50 / p90 (s) | LLM s (mean) | Retrieval s (mean) | Rerank s (mean) | Prompt tok (mean) | LLM calls | Errors |",
           "|---|---|---|---|---|---|---|---|---|"]
    for c in conds:
        rs = [r for d in datasets for r in rows.get(c + (d,), [])]
        if not rs:
            continue
        w = [r["wall_s"] for r in rs]
        md.append(
            f"| {LABEL.get(c, str(c))} | {rs[0]['model_gb']} GB | {pct(w, .5):.1f} / {pct(w, .9):.1f} | "
            f"{st.mean(r['llm_s'] for r in rs):.1f} | {st.mean(r['retrieval_s'] for r in rs):.1f} | "
            f"{st.mean(r['rerank_s'] for r in rs):.1f} | {st.mean(r['prompt_tokens'] for r in rs):.0f} | "
            f"{st.mean(r['llm_calls'] for r in rs):.1f} | {sum(1 for r in rs if r.get('error'))} |")

    os.makedirs(RES, exist_ok=True)
    with open(os.path.join(RES, "REPORT.md"), "w") as f:
        f.write("\n".join(md) + "\n")
    with open(os.path.join(RES, "summary.json"), "w") as f:
        json.dump(summary, f, indent=2)
    print("\n".join(md))


if __name__ == "__main__":
    main()

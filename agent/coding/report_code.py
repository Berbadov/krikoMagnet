"""coding/results/raw/*.jsonl -> coding/results/REPORT.md + summary.json"""
from __future__ import annotations

import glob
import json
import os
import random
import statistics as st
from collections import defaultdict

HERE = os.path.dirname(os.path.abspath(__file__))
RES = os.path.join(HERE, "results")
LABEL = {
    "granite4.2-3b:closed": "Granite 4.2 3B, no docs",
    "granite4.2-3b:rag_text": "3B + Magnet docs (prompt text)",
    "granite4.2-3b:rag_kv": "3B + Magnet docs (KV-cache injection)",
    "granite4.2-3b:agent": "**3B + Magnet docs + API check & repair**",
    "granite4.2-3b:oracle": "3B + benchmark's own doc pages (oracle)",
}
ORDER = list(LABEL)


def ci(xs, iters=4000, seed=0):
    if not xs:
        return 0.0, 0.0
    rng = random.Random(seed)
    n = len(xs)
    m = sorted(sum(rng.choice(xs) for _ in range(n)) / n for _ in range(iters))
    return m[int(.025 * iters)], m[int(.975 * iters)]


def pct(xs, q):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(q * len(xs)))] if xs else 0


def main() -> None:
    runs = {}
    for p in glob.glob(os.path.join(RES, "raw", "*.jsonl")):
        rows = [json.loads(l) for l in open(p) if l.strip()]
        if rows:
            runs[f"{rows[0]['model']}:{rows[0]['strategy']}"] = {r["id"]: r for r in rows}
    keys = [k for k in ORDER if k in runs] + sorted(set(runs) - set(ORDER))
    common = set.intersection(*(set(v) for v in runs.values())) if runs else set()
    md = ["# Coding benchmark: GitChameleon 2.0 (version-pinned Python APIs)", "",
          f"Problems scored by every system: **{len(common)}**. pass@1 means the hidden test passes, "
          "with greedy decoding and thinking off. 95% bootstrap CIs.", "",
          "| System | pass@1 | 95% CI | Δ vs 3B no docs (paired) | median wall s | median TTFT s | prompt tokens |",
          "|---|---|---|---|---|---|---|"]
    summ = {}
    base = runs.get("granite4.2-3b:closed", {})
    for k in keys:
        rs = [runs[k][i] for i in common]
        xs = [float(r["passed"]) for r in rs]
        a = sum(xs) / len(xs) if xs else 0
        lo, hi = ci(xs) if xs else (0, 0)
        if base and k != "granite4.2-3b:closed":
            d = [float(runs[k][i]["passed"]) - float(base[i]["passed"]) for i in common]
            dlo, dhi = ci(d)
            delta = f"{sum(d)/len(d):+.1%} [{dlo:+.0%}, {dhi:+.0%}]"
        else:
            delta = "–"
        wall = [r.get("wall_s", 0) + (r.get("retrieval_s", 0) if r.get("draft_reused") else 0) for r in rs]
        md.append(f"| {LABEL.get(k, k)} | {a:.1%} | {lo:.0%}–{hi:.0%} | {delta} | {pct(wall, .5):.1f} | "
                  f"{pct([r.get('ttft_s', 0) for r in rs], .5):.1f} | {st.mean(r.get('prefill_tokens', 0) or 0 for r in rs):.0f} |")
        summ[k] = {"pass": a, "ci": [lo, hi], "n": len(xs)}

    # KV vs text on identical chunks
    if "granite4.2-3b:rag_kv" in runs and "granite4.2-3b:rag_text" in runs:
        kv, tx = runs["granite4.2-3b:rag_kv"], runs["granite4.2-3b:rag_text"]
        ids = sorted(common)
        same = sum(1 for i in ids if kv[i]["passed"] == tx[i]["passed"])
        both = sum(1 for i in ids if kv[i]["passed"] and tx[i]["passed"])
        kv_only = sum(1 for i in ids if kv[i]["passed"] and not tx[i]["passed"])
        tx_only = sum(1 for i in ids if tx[i]["passed"] and not kv[i]["passed"])
        same_code = sum(1 for i in ids if kv[i].get("code") == tx[i].get("code"))
        md += ["", "## KV-cache injection vs prompt text (same retrieved chunks, same tokens)", "",
               "| | Prompt text | KV injection |", "|---|---|---|",
               f"| pass@1 | {sum(tx[i]['passed'] for i in ids)/len(ids):.1%} | {sum(kv[i]['passed'] for i in ids)/len(ids):.1%} |",
               f"| tokens run through the layers before the 1st output token (mean) | "
               f"{st.mean(tx[i]['prefill_tokens'] for i in ids):.0f} | {st.mean(kv[i]['prefill_tokens'] for i in ids):.0f} |",
               f"| time to first token, median: cold (chunks new to the cache) | {pct([tx[i]['ttft_s'] for i in ids], .5):.1f} s | "
               f"{pct([kv[i]['ttft_s'] for i in ids], .5):.1f} s |",
               f"| time to first token, median: warm (chunks already cached) | (same as cold) | "
               f"{pct([kv[i].get('ttft_warm_s', 0) for i in ids], .5):.1f} s |",
               f"| storage per context token | ~4 bytes of text | {st.mean(kv[i].get('kv_bytes_per_token', 0) for i in ids)/1000:.0f} KB of K/V |",
               "", f"Same pass/fail on {same}/{len(ids)} problems (both pass {both}; only KV passes {kv_only}; "
               f"only text passes {tx_only}). Identical generated code on {same_code}/{len(ids)}."]

    # agent: what the API check found
    if "granite4.2-3b:agent" in runs:
        ag = runs["granite4.2-3b:agent"]
        ids = sorted(common)
        flagged = [i for i in ids if ag[i].get("issues")]
        fixed = [i for i in flagged if ag[i]["passed"]]
        tx = runs.get("granite4.2-3b:rag_text", {})
        newly = [i for i in flagged if ag[i]["passed"] and tx and not tx[i]["passed"]]
        broke = [i for i in flagged if not ag[i]["passed"] and tx and tx[i]["passed"]]
        md += ["", "## API check & repair (agent)", "",
               f"The checker imports the code's API references in the installed library version (never the hidden "
               f"test). It flagged {len(flagged)}/{len(ids)} drafts. After one repair round, {len(fixed)} of those pass: "
               f"{len(newly)} turned from fail to pass, and {len(broke)} turned from pass to fail."]
        ex = [ag[i]["issues"][0] for i in flagged[:5]]
        if ex:
            md += ["", "Examples of findings:", ""] + [f"* {e[:220]}" for e in ex]

    # by library and change type
    for field, title in [("library", "By library"), ("type_of_change", "By type of API change")]:
        groups = defaultdict(list)
        for i in common:
            groups[runs[keys[0]][i][field]].append(i)
        md += ["", f"## {title}", "", "| " + field + " | n | " + " | ".join(LABEL.get(k, k).replace("**", "") for k in keys) + " |",
               "|---|---|" + "---|" * len(keys)]
        for g, ids in sorted(groups.items(), key=lambda x: -len(x[1])):
            md.append(f"| {g} | {len(ids)} | " + " | ".join(f"{sum(runs[k][i]['passed'] for i in ids)/len(ids):.0%}"
                                                         for k in keys) + " |")

    # retrieval diagnostics
    if "granite4.2-3b:rag_text" in runs:
        tx = runs["granite4.2-3b:rag_text"]
        rs = [tx[i] for i in common]
        md += ["", "## Retrieval", "",
               f"* Magnet queries per problem: {st.mean(len(r.get('queries', [])) for r in rs):.1f}. "
               f"Retrieval time median {pct([r.get('retrieval_s', 0) for r in rs], .5):.1f}s, p90 "
               f"{pct([r.get('retrieval_s', 0) for r in rs], .9):.1f}s (polite fetching, ≥1 s per host; cached afterwards)."]
        cache_p = os.path.join(RES, "retrieval_cache.jsonl")
        if os.path.exists(cache_p):
            data = {json.loads(l)["id"]: json.loads(l) for l in open(cache_p) if l.strip()}
            probs = {json.loads(l)["example_id"]: json.loads(l) for l in open(os.path.join(HERE, "data", "gitchameleon.jsonl"))}
            hit = 0
            n = 0
            for i in common:
                gold = [u.split("#")[0].rstrip("/") for u in probs.get(str(i), probs.get(int(i), {})).get("docs", [])]
                got = [u.rstrip("/") for u in data.get(i, {}).get("urls", [])]
                if gold:
                    n += 1
                    hit += any(g.rsplit("/", 1)[-1] in {x.rsplit("/", 1)[-1] for x in got} for g in gold)
            if n:
                md.append(f"* Retrieved a page with the same filename as one of the benchmark's own doc links: {hit}/{n}. "
                          "This is a loose proxy: different versions and pages can hold the same API.")
    os.makedirs(RES, exist_ok=True)
    open(os.path.join(RES, "REPORT.md"), "w").write("\n".join(md) + "\n")
    json.dump(summ, open(os.path.join(RES, "summary.json"), "w"), indent=2)
    print("\n".join(md))


if __name__ == "__main__":
    main()

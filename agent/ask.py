"""Ask the 2B + Magnet agent a question and show what it did.

  python ask.py "Who was the screenwriter for Easy A?"
  python ask.py --model qwen2.5-7b --strategy closed_book "..."
"""
from __future__ import annotations

import argparse
import time

import agent
import llm as llm_mod
import magnet_client as magnet


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("question", nargs="+")
    ap.add_argument("--model", default="gemma2-2b", choices=list(llm_mod.MODELS))
    ap.add_argument("--strategy", default="magnet_agent", choices=list(agent.STRATEGIES))
    args = ap.parse_args()
    q = " ".join(args.question)
    if args.strategy != "closed_book":
        magnet.ensure_server()
        magnet.check_fetch_route()
    m = llm_mod.get(args.model)
    t = time.time()
    ans, tr = agent.STRATEGIES[args.strategy](m, q)
    for s in tr["searches"]:
        if "wiki" in s:
            print(f"  wikipedia  {s['wiki']}  ({s['fetched']} fetched via Magnet)")
        else:
            print(f"  magnet     {s['q']!r}: {s['n']} results {s.get('sources', '')}")
    if tr.get("follow_up"):
        print(f"  follow-up  {tr['follow_up']!r}")
    if tr["context"]:
        print("\n--- evidence given to the model ---\n" + tr["context"][:2000])
    print(f"\nANSWER: {ans}")
    print(f"({time.time() - t:.1f}s: llm {tr['llm_s']:.1f}s, retrieval {tr['retrieval_s']:.1f}s, "
          f"rerank {tr['rerank_s']:.1f}s, {tr['prompt_tokens']} prompt tokens, {tr['llm_calls']} LLM calls)")


if __name__ == "__main__":
    main()

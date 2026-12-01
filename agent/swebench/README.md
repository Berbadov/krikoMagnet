# SWE-bench Lite: Granite 4.2 + Magnet (for you to run)

This was not run in the cloud sandbox: it needs Docker and a GPU to be practical.
`run_swebench.py` only **produces predictions**. The official SWE-bench harness
scores them by running each repo's tests in Docker.

## What the agent does (Agentless-style, suited to small models)

1. **Checkout:** a bare mirror per repo (`~/swe_repos`) and a worktree at the instance's base commit.
2. **Localize:** files named in the issue or traceback come first, then BM25 over path and
   source. The model then picks ≤3 files from the top 15. In a dry run on 8 flask/requests
   issues, the gold file was in the top 15 for 8/8 and in the top 3 for 7/8.
3. **Context:** the most relevant classes and functions of those files, line-numbered, about
   500 lines. Plus **Magnet docs pinned to the repo version** (`sympy==1.12 …`) for repos with
   a docs site in `registry.yaml`.
4. **Edit:** the model writes `SEARCH/REPLACE` blocks. Each must match the file exactly (with a
   whitespace-tolerant fallback), and the file must still compile.
5. **Retry:** up to `--attempts` (default 3), feeding back why the edit didn't apply. The first
   attempt is greedy; later ones sample at T=0.7. The first valid diff is kept.

## Run it

```bash
# 1. Model server (any OpenAI-compatible endpoint; llama.cpp shown)
llama-server -m granite-4.2-8b-Q4_K_M.gguf -c 32768 -ngl 99 --jinja --port 8080
#   (3B: granite-4.2-3b-Q4_K_M.gguf. 30B if you have ~24 GB VRAM: granite-4.2-30b)

# 2. Magnet (repo root): cargo build --release ; the agent starts `magnet serve` itself
cd agent && . .venv/bin/activate && pip install datasets

# 3. Predictions: with Magnet, and the no-docs ablation
export LLM_BASE_URL=http://127.0.0.1:8080/v1 LLM_MODEL=granite-4.2-8b
python swebench/run_swebench.py --out preds_magnet.jsonl
python swebench/run_swebench.py --out preds_nomagnet.jsonl --no-magnet
#   add --thinking to let Granite reason first (slower, usually better)
#   --limit 20 for a quick slice; reruns resume where they stopped

# 4. Official scoring (Docker, ~100 GB disk for images)
pip install swebench
python -m swebench.harness.run_evaluation --dataset_name princeton-nlp/SWE-bench_Lite \
    --predictions_path preds_magnet.jsonl --max_workers 8 --run_id granite-magnet
python -m swebench.harness.run_evaluation --dataset_name princeton-nlp/SWE-bench_Lite \
    --predictions_path preds_nomagnet.jsonl --max_workers 8 --run_id granite-nomagnet
```

`preds_*.jsonl.meta` records, per instance, the chosen files, the top candidates, how much
documentation was used, the attempts and errors, and the time taken.

## What to expect and what to compare

* Report **% resolved** for `magnet` vs `nomagnet` on the same instances, for the same model.
  That difference is Magnet's effect. Also compare the 3B against the 8B.
* For reference, small open models in Agentless-style pipelines score in the single digits to
  low teens of percent on Lite. Large frontier agents score far higher. Don't expect a 3B to
  compete with those; the question is whether retrieval moves it.
* **Docs coverage:** Magnet has version-pinned docs for sympy, scikit-learn, matplotlib,
  pytest, sphinx, requests, flask, xarray, pylint and seaborn. Django (114 of the 300
  instances) has no `searchindex.js`, and astropy's robots.txt disallows crawling. Those two
  run without docs, so read the per-repo split as well as the total.
* Most SWE-bench fixes need understanding the repo itself more than external docs. If Magnet
  helps little here, that's expected. The bigger lever would be indexing the *repo* (symbols,
  call graph) through the same retrieval layer.

## Knobs worth trying

* `--thinking` on the 8B.
* `--attempts 5`.
* Raise the context budget in `code_context` (`budget_lines`) if you have context to spare.

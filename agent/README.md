# Small model + heavy retrieval (Magnet agent prototype)

**Question:** can a 2B model that leans on Kriko Magnet answer factual questions as
well as much bigger models answering from memory?

**Short answer from this prototype:** yes, on entity facts and open-domain questions.
Gemma-2 2B (1.7 GB, CPU) with the Magnet agent beats Qwen2.5 7B and 14B (answering from
memory) by **+20 points on PopQA** and **+18 points on Natural Questions**.
Both gaps have paired 95% CIs that exclude zero. On multi-hop HotpotQA the agent is not
better than the big models, and it is *worse* than a plain single-search setup (details
below).

## How it works

```
question ──► 2B writes 2 search queries ─┬─► Magnet POST /search (live sources, k=5) ──┐
          └► entity spans from question ─┴─► local Wikipedia title index (19.4M titles) │
                                               └─► Magnet POST /fetch (polite, robots.txt)│
                                                                                         ▼
     ~100–400 passages ──► BM25 prefilter (80) ──► bge-small dense + RRF (24) ──► MiniLM cross-encoder ──► best ~500 words
                                                                                         │
            2B reads ──► answer ─────────────────────────────────────────────────────────┤
                     └─► "SEARCH: <query>" ──► one follow-up round (same pipeline) ──► answer
                     └─► abstains ──► falls back to its own closed-book answer
```

The retrieval stack is small: two 20–35M-parameter CPU models and SQLite. Most of
the compute goes into finding the right 500 words, not reading 20 pages.

| File | What it does |
|---|---|
| [agent.py](agent.py) | the three strategies: `closed_book`, `naive_rag`, `magnet_agent` |
| [retrieval.py](retrieval.py) | page cleaning, chunking, BM25 + dense + cross-encoder rerank |
| [wiki_index.py](wiki_index.py) | local Wikipedia title index built from the official dump |
| [magnet_client.py](magnet_client.py) | starts/uses `magnet serve`; `/search` and `/fetch` |
| [llm.py](llm.py) | llama.cpp GGUF models (CPU) |
| [bench.py](bench.py) / [report.py](report.py) / [scoring.py](scoring.py) | benchmark runner, report, scorer |
| [ask.py](ask.py) | ask one question and see the trace |

### Change to Magnet

`POST /fetch {"url": ..., "max_chars": 8000}` was added to the server. It does the same
as `magnet fetch` / `magnet_fetch`: robots.txt, at least 1 s per host, fetch cache, and
extraction. It is token-gated like `/search` and accepts http(s) only. Agents use it to read
pages they found elsewhere.

### Why a local Wikipedia index

Magnet's Wikipedia adapter uses `api.wikimedia.org`. From this container's shared IP,
that API returned HTTP 429 after 3 requests, and Magnet's circuit breaker then shut it off.
Wikipedia's `/w/` search is disallowed by robots.txt, but `/wiki/` article pages are
allowed. So entity lookup runs locally on the official title dump (`setup.sh` builds it in
about 3 minutes, 2 GB), and pages are read through Magnet's polite fetcher.

## Quick start

```bash
cd agent && ./setup.sh            # venv, Magnet build, GGUF models, Wikipedia title index
. .venv/bin/activate
python ask.py "Who was the screenwriter for Easy A?"
python bench.py --limit 60        # resumable; results/raw/*.jsonl
python report.py                  # results/REPORT.md
```

## Benchmark

* **Data:** seeded samples in [data/](data/), 60 questions per set:
  * [PopQA](https://huggingface.co/datasets/akariasai/PopQA): long-tail entity facts, 20 each from head, torso and tail popularity.
  * [NQ-open](https://huggingface.co/datasets/google-research-datasets/nq_open): real Google questions.
  * [HotpotQA](https://huggingface.co/datasets/hotpotqa/hotpot_qa): multi-hop questions, distractor dev set.
* **Systems:** the same short-answer prompt everywhere, greedy decoding, 48-token cap, Q4_K_M GGUF, 4 vCPU and no GPU.
* **Metric:** a gold answer appears in the prediction (PopQA/NQ convention). A short prediction
  inside a multi-token gold also counts ("James Bond" for "Commander James Bond RN").
  Scores are recomputed from the saved predictions, so every system uses the same scorer.
  CIs are 95% bootstrap.

### Accuracy

| System | Params / file | PopQA | NQ | HotpotQA | Avg |
|---|---|---|---|---|---|
| Gemma-2 2B, no retrieval | 2.6B / 1.7 GB | 16.7% | 26.7% | 23.3% | 22.2% |
| Gemma-2 2B + naive Magnet (1 search, top-3 pages) | 2.6B / 1.7 GB | 35.0% | 30.0% | **43.3%** | 36.1% |
| **Gemma-2 2B + Magnet agent** | 2.6B / 1.7 GB | **43.3%** | **43.3%** | 31.7% | **39.4%** |
| Qwen2.5 7B, no retrieval | 7.6B / 4.7 GB | 20.0% | 30.0% | 21.7% | 23.9% |
| Qwen2.5 14B, no retrieval | 14.8B / 9.0 GB | 23.3% | 25.0% | 25.0% | 24.4% |

### 2B + Magnet agent minus each baseline (same questions, paired 95% CI)

| Baseline | PopQA | NQ | HotpotQA |
|---|---|---|---|
| 2B, no retrieval | **+26.7** [+13, +40] | **+16.7** [+5, +28] | +8.3 [−2, +18] |
| 2B + naive Magnet | +8.3 [0, +17] | **+13.3** [+2, +27] | **−11.7** [−23, −2] |
| 7B, no retrieval | **+23.3** [+8, +40] | +13.3 [0, +28] | +10.0 [−3, +23] |
| 14B, no retrieval | **+20.0** [+7, +35] | **+18.3** [+7, +32] | +6.7 [−5, +18] |

### Where retrieval pays: PopQA by popularity

| System | head (>10k views/mo) | torso (1k–10k) | tail (<1k) |
|---|---|---|---|
| 2B, no retrieval | 40% | 0% | 10% |
| **2B + Magnet agent** | 50% | **35%** | **45%** |
| 7B, no retrieval | 40% | 15% | 5% |
| 14B, no retrieval | 50% | 15% | 5% |

Going from 7B to 14B does not help on rare entities (5% → 5%). Retrieval does (10% → 45%).
On popular entities the 14B and the 2B agent tie at 50%.

### Retrieval diagnostics

| System | Set | Answer in context | Reader yield* | Follow-up rate |
|---|---|---|---|---|
| naive | PopQA / NQ / Hotpot | 45% / 37% / 31% | 78% / 64% / 76% | 0% |
| agent | PopQA / NQ / Hotpot | **57% / 47%** / 31% | 76% / 75% / 59% | 17% / 43% / 50% |

\*Reader yield is accuracy when the gold string is in the context, i.e. how well the 2B
reader uses good evidence. The agent's gains come from retrieval (+10–12 points of answer
recall). The reader turns about 3 in 4 good contexts into a correct answer.

### Cost per question (4 vCPU, no GPU)

| System | p50 / p90 wall | Prompt tokens | LLM calls |
|---|---|---|---|
| 2B, no retrieval | 0.8 / 1.1 s | 46 | 1 |
| 2B + naive Magnet | 12.9 / 19.4 s | 903 | 1 |
| 2B + Magnet agent | 32.4 / 57.6 s | 1389 | 2.5 |
| 7B, no retrieval | 1.3 / 2.0 s | 65 | 1 |
| 14B, no retrieval | 2.6 / 4.9 s | 65 | 1 |

The agent splits its time between the 2B (14 s), polite fetching (14 s, ≥1 s per host by
design) and reranking (9 s). It needs 1.7 GB for the model plus a 2 GB title index, against
9 GB for the 14B. On a GPU, or with a warm fetch cache, most of the latency goes away.

## What didn't work, and what to try next

* **HotpotQA: the agent loses to naive (−11.7).** In 9 of the questions naive got right
  and the agent missed, the reranker picked chunks about one entity and dropped the other.
  Comparisons need both. A naive page lead holds the key facts of both entities. In 6 of
  those 9, the follow-up search drifted ("who plays more instruments"). Fixes to try:
  * always keep each fetched page's lead paragraph in the context;
  * rerank per entity (one slot per entity);
  * let the follow-up name an entity from the passages rather than restate the question.
* **Abstention phrasing:** `"Not found."` slipped past the abstention regex, so it never fell
  back to the closed-book answer. Easy fix.
* **NQ answers are from 2018.** Questions like "how many seasons has Grey's Anatomy been
  on" have stale golds. Retrieval finds today's answer and is scored wrong, so the NQ gain
  is, if anything, understated.
* **Sample size.** 60 per set means wide per-set CIs; the paired deltas are the reliable
  part. `bench.py --limit 150` uses the full committed samples.
* **Big-model ceiling not measured.** A 7B + Magnet agent run would show how much is reader
  quality versus retrieval.
* **Kriko's own domain.** These are general-knowledge sets. A product-QA set (problems,
  recalls, specs) labelled from Magnet's registry sources would test the retrieval agent
  where Kriko actually runs.

Full report: [results/REPORT.md](results/REPORT.md). Per-question traces (queries, pages,
context, prediction, timings): [results/raw/](results/raw/).

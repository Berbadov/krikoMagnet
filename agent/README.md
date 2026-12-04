# Small model + heavy retrieval (Magnet agent prototype)

There are two experiments here:

1. **Coding** (newer): Granite 4.2 3B + Magnet's version-pinned API docs, KV-cache injection, and
   an API-check/repair loop, on GitChameleon 2.0. See [Coding](#coding-granite-42-3b--magnet-docs) below
   and [coding/results/REPORT.md](coding/results/REPORT.md).
2. **Knowledge QA** (first): Gemma-2 2B + Magnet against 7B/14B models answering from memory.

Also here:
* the [SWE-bench Lite harness](swebench/README.md), for you to run on a GPU box;
* the [trained LoRA retrieval-adapter plan](LORA_PLAN.md).

## Coding: Granite 4.2 3B + Magnet docs

**Setup.** [GitChameleon 2.0](https://huggingface.co/datasets/cabbage972/GitChameleon-2.0)
pins every problem to a library version (e.g. `scipy==1.9.2`) and checks it with a hidden test.
* 100 problems, seeded and stratified across 16 libraries.
* Each runs in its own uv venv; 247 of 251 candidate problems pass their reference solution here.
* Granite 4.2 3B Q4_K_M on CPU, greedy decoding, thinking off. Thinking costs 500+ tokens,
  about 70 s per problem on this 4-core box.

| System | pass@1 (n=100) | Δ vs no docs, paired 95% CI | tokens run through the model before the 1st output token | median TTFT |
|---|---|---|---|---|
| 3B, no docs | 34% | – | 161 | 1.8 s |
| 3B + Magnet docs as prompt text | 31% | −3 [−13, +7] | 1128 | 14.3 s |
| 3B + Magnet docs as **KV-cache injection** | 34% | 0 [−10, +9] | **156** | 16.1 s cold / **2.4 s warm** |
| 3B + docs + **API check & repair** | 34% | 0 [−11, +10] | 1128 | 14.3 s |
| 3B + the benchmark's *own* doc pages (oracle) | 31% | −3 [−13, +7] | 1068 | 14.1 s |

**What it means**
* **Docs don't make a 3B write better version-specific code.** That includes perfect docs:
  the oracle condition, using the benchmark authors' own doc links, also scores 31%. Magnet
  retrieval is not the limit. Its docs matched the benchmark's doc pages for 62/100 problems,
  and named the reference solution's API in 62/79 checkable contexts. The limit is a
  non-thinking 3B turning docs into code.
* **Docs shift *which* problems are solved, not how many.**
  * They help: librosa (0% → 20–27%), scipy, scikit-learn, tornado.
  * They hurt: sympy, flask, numpy, pytest, where the model already knew the API and the docs
    distracted it.
  * Wrong-attribute errors roughly double with docs (9 → 17), partly because sympy and librosa
    publish only "latest" docs, not per-version ones.
* **KV-cache injection works at the layer level, with no accuracy loss.** On identical chunks
  and tokens it scored 34% vs 31% for text (85/100 identical pass/fail). It runs 7× fewer
  tokens through the model per query, and warm time-to-first-token is 2.4 s vs 14.3 s. The
  price is storage: **82 KB of K/V per context token** against ~4 bytes of text. Cold, it is no
  faster, since every chunk must be encoded once.
* **The API checker is precise but rarely enough.** It inspects the code against the
  *installed* version: imports, attribute chains, keyword arguments. It never uses the hidden
  test. It flagged 27/100 drafts, e.g. "`flask.send_file()` has no keyword argument
  `filename` in this version; its signature is …". One repair turned 3 failures into passes
  and broke none.

**What would move the number** (in order of expected impact):
1. Thinking on (done, see below).
2. Execution feedback: let the model write and run its own small test, not just the static check.
3. More repair rounds.
4. The trained adapter in [LORA_PLAN.md](LORA_PLAN.md), which targets "prefer the retrieved
   API over memory" directly.

### Thinking on (now the default)

Run on an RTX 3060 Laptop GPU (Ollama, same Q4_K_M weights and rendered prompts, greedy) and
scored in Windows venvs. Scoring parity with the Linux runs was checked: re-scoring the saved CPU
outputs here gives the identical 34 and 31 passes. Four librosa 0.6 problems are excluded
because their reference solutions need an audio backend.

| | pass | median tokens | median time |
|---|---|---|---|
| 83 problems, thinking off | 31 | 102 | 2.5 s |
| 83 problems, thinking on (4096-token budget, as first wired up) | 31 | 2806 | 60 s |

Thinking on solved 10 problems that thinking off missed, and missed 10 that thinking off solved.
Two fixes target its failures:
* **Budget forcing.** 24/83 thoughts never closed `</think>` within 4096 tokens, so the
  model wrote no answer; most of its 17 SyntaxErrors came from this. Now a thought that
  hits the budget is closed and the model answers from it. 3 of the 24 then pass.
* **API check + thinking repair (`repair` strategy).** The checker flagged 28/83 thinking
  drafts, all of them failing ones, none of the passing ones. It now also searches submodules
  (`librosa.mel_spectrogram` → "it exists as: librosa.feature.melspectrogram"). One
  thinking repair round fixed 5 of the 8 API-mistake drafts.

On a seeded random dev set of 10 (`#64 71 123 151 215 228 242 256 263 281`):

| | pass |
|---|---|
| thinking off | 4/10 |
| thinking on, as first wired up | 5/10 |
| + budget forcing | 6/10 |
| **+ API check & thinking repair** | **7/10** |

These numbers are small. The full 96-problem run of the new pipeline has not been done yet.

### Magnet-first harness (`harness` strategy, `coding/harness.py`)

The model reasons; Magnet supplies the facts. It is a multi-turn loop with native Granite tool
calls and thinking on in every turn:
* `search_docs(query)` is a version-pinned Magnet lookup, ranked by the symbol asked about.
  Results from unpinned (`latest`) docs are labelled, and "added in version X" notes are
  compared with the pinned version.
* `check_code(code)` runs syntax checks, the API checker (missing names, submodule hints,
  wrong keywords, deprecations) and mypy, all against the installed version.

The model is told to look up every API, to trust docs over memory and the checker over docs,
and to implement missing features itself. An answer given before any lookup is sent back
once. Every answer is checked, and findings come back as a new turn. Full per-turn
transcripts are saved.

On a seeded random 10 plus 3 hard problems (none of the 3 solved in 7–13 earlier attempts),
llama.cpp on an RTX 3060 Laptop, thinking on in every row:

| | random 10 | hard 3 | total |
|---|---|---|---|
| no docs | 6/10 | 0/3 | 6/13 |
| Magnet docs in the prompt | 5/10 | 1/3 | 6/13 |
| harness, first version | 5/10 | 1/3 | 6/13 |
| **harness, after the fixes below** | **8/10** | **2/3** | **10/13** |

The traces drove the fixes:
* Magnet sent package-pinned queries to unrelated indexed sites: rtings TV pages for
  `scikit-learn==1.1 SimpleImputer`, iFixit for a pandas query. These queries now stay on
  docs and code sites (`src/discover.rs`).
* `sympy.ntheory.generate.primepi` is deprecated in 1.13, and the test fails on the
  warning. The checker now reads deprecation notices from the installed docstrings, with
  0 false alarms over 214 saved drafts.

The 3 remaining failures (librosa chirp and pYIN, Pillow soft light) ask for features the
pinned version does not have yet. The model now implements them itself, but the hidden
tests compare against the library's exact output. Showing it the newer version's source
(which the docs link to) is the next step.

`extract_code` also no longer re-attaches the starting code when the model rewrites a
partial last line (66/100 problems end mid-statement); the function's `def` line is the anchor.

GPU / Windows run, from `agent/`: `LLM_BACKEND=ollama` (or `llamaserver` against
`llama-server -m <gguf> -ngl 99`, about 25% faster on the 3060), plus `GC_ENVS`, `PY37` and
`CODE_RAW`. Then
`python -m coding.bench_code --conditions granite4.2-3b-think:closed,granite4.2-3b-think:repair`
(add `--ids 64,71,...` for a subset). `granite4.2-3b` without `-think` is thinking off.

**How the coder reaches Magnet (MCP).** The agent talks to `magnet mcp` over stdio through
`coding/mcp_client.py`, not to a separate HTTP server: the process that owns the registry,
the index and the fetch cache answers the tools directly, and the same surface works for any
MCP client. One server per process, requests matched by JSON-RPC id, so the benchmark's
parallel retrieval calls share it. `magnet_search` gained `include_text` for this: a coder
needs the page text, not a 280-character snippet. `MAGNET_TRANSPORT=http` switches back to
POST /search for comparison with the earlier runs. The harness exposes three tools —
`search_docs` (version-pinned docs), `fetch_page` (one page in full, when a passage is cut
off) and `check_code` (the installed version's API + mypy).

`cd agent && python coding/smoke_mcp.py` checks the whole path without a model: handshake,
tool list, pinned docs with text, a page fetch, and a scripted model driving the tool loop
through `search_docs` and `fetch_page`.

**Magnet changes for coding** (in `src/docs.rs`, `registry.yaml`):
* A new `sphinx_index` adapter. It reads each library's static Sphinx `searchindex.js` for the
  *exact pinned version* (`scipy==1.9.2 …` → docs.scipy.org/doc/scipy-1.9.2/). It ranks
  pages and API objects by stems, camelCase/snake_case words and dotted names, and maps
  aliases (`np.prod` → `numpy.prod`). There is no search API and robots.txt is respected.
* 20 library doc sites; queries naming a package route only to docs and code sources.

**Known issue:** process memory grows by about 0.7 GB per problem when reranking large doc
pages. I suspect the ONNX runtime's memory arena in the fastembed rerankers (it keeps
buffers per input shape). The oracle run was restarted in chunks to stay under 15 GB. For
long-running use, cap the passage length or disable the CPU memory arena.

Run: `python -m coding.gitchameleon build-envs && python -m coding.gitchameleon validate`,
then `python -m coding.bench_code --n 100` and `python -m coding.report_code`.

---

## Knowledge QA: Gemma-2 2B + Magnet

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

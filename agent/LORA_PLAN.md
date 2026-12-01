# Plan: a trained retrieval adapter for Granite 4.2 (LoRA + retrieval attention)

Status: **plan only, not built.** The cloud sandbox has no GPU. This is the next
"layer-level" step after the KV-cache injection prototype (`coding/kvrag.py`).

## Why train anything

KV-cache injection (built) puts Magnet's documents straight into the model's attention
cache. It's fast, but the model was never trained for it:

* each chunk was encoded alone, so chunks can't attend to each other;
* the model has no learned sense of "this block is reference material, trust it over my memory".

The coding benchmark measures the cost of that (`rag_kv` vs `rag_text` on identical tokens).
A small trained adapter can close the gap and teach the model to *prefer retrieved API facts
over stale parametric memory*. That is exactly the failure GitChameleon exposes.

## Three options, cheapest first

| | What is trained | Inference path | Effort | Expected gain |
|---|---|---|---|---|
| **A. Block-attention LoRA** (recommended first) | LoRA on q/k/v/o (+MLP) of all layers | unchanged: llama.cpp + KV injection; LoRA merged or loaded as a GGUF adapter | 1 GPU-day | recovers the KV-injection loss; teaches doc-grounding |
| B. RAG-grounding LoRA (text) | LoRA, same layers | prompt-text RAG | 1 GPU-day | better use of docs, no speed change |
| C. RETRO-style retrieval cross-attention | new cross-attention blocks every 4th layer + LoRA | needs a custom runtime (not stock llama.cpp) | 1–2 GPU-weeks | largest, riskiest |

Start with **A**: it keeps the fast KV path and stock llama.cpp, since llama.cpp loads LoRA
adapters natively with `--lora` or `llama_adapter_lora_init`.

## A in detail: Block-attention LoRA

**Idea** (as in Block-Attention / TurboRAG): fine-tune with the *same attention mask used at
inference*. Each retrieved chunk attends only to the instruction prefix and itself; the
question and answer attend to everything. The LoRA learns to read independently encoded
blocks, so injected caches behave like full-attention RAG.

**Data:** about 20–50k examples, all built from Magnet.
1. **Version-pinned API tasks.** Mine function signatures, deprecations and changelogs from
   the 16+ Sphinx doc sites Magnet indexes (`searchindex.js` objects + pages). Generate
   (task, docs, solution) triples where the solution is *checked by executing it* in a uv
   venv pinned to that version, using the same machinery as `coding/gitchameleon.py`.
   Prefer tasks where the API changed between versions; those are the ones where retrieval
   must beat memory.
2. **Negatives / distractors.** Mix in chunks from the wrong version or a sibling function,
   so the model learns to check the pin.
3. **Abstention.** Some examples have no relevant chunk; the target says so or falls back
   safely.
4. **Keep it general.** Add ~20% general instruction data, so coding and chat skills don't
   regress.

Hold out every library and version that appears in GitChameleon, to avoid contamination.

**Training**
* Base: `ibm-granite/granite-4.2-3b` (bf16), and then the 8B.
* LoRA r=16, α=32, dropout 0.05, on `q_proj,k_proj,v_proj,o_proj,gate_proj,up_proj,down_proj`.
* Custom 4D attention mask per example: block-diagonal over chunks, causal elsewhere. Chunk
  positions are offset as at inference, so RoPE matches the KV-shift path.
* Thinking off (to match the fast path), lr 1e-4 cosine, 2 epochs, seq 4k, packed.
* 3B: one A100/H100 for about 6–10 h. 8B: about 1 day. QLoRA also fits a 24 GB card at
  roughly 2× the time.
* Stack: `transformers` + `peft`. Pass a custom `attention_mask` of shape
  (B, 1, T, T); flash-attention 2 can't take arbitrary masks, so use SDPA.

**Export:** `convert_lora_to_gguf.py` from llama.cpp produces an adapter GGUF that loads next
to the Q4_K_M base. `KVEngine` needs one change: call `llama_adapter_lora_init` and
`llama_set_adapter_lora` before encoding chunks.

**Evaluation (same harness, nothing new to build)**
* GitChameleon pass@1 for: `rag_text` / `rag_kv` / `rag_kv+LoRA` / `closed+LoRA`. The last one
  checks that the LoRA didn't just memorize APIs.
* The gap `rag_text − rag_kv` should shrink to about 0 with the LoRA.
* SWE-bench Lite % resolved with and without Magnet, using `swebench/`.
* A regression check on a general set (e.g. HumanEval and the earlier PopQA/NQ runs).

## C, for later: retrieval cross-attention

RETRO-style chunked cross-attention lets the model attend to *many more* retrieved chunks
(say 50–100) than fit in context, through a compact memory. It needs new parameters (about
5–10% extra), pretraining-scale data to train well, and a custom inference kernel. Only worth
it if A shows that retrieval quality, not reading, is the bottleneck.

## Risks

* Training data generated from docs can leak into evaluation, so hold out by library and version.
* Block-attention LoRA may hurt full-attention use slightly; ship it as an optional adapter.
* KV storage is about 80 KB per token for the 3B in f16 (measured). A q8_0 KV cache halves
  it; budget disk accordingly if caches are persisted.

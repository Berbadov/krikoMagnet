# Small model + heavy retrieval: benchmark report

## Accuracy (answer-in-prediction, 95% bootstrap CI)

| System | Params | popqa | nq | hotpotqa | Avg |
|---|---|---|---|---|---|
| Gemma-2 2B, no retrieval | 2.6B | 16.7% [8%–27%] (n=60) | 26.7% [15%–38%] (n=60) | 23.3% [13%–35%] (n=60) | 22.2% |
| Gemma-2 2B + naive Magnet (1 search, top-3 pages) | 2.6B | 35.0% [23%–48%] (n=60) | 30.0% [20%–42%] (n=60) | 43.3% [30%–55%] (n=60) | 36.1% |
| **Gemma-2 2B + Magnet agent (heavy retrieval)** | 2.6B | 43.3% [32%–57%] (n=60) | 43.3% [32%–57%] (n=60) | 31.7% [20%–43%] (n=60) | 39.4% |
| Qwen2.5 7B, no retrieval | 7.6B | 20.0% [10%–32%] (n=60) | 30.0% [18%–42%] (n=60) | 21.7% [12%–32%] (n=60) | 23.9% |
| Qwen2.5 14B, no retrieval | 14.8B | 23.3% [13%–35%] (n=60) | 25.0% [15%–37%] (n=60) | 25.0% [15%–37%] (n=60) | 24.4% |

## Paired difference: 2B + Magnet agent minus each baseline

Same questions, paired bootstrap 95% CI. Positive = the small retrieval agent wins.

| Baseline | popqa | nq | hotpotqa |
|---|---|---|---|
| Gemma-2 2B, no retrieval | +26.7% [+13%, +40%] | +16.7% [+5%, +28%] | +8.3% [-2%, +18%] |
| Gemma-2 2B + naive Magnet (1 search, top-3 pages) | +8.3% [+0%, +17%] | +13.3% [+2%, +27%] | -11.7% [-23%, -2%] |
| Qwen2.5 7B, no retrieval | +23.3% [+8%, +40%] | +13.3% [+0%, +28%] | +10.0% [-3%, +23%] |
| Qwen2.5 14B, no retrieval | +20.0% [+7%, +35%] | +18.3% [+7%, +32%] | +6.7% [-5%, +18%] |

## Slices

### PopQA by subject popularity (Wikipedia page views/month)

| System | head(>10k) | tail(<1k) | torso(1k-10k) |
|---|---|---|---|
| Gemma-2 2B, no retrieval | 40% (n=20) | 10% (n=20) | 0% (n=20) |
| Gemma-2 2B + naive Magnet (1 search, top-3 pages) | 50% (n=20) | 35% (n=20) | 20% (n=20) |
| **Gemma-2 2B + Magnet agent (heavy retrieval)** | 50% (n=20) | 45% (n=20) | 35% (n=20) |
| Qwen2.5 7B, no retrieval | 40% (n=20) | 5% (n=20) | 15% (n=20) |
| Qwen2.5 14B, no retrieval | 50% (n=20) | 5% (n=20) | 15% (n=20) |

### HotpotQA by question type

| System | bridge | comparison |
|---|---|---|
| Gemma-2 2B, no retrieval | 15% (n=48) | 58% (n=12) |
| Gemma-2 2B + naive Magnet (1 search, top-3 pages) | 35% (n=48) | 75% (n=12) |
| **Gemma-2 2B + Magnet agent (heavy retrieval)** | 25% (n=48) | 58% (n=12) |
| Qwen2.5 7B, no retrieval | 15% (n=48) | 50% (n=12) |
| Qwen2.5 14B, no retrieval | 17% (n=48) | 58% (n=12) |

## Retrieval diagnostics

*Answer in context* = a gold answer string appears verbatim in the passages given to the reader (yes/no questions excluded). *Reader yield* = accuracy on those questions: how often the 2B reader turns good evidence into the right answer.

| System | Dataset | Answer in context | Reader yield | Accuracy when not in context | Magnet searches / q | Follow-up rate |
|---|---|---|---|---|---|---|
| Gemma-2 2B + naive Magnet (1 search, top-3 pages) | popqa | 45% | 78% | 0% | 2.0 | 0% |
| Gemma-2 2B + naive Magnet (1 search, top-3 pages) | nq | 37% | 64% | 11% | 2.0 | 0% |
| Gemma-2 2B + naive Magnet (1 search, top-3 pages) | hotpotqa | 31% | 76% | 24% | 2.0 | 0% |
| **Gemma-2 2B + Magnet agent (heavy retrieval)** | popqa | 57% | 76% | 0% | 3.3 | 17% |
| **Gemma-2 2B + Magnet agent (heavy retrieval)** | nq | 47% | 75% | 16% | 3.9 | 43% |
| **Gemma-2 2B + Magnet agent (heavy retrieval)** | hotpotqa | 31% | 59% | 13% | 4.0 | 50% |

## Cost and latency per question (this machine: 4 vCPU, no GPU)

| System | Model file | Wall p50 / p90 (s) | LLM s (mean) | Retrieval s (mean) | Rerank s (mean) | Prompt tok (mean) | LLM calls | Errors |
|---|---|---|---|---|---|---|---|---|
| Gemma-2 2B, no retrieval | 1.71 GB | 0.8 / 1.1 | 0.8 | 0.0 | 0.0 | 46 | 1.0 | 0 |
| Gemma-2 2B + naive Magnet (1 search, top-3 pages) | 1.71 GB | 12.9 / 19.4 | 7.9 | 5.2 | 0.0 | 903 | 1.0 | 0 |
| **Gemma-2 2B + Magnet agent (heavy retrieval)** | 1.71 GB | 32.4 / 57.6 | 14.2 | 13.5 | 9.3 | 1389 | 2.5 | 1 |
| Qwen2.5 7B, no retrieval | 4.68 GB | 1.3 / 2.0 | 1.4 | 0.0 | 0.0 | 65 | 1.0 | 0 |
| Qwen2.5 14B, no retrieval | 8.99 GB | 2.6 / 4.9 | 3.0 | 0.0 | 0.0 | 65 | 1.0 | 0 |

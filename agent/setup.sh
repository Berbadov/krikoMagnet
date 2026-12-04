#!/usr/bin/env bash
# One-time setup for the small-model + Magnet agent prototype (CPU only).
set -euo pipefail
cd "$(dirname "$0")"
MODELS_DIR="${MODELS_DIR:-$HOME/models}"

python3 -m venv .venv && . .venv/bin/activate
pip install -q --upgrade pip
pip install -q -r requirements.txt --extra-index-url https://abetlen.github.io/llama-cpp-python/whl/cpu

# Magnet (Rust) with POST /fetch
(cd .. && cargo build --release)

# Models (Q4_K_M GGUF). The 7B/14B are only needed for the closed-book baselines.
mkdir -p "$MODELS_DIR"
hf download bartowski/gemma-2-2b-it-GGUF gemma-2-2b-it-Q4_K_M.gguf --local-dir "$MODELS_DIR"
if [ "${BASELINES:-1}" = 1 ]; then
  hf download bartowski/Qwen2.5-7B-Instruct-GGUF Qwen2.5-7B-Instruct-Q4_K_M.gguf --local-dir "$MODELS_DIR"
  hf download bartowski/Qwen2.5-14B-Instruct-GGUF Qwen2.5-14B-Instruct-Q4_K_M.gguf --local-dir "$MODELS_DIR"
fi

# Local Wikipedia title index from the official dump (~110 MB download, ~2 GB SQLite, ~3 min)
if [ ! -f data/wiki_titles.sqlite ]; then
  curl -L -o /tmp/enwiki-titles.gz https://dumps.wikimedia.org/enwiki/latest/enwiki-latest-all-titles-in-ns0.gz
  python wiki_index.py build /tmp/enwiki-titles.gz
fi
echo "ready: . .venv/bin/activate && python ask.py 'Who was the screenwriter for Easy A?'"

"""Local GGUF models via llama.cpp (CPU). One loaded model at a time."""
from __future__ import annotations

import os
import time

MODELS_DIR = os.environ.get("MODELS_DIR", "/home/user/models")

MODELS = {
    # name: (gguf file, params in billions)
    "gemma2-2b": ("gemma-2-2b-it-Q4_K_M.gguf", 2.6),
    "qwen2.5-7b": ("Qwen2.5-7B-Instruct-Q4_K_M.gguf", 7.6),
    "qwen2.5-14b": ("Qwen2.5-14B-Instruct-Q4_K_M.gguf", 14.8),
}

_loaded: dict = {}


class LLM:
    def __init__(self, name: str, n_ctx: int = 4096):
        from llama_cpp import Llama

        fname, self.params_b = MODELS[name]
        self.name = name
        self.path = os.path.join(MODELS_DIR, fname)
        self.file_gb = os.path.getsize(self.path) / 1e9
        self.m = Llama(
            self.path,
            n_ctx=n_ctx,
            n_threads=int(os.environ.get("LLM_THREADS", os.cpu_count() or 4)),
            n_batch=512,
            verbose=False,
        )

    def chat(self, user: str, max_tokens: int = 48, system: str | None = None) -> dict:
        msgs = []
        # Gemma's chat template has no system role: fold it into the user turn.
        if system:
            user = system + "\n\n" + user
        msgs.append({"role": "user", "content": user})
        t = time.time()
        r = self.m.create_chat_completion(msgs, max_tokens=max_tokens, temperature=0.0)
        return {
            "text": r["choices"][0]["message"]["content"].strip(),
            "prompt_tokens": r["usage"]["prompt_tokens"],
            "completion_tokens": r["usage"]["completion_tokens"],
            "llm_s": time.time() - t,
        }

    def count_tokens(self, text: str) -> int:
        return len(self.m.tokenize(text.encode(), add_bos=False))


def get(name: str) -> LLM:
    if name not in _loaded:
        _loaded.clear()  # free the previous model's RAM first
        _loaded[name] = LLM(name)
    return _loaded[name]

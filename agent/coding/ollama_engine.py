"""Text-mode engine backed by a local Ollama server (uses its GPU runner).

Same prompts as KVEngine: the jinja chat template is read from the model's GGUF and
rendered by the Prompter; Ollama receives the result verbatim (raw mode, greedy).
KV-cache injection (rag_kv) is not available on this backend.
"""
from __future__ import annotations

import json
import os
import subprocess
import time

import requests

OLLAMA_URL = os.environ.get("OLLAMA_URL", "http://127.0.0.1:11434")
OLLAMA_MODEL = os.environ.get("OLLAMA_MODEL", "granite4.2:3b")


class OllamaEngine:
    def __init__(self, model: str = OLLAMA_MODEL, n_ctx: int = 8192):
        self.model, self.n_ctx, self.prefix = model, n_ctx, ""

    def chat_template(self) -> str:
        from gguf import GGUFReader

        out = subprocess.run(["ollama", "show", self.model, "--modelfile"], capture_output=True, text=True).stdout
        blob = next(l.split(" ", 1)[1].strip() for l in out.splitlines() if l.startswith("FROM "))
        f = GGUFReader(blob).fields["tokenizer.chat_template"]
        return bytes(f.parts[f.data[0]]).decode()

    def set_prefix(self, text: str) -> None:
        self.prefix = text

    def answer_text(self, chunks: list[str], tail: str, max_tokens: int = 400) -> dict:
        t0 = time.time()
        body = {"model": self.model, "prompt": self.prefix + "".join(chunks) + tail, "raw": True, "stream": True,
                "keep_alive": "30m",
                "options": {"temperature": 0, "top_k": 1, "seed": 0, "num_predict": max_tokens,
                            "num_ctx": self.n_ctx}}
        text, ttft, last = [], None, {}
        with requests.post(f"{OLLAMA_URL}/api/generate", json=body, stream=True, timeout=1800) as r:
            r.raise_for_status()
            for line in r.iter_lines():
                if not line:
                    continue
                last = json.loads(line)
                if last.get("response"):
                    ttft = ttft or time.time() - t0
                    text.append(last["response"])
        n_prompt = last.get("prompt_eval_count", 0)
        return {"text": "".join(text), "ttft_s": ttft or time.time() - t0, "prefill_tokens": n_prompt,
                "context_tokens": n_prompt, "completion_tokens": last.get("eval_count", 0),
                "wall_s": time.time() - t0}

    def answer_kv(self, *a, **k):
        raise NotImplementedError("rag_kv needs the llama.cpp KVEngine")


class LlamaServerEngine(OllamaEngine):
    """Same prompts against a running `llama-server -m <gguf> -ngl 99` (/completion endpoint)."""

    url = os.environ.get("LLAMA_SERVER_URL", "http://127.0.0.1:8080")

    def chat_template(self) -> str:
        """The server reports the template its model was built with; no ollama, no GGUF reader."""
        try:
            with requests.get(f"{self.url}/props", timeout=30) as r:
                r.raise_for_status()
                tpl = r.json().get("chat_template")
            if tpl:
                return tpl
        except Exception:
            pass
        return super().chat_template()

    def answer_text(self, chunks: list[str], tail: str, max_tokens: int = 400) -> dict:
        t0 = time.time()
        body = {"prompt": self.prefix + "".join(chunks) + tail, "n_predict": max_tokens, "temperature": 0,
                "top_k": 1, "seed": 0, "cache_prompt": True, "stream": True}
        text, ttft, last = [], None, {}
        with requests.post(f"{self.url}/completion", json=body, stream=True, timeout=1800) as r:
            r.raise_for_status()
            for line in r.iter_lines():
                if not line.startswith(b"data: "):
                    continue
                last = json.loads(line[6:])
                if last.get("content"):
                    ttft = ttft or time.time() - t0
                    text.append(last["content"])
        t = last.get("timings", {})
        n_prompt = t.get("prompt_n", 0)
        return {"text": "".join(text), "ttft_s": ttft or time.time() - t0, "prefill_tokens": n_prompt,
                "context_tokens": last.get("tokens_evaluated", n_prompt), "completion_tokens": t.get("predicted_n", 0),
                "wall_s": time.time() - t0}

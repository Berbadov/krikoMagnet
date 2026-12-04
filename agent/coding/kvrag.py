"""Layer-level retrieval: inject Magnet doc chunks as precomputed KV caches.

Prompt-text RAG re-reads every retrieved chunk through all transformer layers
on every query. Here each chunk is encoded once (after a fixed instruction
prefix), its per-layer K/V tensors are saved, and at query time the cached
tensors are placed straight into the model's attention cache:

    seq 0:  [prefix][chunk A][chunk B][chunk C][question + answer...]
                     ^ loaded from cache, positions shifted (RoPE re-applied
                       by llama.cpp's K-shift), no forward pass

Only the question is run through the layers. Chunks do not attend to each
other (each was encoded alone after the prefix): the TurboRAG / Block-Attention
trade-off. `answer_text` runs the *identical token sequence* with full
attention, so the two differ only in the attention pattern and in cost.

llama.cpp low-level API; unified KV cache; greedy decoding.
"""
from __future__ import annotations

import ctypes
import hashlib
import os
import time

import llama_cpp as L

SCRATCH = 1  # sequence used to encode/load a chunk before it joins seq 0

_LOG_CB = L.llama_log_callback(lambda level, text, user_data: None)  # silence llama.cpp
L.llama_log_set(_LOG_CB, ctypes.c_void_p(0))


class KVEngine:
    def __init__(self, path: str, n_ctx: int = 8192, n_seq: int = 4, threads: int | None = None,
                 gpu_layers: int | None = None):
        L.llama_backend_init()
        mp = L.llama_model_default_params()
        # Offload to the GPU by default. On CPU a 3B model takes every core for seconds per turn
        # and the machine stops responding; N_GPU_LAYERS=0 forces the CPU path on purpose.
        self.gpu_layers = gpu_layers if gpu_layers is not None else int(os.environ.get("N_GPU_LAYERS", "99"))
        mp.n_gpu_layers = self.gpu_layers
        mp.main_gpu = int(os.environ.get("MAIN_GPU", "0"))
        self.model = L.llama_model_load_from_file(path.encode(), mp)
        if not self.model:
            raise RuntimeError(f"cannot load {path}")
        self.vocab = L.llama_model_get_vocab(self.model)
        cp = L.llama_context_default_params()
        cp.n_ctx = n_ctx
        cp.n_batch = 512
        cp.n_ubatch = 512
        cp.n_seq_max = n_seq
        cp.kv_unified = True
        # Only the work left on the CPU uses these; keep them few so the desktop stays usable.
        cp.n_threads = cp.n_threads_batch = threads or int(os.environ.get("N_THREADS", "4"))
        self.ctx = L.llama_init_from_model(self.model, cp)
        if not self.ctx:
            raise RuntimeError("cannot create context")
        self.mem = L.llama_get_memory(self.ctx)
        self.n_ctx = n_ctx
        self.n_vocab = L.llama_vocab_n_tokens(self.vocab)
        self.batch = L.llama_batch_init(512, 0, 1)
        self.prefix_len = 0
        self.prefix_key = ""
        # chunk key -> (kv bytes, n_tokens); LRU-bounded: a chunk's K/V for every layer is
        # ~80 KB/token for a 3B model in f16, so the store costs RAM, not compute
        self.store: dict[str, tuple[bytes, int]] = {}
        self.store_cap_bytes = int(os.environ.get("KV_STORE_MB", "4000")) * 1_000_000
        self.stats = {"chunk_encodes": 0, "chunk_hits": 0}

    # ------------------------------------------------------------ basics
    def tokenize(self, text: str, add_special: bool = False) -> list[int]:
        b = text.encode()
        buf = (L.llama_token * (len(b) + 16))()
        n = L.llama_tokenize(self.vocab, b, len(b), buf, len(buf), add_special, True)
        if n < 0:
            buf = (L.llama_token * (-n))()
            n = L.llama_tokenize(self.vocab, b, len(b), buf, len(buf), add_special, True)
        return list(buf[:n])

    def piece(self, tok: int) -> bytes:
        buf = ctypes.create_string_buffer(64)
        n = L.llama_token_to_piece(self.vocab, tok, buf, len(buf), 0, False)
        return buf.raw[:n] if n > 0 else b""

    def _decode(self, toks: list[int], pos0: int, seq: int, logits_last: bool) -> None:
        for start in range(0, len(toks), 512):
            part = toks[start:start + 512]
            b = self.batch
            b.n_tokens = len(part)
            for i, t in enumerate(part):
                b.token[i] = t
                b.pos[i] = pos0 + start + i
                b.n_seq_id[i] = 1
                b.seq_id[i][0] = seq
                b.logits[i] = 0
            if logits_last and start + 512 >= len(toks):
                b.logits[len(part) - 1] = 1
            rc = L.llama_decode(self.ctx, b)
            if rc != 0:
                raise RuntimeError(f"llama_decode failed ({rc})")

    def _greedy(self, pos: int, max_tokens: int) -> tuple[str, int]:
        out = bytearray()
        n = 0
        for n in range(1, max_tokens + 1):
            logits = L.llama_get_logits_ith(self.ctx, -1)
            best = _argmax(logits, self.n_vocab)
            if L.llama_vocab_is_eog(self.vocab, best):
                break
            out += self.piece(best)
            self._decode([best], pos, 0, True)
            pos += 1
        return out.decode("utf-8", "replace"), n

    # ------------------------------------------------------------ prefix
    def set_prefix(self, text: str) -> None:
        """Instruction prefix shared by every query; encoded once in seq 0."""
        key = hashlib.sha1(text.encode()).hexdigest()
        if key == self.prefix_key:
            return
        L.llama_memory_clear(self.mem, True)
        self.store.clear()  # chunk caches are conditioned on the prefix
        toks = self.tokenize(text, add_special=True)
        self._decode(toks, 0, 0, False)
        self.prefix_len, self.prefix_key = len(toks), key

    def reset(self) -> None:
        """Drop everything after the prefix."""
        L.llama_memory_seq_rm(self.mem, 0, self.prefix_len, -1)
        L.llama_memory_seq_rm(self.mem, SCRATCH, -1, -1)

    # ------------------------------------------------------------ chunks
    def _chunk_into_scratch(self, toks: list[int]) -> tuple[str, int]:
        """Make the chunk's cells live in SCRATCH at [P, P+n). Encodes once, then reloads."""
        key = hashlib.sha1(bytes(str(toks), "utf-8")).hexdigest()
        L.llama_memory_seq_rm(self.mem, SCRATCH, -1, -1)
        if key in self.store:
            data, n = self.store.pop(key)
            self.store[key] = (data, n)  # mark as recently used
            arr = (ctypes.c_uint8 * len(data)).from_buffer_copy(data)
            if L.llama_state_seq_set_data(self.ctx, arr, len(data), SCRATCH) == 0:
                raise RuntimeError("state_seq_set_data failed")
            self.stats["chunk_hits"] += 1
            return key, n
        # encode after the prefix so the chunk sees the instructions (and BOS sink)
        P = self.prefix_len
        L.llama_memory_seq_cp(self.mem, 0, SCRATCH, 0, P)
        self._decode(toks, P, SCRATCH, False)
        L.llama_memory_seq_rm(self.mem, SCRATCH, 0, P)  # keep only the chunk's own cells
        size = L.llama_state_seq_get_size(self.ctx, SCRATCH)
        arr = (ctypes.c_uint8 * size)()
        got = L.llama_state_seq_get_data(self.ctx, arr, size, SCRATCH)
        self.store[key] = (bytes(arr[:got]), len(toks))
        self.stats["chunk_encodes"] += 1
        while sum(len(v[0]) for v in self.store.values()) > self.store_cap_bytes and len(self.store) > 1:
            self.store.pop(next(iter(self.store)))
        return key, len(toks)

    def answer_kv(self, chunks: list[str], tail: str, max_tokens: int = 400) -> dict:
        """Chunks injected from cache; only `tail` is run through the layers."""
        self.reset()
        t0 = time.time()
        pos = self.prefix_len
        prefilled = 0
        enc_before = self.stats["chunk_encodes"]
        for c in chunks:
            toks = self.tokenize(c)
            if pos + len(toks) + 64 >= self.n_ctx:
                break
            key, n = self._chunk_into_scratch(toks)
            delta = pos - self.prefix_len
            if delta:
                L.llama_memory_seq_add(self.mem, SCRATCH, self.prefix_len, self.prefix_len + n, delta)
            L.llama_memory_seq_cp(self.mem, SCRATCH, 0, pos, pos + n)
            L.llama_memory_seq_rm(self.mem, SCRATCH, -1, -1)
            pos += n
        new_encodes = self.stats["chunk_encodes"] - enc_before
        t_tail = time.time()
        tail_toks = self.tokenize(tail)
        self._decode(tail_toks, pos, 0, True)
        prefilled += len(tail_toks)
        ttft = time.time() - t0
        text, n = self._greedy(pos + len(tail_toks), max_tokens)
        return {"text": text, "ttft_s": ttft, "tail_s": time.time() - t_tail, "prefill_tokens": prefilled,
                "context_tokens": pos + len(tail_toks), "completion_tokens": n, "new_chunk_encodes": new_encodes,
                "wall_s": time.time() - t0}

    def answer_text(self, chunks: list[str], tail: str, max_tokens: int = 400) -> dict:
        """Same tokens as answer_kv, but every chunk is prefilled with full causal attention."""
        self.reset()
        t0 = time.time()
        toks: list[int] = []
        for c in chunks:
            ct = self.tokenize(c)
            if self.prefix_len + len(toks) + len(ct) + 64 >= self.n_ctx:
                break
            toks += ct
        tail_toks = self.tokenize(tail)
        allt = toks + tail_toks
        self._decode(allt, self.prefix_len, 0, True)
        ttft = time.time() - t0
        text, n = self._greedy(self.prefix_len + len(allt), max_tokens)
        return {"text": text, "ttft_s": ttft, "prefill_tokens": len(allt), "context_tokens": self.prefix_len + len(allt),
                "completion_tokens": n, "wall_s": time.time() - t0}

    def kv_bytes_per_token(self) -> float:
        tot = sum(len(v[0]) for v in self.store.values())
        n = sum(v[1] for v in self.store.values())
        return tot / n if n else 0.0

    def answer_plain(self, tail: str, max_tokens: int = 400) -> dict:
        return self.answer_text([], tail, max_tokens)


def _argmax(logits, n: int) -> int:
    # numpy view over the C float array: much faster than a Python loop over 100k entries
    import numpy as np

    arr = np.ctypeslib.as_array(logits, shape=(n,))
    return int(arr.argmax())

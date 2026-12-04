"""Heavy retrieval: Magnet pages -> clean passages -> BM25 + dense + cross-encoder rerank.

Small models (bge-small 33M, MiniLM-L6 22M) do the ranking, so the "intelligence budget"
is spent on finding the right 600 tokens, not on reading 20 pages with a big model. The
reranker takes the GPU when onnxruntime offers one: on CPU it held every core for 18-36s
per query and locked the machine, on a 3060 the same 120 passages rank in 0.6s.
"""
from __future__ import annotations

import ctypes
import os
import re
import time
from dataclasses import dataclass

import numpy as np
from rank_bm25 import BM25Okapi

_IMG = re.compile(r"!\[[^\]]*\]\([^)]*\)")
_LINK = re.compile(r"\[([^\]]*)\]\([^)]*\)")
_REF = re.compile(r"\[\d+\]|\[citation needed\]|\[edit\]", re.I)
_TOKEN = re.compile(r"\w+", re.U)
_JUNK_LINE = re.compile(r"^\s*(\|?\s*-+\s*\|?\s*)+$|^(jump to|from wikipedia|retrieved from|categories?:|this article)", re.I)

STOP = set("""a an the of in on at to for from by with and or is are was were be been what which who whom
whose when where why how does did do is it its this that as into than then there their his her he she
they them i you your we our us about after before during over under name named""".split())


def tokenize(s: str) -> list[str]:
    return [t for t in _TOKEN.findall(s.lower()) if t not in STOP]


def clean(md: str) -> str:
    md = _IMG.sub("", md)
    md = _LINK.sub(r"\1", md)
    md = _REF.sub("", md)
    out = []
    for line in md.splitlines():
        line = line.strip()
        if not line or _JUNK_LINE.search(line):
            continue
        if line.startswith("|"):  # infobox / table row -> "key: value"
            cells = [c.strip() for c in line.strip("|").split("|") if c.strip() and set(c.strip()) != {"-"}]
            if not cells:
                continue
            line = ": ".join(cells)
        line = line.lstrip("#*-> ").strip()
        if len(line) > 2:
            out.append(line)
    return "\n".join(out)


@dataclass
class Passage:
    title: str
    url: str
    text: str
    score: float = 0.0

    def render(self) -> str:
        return f"[{self.title}] {self.text}"


def chunk(title: str, url: str, text: str, words: int = 90, stride: int = 70) -> list[Passage]:
    toks = text.split()
    if not toks:
        return []
    out = []
    for i in range(0, max(1, len(toks) - words + stride), stride):
        piece = " ".join(toks[i : i + words])
        if len(piece) > 40:
            out.append(Passage(title, url, piece))
        if i + words >= len(toks):
            break
    return out


def passages_from_results(results: list[dict], max_chars_per_page: int = 30000) -> list[Passage]:
    seen_urls, seen_text, out = set(), set(), []
    for r in results:
        url = r.get("url", "")
        if url in seen_urls:
            continue
        seen_urls.add(url)
        title = r.get("title") or url
        snippet = (r.get("snippet") or "").strip()
        body = clean((r.get("clean_markdown") or "")[:max_chars_per_page])
        if snippet:
            out.append(Passage(title, url, snippet))
        for p in chunk(title, url, body):
            key = p.text[:120]
            if key not in seen_text:
                seen_text.add(key)
                out.append(p)
    return out


_dll_dirs_done = False


def _cuda_dll_dirs() -> None:
    """Windows: put the CUDA and cuDNN DLLs where onnxruntime's loader can find them.

    onnxruntime-gpu loads cublasLt and cuDNN when its CUDA provider is imported, and neither is on
    PATH on a machine that only has the compiler toolkit. The pip wheels ship them inside the venv;
    CUDA_DLL_DIRS adds any other directory, e.g. a llama.cpp CUDA build. Runs at import of this
    module, before anything imports onnxruntime.
    """
    global _dll_dirs_done
    if os.name != "nt" or _dll_dirs_done:
        return
    _dll_dirs_done = True
    import sysconfig

    nvidia = os.path.join(sysconfig.get_paths()["purelib"], "nvidia")
    dirs = [os.path.join(nvidia, "cu13", "bin", "x86_64"), os.path.join(nvidia, "cudnn", "bin")]
    for pkg in ("cublas", "cuda_runtime", "cudnn"):
        for sub in ("bin", os.path.join("bin", "x86_64")):
            dirs.append(os.path.join(nvidia, pkg, sub))
    dirs += [d for d in os.environ.get("CUDA_DLL_DIRS", "").split(os.pathsep) if d]
    for d in dirs:
        if not os.path.isdir(d):
            continue
        try:
            os.add_dll_directory(d)
        except OSError:
            pass
        os.environ["PATH"] = d + os.pathsep + os.environ.get("PATH", "")
    # onnxruntime asks the loader for a bare "cudnn64_9.dll", which the path changes above do not
    # reach for that lookup. Loading it by full path first means the later request finds it loaded.
    for d in dirs:
        cand = os.path.join(d, "cudnn64_9.dll")
        if os.path.isfile(cand):
            try:
                ctypes.WinDLL(cand)
            except OSError:
                pass
            break


_cuda_dll_dirs()  # before onnxruntime is imported anywhere


def rerank_providers() -> list[str]:
    """CUDA when onnxruntime can do it, CPU otherwise. RERANK_PROVIDER forces one."""
    _cuda_dll_dirs()
    import onnxruntime as ort

    available = ort.get_available_providers()
    want = (os.environ.get("RERANK_PROVIDER") or "").strip()
    if want:
        return [want if want in available else "CPUExecutionProvider"]
    return ["CUDAExecutionProvider"] if "CUDAExecutionProvider" in available else ["CPUExecutionProvider"]


class Reranker:
    """Hybrid sparse+dense fusion, then a cross-encoder on the fused shortlist."""

    def __init__(self, dense: str = "BAAI/bge-small-en-v1.5", cross: str = "Xenova/ms-marco-MiniLM-L-6-v2",
                 **session_opts):
        from fastembed import TextEmbedding
        from fastembed.rerank.cross_encoder import TextCrossEncoder

        providers = rerank_providers()
        self.provider = providers[0]
        threads = int(os.environ["RERANK_THREADS"]) if os.environ.get("RERANK_THREADS") else None
        if threads is None and self.provider == "CPUExecutionProvider":
            # A CPU fallback on every core is what makes the desktop unresponsive for minutes;
            # a handful of threads is slower but leaves the machine usable.
            threads = min(4, os.cpu_count() or 4)
        # The CPU arena keeps a buffer for every input shape it has seen and never hands it back.
        # Doc pages arrive in hundreds of lengths, so a long run grows without bound; RERANK_ARENA=1
        # restores the old behaviour.
        if os.environ.get("RERANK_ARENA", "0").lower() not in ("1", "true", "on", "yes"):
            session_opts.setdefault("enable_cpu_mem_arena", False)
        self.embed = TextEmbedding(dense, threads=threads, providers=providers, **session_opts)
        self.cross = TextCrossEncoder(cross, threads=threads, providers=providers, **session_opts)

    def rank(self, question: str, passages: list[Passage], top: int = 6,
             prefilter: int = 80, shortlist: int = 24) -> tuple[list[Passage], dict]:
        t0 = time.time()
        if not passages:
            return [], {"rerank_s": 0.0, "candidates": 0, "provider": self.provider}
        q_toks = tokenize(question)
        corpus = [tokenize(p.title + " " + p.text) for p in passages]
        bm = BM25Okapi(corpus).get_scores(q_toks) if any(corpus) else np.zeros(len(passages))
        order = list(np.argsort(-bm)[:prefilter])
        pre = [passages[i] for i in order]

        # dense on the prefiltered set
        docs = [p.render() for p in pre]
        qv = next(iter(self.embed.query_embed([question])))
        dv = np.array(list(self.embed.passage_embed(docs)))
        dense = dv @ qv
        # reciprocal-rank fusion of BM25 rank and dense rank
        bm_rank = {i: r for r, i in enumerate(range(len(pre)))}
        dn_rank = {i: r for r, i in enumerate(np.argsort(-dense))}
        rrf = {i: 1 / (60 + bm_rank[i]) + 1 / (60 + dn_rank[i]) for i in range(len(pre))}
        short = sorted(rrf, key=lambda i: -rrf[i])[:shortlist]
        cand = [pre[i] for i in short]

        ce = list(self.cross.rerank(question, [p.render() for p in cand]))
        for p, s in zip(cand, ce):
            p.score = float(s)
        cand.sort(key=lambda p: -p.score)
        return cand[:top], {"rerank_s": time.time() - t0, "candidates": len(passages),
                            "provider": self.provider}


def pack(passages: list[Passage], max_words: int = 520) -> str:
    out, used = [], 0
    for i, p in enumerate(passages, 1):
        w = len(p.text.split())
        if used + w > max_words and out:
            break
        out.append(f"({i}) {p.render()}")
        used += w
    return "\n".join(out)

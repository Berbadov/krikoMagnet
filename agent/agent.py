"""Small model + heavy Magnet retrieval.

Three strategies share one answer format so they can be compared fairly:

  closed_book  - the model alone (used for 2B, 7B and 14B)
  naive_rag    - one retrieval call with the raw question (Magnet search + local
                 Wikipedia title lookup), leading text of the top-3 pages, read once
  magnet_agent - the "heavy retrieval" loop:
                   1. plan: the 2B writes search queries; entity spans are extracted
                   2. search: Magnet /search for live sources, local Wikipedia title
                      index for entities; pages read through Magnet /fetch
                   3. rerank: ~hundreds of passages -> BM25 + bge-small + MiniLM
                      cross-encoder -> best ~500 words
                   4. read: the 2B answers, or asks for one follow-up search
                   5. abstains? fall back to its own closed-book answer
"""
from __future__ import annotations

import re
import time
from concurrent.futures import ThreadPoolExecutor

import magnet_client as magnet
from retrieval import Passage, Reranker, clean, pack, passages_from_results

SHORT = "Reply with only the short answer (a few words), no explanation."

_reranker: Reranker | None = None
_wiki = None


def reranker() -> Reranker:
    global _reranker
    if _reranker is None:
        _reranker = Reranker()
    return _reranker


def wiki():
    global _wiki
    if _wiki is None:
        from wiki_index import WikiTitles

        _wiki = WikiTitles()
    return _wiki


def tidy(ans: str) -> str:
    ans = ans.replace("**", "").replace("`", "").strip()
    ans = re.sub(r"^(final answer|answer)\s*[:\-]\s*", "", ans, flags=re.I)
    return ans.splitlines()[0].strip() if ans else ""


_ABSTAIN = re.compile(r"passages? (do|does) not|not (mentioned|provided|contain)|cannot (be )?(determine|answer|find)|"
                      r"no (information|answer)|unknown|not enough information|not (stated|specified|given|available)|^search:", re.I)


def _acc(trace: dict, r: dict) -> None:
    trace["llm_s"] += r["llm_s"]
    trace["prompt_tokens"] += r["prompt_tokens"]
    trace["completion_tokens"] += r["completion_tokens"]
    trace["llm_calls"] += 1


def new_trace() -> dict:
    return {"llm_s": 0.0, "retrieval_s": 0.0, "rerank_s": 0.0, "prompt_tokens": 0,
            "completion_tokens": 0, "llm_calls": 0, "searches": [], "pages": 0, "context": ""}


# ---------------------------------------------------------------- closed book
def closed_book(llm, question: str) -> tuple[str, dict]:
    tr = new_trace()
    r = llm.chat(f"Answer the question. {SHORT}\n\nQuestion: {question}\nAnswer:")
    _acc(tr, r)
    return tidy(r["text"]), tr


# ------------------------------------------------------------ query planning
_CAP = re.compile(r"\b([A-Z0-9][\w'’.&-]*(?:\s+(?:of|the|de|van|von|du|la|and|for|in|on)?\s*[A-Z0-9][\w'’.&-]*)*)")
_Q_START = {"What", "Who", "Which", "When", "Where", "Why", "How", "In", "Is", "Are", "Was", "Were", "Did",
            "Do", "Does", "The", "A", "An", "On", "For", "Of", "At"}


def entity_spans(question: str) -> list[str]:
    spans = re.findall(r'"([^"]{2,})"', question)
    for m in _CAP.finditer(question):
        words = m.group(1).strip(" ?.,").split()
        while words and words[0] in _Q_START:
            words = words[1:]
        s = re.sub(r"['’]s$", "", " ".join(words))
        if len(s) > 1 and s not in spans:
            spans.append(s)
    return spans


def llm_queries(llm, question: str, tr: dict) -> list[str]:
    r = llm.chat(
        "Write 2 short search queries (2-6 words each) that would find the answer to the "
        "question. Use the names of the people, places or things involved. One query per "
        f"line, nothing else.\n\nQuestion: {question}",
        max_tokens=40,
    )
    _acc(tr, r)
    qs = [re.sub(r"^[\d\-\*\.\)\s\"]+|\"$", "", l).strip() for l in r["text"].splitlines()]
    return [q for q in qs if 2 < len(q) < 80][:2]


# ------------------------------------------------------- Wikipedia entities
def _ngrams(text: str, nmax: int = 6) -> list[str]:
    toks = re.findall(r"[\w'’.&-]+", text)
    out = []
    for n in range(min(nmax, len(toks)), 0, -1):
        for i in range(len(toks) - n + 1):
            g = " ".join(toks[i:i + n]).strip(".'’")
            if n == 1 and (len(g) < 4 or g.lower() in _GENERIC):
                continue
            out.append(g)
    return out


_GENERIC = set("""what who which when where why how does did the was were is are that this with from have has
first last most many much name named called country city year years time people person film movie song
album book band game team member members genre occupation born birth place capital father mother""".split())


def wiki_candidates(question: str, queries: list[str], spans: list[str], max_pages: int) -> list[str]:
    """Resolve likely article titles locally; rank them against the question."""
    w = wiki()
    seen, cands = set(), []

    def add(titles, bonus):
        for t in titles:
            if t not in seen and not t.lower().endswith("(disambiguation)"):
                seen.add(t)
                cands.append((t, bonus))

    for s in spans:
        add(w.exact(s), 0.35)
    for q in queries:
        add(w.exact(q), 0.25)
        add(w.fts(q, 8), 0.0)
    for g in _ngrams(question)[:60]:
        add(w.exact(g, 2)[:4], 0.1)
    if not cands:
        return []
    cands = cands[:80]
    emb = reranker().embed
    qv = next(iter(emb.query_embed([question])))
    import numpy as np

    tv = np.array(list(emb.passage_embed([t for t, _ in cands])))
    scores = tv @ qv + np.array([b for _, b in cands])
    order = np.argsort(-scores)
    return [cands[i][0] for i in order[:max_pages]]


# ---------------------------------------------------------------- retrieval
def _pages_to_results(pages: list[dict]) -> list[dict]:
    out = []
    for p in pages:
        if p.get("ok"):
            title = re.sub(r"_", " ", p["url"].rsplit("/wiki/", 1)[-1])
            from urllib.parse import unquote

            out.append({"url": p["url"], "title": unquote(title), "snippet": "", "clean_markdown": p.get("text", "")})
    return out


def gather(question: str, queries: list[str], spans: list[str], tr: dict, k: int = 5,
           wiki_pages: int = 4, magnet_queries: int = 2) -> list[dict]:
    """Run Magnet search and local-Wikipedia resolution concurrently; return raw page dicts."""
    t = time.time()
    with ThreadPoolExecutor(max_workers=2) as ex:
        f_search = ex.submit(magnet.search_many, queries[:magnet_queries], k)
        titles = wiki_candidates(question, queries, spans, wiki_pages)
        from wiki_index import url_for

        f_pages = ex.submit(magnet.fetch_many, [url_for(x) for x in titles])
        outs, pages = f_search.result(), f_pages.result()
    tr["retrieval_s"] += time.time() - t
    results = []
    for q, o in zip(queries, outs):
        rs = o.get("results", [])
        tr["searches"].append({"q": q, "n": len(rs), "sufficient": o.get("sufficient"),
                               "sources": sorted({r.get("source", "") for r in rs})})
        results.extend(rs)
    wiki_res = _pages_to_results(pages)
    tr["searches"].append({"wiki": titles, "fetched": len(wiki_res)})
    tr["pages"] += len(results) + len(wiki_res)
    return wiki_res + results


# ----------------------------------------------------------------- naive RAG
def naive_rag(llm, question: str) -> tuple[str, dict]:
    """Single retrieval call with the raw question; no planning, rerank or follow-up."""
    tr = new_trace()
    res = gather(question, [question], entity_spans(question), tr, k=3, wiki_pages=2, magnet_queries=1)
    ps = []
    for r in res[:3]:
        body = clean(r.get("clean_markdown") or "")
        lead = " ".join(((r.get("snippet") or "") + " " + body).split()[:170])
        ps.append(Passage(r.get("title") or r.get("url", ""), r.get("url", ""), lead))
    ctx = pack(ps)
    tr["context"] = ctx
    r = llm.chat(_read_prompt(question, ctx, allow_search=False))
    _acc(tr, r)
    return tidy(r["text"]), tr


# ------------------------------------------------------------- Magnet agent
def _read_prompt(question: str, ctx: str, allow_search: bool) -> str:
    if allow_search:
        tail = ("If the passages do not contain the answer, reply exactly `SEARCH: <better search "
                "query>` naming what you still need to look up.")
    else:
        tail = "If the passages do not help, answer from your own knowledge."
    return (f"Passages:\n{ctx}\n\nUse the passages to answer the question. {SHORT} {tail}\n\n"
            f"Question: {question}\nAnswer:")


def magnet_agent(llm, question: str, max_rounds: int = 2, k: int = 5, top: int = 6) -> tuple[str, dict]:
    tr = new_trace()
    spans = entity_spans(question)
    queries = [question] + [q for q in llm_queries(llm, question, tr) if q.lower() != question.lower()]
    pool = passages_from_results(gather(question, queries, spans, tr, k))
    ans = ""
    focus = question
    for rnd in range(max_rounds):
        best, info = reranker().rank(focus, pool, top=top)
        tr["rerank_s"] += info["rerank_s"]
        tr.setdefault("candidates", []).append(info["candidates"])
        ctx = pack(best)
        tr["context"] = ctx
        last = rnd == max_rounds - 1
        r = llm.chat(_read_prompt(question, ctx, allow_search=not last))
        _acc(tr, r)
        text = r["text"].replace("`", "").strip()
        m = re.search(r"SEARCH:\s*(.+)", text, re.I)
        if m and not last:
            follow = m.group(1).strip().strip("<>\"'")[:80]
            tr["follow_up"] = follow
            focus = f"{question} {follow}"
            # keep the best passages so far and add evidence for the follow-up
            pool = best + passages_from_results(gather(question + " " + follow, [follow], entity_spans(follow) or [follow], tr, k))
            continue
        ans = tidy(text)
        break
    if not ans or _ABSTAIN.search(ans):
        tr["fallback"] = ans or "empty"
        r = llm.chat(f"Answer the question. {SHORT}\n\nQuestion: {question}\nAnswer:")
        _acc(tr, r)
        ans = tidy(r["text"])
    return ans, tr


STRATEGIES = {"closed_book": closed_book, "naive_rag": naive_rag, "magnet_agent": magnet_agent}

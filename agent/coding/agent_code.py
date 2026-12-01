"""Granite 4.2 coding agent with Magnet docs retrieval.

Strategies (all greedy, thinking off, same prompt layout; docs sit in the user
turn *before* the task so the instruction prefix is constant and cacheable):

  closed      no documentation
  rag_text    Magnet docs (version-pinned) pasted as prompt text
  rag_kv      the same chunks injected as precomputed KV caches (coding/kvrag.py)
  oracle      the benchmark's own doc URLs, read through Magnet /fetch (upper bound
              for retrieval quality)
  agent       rag_text draft -> API check against the *installed* library version
              (imports, attribute chains, keyword args; never the hidden test)
              -> one repair round with the findings + targeted Magnet lookups
"""
from __future__ import annotations

import ast
import datetime
import json
import os
import re
import subprocess
import sys
import time

import jinja2

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

import magnet_client as magnet  # noqa: E402
from retrieval import Passage, clean, passages_from_results  # noqa: E402

from coding import gitchameleon as gc  # noqa: E402
from coding.kvrag import KVEngine  # noqa: E402

MODELS_DIR = os.environ.get("MODELS_DIR", "/home/user/models")
MODELS = {"granite4.2-3b": "granite-4.2-3b-Q4_K_M.gguf"}
MARK = "⁣DOCS⁣"
CACHE = os.path.join(HERE, "results", "retrieval_cache.jsonl")

INSTRUCT = ("You write Python code that must run with one specific version of a library. "
            "API names and arguments change between versions, so follow the documentation "
            "excerpts when they are relevant.\n\nDocumentation excerpts:\n")
NO_DOCS = "\n(none)\n"


# ------------------------------------------------------------------ prompts
class Prompter:
    def __init__(self, engine: KVEngine):
        tpl = self._template(engine)
        env = jinja2.Environment()
        env.globals["raise_exception"] = lambda m: (_ for _ in ()).throw(Exception(m))
        env.globals["strftime_now"] = lambda f: datetime.date(2026, 12, 1).strftime(f)  # fixed: stable prefix
        self.t = env.from_string(tpl)

    @staticmethod
    def _template(engine: KVEngine) -> str:
        import ctypes

        import llama_cpp as L

        buf = ctypes.create_string_buffer(1 << 16)
        n = L.llama_model_meta_val_str(engine.model, b"tokenizer.chat_template", buf, len(buf))
        return buf.value.decode() if n > 0 else ""

    def split(self, task: str) -> tuple[str, str]:
        full = self.t.render(messages=[{"role": "user", "content": INSTRUCT + MARK + task}],
                             add_generation_prompt=True, enable_thinking=False, bos_token="", eos_token="")
        pre, tail = full.split(MARK)
        return pre, tail


def task_text(p: dict) -> str:
    return (f"\n\nTask (library: {p['library']}=={p['version']}, Python {p['python_version']}):\n"
            f"{p['problem'].strip()}\n\nComplete this code:\n```python\n{p['starting_code'].rstrip()}\n```\n"
            "Reply with the complete code (including the given imports and signature) in a single "
            "```python block and nothing else.")


def extract_code(text: str, p: dict) -> str:
    blocks = re.findall(r"```(?:python|py)?\s*\n(.*?)```", text, re.S)
    code = max(blocks, key=len) if blocks else text.split("```")[-1] if "```" in text else text
    code = code.strip("\n")
    sig = p["starting_code"].strip().splitlines()[-1].strip() if p["starting_code"].strip() else ""
    # the model sometimes returns only the body: re-attach the given starting code
    if sig and sig.split("(")[0] not in code:
        body = "\n".join(("    " + l if l.strip() and not l.startswith((" ", "\t")) else l) for l in code.splitlines())
        code = p["starting_code"].rstrip("\n") + "\n" + body
    return code


# ---------------------------------------------------------------- retrieval
_IMPORT = re.compile(r"^\s*(?:from\s+([\w.]+)\s+import\s+([\w, ]+)|import\s+([\w.]+)(?:\s+as\s+\w+)?)", re.M)
_WORD = re.compile(r"[A-Za-z_][A-Za-z0-9_]+")
_STOP = set("""the a an of to and or in on for with by is are be that this it as from into using use given
return returns function write complete code python which should will if then else not your its their
value values input output inputs outputs result results based each two one new please implement
compute calculate available""".split())


def dotted_from_code(code: str) -> list[str]:
    out = []
    for m in _IMPORT.finditer(code):
        if m.group(1):
            out += [f"{m.group(1)}.{n.strip()}" for n in m.group(2).split(",") if n.strip()]
        elif m.group(3):
            out.append(m.group(3))
    return out


def base_queries(p: dict) -> list[str]:
    pin = f"{p['library']}=={p['version']}"
    words = [w for w in _WORD.findall(p["problem"]) if w.lower() not in _STOP and len(w) > 2][:10]
    qs = [f"{pin} {' '.join(words)}"]
    dots = [d for d in dotted_from_code(p["starting_code"]) if d.count(".") >= 1]
    if dots:
        qs.append(f"{pin} {' '.join(dots[:3])} {' '.join(words[:4])}")
    return qs


def llm_api_guess(engine: KVEngine, prompter: Prompter, p: dict) -> list[str]:
    """Ask the model which APIs it would use (names only); each becomes a docs query."""
    ask = (f"\n\nWhich {p['library']} {p['version']} functions, classes or methods would you use for this task? "
           f"Reply with up to 3 fully qualified names (like package.module.name), one per line, nothing else."
           f"\n\nTask: {p['problem'].strip()}\n```python\n{p['starting_code'].rstrip()}\n```")
    pre, tail = prompter.split(ask)
    engine.set_prefix(pre)
    r = engine.answer_text([NO_DOCS], tail, max_tokens=48)
    names = [n for n in re.findall(r"[A-Za-z_][\w]*(?:\.[A-Za-z_]\w*)+", r["text"])
             if n != "package.module.name"]  # the model sometimes echoes the example
    return names[:3], r


def rank_chunks(question: str, results: list[dict], top: int = 5) -> list[Passage]:
    from agent import reranker  # shared BM25 + bge-small + MiniLM stack

    pool = passages_from_results(results, max_chars_per_page=60000)
    best, _ = reranker().rank(question, pool, top=top, prefilter=100, shortlist=30)
    return best


def render_chunks(ps: list[Passage], max_words: int = 650) -> list[str]:
    out, used = [], 0
    for p in ps:
        w = len(p.text.split())
        if used + w > max_words and out:
            break
        out.append(f"\n[{p.title}] {p.text}\n")
        used += w
    return out


def retrieve(engine: KVEngine, prompter: Prompter, p: dict, cache: dict) -> dict:
    """Magnet docs for a problem; cached so rag_text / rag_kv / agent share identical chunks."""
    key = str(p["example_id"])
    if key in cache:
        return cache[key]
    t0 = time.time()
    names, r = llm_api_guess(engine, prompter, p)
    pin = f"{p['library']}=={p['version']}"
    queries = base_queries(p) + [f"{pin} {n}" for n in names]
    outs = magnet.search_many(queries, k=5)
    results = [x for o in outs for x in o.get("results", [])]
    question = p["problem"] + "\n" + p["starting_code"]
    chunks = render_chunks(rank_chunks(question, results))
    rec = {"queries": queries, "chunks": chunks, "urls": sorted({x["url"].split("#")[0] for x in results}),
           "retrieval_s": time.time() - t0, "guess_llm_s": r["wall_s"],
           "sources": sorted({x.get("source", "") for x in results})}
    cache[key] = rec
    os.makedirs(os.path.dirname(CACHE), exist_ok=True)
    with open(CACHE, "a") as f:
        f.write(json.dumps({"id": key, **rec}) + "\n")
    return rec


def oracle_chunks(p: dict) -> tuple[list[str], float]:
    t0 = time.time()
    pages = magnet.fetch_many([u for u in (p.get("docs") or [])][:4])
    results = [{"url": x["url"], "title": x["url"].rstrip("/").rsplit("/", 1)[-1], "snippet": "",
                "clean_markdown": x.get("text", "")} for x in pages if x.get("ok")]
    return render_chunks(rank_chunks(p["problem"] + "\n" + p["starting_code"], results)), time.time() - t0


def load_cache() -> dict:
    out = {}
    if os.path.exists(CACHE):
        for l in open(CACHE):
            if l.strip():
                r = json.loads(l)
                out[r.pop("id")] = r
    return out


# ---------------------------------------------------------------- API check
CHECKER = r'''
import ast, importlib, inspect, json, sys, difflib
src = open(sys.argv[1]).read()
issues = []
try:
    tree = ast.parse(src)
except SyntaxError as e:
    print(json.dumps([f"SyntaxError: {e}"])); sys.exit()
alias = {}
for n in ast.walk(tree):
    if isinstance(n, ast.Import):
        for a in n.names:
            alias[(a.asname or a.name).split(".")[0] if not a.asname else a.asname] = a.name if a.asname else a.name.split(".")[0]
    elif isinstance(n, ast.ImportFrom) and n.module and n.level == 0:
        for a in n.names:
            alias[a.asname or a.name] = f"{n.module}.{a.name}"
def resolve(path):
    parts = path.split("."); obj = None
    for i in range(len(parts), 0, -1):
        try:
            obj = importlib.import_module(".".join(parts[:i])); rest = parts[i:]; break
        except Exception:
            continue
    else:
        return None, f"cannot import `{parts[0]}`"
    cur = ".".join(parts[:i])
    for r in rest:
        if not hasattr(obj, r):
            near = difflib.get_close_matches(r, [x for x in dir(obj) if not x.startswith("_")], n=4)
            hint = f"; similar names in `{cur}`: {', '.join(near)}" if near else ""
            return None, f"`{cur}.{r}` does not exist in this installed version{hint}"
        obj = getattr(obj, r); cur = f"{cur}.{r}"
    return obj, None
def chain(node):
    out = []
    while isinstance(node, ast.Attribute):
        out.append(node.attr); node = node.value
    if isinstance(node, ast.Name) and node.id in alias:
        return ".".join([alias[node.id]] + out[::-1])
    return None
seen = set()
for name, full in alias.items():
    _, err = resolve(full)
    if err and err not in seen:
        seen.add(err); issues.append(err)
for n in ast.walk(tree):
    target = n.func if isinstance(n, ast.Call) else n if isinstance(n, ast.Attribute) else None
    if target is None:
        continue
    path = chain(target)
    if not path:
        continue
    obj, err = resolve(path)
    if err:
        if err not in seen:
            seen.add(err); issues.append(err)
        continue
    if isinstance(n, ast.Call) and callable(obj):
        try:
            sig = inspect.signature(obj)
        except (TypeError, ValueError):
            continue
        params = sig.parameters
        if any(p.kind == p.VAR_KEYWORD for p in params.values()):
            continue
        for kw in n.keywords:
            if kw.arg and kw.arg not in params:
                msg = f"`{path}()` has no keyword argument `{kw.arg}` in this version; its signature is {path.rsplit('.',1)[-1]}{sig}"
                if msg not in seen:
                    seen.add(msg); issues.append(msg)
print(json.dumps(issues[:6]))
'''


def api_check(p: dict, code: str) -> list[str]:
    import tempfile

    py = os.path.join(gc.env_dir(p), "bin", "python")
    with tempfile.TemporaryDirectory() as d:
        src, chk = os.path.join(d, "cand.py"), os.path.join(d, "check.py")
        open(src, "w").write(code)
        open(chk, "w").write(CHECKER)
        try:
            r = subprocess.run([py, chk, src], capture_output=True, text=True, timeout=60, cwd=d,
                               env={"PATH": "/usr/bin:/bin", "MPLBACKEND": "Agg", "HOME": d})
            return json.loads(r.stdout.strip().splitlines()[-1]) if r.stdout.strip() else []
        except Exception:
            return []


# --------------------------------------------------------------- strategies
class Coder:
    def __init__(self, model: str = "granite4.2-3b"):
        self.model = model
        self.engine = KVEngine(os.path.join(MODELS_DIR, MODELS[model]), n_ctx=8192)
        self.prompter = Prompter(self.engine)
        self.cache = load_cache()

    def _gen(self, p: dict, chunks: list[str], mode: str, extra: str = "") -> dict:
        pre, tail = self.prompter.split(task_text(p) + extra)
        self.engine.set_prefix(pre)
        fn = self.engine.answer_kv if mode == "kv" else self.engine.answer_text
        return fn(chunks or [NO_DOCS], tail, max_tokens=450)

    def run(self, strategy: str, p: dict, draft: dict | None = None) -> dict:
        """`draft`: for `agent`, the saved rag_text record of the same problem. Greedy
        decoding makes it identical to regenerating, so its draft and costs are reused."""
        t0 = time.time()
        rec: dict = {"retrieval_s": 0.0, "llm_calls": 1}
        if strategy == "closed":
            r = self._gen(p, [], "text")
        elif strategy == "oracle":
            chunks, rs = oracle_chunks(p)
            rec["retrieval_s"] = rs
            r = self._gen(p, chunks, "text")
            rec["n_chunks"] = len(chunks)
        else:
            ret = retrieve(self.engine, self.prompter, p, self.cache)
            rec.update(retrieval_s=ret["retrieval_s"], queries=ret["queries"], n_chunks=len(ret["chunks"]),
                       doc_urls=ret["urls"][:12])
            if strategy == "agent" and draft:
                r = {"text": draft["raw"], "ttft_s": draft["ttft_s"], "prefill_tokens": draft["prefill_tokens"],
                     "context_tokens": draft["context_tokens"], "completion_tokens": draft["completion_tokens"],
                     "wall_s": draft["llm_s"]}
                rec["draft_reused"] = True
            elif strategy == "rag_kv":
                r = self._gen(p, ret["chunks"], "kv")
                rec["kv_bytes_per_token"] = self.engine.kv_bytes_per_token()
                rec["new_chunk_encodes"] = r.get("new_chunk_encodes")
                rec["ttft_warm_s"] = self._ttft_warm(p, ret["chunks"])
            else:
                r = self._gen(p, ret["chunks"], "text")
        rec.update(raw=r["text"], ttft_s=r["ttft_s"], prefill_tokens=r["prefill_tokens"],
                   context_tokens=r["context_tokens"], completion_tokens=r["completion_tokens"])
        code = extract_code(r["text"], p)
        llm_s = r["wall_s"]
        if strategy == "agent":
            issues = api_check(p, code)
            rec["issues"] = issues
            if issues:
                pin = f"{p['library']}=={p['version']}"
                names = re.findall(r"similar names in `([\w.]+)`: ([\w, ]+)", " ".join(issues))
                qs = [f"{pin} {mod}.{n.strip()}" for mod, lst in names for n in lst.split(",")[:2]]
                qs += [f"{pin} {m}" for m in re.findall(r"`([\w.]+)\(\)` has no keyword", " ".join(issues))]
                extra_chunks: list[str] = []
                if qs:
                    t1 = time.time()
                    outs = magnet.search_many(qs[:3], k=4)
                    res = [x for o in outs for x in o.get("results", [])]
                    extra_chunks = render_chunks(rank_chunks(p["problem"] + " " + " ".join(issues), res, top=3), 300)
                    rec["retrieval_s"] += time.time() - t1
                ret = self.cache[str(p["example_id"])]
                fix = ("\n\nA previous attempt was:\n```python\n" + code + "\n```\nChecking it against the installed "
                       f"{pin} found these problems:\n- " + "\n- ".join(issues) +
                       "\nFix them. Reply with the complete corrected code in a single ```python block.")
                r2 = self._gen(p, (extra_chunks + ret["chunks"])[:7], "text", extra=fix)
                code = extract_code(r2["text"], p)
                llm_s += r2["wall_s"]
                rec["llm_calls"] = 2
                rec["repaired"] = True
                rec["issues_after"] = api_check(p, code)
        ok, err = gc.run(p, code)
        rec.update(code=code, passed=ok, error=None if ok else err[-300:], llm_s=llm_s, wall_s=time.time() - t0)
        return rec

    def _ttft_warm(self, p: dict, chunks: list[str]) -> float:
        pre, tail = self.prompter.split(task_text(p))
        self.engine.set_prefix(pre)
        return self.engine.answer_kv(chunks or [NO_DOCS], tail, max_tokens=1)["ttft_s"]

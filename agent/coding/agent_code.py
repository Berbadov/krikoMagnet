"""Granite 4.2 coding agent with Magnet docs retrieval.

Strategies (all greedy, same prompt layout; docs sit in the user turn *before* the
task so the instruction prefix is constant and cacheable). Thinking is on by default
(model name `granite4.2-3b-think`); `granite4.2-3b` is the same model, thinking off.
A thought that hits the token budget is closed and the model answers from it.

  closed      no documentation
  rag_text    Magnet docs (version-pinned) pasted as prompt text
  rag_kv      the same chunks injected as precomputed KV caches (coding/kvrag.py)
  oracle      the benchmark's own doc URLs, read through Magnet /fetch (upper bound
              for retrieval quality)
  agent       rag_text draft -> API check against the *installed* library version
              (imports, attribute chains, keyword args; never the hidden test)
              -> one repair round with the findings + targeted Magnet lookups
  repair      like agent, but starting from the `closed` draft (no docs up front;
              only the lookups the API check asks for)
  verify      `closed` draft -> every library API it uses is looked up in Magnet's
              version-pinned docs (the passage that defines it) -> one revision
              against those docs, always (not only when the API check objects)
  harness     multi-turn tool loop (coding/harness.py): the model calls Magnet
              search_docs and check_code (API check + mypy) as often as it needs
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

MODELS_DIR = os.environ.get("MODELS_DIR", "/home/user/models")
MODELS = {"granite4.2-3b": "granite-4.2-3b-Q4_K_M.gguf"}
BACKEND = os.environ.get("LLM_BACKEND", "llamacpp")  # llamacpp | ollama | llamaserver
THINK = "-think"  # model-name suffix: same weights, thinking enabled
MARK = "⁣DOCS⁣"
CACHE = os.path.join(HERE, "results", "retrieval_cache.jsonl")

INSTRUCT = ("You write Python code that must run with one specific version of a library. "
            "API names and arguments change between versions, so follow the documentation "
            "excerpts when they are relevant.\n\nDocumentation excerpts:\n")
NO_DOCS = "\n(none)\n"


# ------------------------------------------------------------------ prompts
class Prompter:
    def __init__(self, engine, thinking: bool = False):
        self.thinking = thinking
        tpl = engine.chat_template() if hasattr(engine, "chat_template") else self._template(engine)
        env = jinja2.Environment()
        env.globals["raise_exception"] = lambda m: (_ for _ in ()).throw(Exception(m))
        env.globals["strftime_now"] = lambda f: datetime.date(2026, 12, 1).strftime(f)  # fixed: stable prefix
        env.filters["tojson"] = lambda x, ensure_ascii=False, indent=None, separators=None, sort_keys=False: \
            json.dumps(x, ensure_ascii=ensure_ascii, indent=indent, separators=separators, sort_keys=sort_keys)
        # `{% generation %}` is transformers' marker for the span it scores, used for token masking; it
        # emits nothing, and the blocks are not even paired. Stock jinja2 will not compile a template
        # that carries it, which is why LFM3's would not load. llama.cpp ignores it too.
        self.t = env.from_string(re.sub(r"\{%-?\s*(?:end)?generation\s*-?%\}", "", tpl))

    @staticmethod
    def _template(engine) -> str:
        import ctypes

        import llama_cpp as L

        buf = ctypes.create_string_buffer(1 << 16)
        n = L.llama_model_meta_val_str(engine.model, b"tokenizer.chat_template", buf, len(buf))
        return buf.value.decode() if n > 0 else ""

    def split(self, task: str) -> tuple[str, str]:
        full = self.t.render(messages=[{"role": "user", "content": INSTRUCT + MARK + task}],
                             add_generation_prompt=True, enable_thinking=self.thinking, bos_token="",
                             eos_token="")
        pre, tail = full.split(MARK)
        return pre, tail


def task_text(p: dict) -> str:
    return (f"\n\nTask (library: {p['library']}=={p['version']}, Python {p['python_version']}):\n"
            f"{p['problem'].strip()}\n\nComplete this code:\n```python\n{p['starting_code'].rstrip()}\n```\n"
            "Reply with the complete code (including the given imports and signature) in a single "
            "```python block and nothing else.")


def extract_code(text: str, p: dict) -> str:
    text = text.rsplit("</think>", 1)[-1]
    blocks = re.findall(r"```(?:python|py)?\s*\n(.*?)```", text, re.S)
    code = max(blocks, key=len) if blocks else text.split("```")[-1] if "```" in text else text
    code = code.strip("\n")
    lines = [l.strip() for l in p["starting_code"].strip().splitlines()]
    defs = [l.split("(")[0].rstrip(":") for l in lines if l.startswith(("def ", "class "))]
    sig = defs[-1] if defs else (lines[-1].split("(")[0] if lines else "")
    # the model sometimes returns only the body: re-attach the given starting code
    if sig and sig not in code:
        body = "\n".join(("    " + l if l.strip() and not l.startswith((" ", "\t")) else l) for l in code.splitlines())
        code = p["starting_code"].rstrip("\n") + "\n" + body
    # ...and the imports the given code came with: a model that writes its own `def` drops them, and
    # then the code is a NameError waiting to happen (one recorded answer used `sympy.Matrix` in its
    # annotation without importing sympy at all)
    missing = [l.strip() for l in p["starting_code"].splitlines()
               if l.strip().startswith(("import ", "from ")) and l.strip() not in code]
    if missing:
        code = "\n".join(missing) + "\n" + code
    # `import numpy as np` in the given code, `numpy.find_common_type` in the answer: a NameError that is a
    # spelling mismatch rather than a wrong idea, and it cost two runs of the loop model. Import the plain
    # module too when the answer writes its full name and nothing defines it.
    for m in re.finditer(r"^import\s+([\w.]+)\s+as\s+\w+", p["starting_code"], re.M):
        root = m.group(1)
        bare = re.search(rf"(?<![\w.]){re.escape(root)}\.", code) and not re.search(
            rf"^import\s+{re.escape(root)}\s*$", code, re.M)
        if bare:
            code = f"import {root}\n" + code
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


def llm_api_guess(engine, prompter: Prompter, p: dict) -> list[str]:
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


def retrieve(engine, prompter: Prompter, p: dict, cache: dict) -> dict:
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


IMPORT_NAME = {"scikit-learn": "sklearn", "pillow": "PIL"}


def api_names(code: str, library: str) -> list[str]:
    """Fully qualified names of the pinned library's APIs that `code` uses, in order of use."""
    root = IMPORT_NAME.get(library, library)
    try:
        tree = ast.parse(code)
    except SyntaxError:
        return []
    alias: dict[str, str] = {}
    for n in ast.walk(tree):
        if isinstance(n, ast.Import):
            for a in n.names:
                alias[a.asname or a.name.split(".")[0]] = a.name if a.asname else a.name.split(".")[0]
        elif isinstance(n, ast.ImportFrom) and n.module and n.level == 0:
            for a in n.names:
                alias[a.asname or a.name] = f"{n.module}.{a.name}"
    out: list[str] = []
    for n in ast.walk(tree):
        if not isinstance(n, (ast.Attribute, ast.Name)):
            continue
        parts = []
        while isinstance(n, ast.Attribute):
            parts.append(n.attr)
            n = n.value
        if isinstance(n, ast.Name) and n.id in alias:
            name = ".".join([alias[n.id]] + parts[::-1])
            if name.split(".")[0] == root and name.count(".") >= 1:
                out.append(name)
    # keep the longest chain for each prefix: `a.b.c` makes `a.b` redundant
    uniq = list(dict.fromkeys(out))
    return [x for x in uniq if not any(y != x and y.startswith(x + ".") for y in uniq)]


def best_passages(results: list[dict], query: str, n: int = 1) -> list[Passage]:
    """Passages that define the queried symbol (`name(`, the dotted name), else share its words."""
    from retrieval import chunk, tokenize

    syms = re.findall(r"[A-Za-z_][\w.]*", query)
    dotted = [s for s in syms if "." in s]
    last = (dotted[-1] if dotted else syms[-1] if syms else "").rsplit(".", 1)[-1]
    words = set(tokenize(query))
    cands = []
    for r in results:
        body = clean(r.get("clean_markdown") or "")[:60000]
        for ps in chunk(r.get("title") or r["url"], r["url"], body, words=160, stride=120):
            score = len(words & set(tokenize(ps.text))) / max(1, len(words))
            if last and last in ps.text:
                score += 3 * (f"{last}(" in ps.text) + 2 * any(d in ps.text for d in dotted) + 1
            cands.append((score, ps))
    out, seen = [], set()
    for _, ps in sorted(cands, key=lambda x: -x[0]):
        if ps.text[:100] not in seen:
            seen.add(ps.text[:100])
            out.append(ps)
        if len(out) == n:
            break
    return out


def symbol_docs(p: dict, names: list[str], max_words: int = 900) -> list[str]:
    """Version-pinned Magnet passages that define each name (not merely resemble the task)."""
    pin = f"{p['library']}=={p['version']}"
    names = names[:5]
    outs = magnet.search_many([f"{pin} {n}" for n in names], k=3)
    picked, used, seen = [], 0, set()
    for name, o in zip(names, outs):
        last = name.rsplit(".", 1)[-1]
        for ps in best_passages(o.get("results", []), name):
            if last not in ps.text or ps.text[:100] in seen or used + 160 > max_words:
                continue
            seen.add(ps.text[:100])
            picked.append(f"\n[{name}, {pin}] {ps.text}\n")
            used += len(ps.text.split())
    return picked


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
import ast, importlib, inspect, json, sys, difflib, re
src = open(sys.argv[1], encoding="utf-8").read()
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
def elsewhere(obj, name):
    if not inspect.ismodule(obj):
        return []
    hits = []
    for attr in dir(obj):
        sub = getattr(obj, attr, None)
        if inspect.ismodule(sub) and getattr(sub, "__name__", "").startswith(obj.__name__ + "."):
            names = [x for x in dir(sub) if not x.startswith("_")]
            hits += [sub.__name__ + "." + m for m in difflib.get_close_matches(name, names, n=2, cutoff=0.8)]
    return sorted(set(hits), key=lambda h: -difflib.SequenceMatcher(None, name, h.rsplit(".", 1)[-1]).ratio())[:4]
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
            found = elsewhere(obj, r)
            if found:
                hint += f"; it exists as: {', '.join(found)}"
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
def deprecated(obj, path):
    try:
        doc = inspect.getdoc(obj) or ""
    except Exception:
        return None
    # the object's own deprecation notice sits right under its summary; later ones are about usages
    head = re.split(r"\n\s*(?:Parameters|Arguments|Args|Returns)\s*:?\s*\n", doc)[0][:600]
    m = re.search(r"\.\. deprecated::[^\n]*\n((?:\s*\n)*(?:[ \t]+.*\n?)+)", head + "\n")
    short = re.escape(path.rsplit(".", 1)[-1])
    own = r"(?<![\w-])`*" + short + r"`*(?:\s+\w+){0,4}\s+(?:is|are|has been|have been|will be)\s+(?:deprecated|removed|moved)"
    if m and re.search(own, " ".join(m.group(1).split())):  # the object itself, not one way of using it
        why = " ".join(m.group(1).split())
    elif head.lstrip().startswith("DEPRECATED"):
        why = head.lstrip().split("\n\n")[0]
    else:
        return None
    return f"`{path}` is deprecated in this installed version: {why[:220]}"
seen = set()
for name, full in alias.items():
    obj, err = resolve(full)
    err = err or (deprecated(obj, full) if not inspect.ismodule(obj) else None)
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
    err = err or deprecated(obj, path)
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


class CheckUnavailable(RuntimeError):
    """A check could not be run at all: no environment for the pin, or the checker itself failed.

    This is raised rather than returning an empty list, because an empty list means "checked and
    clean" and the two must never be confused. Every recorded run so far hit this path: the
    per-problem venvs were missing on this machine, `api_check` and `type_check` swallowed
    FileNotFoundError and returned `[]`, and the agent was told "No problems found against the
    installed <lib>==<ver>" 34 times without anything being checked once.
    """


def _venv(p: dict) -> str:
    py = gc.venv_python(gc.env_dir(p))
    if not os.path.exists(py):
        raise CheckUnavailable(f"there is no environment for {p['library']}=={p['version']} on this machine "
                               f"({gc.env_dir(p)}); build it with `python -m coding.gitchameleon build-envs`")
    return py


def api_check(p: dict, code: str) -> list[str]:
    import tempfile

    py = _venv(p)
    with tempfile.TemporaryDirectory() as d:
        src, chk = os.path.join(d, "cand.py"), os.path.join(d, "check.py")
        open(src, "w", encoding="utf-8").write(code)
        open(chk, "w", encoding="utf-8").write(CHECKER)
        try:
            r = subprocess.run([py, chk, src], capture_output=True, text=True, timeout=60, cwd=d,
                               env=gc.sandbox_env(d))
        except Exception as e:
            raise CheckUnavailable(f"the API check could not run: {e!r}") from e
        tail = r.stdout.strip().splitlines()
        if not tail:
            raise CheckUnavailable(f"the API check produced no verdict: {(r.stderr or r.stdout).strip()[-200:]}")
        try:
            return json.loads(tail[-1])
        except ValueError as e:
            raise CheckUnavailable(f"the API check produced no verdict: {tail[-1][:200]}") from e


MYPY_CODES = {"call-arg", "attr-defined", "name-defined", "arg-type", "call-overload"}

# Finds a name in the *installed* library, for the things the docs do not document. NLTK publishes
# no page for `nltk.usage`, so no ranking recovers it, yet it is one `dir()` away in 3.6.3 —
# the version on this machine is evidence about itself that the documentation is not.
FINDER = r'''
import importlib, inspect, json, pkgutil, re, sys
root, query = sys.argv[1], sys.argv[2]
# A task statement is mostly words that name no API: "write a function that displays usage information
# of an object" scores a dozen encoders that merely mention "function". Only the distinctive words count.
STOP = set("""the and for with you your that this from into not are was has have can one all its but use
using write function functions should return returns given complete code python library method class
object objects information value values input output inputs outputs result results task make take takes
them their these those will would which what when where also just more most such same other another""".split())
words = {w for w in re.findall(r"[a-z_]{3,}", query.lower()) if w not in STOP}
if not words:
    print("[]")
    raise SystemExit
def first_line(doc):
    for line in (doc or "").strip().splitlines():
        line = " ".join(line.split())
        if line:
            return line[:160]
    return ""
def scan(obj, depth, seen, out):
    for name in dir(obj):
        if name.startswith("_"):
            continue
        try:
            sub = getattr(obj, name)
        except Exception:
            continue
        if inspect.ismodule(sub):
            if depth < 2 and getattr(sub, "__name__", "").startswith(root + "."):
                scan(sub, depth + 1, seen, out)
            continue
        if not callable(sub):
            continue
        key = f"{getattr(sub, '__module__', root)}.{name}"
        if key in seen:
            continue
        seen.add(key)
        doc = inspect.getdoc(sub) or ""
        low = name.lower()
        named = any(w in low for w in words)
        # a name that is the thing asked for beats a docstring that merely mentions it
        score = min(0.8, len(words & set(re.findall(r"[a-z_]{3,}", doc.lower()))) / len(words))
        if named:
            score += 1.2 + (0.3 if any(low.endswith(w) or w.endswith(low) for w in words) else 0.0)
        score -= 0.02 * key.count(".")
        if score > 0.2:
            out.append((round(score, 3), key, first_line(doc)))
mod = importlib.import_module(root)
found, seen = [], set()
scan(mod, 0, seen, found)
if len(found) < 3 and hasattr(mod, "__path__"):
    # `import scipy` does not import scipy.stats, and every interesting name lives one level down
    for info in list(pkgutil.iter_modules(mod.__path__))[:30]:
        try:
            scan(importlib.import_module(root + "." + info.name), 1, seen, found)
        except Exception:
            continue
def usable(key):
    """The dotted path if `a.b.c` resolves from the root module, else an import statement.

    `nltk.util.usage` is a true name but not reachable as an attribute in 3.6.3: `nltk.util` resolves
    to `nltk.stem.util`, so the obvious call raises AttributeError. The finder must not hand back a
    path the model cannot actually write.
    """
    cur = mod
    for part in key.split(".")[1:]:
        cur = getattr(cur, part, None)
        if cur is None:
            return "from " + ".".join(key.split(".")[:-1]) + " import " + key.split(".")[-1]
    return key
found.sort(reverse=True)
print(json.dumps([(sc, usable(k), d) for sc, k, d in found[:8]]))
'''


def find_api(p: dict, query: str) -> list[dict]:
    """Public names in the installed library that match a description, with the first doc line."""
    py = _venv(p)
    root = IMPORT_NAME.get(p["library"], p["library"])
    try:
        r = subprocess.run([py, "-c", FINDER, root, query], capture_output=True, text=True, timeout=90)
        return json.loads(r.stdout.strip().splitlines()[-1]) if r.stdout.strip() else []
    except Exception as e:
        raise CheckUnavailable(f"could not search the installed {p['library']} for names: {e!r}") from e


# Runs the candidate once with invented inputs. Static checks cannot see the failures that actually
# sank the last runs: `return buf.getvalue()` placed outside its `with` closes the buffer, so every
# answer raised ValueError while import names, signatures and types were all consistent. This asserts
# nothing and knows no expected value — it only reports that the code raised when called.
SMOKE = r'''
import importlib.util, inspect, json, sys, traceback, warnings
path, fname = sys.argv[1], sys.argv[2]
warnings.simplefilter("ignore")
spec = importlib.util.spec_from_file_location("cand", path)
mod = importlib.util.module_from_spec(spec)
try:
    spec.loader.exec_module(mod)
except Exception as e:
    print(json.dumps({"ok": False, "error": f"importing the code raised {type(e).__name__}: {e}"}))
    raise SystemExit
fn = getattr(mod, fname, None)
if not callable(fn):
    print(json.dumps({"ok": True}))
    raise SystemExit
try:
    sig = inspect.signature(fn)
except Exception:
    print(json.dumps({"ok": True}))
    raise SystemExit
def dummy(name, ann):
    t, h = str(ann).lower(), (name or "").lower()
    try:
        import numpy as np
        if "ndarray" in t or "array" in t or h.startswith(("arr", "a", "x", "y", "data")):
            return np.array([1, 2, 3])
    except Exception:
        pass
    try:
        import pandas as pd
        if "dataframe" in t or h.startswith("df"):
            return pd.DataFrame([[1, 2], [3, 4]])
        if "series" in t or h.startswith("ser"):
            return pd.Series([1, 2])
    except Exception:
        pass
    try:
        import sympy
        if "matrix" in t:
            return sympy.eye(2)
        if "symbol" in t or h in ("t", "z", "x", "s", "var", "a"):
            return sympy.Symbol(h or "x")
        if "expr" in t:
            return sympy.Symbol(h or "x")
    except Exception:
        pass
    for key, val in (("int", 1), ("float", 1.0), ("str", "x"), ("bool", True),
                     ("list", [1, 2]), ("tuple", (1, 2)), ("dict", {"a": 1})):
        if key in t:
            return val
    return object() if "object" in t or t in ("", "any") else None
args = [dummy(n, prm.annotation) for n, prm in sig.parameters.items()]
try:
    out = fn(*args)
except Exception:
    print(json.dumps({"ok": False, "error": "calling " + fname + "(...) raised "
                      + traceback.format_exc().strip().splitlines()[-1][:200]}))
    raise SystemExit
# A placeholder body returns None and gets called without complaint; the signature is the giveaway.
if out is None and "none" not in str(sig.return_annotation).lower():
    print(json.dumps({"ok": False, "error": fname + "(...) returned None, but it is declared to return "
                      + str(sig.return_annotation)[:80]}))
    raise SystemExit
def brief(o):
    try:
        text = repr(o)
    except Exception:
        text = "<no repr>"
    return " ".join(text.split())[:240]
print(json.dumps({"ok": True, "returned": type(out).__name__, "value": brief(out)}))
'''


def probe(p: dict, code: str) -> dict:
    """Run the candidate once with invented inputs and report what happened.

    `{"ok": True, "value": <repr of the return value>}` or `{"ok": False, "error": ...}`.
    The value is the model's own output under inputs nobody asserted anything about, so it gives the
    hidden test away to no one; but "it returned [1, 2]" is the kind of evidence a wrong answer dies
    against, where "no problems found" is not.
    """
    import tempfile

    m = re.search(r"^def\s+(\w+)", p["starting_code"], re.M)
    if not m:
        return {"ok": True, "value": ""}
    py = _venv(p)
    with tempfile.TemporaryDirectory() as d:
        src = os.path.join(d, "cand.py")
        open(src, "w", encoding="utf-8").write(code)
        try:
            r = subprocess.run([py, "-c", SMOKE, src, m.group(1)], capture_output=True, text=True, timeout=120,
                               cwd=d, env=gc.sandbox_env(d))
        except Exception as e:
            raise CheckUnavailable(f"the code could not be run at all: {e!r}") from e
        tail = r.stdout.strip().splitlines()
        if not tail:
            raise CheckUnavailable("the code could not be run at all: "
                                   f"{(r.stderr or r.stdout).strip()[-200:] or 'no output'}")
        try:
            return json.loads(tail[-1])
        except ValueError as e:
            raise CheckUnavailable(f"the code could not be run at all: {tail[-1][:200]}") from e


def smoke(p: dict, code: str) -> list[str]:
    """Anything wrong that only shows up when the code is called."""
    rec = probe(p, code)
    return [] if rec.get("ok") else [f"running the code failed: {rec.get('error')}"]


def type_check(p: dict, code: str) -> list[str]:
    import tempfile

    env = gc.env_dir(p)
    py = _venv(p)
    with tempfile.TemporaryDirectory() as d:
        src = os.path.join(d, "cand.py")
        open(src, "w", encoding="utf-8").write(code)
        try:
            r = subprocess.run([sys.executable, "-m", "mypy", "--python-executable", py,
                                "--ignore-missing-imports", "--follow-imports=silent", "--show-error-codes",
                                "--check-untyped-defs", "--no-error-summary", "--hide-error-context",
                                "--cache-dir", os.path.join(gc.ENV_ROOT, ".mypy_cache", os.path.basename(env)), src],
                               capture_output=True, text=True, timeout=120)
        except Exception as e:
            raise CheckUnavailable(f"the type check could not run: {e!r}") from e
    if "No module named mypy" in (r.stderr or ""):
        raise CheckUnavailable("the type check could not run: mypy is not installed for this interpreter")
    out = []
    for line in r.stdout.splitlines():
        m = re.match(r".*?:(\d+): error: (.*)  \[([\w-]+)\]$", line)
        if m and m.group(3) in MYPY_CODES:
            out.append(f"line {m.group(1)}: {m.group(2)}")
    return out[:5]


def check_all(p: dict, code: str) -> list[str]:
    """Syntax, then the API check and the type check against the installed version. Never the hidden test.

    Raises `CheckUnavailable` when a check cannot be run: an empty list means the code was checked
    and nothing was found, and callers must not be able to mistake one for the other.
    """
    try:
        ast.parse(code)
    except SyntaxError as e:
        return [f"SyntaxError: {e}"]
    issues = api_check(p, code)
    try:
        issues += [t for t in type_check(p, code) if not any(t.split(": ", 1)[-1] in i for i in issues)]
    except CheckUnavailable:
        # The API check is the one that knows the installed version's names and signatures, and it
        # ran; the type check only adds to it. Losing its findings because the second opinion is
        # missing would repeat the original mistake in the other direction.
        pass
    # last, because a crash is the most concrete thing that can be said about the code
    return issues + smoke(p, code)


# --------------------------------------------------------------- strategies
def api_check_or_note(p: dict, code: str) -> list[str]:
    """`api_check` for the one-shot strategies, where an unavailable checker is a finding, not a pass."""
    try:
        return api_check(p, code)
    except CheckUnavailable as e:
        return [f"not checked: {e}"]


class Coder:
    def __init__(self, model: str = "granite4.2-3b" + THINK):
        self.model = model
        thinking = model.endswith(THINK)
        base = model.removesuffix(THINK)
        n_ctx = 16384 if thinking else 8192
        if BACKEND in ("ollama", "llamaserver"):
            from coding.ollama_engine import LlamaServerEngine, OllamaEngine
            self.engine = (OllamaEngine if BACKEND == "ollama" else LlamaServerEngine)(n_ctx=n_ctx)
        else:
            from coding.kvrag import KVEngine
            self.engine = KVEngine(os.path.join(MODELS_DIR, MODELS[base]), n_ctx=n_ctx)
        self.prompter = Prompter(self.engine, thinking)
        self.max_tokens = int(os.environ.get("THINK_TOKENS", 4096)) if thinking else 450
        self.cache = load_cache()

    def _gen(self, p: dict, chunks: list[str], mode: str, extra: str = "") -> dict:
        pre, tail = self.prompter.split(task_text(p) + extra)
        self.engine.set_prefix(pre)
        fn = self.engine.answer_kv if mode == "kv" else self.engine.answer_text
        r = fn(chunks or [NO_DOCS], tail, max_tokens=self.max_tokens)
        if self.prompter.thinking and "</think>" not in r["text"]:
            # thinking hit the budget: close it and make the model answer from what it has so far
            r2 = fn(chunks or [NO_DOCS], tail + r["text"].rstrip() + "\n</think>\n", max_tokens=1024)
            r = {**r2, "text": r["text"].rstrip() + "\n</think>\n" + r2["text"], "ttft_s": r["ttft_s"],
                 "completion_tokens": r["completion_tokens"] + r2["completion_tokens"],
                 "wall_s": r["wall_s"] + r2["wall_s"], "forced_answer": True}
        return r

    def run(self, strategy: str, p: dict, draft: dict | None = None) -> dict:
        """`draft`: for `agent`, the saved rag_text record of the same problem. Greedy
        decoding makes it identical to regenerating, so its draft and costs are reused."""
        t0 = time.time()
        rec: dict = {"retrieval_s": 0.0, "llm_calls": 1}
        if strategy == "harness":
            from coding.harness import Harness

            out = Harness(self.engine, self.prompter.t).solve(p, task_text(p).replace(" and nothing else", ""))
            ok, err = gc.run(p, out["code"])
            rec.update(out, passed=ok, error=None if ok else err[-300:], llm_calls=out["turns"],
                       wall_s=time.time() - t0)
            return rec
        if strategy in ("repair", "verify") and draft:
            r = {"text": draft["raw"], "ttft_s": draft["ttft_s"], "prefill_tokens": draft["prefill_tokens"],
                 "context_tokens": draft["context_tokens"], "completion_tokens": draft["completion_tokens"],
                 "wall_s": draft["llm_s"], "forced_answer": draft.get("forced_answer", False)}
            rec["draft_reused"] = True
        elif strategy in ("closed", "repair", "verify"):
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
                   context_tokens=r["context_tokens"], completion_tokens=r["completion_tokens"],
                   forced_answer=r.get("forced_answer", False))
        code = extract_code(r["text"], p)
        llm_s = r["wall_s"]
        if strategy in ("agent", "repair"):
            issues = api_check_or_note(p, code)
            rec["issues"] = issues
            if issues:
                pin = f"{p['library']}=={p['version']}"
                names = re.findall(r"similar names in `([\w.]+)`: ([\w, ]+)", " ".join(issues))
                qs = [f"{pin} {n.strip()}" for lst in re.findall(r"it exists as: ([\w., ]+)", " ".join(issues))
                      for n in lst.split(",")[:2]]
                qs += [f"{pin} {mod}.{n.strip()}" for mod, lst in names for n in lst.split(",")[:2]]
                qs += [f"{pin} {m}" for m in re.findall(r"`([\w.]+)\(\)` has no keyword", " ".join(issues))]
                extra_chunks: list[str] = []
                if qs:
                    t1 = time.time()
                    outs = magnet.search_many(qs[:3], k=4)
                    res = [x for o in outs for x in o.get("results", [])]
                    extra_chunks = render_chunks(rank_chunks(p["problem"] + " " + " ".join(issues), res, top=3), 300)
                    rec["retrieval_s"] += time.time() - t1
                base_chunks = self.cache[str(p["example_id"])]["chunks"] if strategy == "agent" else []
                fix = ("\n\nA previous attempt was:\n```python\n" + code + "\n```\nChecking it against the installed "
                       f"{pin} found these problems:\n- " + "\n- ".join(issues) +
                       "\nFix them. Reply with the complete corrected code in a single ```python block.")
                r2 = self._gen(p, (extra_chunks + base_chunks)[:7], "text", extra=fix)
                code = extract_code(r2["text"], p)
                llm_s += r2["wall_s"]
                rec["llm_calls"] = 2
                rec["repaired"] = True
                rec["issues_after"] = api_check_or_note(p, code)
        if strategy == "verify":
            code, llm_s = self._verify(p, code, rec, llm_s)
        ok, err = gc.run(p, code)
        rec.update(code=code, passed=ok, error=None if ok else err[-300:], llm_s=llm_s, wall_s=time.time() - t0)
        return rec

    def _verify(self, p: dict, code: str, rec: dict, llm_s: float) -> tuple[str, float]:
        """Look up every library API the draft uses in version-pinned docs, then revise against them."""
        pin = f"{p['library']}=={p['version']}"
        names = api_names(code, p["library"])
        issues = api_check_or_note(p, code)
        t1 = time.time()
        docs = symbol_docs(p, names) if names else []
        rec.update(issues=issues, verify_names=names, n_chunks=len(docs), retrieval_s=time.time() - t1)
        if not docs and not issues:
            return code, llm_s
        ask = ("\n\nYour draft solution:\n```python\n" + code + "\n```\n"
               + (f"Checking it against the installed {pin} found these problems:\n- " + "\n- ".join(issues) + "\n"
                  if issues else "")
               + f"The documentation excerpts above are the official {pin} docs for the APIs the draft uses. Check "
               "every library call in the draft against them: does it exist in this version, under this module path, "
               "with these parameters, return values and behaviour? Fix anything that differs, and prefer the "
               "documentation over what you remember. If the draft already matches, return it unchanged. Reply with "
               "the complete code in a single ```python block.")
        r2 = self._gen(p, docs, "text", extra=ask)
        new = extract_code(r2["text"], p)
        after = api_check_or_note(p, new)
        rec.update(llm_calls=2, revised=new != code, issues_after=after, verify_raw=r2["text"])
        # never trade a clean draft for one the checker objects to
        if after and len(after) > len(issues):
            rec["revision_rejected"] = True
            return code, llm_s + r2["wall_s"]
        return new, llm_s + r2["wall_s"]

    def _ttft_warm(self, p: dict, chunks: list[str]) -> float:
        pre, tail = self.prompter.split(task_text(p))
        self.engine.set_prefix(pre)
        return self.engine.answer_kv(chunks or [NO_DOCS], tail, max_tokens=1)["ttft_s"]

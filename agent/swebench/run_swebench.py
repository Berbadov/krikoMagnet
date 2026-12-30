"""SWE-bench Lite predictions with Granite 4.2 + Magnet (Agentless-style pipeline).

Meant to be run by you on a GPU box; it only *produces* predictions.jsonl.
Scoring is done by the official SWE-bench Docker harness.

Per instance:
  1. checkout     bare mirror per repo, worktree at base_commit
  2. localize     files named in the issue/traceback + BM25 over path and source,
                  then the model picks <=3 files from the top 15
  3. context      the most relevant classes/functions of those files (line-numbered)
                  + Magnet docs pinned to the repo version (`sympy==1.12 ...`)
  4. edit         the model writes SEARCH/REPLACE blocks; they must match exactly
                  (whitespace-tolerant fallback) and the file must still compile
  5. retry        up to --attempts samples with feedback; first valid patch wins

LLM: any OpenAI-compatible endpoint (llama-server, vLLM, Ollama). Granite's
thinking is toggled with chat_template_kwargs.enable_thinking.

  python run_swebench.py --out preds.jsonl --limit 10
  python run_swebench.py --out preds_nomagnet.jsonl --no-magnet     # ablation
"""
from __future__ import annotations

import argparse
import ast
import json
import math
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.request
from collections import Counter

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

REPO_CACHE = os.environ.get("SWE_REPOS", os.path.expanduser("~/swe_repos"))
LLM_URL = os.environ.get("LLM_BASE_URL", "http://127.0.0.1:8080/v1")
LLM_MODEL = os.environ.get("LLM_MODEL", "granite-4.2-3b")
LLM_KEY = os.environ.get("LLM_API_KEY", "none")

# repo -> package name Magnet's docs sites answer for
PKG = {"django/django": "django", "sympy/sympy": "sympy", "scikit-learn/scikit-learn": "scikit-learn",
       "matplotlib/matplotlib": "matplotlib", "pytest-dev/pytest": "pytest", "sphinx-doc/sphinx": "sphinx",
       "astropy/astropy": "astropy", "psf/requests": "requests", "pallets/flask": "flask",
       "pydata/xarray": "xarray", "pylint-dev/pylint": "pylint", "mwaskom/seaborn": "seaborn"}


# ----------------------------------------------------------------- LLM
def chat(messages: list[dict], max_tokens: int, temperature: float, thinking: bool) -> str:
    body = {"model": LLM_MODEL, "messages": messages, "max_tokens": max_tokens, "temperature": temperature,
            "chat_template_kwargs": {"enable_thinking": thinking}}
    req = urllib.request.Request(LLM_URL.rstrip("/") + "/chat/completions", data=json.dumps(body).encode(),
                                 headers={"Content-Type": "application/json", "Authorization": f"Bearer {LLM_KEY}"})
    with urllib.request.urlopen(req, timeout=1800) as r:
        msg = json.loads(r.read())["choices"][0]["message"]
    text = msg.get("content") or ""
    return re.sub(r"<think>.*?</think>", "", text, flags=re.S).strip()


# ------------------------------------------------------------- checkout
def checkout(repo: str, commit: str) -> str:
    os.makedirs(REPO_CACHE, exist_ok=True)
    mirror = os.path.join(REPO_CACHE, repo.replace("/", "__") + ".git")
    if not os.path.exists(mirror):
        subprocess.run(["git", "clone", "--bare", "--quiet", f"https://github.com/{repo}.git", mirror], check=True)
    wt = tempfile.mkdtemp(prefix="swe_")
    subprocess.run(["git", "--git-dir", mirror, "worktree", "add", "--detach", "--force", "-q", wt, commit], check=True)
    return wt


def drop_worktree(repo: str, wt: str) -> None:
    mirror = os.path.join(REPO_CACHE, repo.replace("/", "__") + ".git")
    subprocess.run(["git", "--git-dir", mirror, "worktree", "remove", "--force", wt], capture_output=True)


# -------------------------------------------------------------- localize
_TOK = re.compile(r"[A-Za-z_][A-Za-z0-9_]{2,}")


def toks(s: str) -> list[str]:
    out = []
    for t in _TOK.findall(s):
        out.append(t.lower())
        out += [p.lower() for p in re.findall(r"[A-Z]?[a-z]+|[A-Z]+(?![a-z])", t) if len(p) > 2]
        out += [p.lower() for p in t.split("_") if len(p) > 2]
    return out


def py_files(wt: str) -> list[str]:
    r = subprocess.run(["git", "ls-files", "*.py"], cwd=wt, capture_output=True, text=True)
    return [f for f in r.stdout.splitlines() if not re.search(r"(^|/)(tests?|testing|docs?|examples?)/", f)]


def localize(wt: str, issue: str, k: int = 15) -> list[str]:
    files = py_files(wt)
    mentioned = set()
    for f in files:
        mod = f[:-3].replace("/", ".")
        if f in issue or mod in issue or (os.path.basename(f) in issue and len(os.path.basename(f)) > 8):
            mentioned.add(f)
    q = Counter(toks(issue))
    docs = {}
    df: Counter = Counter()
    for f in files:
        try:
            src = open(os.path.join(wt, f), errors="ignore").read()[:200_000]
        except OSError:
            continue
        c = Counter(toks(f) * 3 + toks(src))
        docs[f] = c
        df.update(c.keys())
    n = len(docs) or 1
    avg = sum(sum(c.values()) for c in docs.values()) / n

    def bm25(c: Counter) -> float:
        L = sum(c.values())
        s = 0.0
        for t, qf in q.items():
            if t in c:
                idf = math.log(1 + (n - df[t] + 0.5) / (df[t] + 0.5))
                s += idf * c[t] * 2.2 / (c[t] + 1.2 * (0.25 + 0.75 * L / avg))
        return s

    ranked = sorted(docs, key=lambda f: -bm25(docs[f]))
    out = [f for f in ranked if f in mentioned] + [f for f in ranked if f not in mentioned]
    return out[:k]


def pick_files(issue: str, cands: list[str], thinking: bool) -> list[str]:
    msg = ("Here is a GitHub issue and a list of candidate files. Which files most likely need to be edited "
           "to fix the issue? Reply with up to 3 paths from the list, one per line, nothing else.\n\n"
           f"### Issue\n{issue[:6000]}\n\n### Candidate files\n" + "\n".join(cands))
    out = chat([{"role": "user", "content": msg}], 200, 0.0, thinking)
    picked = [l.strip(" -*`") for l in out.splitlines() if l.strip(" -*`") in cands]
    return (picked or cands[:2])[:3]


def code_context(wt: str, files: list[str], issue: str, budget_lines: int = 500) -> str:
    q = set(toks(issue))
    blocks = []
    for f in files:
        src = open(os.path.join(wt, f), errors="ignore").read()
        lines = src.splitlines()
        try:
            tree = ast.parse(src)
        except SyntaxError:
            blocks.append((1.0, f, 1, min(len(lines), 120), lines))
            continue
        nodes = [n for n in ast.walk(tree) if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef))]
        for nd in nodes:
            a, b = nd.lineno, getattr(nd, "end_lineno", nd.lineno)
            if isinstance(nd, ast.ClassDef) and b - a > 80:
                b = a + 15  # class header; methods are separate nodes
            body = "\n".join(lines[a - 1:b])
            overlap = len(q & set(toks(body)))
            name_hit = 3.0 if nd.name.lower() in issue.lower() else 0.0
            blocks.append((overlap / math.sqrt(1 + b - a) + name_hit, f, a, b, lines))
    blocks.sort(key=lambda x: -x[0])
    used, shown, out = 0, set(), []
    for score, f, a, b, lines in blocks:
        if (f, a) in shown or used + (b - a + 1) > budget_lines:
            continue
        shown.add((f, a))
        used += b - a + 1
        out.append((f, a, b, lines))
    out.sort(key=lambda x: (x[0], x[1]))
    text = []
    for f, a, b, lines in out:
        text.append(f"### {f} (lines {a}-{b})\n" + "\n".join(f"{i:5d} {lines[i - 1]}" for i in range(a, b + 1)))
    return "\n\n".join(text)


def magnet_docs(repo: str, version: str, issue: str) -> str:
    import magnet_client as magnet

    pkg = PKG.get(repo)
    if not pkg:
        return ""
    words = [w for w in re.findall(r"[A-Za-z_][\w.]{3,}", issue)][:40]
    dotted = [w for w in words if "." in w and not w.endswith(".py")][:4]
    plain = [w for w in words if "." not in w][:8]
    qs = [f"{pkg}=={version} {' '.join(dotted + plain[:4])}", f"{pkg}=={version} {' '.join(plain)}"]
    outs = magnet.search_many(qs, k=4)
    res = [x for o in outs for x in o.get("results", [])]
    if not res:
        return ""
    from agent import reranker
    from retrieval import pack, passages_from_results

    best, _ = reranker().rank(issue[:2000], passages_from_results(res, 60000), top=4)
    return pack(best, max_words=500)


# ------------------------------------------------------------------ edit
EDIT_RE = re.compile(r"(?:^|\n)([\w./-]+\.py)\s*\n<<<<<<< SEARCH\n(.*?)\n=======\n(.*?)\n>>>>>>> REPLACE", re.S)

EDIT_FMT = """Reply with one or more edits in exactly this format (no other text):

path/to/file.py
<<<<<<< SEARCH
<exact existing lines, copied verbatim without line numbers>
=======
<replacement lines>
>>>>>>> REPLACE
"""


def apply_edits(wt: str, text: str, allowed: list[str]) -> tuple[list[str], str]:
    edits = EDIT_RE.findall(text)
    if not edits:
        return [], "no SEARCH/REPLACE block found"
    touched = []
    for path, search, replace in edits:
        if path not in allowed:
            return [], f"{path} is not one of the files shown"
        fp = os.path.join(wt, path)
        src = open(fp).read()
        if search == "":
            return [], f"empty SEARCH block for {path}"
        if search in src:
            src = src.replace(search, replace, 1)
        else:
            # whitespace-tolerant: match on stripped lines
            s_lines = [l.strip() for l in search.splitlines()]
            lines = src.splitlines(keepends=True)
            hit = None
            for i in range(len(lines) - len(s_lines) + 1):
                if [l.strip() for l in lines[i:i + len(s_lines)]] == s_lines:
                    hit = i
                    break
            if hit is None:
                return [], f"SEARCH block for {path} does not match the file"
            indent = re.match(r"\s*", lines[hit]).group(0)
            first_indent = re.match(r"\s*", search.splitlines()[0]).group(0) if search.strip() else ""
            rep = [(indent + l[len(first_indent):] if l.startswith(first_indent) else l) for l in replace.splitlines()]
            lines[hit:hit + len(s_lines)] = [l + "\n" for l in rep]
            src = "".join(lines)
        try:
            compile(src, path, "exec")
        except SyntaxError as e:
            return [], f"edit leaves {path} with a SyntaxError: {e}"
        open(fp, "w").write(src)
        touched.append(path)
    return touched, ""


def solve(inst: dict, args) -> dict:
    t0 = time.time()
    wt = checkout(inst["repo"], inst["base_commit"])
    try:
        issue = inst["problem_statement"]
        cands = localize(wt, issue)
        files = pick_files(issue, cands, args.thinking)
        ctx = code_context(wt, files, issue)
        docs = "" if args.no_magnet else magnet_docs(inst["repo"], inst.get("version", ""), issue)
        base = (f"You are fixing a bug in the {inst['repo']} repository (version {inst.get('version', '?')}).\n\n"
                f"### Issue\n{issue[:8000]}\n\n### Relevant code\n{ctx}\n\n"
                + (f"### Library documentation (from Magnet)\n{docs}\n\n" if docs else "")
                + "Make the smallest change that fixes the issue. " + EDIT_FMT)
        msgs = [{"role": "user", "content": base}]
        patch, log = "", []
        for attempt in range(args.attempts):
            temp = 0.0 if attempt == 0 else 0.7
            out = chat(msgs, 2048, temp, args.thinking)
            touched, err = apply_edits(wt, out, files)
            if touched:
                patch = subprocess.run(["git", "diff"], cwd=wt, capture_output=True, text=True).stdout
                if patch.strip():
                    break
                err = "edits produced no change"
            log.append(err)
            subprocess.run(["git", "checkout", "-q", "--", "."], cwd=wt)
            msgs = [{"role": "user", "content": base},
                    {"role": "assistant", "content": out},
                    {"role": "user", "content": f"That did not apply: {err}. Try again. " + EDIT_FMT}]
        return {"instance_id": inst["instance_id"], "model_name_or_path": f"{LLM_MODEL}+magnet"
                if not args.no_magnet else LLM_MODEL, "model_patch": patch,
                "_meta": {"files": files, "candidates": cands[:5], "docs_chars": len(docs), "attempts": len(log) + 1,
                          "errors": log, "seconds": round(time.time() - t0, 1)}}
    finally:
        drop_worktree(inst["repo"], wt)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default="preds.jsonl")
    ap.add_argument("--limit", type=int, default=0)
    ap.add_argument("--instances", default="", help="comma-separated instance ids")
    ap.add_argument("--attempts", type=int, default=3)
    ap.add_argument("--thinking", action="store_true", help="enable Granite thinking (slower, usually better)")
    ap.add_argument("--no-magnet", action="store_true", help="ablation: no documentation retrieval")
    ap.add_argument("--dry-run", action="store_true", help="localize + build prompts only, no LLM calls")
    args = ap.parse_args()

    from datasets import load_dataset

    data = list(load_dataset("princeton-nlp/SWE-bench_Lite", split="test"))
    if args.instances:
        keep = set(args.instances.split(","))
        data = [d for d in data if d["instance_id"] in keep]
    if args.limit:
        data = data[:args.limit]
    if not args.no_magnet and not args.dry_run:
        import magnet_client as magnet

        magnet.ensure_server()
    done = set()
    if os.path.exists(args.out):
        done = {json.loads(l)["instance_id"] for l in open(args.out) if l.strip()}
    for i, inst in enumerate(data, 1):
        if inst["instance_id"] in done:
            continue
        if args.dry_run:
            wt = checkout(inst["repo"], inst["base_commit"])
            try:
                cands = localize(wt, inst["problem_statement"])
                gold = re.findall(r"^diff --git a/(\S+)", inst["patch"], re.M)
                ctx = code_context(wt, cands[:3], inst["problem_statement"])
                print(f"[{i}] {inst['instance_id']}: gold {gold} | top3 {cands[:3]} | "
                      f"gold@15 {all(g in cands for g in gold)} | ctx {len(ctx.splitlines())} lines")
            finally:
                drop_worktree(inst["repo"], wt)
            continue
        rec = solve(inst, args)
        meta = rec.pop("_meta")
        with open(args.out, "a") as f:
            f.write(json.dumps(rec) + "\n")
        with open(args.out + ".meta", "a") as f:
            f.write(json.dumps({"instance_id": inst["instance_id"], **meta}) + "\n")
        print(f"[{i}/{len(data)}] {inst['instance_id']}: {'patch' if rec['model_patch'] else 'NO PATCH'} "
              f"({meta['seconds']}s, files {meta['files']})", flush=True)


if __name__ == "__main__":
    main()

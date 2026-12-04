"""Magnet-first coding harness: the model reasons, Magnet supplies the facts.

A multi-turn loop with native Granite tool calls (thinking on in every turn):

  search_docs(query)  version-pinned Magnet docs, ranked by the symbol asked about
  fetch_page(url)     one documentation page in full, when a passage is cut off
  check_code(code)    syntax + API check + mypy, all against the installed version

Magnet is reached over MCP (`magnet mcp`): the agent and Magnet talk the same tool protocol any
other MCP client uses, instead of a bespoke HTTP call.

The model is told not to trust its memory of the library. The harness enforces it: an
answer given before any lookup is sent back once, and every answer is checked; findings go
back as a new turn (up to `repairs` times). The hidden test is never used.
"""
from __future__ import annotations

import re
import time

import magnet_client as magnet

from coding.agent_code import best_passages, check_all, extract_code

TOOLS = [
    {"type": "function", "function": {
        "name": "search_docs",
        "description": "Search the official documentation of the exact library version this task uses. Query "
                       "with a fully qualified API name (e.g. scipy.linalg.lu) or a short description of what "
                       "you need. Returns the matching documentation passages.",
        "parameters": {"type": "object", "properties": {"query": {"type": "string", "description": "API name or description"}},
                       "required": ["query"]}}},
    {"type": "function", "function": {
        "name": "fetch_page",
        "description": "Read one documentation page in full. Use it when a passage from search_docs is cut "
                       "off, or when the page also describes parameters and return values you still need.",
        "parameters": {"type": "object", "properties": {"url": {"type": "string", "description": "http(s) URL, e.g. from a search_docs result"}},
                       "required": ["url"]}}},
    {"type": "function", "function": {
        "name": "check_code",
        "description": "Check Python code against the installed library version: syntax, imports, attribute "
                       "names, keyword arguments and a static type check. It does not run any tests.",
        "parameters": {"type": "object", "properties": {"code": {"type": "string", "description": "complete code"}},
                       "required": ["code"]}}},
]

SYSTEM = ("You write Python code that must run with one specific version of a library. What you remember about "
          "the library may come from a different version, so do not rely on it: look up every library function, "
          "class, attribute and argument you plan to use with search_docs, and when the documentation and your "
          "memory disagree, follow the documentation. check_code inspects the version that is actually "
          "installed, so when it disagrees with the documentation (which may describe a newer version), "
          "check_code is right. If something does not exist in this version, do not keep searching for it: "
          "implement that behaviour yourself with what the version does have. If a passage is cut off, fetch_page "
          "reads the whole page. Check your code with check_code before you answer. The "
          "final answer is the complete code (including the given imports and signature) in a single ```python "
          "block.")

def _ver(s: str) -> tuple:
    return tuple(int(x) for x in re.findall(r"\d+", s)[:3])


def version_notes(results: list[dict], query: str, p: dict) -> list[str]:
    """`New in version X` notes for the queried symbol, judged against the pinned version."""
    sym = re.findall(r"[A-Za-z_][\w.]*", query)
    if not sym:
        return []
    name = sym[-1].rsplit(".", 1)[-1]
    pinned, lib = _ver(p["version"]), p["library"]
    out: list[str] = []
    for r in results:
        if not (r.get("title") or "").rsplit(".", 1)[-1] == name and name not in (r.get("url") or "").rsplit("/", 1)[-1]:
            continue  # only the symbol's own page: other pages' notes are about other things
        for kind, v in re.findall(r"(New in version|Added in version|Changed in version|Deprecated since version)"
                                  r"\s*:?\s*v?(\d+\.\d+(?:\.\d+)?)", r.get("clean_markdown") or ""):
            if kind in ("New in version", "Added in version") and _ver(v) > pinned:
                note = (f"`{name}` was added in {lib} {v}, after {lib}=={p['version']}: it does not exist in this "
                        "version. Implement the behaviour yourself with what this version has.")
            else:
                note = f"Documentation note for `{name}`: {kind} {v} (this task uses {lib}=={p['version']})."
            if note not in out:
                out.append(note)
    return out[:4]


_CALL = re.compile(r"<tool_call>\s*<function=([\w-]+)>(.*?)(?:</function>|$)", re.S)
_PARAM = re.compile(r"<parameter=(\w+)>\n?(.*?)\n?</parameter>", re.S)


class Harness:
    def __init__(self, engine, template, max_turns: int = 10, think_tokens: int = 3072, repairs: int = 2):
        self.engine, self.t = engine, template
        self.max_turns, self.think_tokens, self.repairs = max_turns, think_tokens, repairs

    def _gen(self, messages: list[dict]) -> dict:
        prompt = self.t.render(messages=messages, tools=TOOLS, add_generation_prompt=True, enable_thinking=True,
                               bos_token="", eos_token="")
        self.engine.set_prefix("")
        r = self.engine.answer_text([], prompt, max_tokens=self.think_tokens)
        if "</think>" not in r["text"]:  # thinking hit the budget: close it and answer from it
            head = r["text"].rstrip() + "\n</think>\n"
            r2 = self.engine.answer_text([], prompt + head, max_tokens=1024)
            r = {**r2, "text": head + r2["text"], "completion_tokens": r["completion_tokens"] + r2["completion_tokens"],
                 "wall_s": r["wall_s"] + r2["wall_s"], "forced": True}
        return r

    def search(self, p: dict, query: str) -> str:
        pin = f"{p['library']}=={p['version']}"
        results = magnet.search_many([query if pin in query else f"{pin} {query}"], k=4)[0].get("results", [])
        ps = best_passages(results, query, n=3)
        if not ps:
            return f"No {pin} documentation found for `{query}`. Try another API name or a broader description."
        out = []
        for x in ps:
            unpinned = re.search(r"/(latest|stable|main|master|dev)/", x.url)
            label = f" (latest docs, not {pin}: they may describe newer features)" if unpinned else ""
            out.append(f"[{x.title}] ({x.url}){label}\n{x.text}")
        notes = version_notes(results, query, p)
        return "\n\n".join(out) + (("\n\n" + "\n".join(notes)) if notes else "")

    def check(self, p: dict, code: str) -> str:
        issues = check_all(p, code)
        pin = f"{p['library']}=={p['version']}"
        if not issues:
            return f"No problems found against the installed {pin} (this does not run tests)."
        return f"Problems found against the installed {pin}:\n- " + "\n- ".join(issues)

    def solve(self, p: dict, task: str) -> dict:
        pin = f"{p['library']}=={p['version']}"
        msgs = [{"role": "system", "content": SYSTEM}, {"role": "user", "content": task}]
        log: list[dict] = []
        transcript: list[dict] = []  # every turn's full output, thinking included, and what came back
        code, nudged, repairs, toks, llm_s = "", False, 0, 0, 0.0
        n_msgs = len(msgs)
        for turn in range(self.max_turns):
            if transcript:
                transcript[-1]["then"] = msgs[n_msgs + 1:]  # tool result / harness feedback after that turn
            n_msgs = len(msgs)
            r = self._gen(msgs)
            toks += r["completion_tokens"]
            llm_s += r["wall_s"]
            transcript.append({"turn": turn + 1, "raw": r["text"], "tokens": r["completion_tokens"],
                               "forced": r.get("forced", False), "wall_s": round(r["wall_s"], 1)})
            visible = r["text"].rsplit("</think>", 1)[-1]
            call = _CALL.search(visible)
            if call:
                name, args = call.group(1), dict(_PARAM.findall(call.group(2)))
                if name == "search_docs":
                    t0 = time.time()
                    result = self.search(p, args.get("query", ""))
                    log.append({"tool": name, "query": args.get("query", ""), "s": time.time() - t0,
                                "found": not result.startswith("No ")})
                elif name == "fetch_page":
                    url = args.get("url", "").strip()
                    t0 = time.time()
                    page = magnet.fetch(url, max_chars=12000)
                    if page.get("ok"):
                        head = page.get("final_url") or url
                        result = f"[{head}]\n{page.get('text', '')}"[:12000]
                    else:
                        result = f"Could not read {url}: {page.get('error') or 'fetch failed'}"
                    log.append({"tool": name, "url": url, "ok": bool(page.get("ok")), "s": time.time() - t0})
                elif name == "check_code":
                    code = extract_code(args.get("code", ""), p) or code
                    result = self.check(p, args.get("code", ""))
                    log.append({"tool": name, "ok": result.startswith("No problems"), "result": result[:300]})
                else:
                    result = f"Unknown function `{name}`. Available: search_docs, fetch_page, check_code."
                    log.append({"tool": name})
                msgs.append({"role": "assistant", "content": visible[:call.start()].strip(),
                             "tool_calls": [{"function": {"name": name, "arguments": args}}]})
                msgs.append({"role": "tool", "content": result})
                continue
            code = extract_code(visible, p)
            msgs.append({"role": "assistant", "content": visible.strip()})
            if not any(x.get("tool") == "search_docs" for x in log) and not nudged:
                nudged = True
                log.append({"nudge": "lookup"})
                msgs.append({"role": "user", "content": f"Before the final answer, look up the {p['library']} APIs "
                             f"you used with search_docs and make sure they exist and behave this way in {pin}."})
                continue
            issues = check_all(p, code)
            if issues and repairs < self.repairs:
                repairs += 1
                log.append({"auto_check": issues})
                msgs.append({"role": "user", "content": f"An automatic check against the installed {pin} found:\n- "
                             + "\n- ".join(issues) + "\nFix the code. Use search_docs if you need the documentation."})
                continue
            break
        if transcript:
            transcript[-1]["then"] = msgs[n_msgs + 1:]
        return {"code": code, "turns": turn + 1, "tools": log, "transcript": transcript, "searches": sum(x.get("tool") == "search_docs" for x in log),
                "completion_tokens": toks, "llm_s": llm_s, "final_text": msgs[-1].get("content", "")[-2000:]}

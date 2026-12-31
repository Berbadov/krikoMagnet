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

import ast
import re
import time

import magnet_client as magnet

from coding.agent_code import CheckUnavailable, best_passages, check_all, extract_code, find_api, probe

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
        "name": "find_api",
        "description": "List names that exist in the installed library version and match a short description, with "
                       "the first line of each one's documentation. Use it when search_docs returns nothing but "
                       "the behaviour you need must already exist in the library.",
        "parameters": {"type": "object", "properties": {"description": {"type": "string", "description": "short description, e.g. 'show usage information of an object'"}},
                       "required": ["description"]}}},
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
          "implement that behaviour yourself with what the version does have. Some documented-in-spirit APIs have "
          "no documentation page at all; when search_docs finds nothing but the behaviour must exist, find_api "
          "lists the names that actually exist in the installed version. If a passage is cut off, fetch_page "
          "reads the whole page. Check your code with check_code before you answer. The "
          "final answer is the complete code (including the given imports and signature) in a single ```python "
          "block.")
def _ver(s: str) -> tuple:
    return tuple(int(x) for x in re.findall(r"\d+", s)[:3])


def _at_anchor(text: str, url: str, window: int = 4000) -> str:
    """The part of a page around the anchor the URL points at.

    Sphinx keeps a whole module on one page (`sympy/integrals.html` carries every transform), so a
    fetched page arrives as tens of thousands of characters. Handed all of it, a small model stops
    answering and starts quoting: one run ended with pasted documentation instead of code. A window
    around the anchor is what was asked for.
    """
    if not text:
        return ""
    frag = url.split("#", 1)[1] if "#" in url else ""
    for needle in (frag, frag.rsplit(".", 1)[-1] if frag else ""):
        if not needle or len(needle) < 4:
            continue
        at = text.lower().find(needle.lower())
        if at < 0:
            continue
        start = max(0, at - 300)
        return text[start:start + window]
    return text[:window]


def version_notes(results: list[dict], query: str, p: dict) -> list[str]:
    """`New in version X` notes for the queried symbol, judged against the pinned version."""
    sym = re.findall(r"[A-Za-z_][\w.]*", query)
    if not sym:
        return []
    name = sym[-1].rsplit(".", 1)[-1]
    pinned, lib = _ver(p["version"]), p["library"]
    out: list[str] = []
    for r in results:
        url, title = r.get("url") or "", r.get("title") or ""
        # Only the symbol's own API page speaks for the symbol. Release notes and tutorials carry
        # notes for other symbols, and claiming "this does not exist in your version" from a page
        # that is not even version-pinned (pandas serves only /docs/) sent the model down a wrong path.
        own_page = f"/generated/{name}.html" in url or title.rsplit(".", 1)[-1] == name
        changelog = any(t in url for t in ("/release", "release-", "whatsnew", "changelog", "/news"))
        unpinned = any(t in url for t in ("/latest/", "/stable/", "/dev/", "/main/", "/master/")) or "pandas.pydata.org/docs/" in url
        if not own_page or changelog:
            continue
        for kind, v in re.findall(r"(New in version|Added in version|Changed in version|Deprecated since version)"
                                  r"\s*:?\s*v?(\d+\.\d+(?:\.\d+)?)", r.get("clean_markdown") or ""):
            if unpinned:
                continue  # the page describes another version; check_code is the authority here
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
    def __init__(self, engine, template, max_turns: int = 10, think_tokens: int = 3072, repairs: int = 2,
                 max_searches: int = 4, max_fetches: int = 3, max_finds: int = 2):
        self.engine, self.t = engine, template
        self.max_turns, self.think_tokens, self.repairs = max_turns, think_tokens, repairs
        self.max_searches, self.max_fetches, self.max_finds = max_searches, max_fetches, max_finds

    def _gen(self, messages: list[dict], tools: list | None = None, think: bool = True,
             max_tokens: int | None = None) -> dict:
        prompt = self.t.render(messages=messages, tools=TOOLS if tools is None else tools,
                               add_generation_prompt=True, enable_thinking=think, bos_token="", eos_token="")
        self.engine.set_prefix("")
        r = self.engine.answer_text([], prompt, max_tokens=max_tokens or self.think_tokens)
        if think and "</think>" not in r["text"]:  # thinking hit the budget: close it and answer from it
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
        body = "\n\n".join(out) + (("\n\n" + "\n".join(notes)) if notes else "")
        dotted = [x for x in re.findall(r"[A-Za-z_][\w.]*", query) if "." in x]
        if dotted:
            want = dotted[-1].rsplit(".", 1)[-1]
            if len(want) >= 4 and not any(want in x.text for x in ps):
                # NLTK documents no page for `nltk.util.usage`, so every query naming it came back with the
                # module page and passages about other functions, and the model kept asking. The pages cannot
                # answer; say so once, and point at the thing that can.
                body += (f"\n\nNone of these pages contains `{want}`, so the {pin} documentation may not cover it. "
                         "Do not search for it again: use find_api to see whether it exists in the installed "
                         "version, and if it does, use it exactly as find_api spells it.")
        return body

    def check(self, p: dict, code: str) -> str:
        pin = f"{p['library']}=={p['version']}"
        try:
            issues = check_all(p, code)
        except CheckUnavailable as e:
            # Silence here is the worst possible answer: it reads as approval, and every run so far
            # was told "no problems found" by a checker that had never executed.
            return (f"The automatic check could not run ({e}). This is NOT a pass: nothing was verified. "
                    "Check the code against the documentation yourself, and do not claim it is correct.")
        if not issues:
            head = (f"Syntax, imports, attribute names, keyword arguments and types are consistent with the installed "
                    f"{pin}, and it ran.")
            try:
                rec = probe(p, code)
            except CheckUnavailable:
                return head + " No behaviour was exercised, so this is not evidence that it is right."
            if rec.get("ok") and rec.get("value"):
                # The values are the model's own output on inputs nobody asserted anything about, so this
                # leaks nothing; but "it returned [1, 2]" is what a wrong answer dies against.
                return (head + " Called with invented inputs it returned:\n" + rec["value"]
                        + "\n\nCompare that with what the task asks for, and fix it if the task asks for "
                          "something else. A check that does not crash is not an answer that is right.")
            return head + " No behaviour was exercised, so this is not evidence that it is right."
        head = ("Problems found when running the code"
                if any("running the code failed" in i for i in issues) else f"Problems found against the installed {pin}")
        return head + ":\n- " + "\n- ".join(issues)

    def seed_lookup(self, p: dict) -> str:
        """One small docs lookup before the model speaks, from the task statement.

        The model's own first query is often a vague description of the problem, which returns the
        wrong page and costs a turn to notice. The task statement names the behaviour to implement,
        which is what docs search answers best; the starting code comes second, because a fragment
        of code names objects, not intentions.

        Kept deliberately small. A wrong page in the first message is worse than no page: it reads
        as authoritative, and a run that seeds three long passages and searches anyway pays for the
        passages and the search. One page with real text, and nothing at all when the search is
        unsure.
        """
        from coding.agent_code import dotted_from_code

        pin = f"{p['library']}=={p['version']}"
        names = dotted_from_code(p["starting_code"])[:3]
        queries = [f"{pin} {p['problem']}"]
        if names:
            queries.append(f"{pin} {' '.join(names)}")
        try:
            outs = magnet.search_many(queries, k=3)
        except Exception:
            return ""
        seen, picked = set(), []
        for q, out in zip(queries, outs):
            for ps in best_passages(out.get("results", []), q, n=2):
                if ps.url in seen or not ps.text.strip():
                    continue
                seen.add(ps.url)
                picked.append(ps)
            if picked:
                break
        # one page with real text, or nothing: a thin snippet is a guess, and a guess in the
        # first message steers the whole run
        if not picked or len(picked[0].text) < 400:
            return ""
        ps = picked[0]
        return f"[{ps.title}] ({ps.url})\n{ps.text[:1200]}"

    def seed_names(self, p: dict) -> list[str]:
        """Names in the installed version that match the task, for what the docs do not document.

        NLTK documents no page for `nltk.usage`, which is why no ranking ever returned it and the old
        harness called the problem unanswerable. The function is in the installed version all the same.
        """
        try:
            hits = find_api(p, p["problem"])
        except CheckUnavailable:
            return []
        return [f"{name} — {doc}" if doc else name for _, name, doc in hits[:3]]

    def solve(self, p: dict, task: str) -> dict:
        pin = f"{p['library']}=={p['version']}"
        seeded = self.seed_lookup(p)
        first = task
        if seeded:
            first = (task + "\n\nOne page from the " + pin + " docs that may answer this, retrieved before you"
                     " start (unverified: if it does not cover the task, search_docs instead):\n\n" + seeded)
        msgs = [{"role": "system", "content": SYSTEM}, {"role": "user", "content": first}]
        log: list[dict] = []
        transcript: list[dict] = []  # every turn's full output, thinking included, and what came back
        code, nudged, repairs, toks, llm_s, last_call = "", False, 0, 0, 0.0, ("", "")
        nocode_asked, repeats, searches, fetches, finds = False, 0, 0, 0, 0
        n_msgs = len(msgs)
        for turn in range(self.max_turns):
            if transcript:
                transcript[-1]["then"] = msgs[n_msgs + 1:]  # tool result / harness feedback after that turn
            n_msgs = len(msgs)
            r = self._gen(msgs)
            toks += r["completion_tokens"]
            llm_s += r["wall_s"]
            transcript.append({"turn": turn + 1, "raw": r["text"], "tokens": r["completion_tokens"],
                               "prefill_tokens": r.get("prefill_tokens"), "context_tokens": r.get("context_tokens"),
                               "forced": r.get("forced", False), "wall_s": round(r["wall_s"], 1)})
            visible = r["text"].rsplit("</think>", 1)[-1]
            call = _CALL.search(visible)
            if call:
                name, args = call.group(1), dict(_PARAM.findall(call.group(2)))
                if last_call == (name, repr(sorted(args.items()))):
                    # The same call with the same arguments cannot return anything new. Stop before
                    # paying for it, but give the model the one thing it is missing: an instruction
                    # to answer. It re-fetched a page it already had and then pasted it back.
                    if repeats == 0:
                        repeats += 1
                        log.append({"repeat": name})
                        msgs.append({"role": "assistant", "content": visible.strip()})
                        msgs.append({"role": "user", "content": "You already have that. Write the code for the "
                                     "task now, in one ```python block."})
                        continue
                    log.append({"loop": name})
                    break
                last_call = (name, repr(sorted(args.items())))
                if name == "search_docs":
                    searches += 1
                    if searches > self.max_searches:
                        # A model that keeps rephrasing the same search is not learning from the
                        # answers: one run issued six searches, each returning the same page, and
                        # never wrote code at all.
                        log.append({"tool": name, "capped": True, "query": args.get("query", "")})
                        msgs.append({"role": "assistant", "content": visible[:call.start()].strip()})
                        msgs.append({"role": "tool", "content": "You have searched four times and the pages are "
                                     "above. Write the code for the task now, in one ```python block."})
                        continue
                    t0 = time.time()
                    result = self.search(p, args.get("query", ""))
                    log.append({"tool": name, "query": args.get("query", ""), "s": time.time() - t0,
                                "found": not result.startswith("No ")})
                elif name == "fetch_page":
                    url = args.get("url", "").strip()
                    fetches += 1
                    if fetches > self.max_fetches:
                        log.append({"tool": name, "capped": True, "url": url})
                        msgs.append({"role": "assistant", "content": visible[:call.start()].strip()})
                        msgs.append({"role": "user", "content": "You have read enough pages. Write the code for the "
                                     "task now, in one ```python block."})
                        continue
                    t0 = time.time()
                    page = magnet.fetch(url, max_chars=24000)
                    if page.get("ok"):
                        head = page.get("final_url") or url
                        result = f"[{head}]\n{_at_anchor(page.get('text', ''), url)}"
                    else:
                        result = f"Could not read {url}: {page.get('error') or 'fetch failed'}"
                    log.append({"tool": name, "url": url, "ok": bool(page.get("ok")), "s": time.time() - t0})
                elif name == "find_api":
                    finds += 1
                    if finds > self.max_finds:
                        log.append({"tool": name, "capped": True, "description": args.get("description", "")})
                        msgs.append({"role": "assistant", "content": visible[:call.start()].strip()})
                        msgs.append({"role": "user", "content": "You have listed enough names. Write the code for "
                                     "the task now, in one ```python block."})
                        continue
                    t0 = time.time()
                    try:
                        hits = find_api(p, args.get("description", ""))
                    except CheckUnavailable as e:
                        result = f"Could not search the installed {pin}: {e}"
                        hits = []
                    else:
                        if hits:
                            result = ("Names in the installed " + pin + " that match:" + chr(10)
                                      + chr(10).join(f"- {n}  {d}".rstrip() for _, n, d in hits))
                        else:
                            result = (f"No name in the installed {pin} matches that. The behaviour is "
                                      "not in this version: implement it yourself with what the version has.")
                    log.append({"tool": name, "description": args.get("description", ""), "hits": len(hits),
                                "s": time.time() - t0})
                elif name == "check_code":
                    code = extract_code(args.get("code", ""), p) or code
                    result = self.check(p, args.get("code", ""))
                    log.append({"tool": name, "ok": result.startswith("Syntax, imports"), "result": result[:300]})
                else:
                    result = f"Unknown function `{name}`. Available: search_docs, fetch_page, find_api, check_code."
                    log.append({"tool": name})
                msgs.append({"role": "assistant", "content": visible[:call.start()].strip(),
                             "tool_calls": [{"function": {"name": name, "arguments": args}}]})
                msgs.append({"role": "tool", "content": result})
                continue
            code = extract_code(visible, p)
            msgs.append({"role": "assistant", "content": visible.strip()})
            if not code and not nocode_asked:
                # it answered with prose, usually after a long fetch: ask for the code block alone
                nocode_asked = True
                log.append({"repair": "no-code"})
                msgs.append({"role": "user", "content": "Your answer contains no Python code block. Reply with the "
                             "complete code for the task in one ```python block, and nothing else."})
                continue
            if not any(x.get("tool") == "search_docs" for x in log) and not nudged:
                nudged = True
                docs = self.seed_lookup(p)
                names = self.seed_names(p)
                log.append({"nudge": "lookup", "found": bool(docs), "names": len(names)})
                if names:
                    # The model answered three times in a row without ever calling find_api, so a tool
                    # it has not used is a tool it will not use: the harness asks on its behalf.
                    listed = "\n- ".join(names)
                    msgs.append({"role": "user", "content": "Nothing you wrote uses the " + pin + " API the task "
                                 "is about. These names exist in the installed " + pin + " and match the task:\n- "
                                 + listed + "\n\nIf one of them does what the task asks, use it and look it up "
                                 "in the docs. Otherwise implement the behaviour yourself."})
                    continue
                if docs:
                    # Asking it to look is not enough: a model that believes the task needs no
                    # library API argues with the instruction and repeats its last tool call.
                    msgs.append({"role": "user", "content": "A page from the docs that may answer this:\n\n" + docs
                                 + "\n\nCorrect anything in your answer that disagrees with it, and check_code "
                                 "before you finish."})
                else:
                    msgs.append({"role": "user", "content": f"Before the final answer, look up the {p['library']} "
                                 "APIs you used with search_docs and make sure they exist and behave this way "
                                 f"in {pin}."})
                continue
            try:
                issues = check_all(p, code)
            except CheckUnavailable as e:
                # nothing to repair towards, and asking again cannot help; say so and stop
                log.append({"unverified": str(e)})
                issues = []
            if issues and repairs < self.repairs:
                repairs += 1
                log.append({"auto_check": issues})
                msgs.append({"role": "user", "content": f"An automatic check against the installed {pin} found:\n- "
                             + "\n- ".join(issues) + "\nFix the code. Use search_docs if you need the documentation."})
                continue
            break
        if transcript:
            transcript[-1]["then"] = msgs[n_msgs + 1:]
        turns = turn + 1
        if not code:
            # The loop can run out of turns on a tool call, and then the run has produced nothing at all.
            # A model whose instinct is to write first never notices; one that reads before it writes
            # spends every turn gathering and ends with an empty answer. Ask, with the pages in hand.
            #
            # Twice, because this model thinks *inside* the code fence: with tools and thinking both
            # closed it still wrote twenty comment lines of deliberation ("Let's search…", "Given the
            # time, I'll produce the code as:") and ran out of budget before the body existed. Saying
            # "no commentary" and retrying on a parse error is what gets an answer out of it.
            ask = ("Stop researching: everything you found is above. Reply with the complete code for the task in "
                   "one ```python block. No commentary, no explanatory comments, no notes: runnable code only.")
            for attempt in range(2):
                msgs.append({"role": "user", "content": ask})
                # with no tools on offer it cannot answer by searching, which is what it did when given a
                # choice: the forced turn came back as another tool call, and the code block was never written.
                r = self._gen(msgs, tools=[], think=False, max_tokens=self.think_tokens + 1024)
                toks += r["completion_tokens"]
                llm_s += r["wall_s"]
                turns += 1
                transcript.append({"turn": turns, "raw": r["text"], "tokens": r["completion_tokens"],
                                   "prefill_tokens": r.get("prefill_tokens"),
                                   "context_tokens": r.get("context_tokens"), "forced": r.get("forced", False),
                                   "wall_s": round(r["wall_s"], 1), "final_ask": True})
                code = extract_code(r["text"], p)
                try:
                    ast.parse(code)
                    break
                except SyntaxError as e:
                    ask = (f"That does not parse: {e}. Reply again with only the code, in one ```python block, "
                           "with no comments and no explanation.")
                    msgs.append({"role": "assistant", "content": r["text"].rsplit("</think>", 1)[-1].strip()})
            if not code:
                log.append({"no_answer": True})
        return {"code": code, "turns": turns, "tools": log, "transcript": transcript, "searches": sum(x.get("tool") == "search_docs" for x in log),
                "completion_tokens": toks, "llm_s": llm_s, "final_text": msgs[-1].get("content", "")[-2000:]}

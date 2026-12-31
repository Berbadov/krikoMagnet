"""Integration check for the coder agent over MCP, with no model needed.

Runs `magnet mcp`, exercises all three tools through `magnet_client` (the transport the agent
actually uses), then drives `Harness.solve` with a scripted model to prove the tool loop feeds
real documentation back into the conversation.

    cd agent && python coding/smoke_mcp.py
"""
from __future__ import annotations

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))  # agent/ on the path

import magnet_client as magnet  # noqa: E402
from coding.harness import Harness  # noqa: E402
from coding.mcp_client import shared  # noqa: E402

FAILED: list[str] = []


def check(name: str, cond: bool, detail: str = "") -> None:
    print(f"{'ok  ' if cond else 'FAIL'} {name}" + (f" — {detail}" if detail and not cond else ""))
    if not cond:
        FAILED.append(name)


# 1. transport, handshake, tool inventory
check("transport is mcp", magnet.TRANSPORT == "mcp", magnet.TRANSPORT)
srv = shared()
check("handshake", srv.server_info.get("name") == "magnet", str(srv.server_info))
tools = sorted(t["name"] for t in srv.tools())
check("tools/list", tools == ["magnet_fetch", "magnet_health", "magnet_knowledge_search", "magnet_search"], str(tools))

# 2. search returns version-pinned docs, with the page text the coder needs
out = magnet.search("scipy==1.9.2 scipy.linalg.lu", k=3)
results = out.get("results") or []
check("search results", len(results) >= 1, str(out.get("reason")))
url = results[0]["url"] if results else ""
check("result carries page text", bool((results[0].get("clean_markdown") or "").strip()) if results else False)
check("docs are the pinned version", "1.9.2" in url, url)

# 3. fetch one page in full
page = magnet.fetch(url)
check("fetch ok", bool(page.get("ok")), str(page.get("error")))
check("fetch text", len(page.get("text") or "") > 200, (page.get("text") or "")[:80])

# 4. the agent's own tool loop, driven by a scripted model
class Scripted:
    def __init__(self, turns: list[str]):
        self.turns, self.i = turns, 0

    def set_prefix(self, _text: str) -> None:
        pass

    def answer_text(self, chunks: list[str], tail: str, max_tokens: int = 400) -> dict:
        text = self.turns[min(self.i, len(self.turns) - 1)]
        self.i += 1
        return {"text": text, "completion_tokens": 8, "wall_s": 0.0}


class Template:
    def render(self, **_kwargs) -> str:
        return ""


def call(tool: str, body: str) -> str:
    return f"</think>Looking that up.\n<tool_call><function={tool}>{body}</function></tool_call>"


p = {
    "example_id": "smoke-1",
    "library": "scipy",
    "version": "1.9.2",
    "python_version": "3.11",
    "problem": "Return the LU decomposition of a matrix.",
    "starting_code": "def solve_lu(a):\n",
}
turns = [
    call("search_docs", "<parameter=query>\nscipy==1.9.2 scipy.linalg.lu\n</parameter>"),
    call("fetch_page", f"<parameter=url>\n{url}\n</parameter>"),
    "</think>Here is the implementation.\n```python\nimport scipy.linalg\n\n\ndef solve_lu(a):\n"
    "    return scipy.linalg.lu(a)\n```",
]
harness = Harness(Scripted(turns), Template(), max_turns=6, think_tokens=64, repairs=0)

docs = harness.search(p, "scipy==1.9.2 scipy.linalg.lu")
check("search_docs renders passages", "lu" in docs.lower() and "http" in docs, docs[:120])

rec = harness.solve(p, "Return the LU decomposition of a matrix.")
used = {t.get("tool"): t for t in rec["tools"] if t.get("tool")}
check("loop called search_docs", used.get("search_docs", {}).get("found") is True, str(used.get("search_docs")))
check("loop called fetch_page", used.get("fetch_page", {}).get("ok") is True, str(used.get("fetch_page")))
check("answer extracted", "scipy.linalg.lu" in rec["code"], rec["code"][:120])
check("turns recorded", rec["turns"] >= 3, str(rec["turns"]))

magnet.shutdown()
print(f"\n{'FAILED: ' + ', '.join(FAILED) if FAILED else 'all checks passed'}")
sys.exit(1 if FAILED else 0)

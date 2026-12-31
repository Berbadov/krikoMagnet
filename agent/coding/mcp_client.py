"""Magnet over MCP: one `magnet mcp` stdio server, JSON-RPC 2.0, newline-delimited.

The coder agent reaches Magnet through this instead of POSTing to a separate `magnet serve`:
the same process that owns the registry, the index and the fetch cache answers the tools, and
any MCP client (the Rust server, an editor, another agent) gets the identical surface.

    mcp = shared()                 # spawns once per process, handshakes, reused
    docs = mcp.search("scipy==1.9.2 scipy.linalg.lu", k=4)
    page = mcp.fetch("https://docs.scipy.org/...")
    mcp.health()

Requests carry ids and are answered out of order (the server runs up to
MAGNET_MCP_CONCURRENCY of them at once), so a reader thread routes each reply to the caller
waiting on that id.
"""
from __future__ import annotations

import json
import os
import queue
import subprocess
import threading
import time

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BINARY = os.path.join(REPO, "target", "release", "magnet.exe" if os.name == "nt" else "magnet")
PROTOCOL = "2025-03-26"


class MCPError(RuntimeError):
    """A tool call or a protocol request failed."""


class MagnetMCP:
    def __init__(self, command: list[str] | None = None, timeout: float = 180.0):
        self.command = command or [BINARY, "mcp"]
        self.timeout = timeout
        self.server_info: dict = {}
        self._proc: subprocess.Popen | None = None
        self._pending: dict[int, queue.Queue] = {}
        self._lock = threading.Lock()
        self._write_lock = threading.Lock()
        self._next_id = 0

    # --- process and framing -------------------------------------------------------------

    def start(self) -> "MagnetMCP":
        if self._proc and self._proc.poll() is None:
            return self
        if not os.path.exists(self.command[0]):
            raise MCPError(f"magnet binary not found: {self.command[0]} (run: cargo build --release)")
        env = dict(os.environ, MAGNET_LOG=os.environ.get("MAGNET_LOG", "error"))
        self._proc = subprocess.Popen(
            self.command,
            cwd=REPO,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
        )
        try:
            threading.Thread(target=self._read_loop, daemon=True).start()
            init = self._request(
                "initialize",
                {
                    "protocolVersion": PROTOCOL,
                    "capabilities": {},
                    "clientInfo": {"name": "kriko-coder", "version": "0.1"},
                },
            )
            self.server_info = init.get("serverInfo", {})
            self._notify("notifications/initialized")
        except Exception:
            self.close()
            raise
        return self

    def _read_loop(self) -> None:
        assert self._proc and self._proc.stdout
        try:
            for line in self._proc.stdout:
                line = line.strip()
                if not line:
                    continue
                try:
                    msg = json.loads(line)
                except json.JSONDecodeError:
                    continue
                mid = msg.get("id")
                if mid is None:
                    continue
                with self._lock:
                    waiter = self._pending.get(mid)
                if waiter is not None:
                    waiter.put(msg)
        finally:
            # The server exited or the pipe broke: fail every caller waiting on it instead of
            # letting them sit until their timeout.
            with self._lock:
                waiting = list(self._pending.values())
            for waiter in waiting:
                waiter.put({"error": {"message": "magnet mcp closed the connection"}})

    def _send(self, payload: dict) -> None:
        with self._write_lock:
            if not self._proc or not self._proc.stdin or self._proc.poll() is not None:
                raise MCPError("magnet mcp is not running")
            self._proc.stdin.write(json.dumps(payload) + "\n")
            self._proc.stdin.flush()

    def _notify(self, method: str) -> None:
        self._send({"jsonrpc": "2.0", "method": method})

    def _request(self, method: str, params: dict, timeout: float | None = None) -> dict:
        with self._lock:
            self._next_id += 1
            mid = self._next_id
            waiter: queue.Queue = queue.Queue()
            self._pending[mid] = waiter
        try:
            self._send({"jsonrpc": "2.0", "id": mid, "method": method, "params": params})
            try:
                msg = waiter.get(timeout=timeout or self.timeout)
            except queue.Empty:
                raise MCPError(f"{method} timed out after {timeout or self.timeout:g}s") from None
        finally:
            with self._lock:
                self._pending.pop(mid, None)
        if "error" in msg:
            raise MCPError(str(msg["error"].get("message") or msg["error"]))
        return msg.get("result", {})

    # --- tools ---------------------------------------------------------------------------

    def tools(self) -> list[dict]:
        return self._request("tools/list", {}).get("tools", [])

    def call(self, name: str, arguments: dict, timeout: float | None = None) -> dict:
        res = self._request("tools/call", {"name": name, "arguments": arguments}, timeout=timeout)
        text = "".join(c.get("text", "") for c in res.get("content", []) if c.get("type") == "text")
        if res.get("isError"):
            raise MCPError(text or f"{name} failed")
        try:
            return json.loads(text)
        except json.JSONDecodeError:
            return {"text": text}

    def search(
        self,
        query: str,
        k: int = 5,
        fetch: bool = True,
        lang: str | None = None,
        include_text: bool = True,
        prefer_domains: list[str] | None = None,
        avoid_domains: list[str] | None = None,
    ) -> dict:
        args: dict = {"query": query, "k": k, "fetch": fetch, "include_text": include_text}
        if lang:
            args["lang"] = lang
        if prefer_domains:
            args["prefer_domains"] = prefer_domains
        if avoid_domains:
            args["avoid_domains"] = avoid_domains
        return self.call("magnet_search", args)

    def fetch(self, url: str) -> dict:
        return self.call("magnet_fetch", {"url": url})

    def health(self, probe: bool = False) -> dict:
        return self.call("magnet_health", {"probe": probe})

    def close(self) -> None:
        proc, self._proc = self._proc, None
        if not proc or proc.poll() is not None:
            return
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=5)
        except Exception:
            proc.kill()


_shared: MagnetMCP | None = None
_shared_lock = threading.Lock()


def shared() -> MagnetMCP:
    """The process-wide server, started on first use and reused by every caller."""
    global _shared
    with _shared_lock:
        if _shared is None:
            _shared = MagnetMCP().start()
        elif _shared._proc is None or _shared._proc.poll() is not None:
            _shared.start()
        return _shared


def shutdown() -> None:
    global _shared
    with _shared_lock:
        if _shared is not None:
            _shared.close()
            _shared = None


if __name__ == "__main__":  # smoke check: python mcp_client.py <query>
    import sys

    t0 = time.time()
    srv = shared()
    print(f"server {srv.server_info} handshake {time.time() - t0:.2f}s")
    print("tools:", [t["name"] for t in srv.tools()])
    q = " ".join(sys.argv[1:]) or "scipy==1.9.2 scipy.linalg.lu"
    out = srv.search(q, k=3)
    for r in out.get("results", []):
        print(f"  {r['rank']}. {r['title'][:60]} :: {len(r.get('clean_markdown') or '')} chars :: {r['url'][:80]}")
    print("plan:", out.get("plan"), "sufficient:", out.get("sufficient"))
    shutdown()

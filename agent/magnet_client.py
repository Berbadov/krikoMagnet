"""Thin client for a running `magnet serve` (POST /search)."""
from __future__ import annotations

import json
import os
import subprocess
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor

MAGNET_URL = os.environ.get("MAGNET_URL", "http://127.0.0.1:8000")
REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def _post(path: str, body: dict, timeout: float = 120) -> dict:
    req = urllib.request.Request(
        MAGNET_URL + path,
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    token = os.environ.get("MAGNET_API_TOKEN")
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read())


def healthy() -> bool:
    try:
        with urllib.request.urlopen(MAGNET_URL + "/health", timeout=3) as r:
            return r.status == 200
    except Exception:
        return False


def ensure_server(budget_ms: int = 15000) -> subprocess.Popen | None:
    """Start `magnet serve` from the repo root if nothing is listening."""
    if healthy():
        return None
    binary = os.path.join(REPO, "target", "release", "magnet.exe" if os.name == "nt" else "magnet")
    if not os.path.exists(binary):
        raise SystemExit("build Magnet first: cargo build --release")
    env = dict(os.environ, MAGNET_RATE_PER_MIN="0", MAGNET_LOG=os.environ.get("MAGNET_LOG", "error"))
    proc = subprocess.Popen(
        [binary, "serve", "--budget-ms", str(budget_ms)],
        cwd=REPO, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    for _ in range(100):
        if healthy():
            return proc
        time.sleep(0.2)
    raise SystemExit("magnet serve did not come up")


def check_fetch_route() -> None:
    """Fail fast if the running Magnet predates POST /fetch (it would 404 every page)."""
    try:
        _post("/fetch", {"url": "not-a-url"}, timeout=5)
    except urllib.error.HTTPError as e:
        if e.code == 404:
            raise SystemExit("running magnet has no POST /fetch: rebuild (cargo build --release) and restart it")
        return


def search(query: str, k: int = 5, fetch: bool = True) -> dict:
    t = time.time()
    try:
        out = _post("/search", {"query": query, "k": k, "fetch": fetch})
    except Exception as e:  # network / server error: treat as empty result
        out = {"results": [], "sufficient": False, "reason": f"error: {e}"}
    out["_wall_s"] = time.time() - t
    return out


def search_many(queries: list[str], k: int = 5, fetch: bool = True) -> list[dict]:
    if not queries:
        return []
    with ThreadPoolExecutor(max_workers=min(4, len(queries))) as ex:
        return list(ex.map(lambda q: search(q, k, fetch), queries))


def fetch(url: str, max_chars: int = 40000) -> dict:
    """Polite single-page fetch through Magnet (robots.txt, per-host delay, cache)."""
    try:
        return _post("/fetch", {"url": url, "max_chars": max_chars}, timeout=60)
    except Exception as e:
        return {"url": url, "ok": False, "error": str(e)}


def fetch_many(urls: list[str]) -> list[dict]:
    if not urls:
        return []
    with ThreadPoolExecutor(max_workers=min(6, len(urls))) as ex:
        return list(ex.map(fetch, urls))

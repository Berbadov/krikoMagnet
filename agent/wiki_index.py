"""Local Wikipedia title index (official dump, ~17M titles incl. redirects).

Why: api.wikimedia.org's anonymous search quota is tiny (we got HTTP 429 after
3 requests from a shared IP), and en.wikipedia.org's /w/ search is disallowed by
robots.txt. Article pages under /wiki/ are allowed. So the agent resolves
entities locally, then reads the pages through Magnet's polite fetcher
(POST /fetch: robots.txt, 1 req/s per host, fetch cache).

  python wiki_index.py build /path/enwiki-latest-all-titles-in-ns0.gz
"""
from __future__ import annotations

import gzip
import os
import re
import sqlite3
import sys
import unicodedata

DB = os.environ.get("WIKI_INDEX", os.path.join(os.path.dirname(os.path.abspath(__file__)), "data", "wiki_titles.sqlite"))


def norm(s: str) -> str:
    s = unicodedata.normalize("NFKD", s.replace("_", " "))
    s = "".join(c for c in s if not unicodedata.combining(c)).lower()
    s = re.sub(r"[^\w()]+", " ", s)
    return " ".join(s.split())


def build(dump: str) -> None:
    if os.path.exists(DB):
        os.remove(DB)
    con = sqlite3.connect(DB)
    con.executescript("""
        PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
        CREATE TABLE t(norm TEXT NOT NULL, title TEXT NOT NULL);
        CREATE VIRTUAL TABLE fts USING fts5(title, content='t', content_rowid='rowid', tokenize='unicode61 remove_diacritics 2');
    """)
    batch, n = [], 0
    with gzip.open(dump, "rt", encoding="utf-8", errors="replace") as f:
        next(f)  # header "page_title"
        for line in f:
            title = line.rstrip("\n")
            if not title:
                continue
            batch.append((norm(title), title.replace("_", " ")))
            if len(batch) >= 200_000:
                con.executemany("INSERT INTO t VALUES (?,?)", batch)
                n += len(batch)
                batch.clear()
                print(f"\r{n:,} titles", end="", flush=True)
    con.executemany("INSERT INTO t VALUES (?,?)", batch)
    print("\nindexing norm ...", flush=True)
    con.execute("CREATE INDEX t_norm ON t(norm)")
    print("building fts ...", flush=True)
    con.execute("INSERT INTO fts(fts) VALUES('rebuild')")
    con.commit()
    con.execute("VACUUM")
    con.close()
    print("done", DB)


class WikiTitles:
    def __init__(self, path: str = DB):
        self.con = sqlite3.connect(f"file:{path}?mode=ro", uri=True, check_same_thread=False)

    def exact(self, phrase: str, limit: int = 3) -> list[str]:
        n = norm(phrase)
        rows = self.con.execute("SELECT title FROM t WHERE norm = ? LIMIT ?", (n, limit)).fetchall()
        # disambiguated variants: "swingers (1996 film)"
        rows += self.con.execute(
            "SELECT title FROM t WHERE norm >= ? AND norm < ? LIMIT ?", (n + " (", n + " )", 40)
        ).fetchall()
        return [r[0] for r in rows]

    def fts(self, query: str, limit: int = 15) -> list[str]:
        toks = [t for t in re.findall(r"\w+", query.lower()) if len(t) > 1]
        if not toks:
            return []
        rows = []
        for joiner in (" ", " OR "):  # all terms first, then any term
            q = joiner.join(f'"{t}"' for t in toks)
            try:
                rows = self.con.execute(
                    "SELECT t.title FROM fts JOIN t ON t.rowid = fts.rowid WHERE fts MATCH ? ORDER BY bm25(fts) LIMIT ?",
                    (q, limit)).fetchall()
            except sqlite3.OperationalError:
                rows = []
            if rows or len(toks) < 3:
                break
        return [r[0] for r in rows]


def url_for(title: str) -> str:
    from urllib.parse import quote

    return "https://en.wikipedia.org/wiki/" + quote(title.replace(" ", "_"), safe="()_,'-.!")


if __name__ == "__main__":
    if len(sys.argv) >= 3 and sys.argv[1] == "build":
        build(sys.argv[2])
    else:
        w = WikiTitles()
        for q in sys.argv[1:]:
            print(q, "->", w.exact(q)[:8], "| fts:", w.fts(q)[:8])

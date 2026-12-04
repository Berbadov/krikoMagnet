"""SQuAD-style normalisation; PopQA/NQ 'answer in prediction' accuracy and token F1."""
from __future__ import annotations

import re
import string
from collections import Counter

_ART = re.compile(r"\b(a|an|the)\b")
_PUNCT = set(string.punctuation) | {"‘", "’", "“", "”", "–", "—"}


def norm(s: str) -> str:
    s = s.lower()
    s = "".join(ch if ch not in _PUNCT else " " for ch in s)
    s = _ART.sub(" ", s)
    return " ".join(s.split())


def accuracy(pred: str, golds: list[str]) -> bool:
    p = norm(pred)
    if not p:
        return False
    for g in golds:
        g = norm(g)
        if not g:
            continue
        if g in ("yes", "no"):
            if p.split()[0] == g:
                return True
            continue
        if re.search(rf"(?<!\w){re.escape(g)}(?!\w)", p):
            return True
        # short prediction inside a longer gold ("James Bond" vs "Commander James Bond RN"),
        # only for multi-token golds and predictions with a non-trivial overlap
        if len(g.split()) > 1 and len(p) >= 4 and len(p.split()) >= len(g.split()) / 2 \
                and re.search(rf"(?<!\w){re.escape(p)}(?!\w)", g):
            return True
    return False


def f1(pred: str, golds: list[str]) -> float:
    best = 0.0
    pt = norm(pred).split()
    for g in golds:
        gt = norm(g).split()
        common = Counter(pt) & Counter(gt)
        same = sum(common.values())
        if not pt or not gt or same == 0:
            continue
        prec, rec = same / len(pt), same / len(gt)
        best = max(best, 2 * prec * rec / (prec + rec))
    return best


def context_has_answer(ctx: str, golds: list[str]) -> bool | None:
    """None when the answer cannot appear verbatim (yes/no questions)."""
    gs = [norm(g) for g in golds if norm(g) and norm(g) not in ("yes", "no")]
    if not gs:
        return None
    c = " " + norm(ctx) + " "
    return any(f" {g} " in c for g in gs)

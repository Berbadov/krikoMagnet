"""GitChameleon 2.0 (version-conditioned Python code generation) harness.

Each problem pins python + library versions. We build one uv venv per distinct
pin set, run the reference solution to keep only problems that are executable
here, and score generated code by running the problem's test in that venv.

  python -m coding.gitchameleon build-envs     # slow, one-time
  python -m coding.gitchameleon validate
"""
from __future__ import annotations

import hashlib
import json
import os
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))
ENV_ROOT = os.environ.get("GC_ENVS", "/home/user/gc_envs")
DATA = os.path.join(HERE, "data")
UV = os.environ.get("UV", "uv")
# uv ships no CPython 3.7 build; we compile one from python.org source
PY_OVERRIDES = {"3.7": os.environ.get("PY37", "/home/user/py37/bin/python3.7")}

# libraries whose docs Magnet can reach (Sphinx searchindex.js, robots-allowed)
# and whose wheels are small enough to build ~60 envs on a 4-core CPU box
KEEP_LIBS = {"scipy", "sympy", "flask", "falcon", "numpy", "scikit-learn", "pandas", "networkx",
             "pytest", "seaborn", "tornado", "nltk", "matplotlib", "pillow", "jinja2", "librosa"}


def load_problems() -> list[dict]:
    from datasets import load_dataset

    d = load_dataset("cabbage972/GitChameleon-2.0", "problems")["train"]
    return [dict(x) for x in d]


def env_spec(p: dict) -> tuple[str, list[str]]:
    pkgs = [f"{p['library']}=={p['version']}"]
    for field in ("additional_dependencies", "extra_dependencies"):
        v = p.get(field) or ""
        pkgs += [t for t in v.replace(",", " ").split() if t and t.lower() != "none"]
    return p["python_version"], sorted(set(pkgs))


def venv_python(d: str) -> str:
    return os.path.join(d, "Scripts", "python.exe") if os.name == "nt" else os.path.join(d, "bin", "python")


def sandbox_env(home: str) -> dict:
    env = {"MPLBACKEND": "Agg", "HOME": home, "OMP_NUM_THREADS": "1", "OPENBLAS_NUM_THREADS": "1",
           "MKL_NUM_THREADS": "1", "NUMBA_NUM_THREADS": "1"}
    if os.name == "nt":
        env.update(PATH=os.environ.get("SYSTEMROOT", r"C:\Windows") + r"\System32",
                   SYSTEMROOT=os.environ.get("SYSTEMROOT", r"C:\Windows"), USERPROFILE=home, TEMP=home, TMP=home,
                   PYTHONIOENCODING="utf-8")
    else:
        env["PATH"] = "/usr/bin:/bin"
    return env


def env_dir(p: dict) -> str:
    py, pkgs = env_spec(p)
    h = hashlib.sha1((py + "|" + " ".join(pkgs)).encode()).hexdigest()[:12]
    return os.path.join(ENV_ROOT, f"{p['library']}-{p['version']}-py{py}-{h}")


def build_env(p: dict) -> tuple[str, bool, str]:
    d = env_dir(p)
    ok_marker = os.path.join(d, ".ok")
    if os.path.exists(ok_marker):
        return d, True, "cached"
    py, pkgs = env_spec(p)
    try:
        interp = PY_OVERRIDES.get(py, py)
        subprocess.run([UV, "venv", "-q", "--python", interp, d], check=True, capture_output=True, timeout=600)
        r = subprocess.run([UV, "pip", "install", "-q", "--python", venv_python(d), *pkgs],
                           capture_output=True, text=True, timeout=1800)
        if r.returncode != 0:
            return d, False, r.stderr[-400:]
        # old librosa/numba import pkg_resources, which newer venvs no longer ship
        subprocess.run([UV, "pip", "install", "-q", "--python", venv_python(d), "setuptools<70"],
                       capture_output=True, timeout=600)
        open(ok_marker, "w").close()
        return d, True, "built"
    except Exception as e:
        return d, False, repr(e)[-400:]


def program(p: dict, code: str) -> str:
    """Full test program. `code` is either a function body continuation or a full solution."""
    return code.rstrip() + "\n\n" + p["test"] + "\n"


def reference_code(p: dict, solution: str) -> str:
    return p["starting_code"].rstrip("\n") + "\n" + solution


def run(p: dict, code: str, timeout: int = 60) -> tuple[bool, str]:
    py = venv_python(env_dir(p))
    with tempfile.NamedTemporaryFile("w", suffix=".py", delete=False, encoding="utf-8") as f:
        f.write(program(p, code))
        path = f.name
    try:
        r = subprocess.run([py, path], capture_output=True, text=True, timeout=timeout, encoding="utf-8",
                           errors="replace", cwd=tempfile.gettempdir(), env=sandbox_env(tempfile.gettempdir()))
        return r.returncode == 0, (r.stderr or r.stdout)[-600:]
    except subprocess.TimeoutExpired:
        return False, "timeout"
    finally:
        os.unlink(path)


def selected() -> list[dict]:
    return [p for p in load_problems() if p["library"] in KEEP_LIBS]


def build_all(workers: int = 3) -> None:
    probs = selected()
    uniq = {env_dir(p): p for p in probs}
    print(f"{len(probs)} problems, {len(uniq)} envs", flush=True)
    with ThreadPoolExecutor(workers) as ex:
        for d, ok, msg in ex.map(build_env, uniq.values()):
            print(("OK  " if ok else "FAIL"), os.path.basename(d), msg.strip().splitlines()[-1][:160] if msg else "",
                  flush=True)


def validate() -> None:
    """Keep problems whose reference solution passes here -> data/gitchameleon.jsonl"""
    from datasets import load_dataset

    sols = {str(x["example_id"]): x for x in load_dataset("cabbage972/GitChameleon-2.0", "solutions")["train"]}
    os.makedirs(DATA, exist_ok=True)
    kept = 0
    with open(os.path.join(DATA, "gitchameleon.jsonl"), "w") as out:
        for p in selected():
            if not os.path.exists(os.path.join(env_dir(p), ".ok")):
                continue
            ans = sols.get(str(p["example_id"]), {}).get("answer")
            code = ans if ans else reference_code(p, p["solution"])
            ok, err = run(p, code)
            if ok:
                kept += 1
                out.write(json.dumps({k: p[k] for k in ("example_id", "library", "version", "python_version",
                                                         "problem", "starting_code", "test", "docs",
                                                         "type_of_change", "name_of_class_or_func",
                                                         "additional_dependencies", "extra_dependencies",
                                                         "release_date")}) + "\n")
            else:
                print("ref fails", p["example_id"], p["library"], err.strip().splitlines()[-1:] if err else "")
    print("kept", kept)


if __name__ == "__main__":
    {"build-envs": build_all, "validate": validate}[sys.argv[1]]()

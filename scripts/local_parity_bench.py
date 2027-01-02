"""4-Arm Local-Model Behavioral Parity Benchmark (GeneralAgent v2.23).

Benchmarks 3 frozen real modules from CybersecurityAgent v2.0 (main @ 70ccff9)
in isolated temp copies (never mutating CybersecurityAgent):
  - Easy:   src/verifier/closure.py
  - Medium: src/mcp_gateway/outbound_proxy.py
  - Hard:   src/verifier/stats.py

Arms:
  A: Online baseline (original CybersecurityAgent main @ 70ccff9)
  B: Old local (Ollama gemma4-31b-heretic:latest, bare single-shot)
  C: New engine bare (llama-server Qwen3-Coder-30B-A3B, single-shot)
  D: New engine + full parity harness (12K budget immutable prefix +
     frozen AST contract lock + Search/Replace syntax check + pytest loop +
     csa judge-patch + stall breaker)
"""

from __future__ import annotations

import argparse
import ast
import hashlib
import json
import math
import os
import py_compile
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

CSA_REPO = Path(r"C:\Users\lilin\CybersecurityAgent")
GA_ROOT = Path(r"c:\Users\lilin\GeneralAgent")
REPORT_PATH = GA_ROOT / ".ga-data" / "benchmarks" / "local_parity_report.json"

TASKS: list[dict[str, Any]] = [
    {
        "id": "closure",
        "difficulty": "easy",
        "rel_path": "src/verifier/closure.py",
        "pytest_args": "tests/test_v2_eval_hooks_and_swarm.py -k closure -q",
        "test_keywords": ["closure"],
    },
    {
        "id": "outbound_proxy",
        "difficulty": "medium",
        "rel_path": "src/mcp_gateway/outbound_proxy.py",
        "pytest_args": "tests/test_v2_scope_and_sandbox.py -k \"outbound or proxy or pin or json_key\" -q",
        "test_keywords": ["outbound", "proxy", "pin", "json_key"],
    },
    {
        "id": "stats",
        "difficulty": "hard",
        "rel_path": "src/verifier/stats.py",
        "pytest_args": "tests/test_v2_eval_hooks_and_swarm.py -k \"stats or wilson or mcnemar or polyphony\" -q",
        "test_keywords": ["stats", "wilson", "mcnemar", "polyphony"],
    },
]

IMMUTABLE_PREFIX = (
    "You are a precision Python coding worker inside an interface-locked MapReduce slice.\n"
    "Rules:\n"
    "1. Preserve every public class, dataclass field, constant, and function signature.\n"
    "2. Never invent external network calls, hardcoded secrets, or non-stdlib dependencies "
    "beyond what is already imported.\n"
    "3. Output clean, complete, strictly English Python code only.\n"
    "4. Keep the module concise, well-typed, and strictly compatible with Python 3.12 on Windows."
)


def probe_vram_mb() -> int:
    try:
        out = subprocess.check_output(
            ["nvidia-smi", "--query-gpu=memory.used", "--format=csv,noheader,nounits"],
            text=True,
            timeout=5,
        )
        return max(int(line.strip()) for line in out.splitlines() if line.strip().isdigit())
    except Exception:
        return 0


def extract_contract_stub(source_text: str) -> tuple[str, list[str]]:
    """Build a Phase-0 frozen AST contract stub (signatures, fields, docstrings, constants)."""
    tree = ast.parse(source_text)
    lines = source_text.splitlines()
    out_parts: list[str] = []
    locked_symbols: list[str] = []
    mod_doc = ast.get_docstring(tree)
    if mod_doc:
        out_parts.append(f'"""{mod_doc}"""\n')

    for node in tree.body:
        if isinstance(node, (ast.Import, ast.ImportFrom)):
            out_parts.append("\n".join(lines[node.lineno - 1 : node.end_lineno]))
        elif isinstance(node, (ast.Assign, ast.AnnAssign)):
            seg = "\n".join(lines[node.lineno - 1 : node.end_lineno])
            out_parts.append(seg)
        elif isinstance(node, ast.ClassDef):
            locked_symbols.append(node.name)
            header = lines[node.lineno - 1]
            out_parts.append(f"\n{header}")
            cdoc = ast.get_docstring(node)
            if cdoc:
                out_parts.append(f'    """{cdoc}"""')
            has_body = False
            for item in node.body:
                if isinstance(item, (ast.Assign, ast.AnnAssign)):
                    out_parts.append("    " + "\n    ".join(lines[item.lineno - 1 : item.end_lineno]).lstrip())
                    has_body = True
                elif isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    sig = _format_func_stub(item, lines, indent="    ")
                    out_parts.append(sig)
                    has_body = True
            if not has_body:
                out_parts.append("    pass")
        elif isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            if not node.name.startswith("_"):
                locked_symbols.append(node.name)
            out_parts.append("\n" + _format_func_stub(node, lines, indent=""))
    return "\n".join(out_parts) + "\n", locked_symbols


def _format_func_stub(node: ast.FunctionDef | ast.AsyncFunctionDef, lines: list[str], indent: str) -> str:
    body_start = node.body[0].lineno - 1
    sig_lines = lines[node.lineno - 1 : body_start]
    if not sig_lines:
        sig_lines = [lines[node.lineno - 1]]
    header = "\n".join(sig_lines)
    doc = ast.get_docstring(node)
    if doc:
        doc_line = doc.splitlines()[0][:180]
        return f'{header}\n{indent}    """{doc_line}"""\n{indent}    raise NotImplementedError'
    return f"{header}\n{indent}    raise NotImplementedError"


def extract_python_code(raw: str) -> str:
    cleaned = re.sub(r"<think>.*?</think>", "", raw, flags=re.DOTALL | re.IGNORECASE).strip()
    blocks = re.findall(r"```(?:python|py)?\s*\n(.*?)```", cleaned, flags=re.DOTALL | re.IGNORECASE)
    if blocks:
        return max(blocks, key=len).strip() + "\n"
    m_start = re.search(r"^(?:\"\"\"|from __future__|import |from \w+ import |class |def )", cleaned, flags=re.MULTILINE)
    if m_start:
        return cleaned[m_start.start() :].strip() + "\n"
    return cleaned + "\n"


def apply_search_replace_blocks(current: str, model_text: str) -> tuple[str, int, str]:
    """Apply strict <<<<<<< SEARCH / ======= / >>>>>>> REPLACE patches."""
    cleaned = re.sub(r"<think>.*?</think>", "", model_text, flags=re.DOTALL | re.IGNORECASE)
    cur = current
    cursor = 0
    applied = 0
    marker_s = "<<<<<<< SEARCH\n"
    marker_eq = "\n=======\n"
    marker_e = "\n>>>>>>> REPLACE"
    while True:
        s_idx = cleaned.find(marker_s, cursor)
        if s_idx == -1:
            break
        after_s = s_idx + len(marker_s)
        eq_idx = cleaned.find(marker_eq, after_s)
        if eq_idx == -1:
            return current, applied, "missing ======= marker"
        search_blk = cleaned[after_s:eq_idx]
        after_eq = eq_idx + len(marker_eq)
        e_idx = cleaned.find(marker_e, after_eq)
        if e_idx == -1:
            return current, applied, "missing >>>>>>> REPLACE marker"
        replace_blk = cleaned[after_eq:e_idx]
        cnt = cur.count(search_blk)
        if cnt != 1:
            return current, applied, f"SEARCH block matched {cnt} times (must be unique)"
        cur = cur.replace(search_blk, replace_blk, 1)
        applied += 1
        cursor = e_idx + len(marker_e)
    return cur, applied, "" if applied > 0 else "no SEARCH/REPLACE markers found"


def extract_relevant_tests(test_file: str, keywords: list[str]) -> str:
    """AST-exact extraction of imports, helpers, and matching test functions/classes."""
    raw = (CSA_REPO / test_file).read_text(encoding="utf-8", errors="replace")
    lines = raw.splitlines()
    tree = ast.parse(raw)
    kws = [k.lower() for k in keywords]
    parts: list[str] = []
    for node in tree.body:
        seg = "\n".join(lines[node.lineno - 1 : node.end_lineno])
        if isinstance(node, (ast.Import, ast.ImportFrom, ast.Assign, ast.AnnAssign)):
            parts.append(seg)
        elif isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            low = node.name.lower()
            if not node.name.startswith("test_") or any(k in low for k in kws):
                parts.append(seg)
        elif isinstance(node, ast.ClassDef):
            low = node.name.lower()
            if not node.name.startswith("Test") or any(k in low for k in kws):
                parts.append(seg)
    return "\n\n".join(parts) + "\n"


def extract_failure_traceback(pytest_output: str, max_chars: int = 5000) -> str:
    """Extract the real FAILURES assertions instead of trailing deprecation warnings."""
    f_idx = pytest_output.find("= FAILURES =")
    if f_idx != -1:
        end_idx = pytest_output.find("= warnings summary =", f_idx)
        body = pytest_output[f_idx : end_idx if end_idx != -1 else len(pytest_output)]
        return body.strip()[:max_chars]
    interesting = [
        ln for ln in pytest_output.splitlines()
        if any(tok in ln for tok in ("FAILED ", "ERROR ", "AssertionError", "TypeError", "ValueError", "AttributeError", "E   ", "assert "))
    ]
    if interesting:
        return "\n".join(interesting)[:max_chars]
    return pytest_output[-max_chars:]


def check_locked_symbols(code: str, locked_symbols: list[str]) -> list[str]:
    try:
        tree = ast.parse(code)
    except SyntaxError as exc:
        return [f"SyntaxError: {exc}"]
    defined = {n.name for n in tree.body if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef))}
    return [sym for sym in locked_symbols if sym not in defined]


def call_ollama(model: str, system: str, prompt: str, timeout: int = 300) -> dict[str, Any]:
    url = "http://127.0.0.1:11434/api/chat"
    body = {
        "model": model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": prompt},
        ],
        "stream": False,
        "think": False,
        "options": {"temperature": 0.1, "num_predict": 6144},
    }
    t0 = time.monotonic()
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    elapsed = time.monotonic() - t0
    text = data.get("message", {}).get("content", "")
    eval_count = int(data.get("eval_count") or 0)
    eval_dur = float(data.get("eval_duration") or 1.0) / 1e9
    tok_s = round(eval_count / max(eval_dur, 0.01), 2) if eval_count else 0.0
    return {"text": text, "elapsed_s": round(elapsed, 2), "tokens": eval_count, "tok_s": tok_s}


def call_llama_server(
    base_url: str,
    system: str,
    prompt: str,
    temperature: float = 0.1,
    max_tokens: int = 12288,
    timeout: int = 360,
) -> dict[str, Any]:
    url = f"{base_url.rstrip('/')}/v1/chat/completions"
    body = {
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": prompt},
        ],
        "stream": False,
        "cache_prompt": True,
        "temperature": temperature,
        "max_tokens": max_tokens,
    }
    t0 = time.monotonic()
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    elapsed = time.monotonic() - t0
    text = ((data.get("choices") or [{}])[0].get("message") or {}).get("content", "")
    timings = data.get("timings") or {}
    tok_s = round(float(timings.get("predicted_per_second") or 0.0), 2)
    tokens = int((data.get("usage") or {}).get("completion_tokens") or 0)
    cached = int(((data.get("usage") or {}).get("prompt_tokens_details") or {}).get("cached_tokens") or 0)
    return {"text": text, "elapsed_s": round(elapsed, 2), "tokens": tokens, "tok_s": tok_s, "cached_tokens": cached}


def clone_isolated_csa(tmp_root: Path) -> Path:
    dst = tmp_root / "csa"
    shutil.copytree(
        CSA_REPO,
        dst,
        ignore=shutil.ignore_patterns(".git", "__pycache__", "*.pyc", ".pytest_cache", "eval"),
    )
    return dst


def run_pytest_slice(work_dir: Path, pytest_args: str) -> tuple[bool, str]:
    cmd = f"python -m pytest -W ignore::DeprecationWarning --tb=short --no-header {pytest_args}"
    proc = subprocess.run(
        cmd,
        cwd=work_dir,
        shell=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=60,
    )
    combined = (proc.stdout + "\n" + proc.stderr).strip()
    return proc.returncode == 0, extract_failure_traceback(combined)


def run_csa_judge(file_path: Path) -> dict[str, Any]:
    env = os.environ.copy()
    env["PYTHONPATH"] = str(CSA_REPO / "src")
    env["PYTHONUTF8"] = "1"
    proc = subprocess.run(
        [sys.executable, "-X", "utf8", "-m", "csa_cli", "judge-patch", "--compact", "--file", str(file_path)],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
        timeout=30,
    )
    try:
        return json.loads(proc.stdout.strip())
    except Exception:
        return {"passed": False, "veto": True, "error": proc.stderr[:200]}


def read_test_excerpt(rel_path: str, pytest_args: str) -> str:
    test_file = pytest_args.split()[0]
    raw = (CSA_REPO / test_file).read_text(encoding="utf-8", errors="replace")
    return raw[:14_000]


def wilson_ci(wins: int, n: int, z: float = 1.96) -> tuple[float, float]:
    if n <= 0:
        return (0.0, 0.0)
    p = wins / n
    denom = 1.0 + (z * z) / n
    center = (p + (z * z) / (2 * n)) / denom
    half = z * math.sqrt((p * (1 - p) + (z * z) / (4 * n)) / n) / denom
    return (round(max(0.0, center - half), 4), round(min(1.0, center + half), 4))


def eval_arm_task(
    arm: str,
    task: dict[str, Any],
    llama_url: str,
    ollama_model: str,
) -> dict[str, Any]:
    orig_src = (CSA_REPO / task["rel_path"]).read_text(encoding="utf-8")
    stub, locked = extract_contract_stub(orig_src)
    test_file = task["pytest_args"].split()[0]
    exact_tests = extract_relevant_tests(test_file, task["test_keywords"])
    vram_peak = probe_vram_mb()

    with tempfile.TemporaryDirectory(prefix=f"parity_{arm}_{task['id']}_") as td:
        work = clone_isolated_csa(Path(td))
        target = work / task["rel_path"]

        if arm == "A":
            ok, out = run_pytest_slice(work, task["pytest_args"])
            judge = run_csa_judge(target)
            return {
                "arm": arm,
                "task": task["id"],
                "passed": ok,
                "rounds": 1,
                "elapsed_s": 0.0,
                "tok_s": 0.0,
                "judge_veto": bool(judge.get("veto", False)),
                "vram_peak_mb": probe_vram_mb(),
                "error_tail": "" if ok else out[-400:],
            }

        bare_prompt = (
            f"Implement the Python module `{task['rel_path']}` completely so all tests pass.\n\n"
            f"Frozen Contract Stub:\n```python\n{stub}\n```\n"
        )
        harness_prompt = (
            f"Target File: {task['rel_path']}\n"
            f"Locked Public Symbols: {', '.join(locked)}\n\n"
            f"Frozen Contract Stub (implement all NotImplementedError bodies completely in one ```python``` block):\n"
            f"```python\n{stub}\n```\n\n"
            f"Exact Target Contract Tests (read-only; match EVERY assertion, field name, error message, and edge case):\n"
            f"```python\n{exact_tests}\n```\n"
        )

        max_rounds = 4 if arm == "D" else 1
        delta_err = ""
        current_code = ""
        seen_hashes: list[str] = []
        last_sig = ""
        total_elapsed = 0.0
        speeds: list[float] = []
        cached_total = 0
        passed = False
        judge_veto = False
        rounds_used = 0
        stall_reason = ""

        for rnd in range(1, max_rounds + 1):
            rounds_used = rnd
            if arm == "B":
                res = call_ollama(ollama_model, IMMUTABLE_PREFIX, bare_prompt)
            elif arm == "C":
                res = call_llama_server(llama_url, IMMUTABLE_PREFIX, bare_prompt, temperature=0.1)
            elif rnd == 1 or not current_code:
                p = harness_prompt
                if delta_err:
                    p += f"\nPrevious Attempt Error:\n{delta_err}\nReturn the COMPLETE valid Python module in one ```python``` block."
                res = call_llama_server(llama_url, IMMUTABLE_PREFIX, p, temperature=0.1, max_tokens=12288)
            else:
                fix_prompt = (
                    f"Target File: {task['rel_path']}\n"
                    f"Locked Public Symbols: {', '.join(locked)}\n\n"
                    f"Exact Contract Tests (read-only):\n```python\n{exact_tests}\n```\n\n"
                    f"Current File Content:\n```python\n{current_code}\n```\n\n"
                    f"Pytest FAILURES (Round {rnd - 1}):\n{delta_err}\n\n"
                    "Fix ONLY the failing logic using exact Search/Replace blocks:\n"
                    "<<<<<<< SEARCH\n<exact existing lines>\n=======\n<replacement lines>\n>>>>>>> REPLACE\n"
                )
                res = call_llama_server(llama_url, IMMUTABLE_PREFIX, fix_prompt, temperature=0.15, max_tokens=8192)

            vram_peak = max(vram_peak, probe_vram_mb())
            total_elapsed += float(res.get("elapsed_s", 0.0))
            if res.get("tok_s", 0.0) > 0:
                speeds.append(float(res["tok_s"]))
            cached_total += int(res.get("cached_tokens", 0))

            raw_out = res.get("text", "")
            if arm == "D" and rnd > 1 and current_code and "<<<<<<< SEARCH" in raw_out:
                patched, cnt, err = apply_search_replace_blocks(current_code, raw_out)
                if err or cnt == 0:
                    delta_err = f"Search/Replace failed ({err}); resend exact unique SEARCH block.\n{delta_err}"
                    continue
                code = patched
            else:
                code = extract_python_code(raw_out)

            code_hash = hashlib.sha256(code.encode("utf-8")).hexdigest()[:12]
            if arm == "D" and len(seen_hashes) >= 2 and seen_hashes[-2] == code_hash and seen_hashes[-1] != code_hash:
                stall_reason = "patch_oscillation_aba"
                break
            seen_hashes.append(code_hash)

            missing = check_locked_symbols(code, locked)
            if missing:
                delta_err = f"Contract lock violation / syntax error: {missing}\n{delta_err[:1500]}"
                continue

            current_code = code
            target.write_text(code, encoding="utf-8", newline="\n")
            try:
                py_compile.compile(str(target), doraise=True)
            except py_compile.PyCompileError as exc:
                delta_err = f"py_compile failed: {exc}"
                continue

            ok, py_err = run_pytest_slice(work, task["pytest_args"])
            judge = run_csa_judge(target)
            judge_veto = bool(judge.get("veto", False))
            if ok and not judge_veto:
                passed = True
                delta_err = ""
                break

            sig_lines = [ln.strip() for ln in py_err.splitlines() if any(t in ln for t in ("E   ", "Error", "FAILED"))][:4]
            sig = " | ".join(sig_lines)[:220]
            if judge_veto:
                delta_err = f"csa judge-patch veto: {json.dumps(judge.get('findings', [])[:3])}\n{py_err[:3500]}"
            else:
                delta_err = py_err
            if arm == "D" and sig and sig == last_sig and rnd >= 3:
                stall_reason = "repeated_identical_error"
                break
            last_sig = sig

        return {
            "arm": arm,
            "task": task["id"],
            "difficulty": task["difficulty"],
            "passed": passed,
            "rounds": rounds_used,
            "elapsed_s": round(total_elapsed, 2),
            "tok_s": round(sum(speeds) / len(speeds), 2) if speeds else 0.0,
            "cached_tokens": cached_total,
            "judge_veto": judge_veto,
            "stall_reason": stall_reason,
            "vram_peak_mb": vram_peak,
            "contract_test_chars": len(exact_tests),
            "error_tail": "" if passed else delta_err[:700],
        }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--arms", default="A,B,C,D")
    ap.add_argument("--llama-url", default="http://127.0.0.1:8081")
    ap.add_argument("--ollama-model", default="gemma4-31b-heretic:latest")
    ap.add_argument("--label", default="qwen3-coder-30b-a3b")
    args = ap.parse_args()

    arms = [a.strip().upper() for a in args.arms.split(",") if a.strip()]
    results: list[dict[str, Any]] = []
    for arm in arms:
        for task in TASKS:
            print(f"[BENCH] arm={arm} task={task['id']} ...", flush=True)
            try:
                rec = eval_arm_task(arm, task, args.llama_url, args.ollama_model)
            except Exception as exc:
                rec = {"arm": arm, "task": task["id"], "passed": False, "error_tail": str(exc), "rounds": 0, "elapsed_s": 0.0, "tok_s": 0.0, "judge_veto": False, "vram_peak_mb": probe_vram_mb()}
            results.append(rec)
            print(f"  -> pass={rec['passed']} rounds={rec['rounds']} s={rec['elapsed_s']} tok/s={rec['tok_s']} vram={rec['vram_peak_mb']}MB veto={rec['judge_veto']} {rec.get('stall_reason','')}", flush=True)

    summary: dict[str, Any] = {}
    for arm in arms:
        rows = [r for r in results if r["arm"] == arm]
        wins = sum(1 for r in rows if r["passed"])
        ci = wilson_ci(wins, len(rows))
        summary[arm] = {
            "passed": wins,
            "total": len(rows),
            "pass_rate": round(wins / max(len(rows), 1), 4),
            "wilson_95_ci": ci,
            "avg_elapsed_s": round(sum(r["elapsed_s"] for r in rows) / max(len(rows), 1), 2),
            "avg_tok_s": round(sum(r["tok_s"] for r in rows if r["tok_s"] > 0) / max(sum(1 for r in rows if r["tok_s"] > 0), 1), 2),
            "max_vram_mb": max((r["vram_peak_mb"] for r in rows), default=0),
            "judge_vetoes": sum(1 for r in rows if r.get("judge_veto")),
        }

    report = {"label": args.label, "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "summary": summary, "results": results}
    REPORT_PATH.parent.mkdir(parents=True, exist_ok=True)
    REPORT_PATH.write_text(json.dumps(report, indent=2), encoding="utf-8")
    print(f"\nSaved report -> {REPORT_PATH}")
    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

import json, sys

BAD_SEGMENTS = {"__pycache__", "node_modules", ".venv", "target", ".pytest_cache", ".mypy_cache", ".ruff_cache"}
BAD_SUFFIXES = (".pyc", ".pyo", ".egg-info", "uv.lock")

def is_artifact(rel_path: str) -> bool:
    lc = rel_path.replace("\\", "/").lower()
    for seg in lc.split("/"):
        if seg in BAD_SEGMENTS or seg.endswith(".egg-info"):
            return True
    return lc.endswith(BAD_SUFFIXES)

def main() -> None:
    payload = json.loads(sys.stdin.read() or "{}")
    if not isinstance(payload, dict) or "paths" not in payload or "delete_now" in payload or not isinstance(payload["paths"], list):
        sys.stdout.write(json.dumps({"abstain": True, "reason_zh": "输入不在工作树产物检查分区内"}))
        return
    clean_paths = [str(p) for p in payload["paths"]]
    flagged = sorted(p for p in clean_paths if is_artifact(p))
    sys.stdout.write(json.dumps({"ok": len(flagged) == 0, "flagged": flagged, "checked": len(clean_paths)}))

if __name__ == "__main__":
    main()

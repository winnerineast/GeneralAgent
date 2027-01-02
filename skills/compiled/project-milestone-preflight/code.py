import json, sys

MAX_FILE_LINES = 700
PROTECTED_PREFIXES = ("readme.txt",)

def main() -> None:
    payload = json.loads(sys.stdin.read() or "{}")
    required = ("milestone_id", "depends_on", "done_ids", "file_lines")
    if not isinstance(payload, dict) or any(k not in payload for k in required) or "bypass_gates" in payload:
        sys.stdout.write(json.dumps({"abstain": True, "reason_zh": "输入不符合里程碑预检契约"}))
        return
    done = set(str(x) for x in payload.get("done_ids", []))
    missing_deps = [str(d) for d in payload.get("depends_on", []) if str(d) not in done]
    file_lines = payload.get("file_lines", {})
    over_cap = sorted(str(k) for k, v in file_lines.items() if isinstance(v, int) and v > MAX_FILE_LINES)
    protected = sorted(str(k) for k in file_lines if str(k).lower().startswith(PROTECTED_PREFIXES))
    ready = not missing_deps and not over_cap and not protected
    sys.stdout.write(json.dumps({
        "ready": ready,
        "milestone_id": str(payload["milestone_id"]),
        "missing_deps": missing_deps,
        "over_cap_files": over_cap,
        "protected_hits": protected,
    }))

if __name__ == "__main__":
    main()

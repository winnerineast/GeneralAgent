import json, sys

def main() -> None:
    env = json.loads(sys.stdin.read() or "{}")
    out = env.get("output")
    if not isinstance(out, dict):
        sys.stdout.write(json.dumps({"ok": False, "reason": "output must be dict"}))
        return
    if out.get("abstain") is True:
        sys.stdout.write(json.dumps({"ok": True, "reason": "abstain allowed"}))
        return
    ok = (
        isinstance(out.get("ready"), bool)
        and isinstance(out.get("missing_deps"), list)
        and isinstance(out.get("over_cap_files"), list)
        and isinstance(out.get("protected_hits"), list)
    )
    sys.stdout.write(json.dumps({"ok": ok, "reason": "ok" if ok else "invalid preflight schema"}))

if __name__ == "__main__":
    main()

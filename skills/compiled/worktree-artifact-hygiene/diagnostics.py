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
    ok = isinstance(out.get("ok"), bool) and isinstance(out.get("flagged"), list) and isinstance(out.get("checked"), int)
    sys.stdout.write(json.dumps({"ok": ok, "reason": "ok" if ok else "missing ok/flagged/checked fields"}))

if __name__ == "__main__":
    main()

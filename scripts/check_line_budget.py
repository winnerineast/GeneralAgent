"""Enforce <= 700 line budget across all Rust source files under crates/."""

from __future__ import annotations

import pathlib
import sys

MAX_LINES = 700


def main() -> int:
    root = pathlib.Path(__file__).resolve().parent.parent
    offenders: list[tuple[int, str]] = []
    near_cap: list[tuple[int, str]] = []
    for path in sorted((root / "crates").rglob("*.rs")):
        lines = len(path.read_text(encoding="utf-8").splitlines())
        rel = path.relative_to(root).as_posix()
        if lines > MAX_LINES:
            offenders.append((lines, rel))
        elif lines >= 650:
            near_cap.append((lines, rel))
    if offenders:
        print(f"FAIL: {len(offenders)} Rust file(s) exceed {MAX_LINES} lines:")
        for count, rel in offenders:
            print(f"  {count:4d} {rel}")
        return 1
    print(f"PASS: all crates/**/*.rs files <= {MAX_LINES} lines (near cap >=650: {len(near_cap)})")
    for count, rel in sorted(near_cap, reverse=True):
        print(f"  WARN {count:4d} {rel}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

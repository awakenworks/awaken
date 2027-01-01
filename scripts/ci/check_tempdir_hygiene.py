#!/usr/bin/env python3
"""Static guard against PID-only temp directory paths in Rust code.

PID-only paths like `std::env::temp_dir().join(format!("prefix-{}", std::process::id()))`
collide across parallel tests and Windows PID reuse. Require a unique nonce,
atomic counter, UUID, timestamp, or `tempfile::tempdir()` instead.

An intentional regression fixture that tests collision/migration behavior may
opt out on the exact line with `// tempdir-hygiene: intentional-pid-only`.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

INPUT_GLOBS = ("crates/**/*.rs",)

# Matches `temp_dir().join(format!("...{}", std::process::id()))` where `{}` is
# the ONLY placeholder in the format string (no inline `{nonce}`/`{seq}`/`{n}`).
PID_ONLY_RE = re.compile(
    r'temp_dir\(\)\s*\.join\(\s*format!\(\s*"[^"{}]*\{\}[^"{}]*"\s*,\s*(?:std::)?process::id\(\)\s*,?\s*\)\s*\)'
)


def scan(root: Path) -> list[str]:
    errors: list[str] = []
    crates_dir = root / "crates"
    if not crates_dir.exists():
        return errors
    for rs in sorted(crates_dir.rglob("*.rs")):
        text = rs.read_text(encoding="utf-8", errors="replace")
        if "temp_dir()" not in text or "process::id()" not in text:
            continue
        for match in PID_ONLY_RE.finditer(text):
            line_no = text.count("\n", 0, match.start()) + 1
            line_text = text.splitlines()[line_no - 1]
            if "tempdir-hygiene: intentional-pid-only" in line_text:
                continue
            rel = rs.relative_to(root)
            errors.append(
                f"{rel}:{line_no}: PID-only temp_dir path collides across restarts/Windows PID reuse; use tempfile::tempdir() or include a unique atomic counter/nonce"
            )
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--root", type=Path, default=ROOT)
    args = parser.parse_args()
    errors = scan(args.root)
    if errors:
        for err in errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1
    print("OK - no PID-only temp_dir paths found in crates/.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

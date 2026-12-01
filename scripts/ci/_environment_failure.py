#!/usr/bin/env python3
"""Name a failed gate step whose cause is the host, not the change.

land.py ejects a lane, or declares main broken, on any non-zero gate exit
except 75. A full disk, a port another session holds, or a registry that timed
out reached it as an ordinary failure: a batch was refused for main's sake and
a re-run on the same commit passed. check-all.sh asks this module about every
step that fails, and when the step's last output names one of these causes the
step exits 75 instead, the refusal land.py retries rather than judges.

The table is deliberately narrow: each row is an operating-system or network
error a tool prints verbatim, never a phrase a failing assertion would. Only the
tail of the step's output is read, where a tool reports the error that stopped it.

Usage: _environment_failure.py classify LOG   (prints the cause; exit 0 = host, 1 = not)
       _environment_failure.py --self-test
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

TAIL_LINES = 400

# (cause, pattern). Order is the report order when several match.
SIGNATURES: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("disk full", re.compile(r"No space left on device|\bENOSPC\b|\[Errno 28\]|os error 28\b")),
    ("memory exhausted", re.compile(r"Cannot allocate memory|\bENOMEM\b|\[Errno 12\]|os error 12\b")),
    ("port already in use", re.compile(r"Address already in use|\bEADDRINUSE\b|os error 98\b|\[Errno 98\]")),
    ("name resolution failed", re.compile(
        r"Temporary failure in name resolution|Could not resolve host|Couldn't resolve host name"
        r"|\bEAI_AGAIN\b|dial tcp: lookup \S+.*: no such host")),
    ("registry or download timed out", re.compile(
        r"TLS handshake timeout|net/http: request canceled while waiting for connection"
        r"|dial tcp \S+: i/o timeout|\[28\] Timeout was reached|spurious network error"
        r"|ERR_PNPM_META_FETCH_FAIL|ERR_PNPM_FETCH_\w+|\bfetch failed\b.*\b(ETIMEDOUT|ECONNRESET|ECONNREFUSED)\b"
        r"|GET https?://\S+ error \((ETIMEDOUT|ECONNRESET|EAI_AGAIN)\)")),
    ("registry rate limit", re.compile(r"\btoomanyrequests\b|429 Too Many Requests")),
    # The shared compiler cache daemon, not the compiler: a server whose
    # inherited temp directory another gate removed fails every compile.
    ("compiler cache unavailable", re.compile(
        r"sccache: encountered fatal error|sccache: error: (?:Failed to create temp dir|Server startup failed)")),
    # A gate tool that bounds a pinned helper (a parser, a solver) and saw the
    # bound pass names it with this marker; a slow host is not a verdict.
    ("pinned tool outlived its bound", re.compile(r"\bawaken-host-refusal: [^\n]*")),
)


def classify(text: str) -> str | None:
    """The host cause the tail of ``text`` names, or None."""
    tail = "\n".join(text.splitlines()[-TAIL_LINES:])
    for cause, pattern in SIGNATURES:
        match = pattern.search(tail)
        if match:
            return f"{cause} ({match.group(0)})"
    return None


def self_test() -> int:
    rows = (
        # H1 each host cause, as its tool prints it, is named.
        ("error: could not write to target: No space left on device (os error 28)", "disk full"),
        ("OSError: [Errno 28] No space left on device: 'target/test-timings/formal-run.json'", "disk full"),
        ("thread 'main' panicked: Os { code: 98, kind: AddrInUse, message: \"Address already in use\" }",
         "port already in use"),
        ("Error: listen EADDRINUSE: address already in use :::4317", "port already in use"),
        ("fatal: unable to access 'https://github.com/x/y/': Could not resolve host: github.com",
         "name resolution failed"),
        ("Error response from daemon: Get \"https://quay.io/v2/\": net/http: TLS handshake timeout",
         "registry or download timed out"),
        ("[WARN] GET https://registry.npmjs.org/@babel/runtime/-/runtime-7.29.14.tgz error (ETIMEDOUT).",
         "registry or download timed out"),
        ("warning: spurious network error (2 tries remaining): [28] Timeout was reached",
         "registry or download timed out"),
        ("toomanyrequests: You have reached your pull rate limit.", "registry rate limit"),
        ("java.io.IOException: Cannot allocate memory", "memory exhausted"),
        ("sccache: encountered fatal error\nsccache: error: Failed to create temp dir", "compiler cache unavailable"),
        ("check_session_acceptance.HostRefused: awaken-host-refusal: the pinned JavaScript parser did not "
         "answer within 300s; the ledger was not judged", "pinned tool outlived its bound"),
    )
    failures = []
    for text, cause in rows:
        found = classify("noise\n" + text + "\nmore noise\n")
        if not found or not found.startswith(cause):
            failures.append(f"H1 {cause!r} not named in {text!r}: {found!r}")
    # N1 an assertion, a panic or a compile error is not a host cause.
    for text in ("assertion `left == right` failed\n  left: 1\n right: 2",
                 "error[E0308]: mismatched types", "test result: FAILED. 1 passed; 1 failed",
                 "Error: Invariant SessionMutex is violated.", "TimeoutError: waiting for selector",
                 "fetch failed: 500 Internal Server Error",
                 "L02 JavaScript source could not be parsed with the pinned repository tools: SyntaxError",
                 "subprocess.TimeoutExpired: Command '['node']' timed out after 30 seconds"):
        if classify(text) is not None:
            failures.append(f"N1 named a host cause in {text!r}: {classify(text)!r}")
    # N2 a cause older than the tail (a fixture message early in a long log) is not the failure.
    early = "No space left on device\n" + "ordinary line\n" * TAIL_LINES + "assertion failed\n"
    if classify(early) is not None:
        failures.append("N2 a signature above the tail must not classify the failure")
    for failure in failures:
        print(failure, file=sys.stderr)
    if failures:
        return 1
    print("environment failure self-test: H1, N1, N2 hold")
    return 0


def main(argv: list[str]) -> int:
    if argv == ["--self-test"]:
        return self_test()
    if len(argv) != 2 or argv[0] != "classify":
        print(__doc__.strip().splitlines()[-2], file=sys.stderr)
        return 2
    try:
        text = Path(argv[1]).read_text(encoding="utf-8", errors="replace")
    except OSError as error:
        # An unreadable step log on a failing step is itself the host failing.
        print(f"step log unreadable ({error.strerror})")
        return 0
    cause = classify(text)
    if cause is None:
        return 1
    print(cause)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))

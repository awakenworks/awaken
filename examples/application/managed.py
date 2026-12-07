#!/usr/bin/env python3
"""Trusted backend Python example for Awaken Managed Agents.

Requires: pip install anthropic
Keep AWAKEN_API_KEY (Workspace service API key) on the backend only.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
import urllib.parse
import uuid
from typing import Any, Callable

MANAGED_AGENTS_BETA = "managed-agents-2026-04-01"
DEFAULT_BASE_URL = "http://127.0.0.1:8080"
DEFAULT_TIMEOUT_SECS = 120.0
DEFAULT_PROMPT = "Reply with a two-item API review checklist."


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="managed.py",
        description="Run a durable Awaken Managed Agents session from Python.",
    )
    parser.add_argument("--session", help="Existing Awaken Session ID to reuse")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--history", action="store_true", help="Read committed agent messages without starting a Run")
    mode.add_argument("--receipt", help="Observe an already-accepted event receipt without resending")
    mode.add_argument("--approve", metavar="TOOL_USE_ID", help="Approve a pending tool call")
    mode.add_argument("--deny", metavar="TOOL_USE_ID", help="Deny a pending tool call")
    parser.add_argument(
        "--idempotency-key",
        help="Stable Idempotency-Key header for approval/denial retries",
    )
    parser.add_argument("message", nargs="*", help="Message text to send")
    args = parser.parse_args(argv)

    observation_only = args.history or bool(args.receipt)
    if (observation_only or args.approve or args.deny) and not args.session:
        parser.error("--history, --receipt, --approve, and --deny require --session")
    if (observation_only or args.approve or args.deny) and args.message:
        parser.error("Provide either a message or one of --history/--receipt/--approve/--deny")
    return args


def _get(obj: Any, key: str, default: Any = None) -> Any:
    if isinstance(obj, dict):
        return obj.get(key, default)
    return getattr(obj, key, default)


def console_url(base_url: str, session_id: str, workspace_id: str | None) -> str:
    ws = urllib.parse.quote(workspace_id or "default", safe="")
    sid = urllib.parse.quote(session_id, safe="")
    return urllib.parse.urljoin(base_url.rstrip("/") + "/", f"w/{ws}/sessions/{sid}")


def build_scope(workspace_id: str | None) -> dict[str, Any]:
    scope: dict[str, Any] = {"betas": [MANAGED_AGENTS_BETA]}
    if workspace_id:
        scope["workspace_id"] = workspace_id
    return scope


def open_session(
    client: Any,
    *,
    session_id: str | None,
    agent_id: str | None,
    environment_id: str | None,
    title: str | None,
    scope: dict[str, Any],
) -> Any:
    if session_id:
        return client.beta.sessions.retrieve(session_id, **scope)
    if not agent_id or not environment_id:
        raise ValueError(
            "Set AWAKEN_AGENT_ID and AWAKEN_ENVIRONMENT_ID from the published Agent and Environment"
        )
    return client.beta.sessions.create(
        agent=agent_id,
        environment_id=environment_id,
        title=title or "Python SDK integration task",
        **scope,
    )


def observe_receipt(
    client: Any,
    session_id: str,
    receipt_id: str,
    scope: dict[str, Any],
    *,
    timeout_secs: float = DEFAULT_TIMEOUT_SECS,
    poll_interval_secs: float = 0.2,
    sleep_fn: Callable[[float], None] = time.sleep,
    clock_fn: Callable[[], float] = time.monotonic,
    out: Any = None,
) -> int:
    """Observe only committed facts after receipt_id without resending input."""
    writer = out if out is not None else sys.stdout
    deadline = clock_fn() + timeout_secs

    while clock_fn() < deadline:
        events = list(client.beta.sessions.events.list(session_id, order="asc", limit=100, **scope))
        receipt_index = next(
            (i for i, item in enumerate(events) if _get(item, "id") == receipt_id and _get(item, "processed_at")),
            -1,
        )
        delta = [] if receipt_index < 0 else events[receipt_index + 1 :]
        terminal = next(
            (
                item
                for item in reversed(delta)
                if _get(item, "type") in {"session.status_idle", "session.status_terminated", "session.deleted"}
            ),
            None,
        )
        if terminal is not None:
            for item in delta:
                if _get(item, "type") == "agent.message":
                    for block in _get(item, "content") or []:
                        if _get(block, "type") == "text":
                            print(_get(block, "text", ""), file=writer)
                elif _get(item, "type") == "agent.tool_use":
                    print(
                        f"tool_use={_get(item, 'id')} name={_get(item, 'name')} "
                        f"input={json.dumps(_get(item, 'input') or {}, ensure_ascii=False)}",
                        file=writer,
                    )

            stop_reason = _get(terminal, "stop_reason")
            reason_type = _get(stop_reason, "type")
            if _get(terminal, "type") != "session.status_idle" or reason_type not in {
                "end_turn",
                "requires_action",
                "budget_reached",
            }:
                err_event = next(
                    (item for item in reversed(delta) if _get(item, "type") == "session.error"),
                    None,
                )
                detail = _get(err_event, "error") if err_event is not None else terminal
                raise RuntimeError(f"Session ended without success: {detail}")

            print(f"status={reason_type}", file=writer)
            if reason_type != "end_turn":
                print(
                    f"Waiting ({reason_type}). Re-run with --session {session_id} --approve <TOOL_USE_ID> "
                    "or inspect the Session in Console.",
                    file=writer,
                )
                return 2
            return 0

        sleep_fn(poll_interval_secs)

    raise TimeoutError(
        f"Observation timed out. Re-run with --session {session_id} --receipt {receipt_id}; no input was resent."
    )


def run_cli(
    argv: list[str] | None = None,
    *,
    env: dict[str, str] | None = None,
    client_factory: Callable[..., Any] | None = None,
    out: Any = None,
    err: Any = None,
) -> int:
    args = parse_args(argv)
    environ = env if env is not None else dict(os.environ)
    writer = out if out is not None else sys.stdout
    err_writer = err if err is not None else sys.stderr

    base_url = environ.get("AWAKEN_BASE_URL") or DEFAULT_BASE_URL
    api_key = environ.get("AWAKEN_API_KEY") or "local"
    workspace_id = environ.get("AWAKEN_WORKSPACE_ID")
    timeout_secs = float(environ.get("AWAKEN_TIMEOUT_MS", str(int(DEFAULT_TIMEOUT_SECS * 1000)))) / 1000.0
    if timeout_secs <= 0:
        raise ValueError("AWAKEN_TIMEOUT_MS must be positive")

    if client_factory is None:
        try:
            from anthropic import Anthropic
        except ImportError as exc:
            raise RuntimeError("Install the official SDK first: pip install anthropic") from exc
        client = Anthropic(api_key=api_key, base_url=base_url, max_retries=0, timeout=timeout_secs)
    else:
        client = client_factory(api_key=api_key, base_url=base_url, max_retries=0, timeout=timeout_secs)

    scope = build_scope(workspace_id)
    session = open_session(
        client,
        session_id=args.session,
        agent_id=environ.get("AWAKEN_AGENT_ID"),
        environment_id=environ.get("AWAKEN_ENVIRONMENT_ID"),
        title=environ.get("AWAKEN_SESSION_TITLE"),
        scope=scope,
    )
    session_id = _get(session, "id")
    print(f"session={session_id}", file=writer)
    print(f"Open in Console: {console_url(base_url, session_id, workspace_id)}", file=writer)

    if args.history:
        for event in client.beta.sessions.events.list(session_id, order="asc", limit=100, **scope):
            if _get(event, "processed_at") and _get(event, "type") == "agent.message":
                for block in _get(event, "content") or []:
                    if _get(block, "type") == "text":
                        print(_get(block, "text", ""), file=writer)
        return 0

    if args.receipt:
        receipt_id = args.receipt
    else:
        extra_headers: dict[str, str] = {}
        if args.approve or args.deny:
            tool_use_id = args.approve or args.deny
            event: dict[str, Any] = {
                "type": "user.tool_confirmation",
                "tool_use_id": tool_use_id,
                "result": "allow" if args.approve else "deny",
            }
            extra_headers["Idempotency-Key"] = args.idempotency_key or f"approval-{tool_use_id}-{uuid.uuid4().hex[:8]}"
        else:
            prompt = " ".join(args.message).strip() or DEFAULT_PROMPT
            event = {"type": "user.message", "content": [{"type": "text", "text": prompt}]}

        send_kwargs: dict[str, Any] = {"events": [event], **scope}
        if extra_headers:
            send_kwargs["extra_headers"] = extra_headers
        sent = client.beta.sessions.events.send(session_id, **send_kwargs)
        data = _get(sent, "data") or []
        receipt_id = _get(data[0], "id") if data else None
        if not receipt_id:
            print("The server returned no Event receipt; inspect the Session before retrying", file=err_writer)
            return 1

    print(f"receipt={receipt_id}", file=writer)
    return observe_receipt(client, session_id, receipt_id, scope, timeout_secs=timeout_secs, out=writer)


def main() -> int:
    try:
        return run_cli()
    except Exception as exc:
        print(f"Example failed: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())

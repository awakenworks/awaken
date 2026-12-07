"""Offline unit tests for the Python Managed Agents application example."""

from __future__ import annotations

import io
import unittest
from types import SimpleNamespace

import managed


class _FakeEvents:
    def __init__(self, send_receipt_id: str, listed_events: list[dict]) -> None:
        self.send_receipt_id = send_receipt_id
        self.listed_events = listed_events
        self.sent_calls: list[dict] = []

    def send(self, session_id: str, **kwargs):
        self.sent_calls.append({"session_id": session_id, **kwargs})
        return SimpleNamespace(data=[SimpleNamespace(id=self.send_receipt_id)])

    def list(self, session_id: str, **kwargs):
        return list(self.listed_events)


class _FakeSessions:
    def __init__(self, events: _FakeEvents, session_id: str = "sesn_py_1") -> None:
        self.events = events
        self.session_id = session_id
        self.created: list[dict] = []
        self.retrieved: list[dict] = []

    def create(self, **kwargs):
        self.created.append(kwargs)
        return SimpleNamespace(id=self.session_id)

    def retrieve(self, session_id: str, **kwargs):
        self.retrieved.append({"session_id": session_id, **kwargs})
        return SimpleNamespace(id=session_id)


def _fake_client_factory(sessions: _FakeSessions):
    def _factory(**kwargs):
        if kwargs.get("max_retries") != 0:
            raise AssertionError("max_retries must be 0 to prevent blind mutation retries")
        return SimpleNamespace(beta=SimpleNamespace(sessions=sessions))

    return _factory


class ManagedPythonExampleTests(unittest.TestCase):
    def test_create_session_send_and_observe_end_turn(self) -> None:
        events = _FakeEvents(
            "evnt_u1",
            [
                {"id": "evnt_u1", "type": "user.message", "processed_at": "2026-12-06T00:00:00Z"},
                {
                    "id": "evnt_a1",
                    "type": "agent.message",
                    "processed_at": "2026-12-06T00:00:01Z",
                    "content": [{"type": "text", "text": "1. Check auth\n2. Check errors"}],
                },
                {
                    "id": "evnt_idle",
                    "type": "session.status_idle",
                    "processed_at": "2026-12-06T00:00:02Z",
                    "stop_reason": {"type": "end_turn"},
                },
            ],
        )
        sessions = _FakeSessions(events)
        out = io.StringIO()
        code = managed.run_cli(
            ["Check", "API"],
            env={
                "AWAKEN_AGENT_ID": "agnt_1",
                "AWAKEN_ENVIRONMENT_ID": "env_1",
                "AWAKEN_API_KEY": "svc_key",
            },
            client_factory=_fake_client_factory(sessions),
            out=out,
        )
        self.assertEqual(code, 0)
        self.assertIn("session=sesn_py_1", out.getvalue())
        self.assertIn("receipt=evnt_u1", out.getvalue())
        self.assertIn("1. Check auth", out.getvalue())
        self.assertIn("status=end_turn", out.getvalue())
        self.assertEqual(len(sessions.created), 1)
        self.assertEqual(events.sent_calls[0]["betas"], [managed.MANAGED_AGENTS_BETA])

    def test_requires_action_returns_exit_2_and_prints_tool_use(self) -> None:
        events = _FakeEvents(
            "evnt_u2",
            [
                {"id": "evnt_u2", "type": "user.message", "processed_at": "2026-12-06T00:00:00Z"},
                {
                    "id": "toolu_99",
                    "type": "agent.tool_use",
                    "name": "bash",
                    "input": {"command": "ls -la"},
                },
                {
                    "id": "evnt_idle",
                    "type": "session.status_idle",
                    "stop_reason": {"type": "requires_action"},
                },
            ],
        )
        sessions = _FakeSessions(events)
        out = io.StringIO()
        code = managed.run_cli(
            ["--session", "sesn_py_1", "List files"],
            env={"AWAKEN_API_KEY": "svc_key"},
            client_factory=_fake_client_factory(sessions),
            out=out,
        )
        self.assertEqual(code, 2)
        self.assertIn("tool_use=toolu_99 name=bash", out.getvalue())
        self.assertIn("status=requires_action", out.getvalue())

    def test_approve_sends_tool_confirmation_with_idempotency_key(self) -> None:
        events = _FakeEvents(
            "evnt_conf",
            [
                {"id": "evnt_conf", "type": "user.tool_confirmation", "processed_at": "2026-12-06T00:00:03Z"},
                {
                    "id": "evnt_a2",
                    "type": "agent.message",
                    "processed_at": "2026-12-06T00:00:04Z",
                    "content": [{"type": "text", "text": "Done after approval."}],
                },
                {
                    "id": "evnt_idle2",
                    "type": "session.status_idle",
                    "stop_reason": {"type": "end_turn"},
                },
            ],
        )
        sessions = _FakeSessions(events)
        out = io.StringIO()
        code = managed.run_cli(
            ["--session", "sesn_py_1", "--approve", "toolu_99", "--idempotency-key", "idem-1"],
            env={"AWAKEN_API_KEY": "svc_key"},
            client_factory=_fake_client_factory(sessions),
            out=out,
        )
        self.assertEqual(code, 0)
        sent = events.sent_calls[0]
        self.assertEqual(
            sent["events"],
            [{"type": "user.tool_confirmation", "tool_use_id": "toolu_99", "result": "allow"}],
        )
        self.assertEqual(sent["extra_headers"], {"Idempotency-Key": "idem-1"})
        self.assertIn("Done after approval.", out.getvalue())

    def test_history_reads_without_sending(self) -> None:
        events = _FakeEvents(
            "unused",
            [
                {
                    "id": "evnt_a1",
                    "type": "agent.message",
                    "processed_at": "2026-12-06T00:00:01Z",
                    "content": [{"type": "text", "text": "Saved reply"}],
                }
            ],
        )
        sessions = _FakeSessions(events)
        out = io.StringIO()
        code = managed.run_cli(
            ["--session", "sesn_py_1", "--history"],
            env={"AWAKEN_API_KEY": "svc_key"},
            client_factory=_fake_client_factory(sessions),
            out=out,
        )
        self.assertEqual(code, 0)
        self.assertEqual(events.sent_calls, [])
        self.assertIn("Saved reply", out.getvalue())

    def test_missing_agent_and_env_refuses_new_session(self) -> None:
        events = _FakeEvents("unused", [])
        sessions = _FakeSessions(events)
        with self.assertRaises(ValueError):
            managed.run_cli(
                ["Hello"],
                env={"AWAKEN_API_KEY": "svc_key"},
                client_factory=_fake_client_factory(sessions),
                out=io.StringIO(),
            )


if __name__ == "__main__":
    unittest.main()

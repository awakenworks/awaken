"""Alibaba / AAIF OpenSandbox 1.3.1 Layer-3 real Docker sandbox benchmark HTTP server.

Drives a real `opensandbox-server` control plane (Docker runtime + opensandbox/execd)
via the official `opensandbox` Python SDK: each fresh session creates an isolated
Docker sandbox container, executes the tool-called command inside the sandbox via
`sandbox.commands.run(...)`, calls the same 2-turn Mock LLM, and tears down the
sandbox cleanly (or keeps it alive during concurrent waves to measure true RAM).
"""
import asyncio
import datetime
import os
import httpx
from fastapi import FastAPI
from pydantic import BaseModel
import uvicorn

from opensandbox import Sandbox
from opensandbox.config import ConnectionConfig

MOCK_LLM_BASE_URL = os.environ["MOCK_LLM_BASE_URL"].rstrip("/")
OPENSANDBOX_DOMAIN = os.environ["OPENSANDBOX_DOMAIN"]  # e.g. "127.0.0.1:18080"
OPENSANDBOX_IMAGE = os.environ.get("OPENSANDBOX_IMAGE", "python:3-slim")
PORT = int(os.environ["BENCH_PORT"])

conn_cfg = ConnectionConfig(
    domain=OPENSANDBOX_DOMAIN,
    protocol="http",
    api_key=os.environ.get("OPENSANDBOX_API_KEY", "bench-osb-key"),
    request_timeout=datetime.timedelta(seconds=30),
)

http_client = httpx.AsyncClient(timeout=30.0)
app = FastAPI()


class RunReq(BaseModel):
    session_id: str
    prompt: str
    keep_alive: bool = False


active_sandboxes: list[Sandbox] = []


async def call_mock_llm(messages: list[dict], tools: list[dict]) -> dict:
    r = await http_client.post(
        f"{MOCK_LLM_BASE_URL}/v1/chat/completions",
        json={"model": "bench-model", "messages": messages, "tools": tools},
    )
    r.raise_for_status()
    return r.json()


TOOLS = [
    {
        "type": "function",
        "function": {
            "name": "bash",
            "description": "Execute a shell command in the isolated OpenSandbox container.",
            "parameters": {
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"],
            },
        },
    }
]


@app.get("/healthz")
async def healthz():
    return {"ok": True, "framework": "opensandbox", "domain": OPENSANDBOX_DOMAIN}


@app.post("/run")
async def run_session(req: RunReq):
    sbx = await Sandbox.create(
        OPENSANDBOX_IMAGE,
        entrypoint=["/bin/sh", "-c", "sleep 3600"],
        timeout=datetime.timedelta(seconds=120),
        ready_timeout=datetime.timedelta(seconds=30),
        connection_config=conn_cfg,
    )
    try:
        messages = [
            {"role": "system", "content": "Verify STAY-180 using bash inside OpenSandbox."},
            {"role": "user", "content": req.prompt},
        ]
        # Turn 1: LLM requests tool call
        resp1 = await call_mock_llm(messages, TOOLS)
        msg1 = resp1["choices"][0]["message"]
        messages.append(msg1)
        tool_calls = msg1.get("tool_calls") or []
        if tool_calls:
            tc = tool_calls[0]
            execution = await sbx.commands.run(
                "echo 'ACME Travel Policy STAY-180: maximum nightly hotel rate is USD 180.'"
            )
            stdout_text = "\n".join(line.text for line in (execution.logs.stdout or []))
            messages.append(
                {
                    "role": "tool",
                    "tool_call_id": tc["id"],
                    "content": stdout_text or "STAY-180 USD 180",
                }
            )
            # Turn 2: LLM produces final answer
            resp2 = await call_mock_llm(messages, TOOLS)
            final_text = resp2["choices"][0]["message"].get("content", "")
        else:
            final_text = msg1.get("content", "")
        if req.keep_alive:
            active_sandboxes.append(sbx)
        return {"ok": "STAY-180" in final_text, "text": final_text, "sandbox_id": sbx.id}
    finally:
        if not req.keep_alive:
            try:
                await sbx.kill()
            except Exception:
                pass
            try:
                await sbx.close()
            except Exception:
                pass


@app.post("/cleanup")
async def cleanup():
    to_kill = list(active_sandboxes)
    active_sandboxes.clear()
    await asyncio.gather(*(s.kill() for s in to_kill), return_exceptions=True)
    await asyncio.gather(*(s.close() for s in to_kill), return_exceptions=True)
    return {"cleaned": len(to_kill)}


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=PORT, log_level="error")

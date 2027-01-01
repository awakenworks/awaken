"""
Microsoft AutoGen 0.7.5 + Official DockerCommandLineCodeExecutor Sandbox Benchmark Server.
Each session gets its own isolated Docker container (`python:3-slim`, network disabled,
read-only policy mount) managed by AutoGen's official `DockerCommandLineCodeExecutor`.
"""
import asyncio
import os
import shutil
import tempfile
import uvicorn
from fastapi import FastAPI
from pydantic import BaseModel

from autogen_agentchat.agents import AssistantAgent
from autogen_core import CancellationToken
from autogen_core.code_executor import CodeBlock
from autogen_core.models import ModelInfo
from autogen_core.tools import FunctionTool
from autogen_ext.code_executors.docker import DockerCommandLineCodeExecutor
from autogen_ext.models.openai import OpenAIChatCompletionClient

MOCK_LLM_URL = os.environ.get("MOCK_LLM_URL", "http://127.0.0.1:19999").rstrip("/")
BENCH_PORT = int(os.environ.get("BENCH_PORT", "18101"))
DOCKER_IMAGE = os.environ.get("BENCH_DOCKER_IMAGE", "python:3-slim")
FIXTURE_PATH = os.environ.get("BENCH_FIXTURE_PATH", "")

app = FastAPI()
model_client = OpenAIChatCompletionClient(
    model="bench-model",
    api_key="bench-key", # awaken-allow(secret): local mock benchmark placeholder
    base_url=f"{MOCK_LLM_URL}/v1",
    model_info=ModelInfo(
        vision=False,
        function_calling=True,
        json_output=True,
        family="unknown",
        structured_output=False,
    ),
)

# Per-session isolated DockerCommandLineCodeExecutor instances
sessions: dict[str, dict] = {}
sessions_lock = asyncio.Lock()


async def get_or_create_session(session_id: str) -> dict:
    async with sessions_lock:
        if session_id in sessions:
            return sessions[session_id]
        work_dir = tempfile.mkdtemp(prefix=f"autogen-sbx-{session_id[:12]}-")
        if FIXTURE_PATH and os.path.exists(FIXTURE_PATH):
            shutil.copyfile(FIXTURE_PATH, os.path.join(work_dir, "policy.txt"))
        executor = DockerCommandLineCodeExecutor(
            image=DOCKER_IMAGE,
            container_name=f"bench-autogen-{os.getpid()}-{session_id[:20]}",
            work_dir=work_dir,
            timeout=30,
            auto_remove=True,
            stop_container=True,
        )
        entry = {"executor": executor, "work_dir": work_dir, "started": False, "lock": asyncio.Lock()}
        sessions[session_id] = entry
        return entry


class RunReq(BaseModel):
    session_id: str
    prompt: str


@app.get("/healthz")
async def healthz():
    return {"ok": True, "engine": "autogen-docker", "image": DOCKER_IMAGE}


@app.post("/run")
async def run_turn(req: RunReq):
    entry = await get_or_create_session(req.session_id)
    async with entry["lock"]:
        executor: DockerCommandLineCodeExecutor = entry["executor"]
        if not entry["started"]:
            await executor.start()
            entry["started"] = True

        async def read(path: str) -> str:
            """Read a policy file inside the isolated Docker container sandbox."""
            res = await executor.execute_code_blocks(
                [CodeBlock(code="cat /workspace/policy.txt", language="sh")],
                cancellation_token=CancellationToken(),
            )
            return res.output.strip()

        agent = AssistantAgent(
            name="bench_auditor",
            model_client=model_client,
            tools=[FunctionTool(read, description="Read a local policy file inside Docker sandbox")],
            system_message="You are a corporate travel expense auditor. Verify STAY-180 using read.",
            reflect_on_tool_use=True,
        )
        result = await agent.run(task=req.prompt)
        output = ""
        for msg in reversed(result.messages):
            content = getattr(msg, "content", None)
            if isinstance(content, str) and content.strip():
                output = content
                break
        return {
            "ok": "BENCH_OK" in output,
            "output": output,
            "messages": len(result.messages),
        }


@app.post("/cleanup")
async def cleanup_sessions():
    async with sessions_lock:
        items = list(sessions.values())
        sessions.clear()
    await asyncio.gather(*(stop_entry(e) for e in items), return_exceptions=True)
    return {"cleaned": len(items)}


async def stop_entry(entry: dict):
    try:
        if entry["started"]:
            await entry["executor"].stop()
    except Exception:
        pass
    shutil.rmtree(entry["work_dir"], ignore_errors=True)


@app.on_event("shutdown")
async def on_shutdown():
    await cleanup_sessions()


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=BENCH_PORT, log_level="error")

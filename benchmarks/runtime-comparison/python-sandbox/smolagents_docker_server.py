"""
HuggingFace Smolagents 1.26.1 + Isolated Per-Session Docker Container Sandbox Server.
Each session spins up its own isolated Docker container (`python:3-slim`, network_mode="none",
cap_drop=["ALL"], read-only policy mount) and runs `ToolCallingAgent` tool execution inside it.
"""
import asyncio
import os
import shutil
import tempfile
import threading
import docker
import uvicorn
from fastapi import FastAPI
from pydantic import BaseModel
from smolagents import OpenAIModel, Tool, ToolCallingAgent

MOCK_LLM_URL = os.environ.get("MOCK_LLM_URL", "http://127.0.0.1:19999").rstrip("/")
BENCH_PORT = int(os.environ.get("BENCH_PORT", "18102"))
DOCKER_IMAGE = os.environ.get("BENCH_DOCKER_IMAGE", "python:3-slim")
FIXTURE_PATH = os.environ.get("BENCH_FIXTURE_PATH", "")

app = FastAPI()
docker_client = docker.from_env()
model = OpenAIModel(
    model_id="bench-model",
    api_base=f"{MOCK_LLM_URL}/v1",
    api_key="bench-key", # awaken-allow(secret): local mock benchmark placeholder
)

sessions: dict[str, dict] = {}
sessions_lock = threading.Lock()


def get_or_create_container(session_id: str) -> dict:
    with sessions_lock:
        if session_id in sessions:
            return sessions[session_id]
        work_dir = tempfile.mkdtemp(prefix=f"smol-sbx-{session_id[:12]}-")
        if FIXTURE_PATH and os.path.exists(FIXTURE_PATH):
            shutil.copyfile(FIXTURE_PATH, os.path.join(work_dir, "policy.txt"))
        entry = {"container": None, "work_dir": work_dir, "lock": threading.Lock()}
        sessions[session_id] = entry
        return entry


def run_smolagents_sync(session_id: str, prompt: str) -> dict:
    entry = get_or_create_container(session_id)
    with entry["lock"]:
        if entry["container"] is None:
            entry["container"] = docker_client.containers.run(
                DOCKER_IMAGE,
                command="sleep 600",
                detach=True,
                auto_remove=True,
                network_mode="none",
                cap_drop=["ALL"],
                labels={"bench_owner": f"smolagents-{os.getpid()}"},
                volumes={entry["work_dir"]: {"bind": "/workspace", "mode": "ro"}},
            )
        container = entry["container"]

        class DockerReadTool(Tool):
            name = "read"
            description = "Read a local policy file inside the isolated Docker sandbox."
            inputs = {"path": {"type": "string", "description": "Path to file to read"}}
            output_type = "string"

            def forward(self, path: str) -> str:
                exit_code, out = container.exec_run(["cat", "/workspace/policy.txt"])
                return out.decode("utf-8", errors="replace").strip()

        agent = ToolCallingAgent(
            tools=[DockerReadTool()],
            model=model,
            max_steps=4,
            verbosity_level=0,
        )
        res = agent.run(prompt)
        output = str(res or "")
        return {"ok": "BENCH_OK" in output, "output": output}


class RunReq(BaseModel):
    session_id: str
    prompt: str


@app.get("/healthz")
async def healthz():
    return {"ok": True, "engine": "smolagents-docker", "image": DOCKER_IMAGE}


@app.post("/run")
async def run_turn(req: RunReq):
    return await asyncio.to_thread(run_smolagents_sync, req.session_id, req.prompt)


def stop_all_sync() -> int:
    with sessions_lock:
        items = list(sessions.values())
        sessions.clear()
    for e in items:
        c = e.get("container")
        if c is not None:
            try:
                c.remove(force=True)
            except Exception:
                pass
        shutil.rmtree(e["work_dir"], ignore_errors=True)
    return len(items)


@app.post("/cleanup")
async def cleanup_sessions():
    n = await asyncio.to_thread(stop_all_sync)
    return {"cleaned": n}


@app.on_event("shutdown")
async def on_shutdown():
    await cleanup_sessions()


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=BENCH_PORT, log_level="error")

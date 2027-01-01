"""Agno 3.3.4 Layer-1 benchmark HTTP server (In-Memory and SQLite modes)."""
import os
import sys
from fastapi import FastAPI
from pydantic import BaseModel
import uvicorn

from agno.agent import Agent
from agno.models.openai import OpenAIChat

MOCK_LLM_BASE_URL = os.environ["MOCK_LLM_BASE_URL"].rstrip("/") + "/v1"
PORT = int(os.environ["BENCH_PORT"])
AGNO_STORAGE = os.environ.get("AGNO_STORAGE", "memory")
AGNO_DB_PATH = os.environ.get("AGNO_DB_PATH", "/tmp/agno_bench.db")

POLICY_TEXT = (
    "ACME Travel Policy STAY-180: maximum nightly hotel rate is USD 180. "
    "Amounts exceeding USD 180 require VP approval."
)


def read_policy(path: str = "policy.txt") -> str:
    """Read the travel policy document."""
    return POLICY_TEXT


db = None
if AGNO_STORAGE == "sqlite":
    from agno.db.sqlite import AsyncSqliteDb
    db = AsyncSqliteDb(db_file=AGNO_DB_PATH)


def make_agent(session_id: str) -> Agent:
    model = OpenAIChat(
        id="bench-model",
        api_key="bench-key", # awaken-allow(secret): local mock benchmark placeholder
        base_url=MOCK_LLM_BASE_URL,
    )
    kwargs = dict(
        model=model,
        tools=[read_policy],
        instructions="Verify STAY-180 using read_policy and reply concisely.",
        session_id=session_id,
        markdown=False,
    )
    if db is not None:
        kwargs["db"] = db
        kwargs["add_history_to_context"] = True
    return Agent(**kwargs)


app = FastAPI()


class RunReq(BaseModel):
    session_id: str
    prompt: str


@app.get("/healthz")
async def healthz():
    return {"ok": True, "framework": "agno", "storage": AGNO_STORAGE}


@app.post("/run")
async def run_agent(req: RunReq):
    agent = make_agent(req.session_id)
    resp = await agent.arun(req.prompt)
    text = str(resp.content or "")
    return {"ok": "STAY-180" in text, "text": text}


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=PORT, log_level="error")

"""
Real LangChain Deep Agents (deepagents + langgraph + langchain-openai) benchmark server.
Supports:
  BENCH_PERSISTENCE=memory (default: MemorySaver)
  BENCH_PERSISTENCE=sqlite (real AsyncSqliteSaver with WAL mode at BENCH_DB_PATH)
Exposes:
  GET  /healthz -> {"ok": true, "runtime": "langchain-deepagents", "persistence": "...", "version": "..."}
  POST /run     -> {"session_id": "...", "prompt": "..."} -> {"ok": true, "output": "..."}
"""
import os
import tempfile
from contextlib import asynccontextmanager
import aiosqlite
import uvicorn
from fastapi import FastAPI
from pydantic import BaseModel
from langchain_core.tools import tool
from langchain_openai import ChatOpenAI
from langgraph.checkpoint.memory import MemorySaver
from langgraph.checkpoint.sqlite.aio import AsyncSqliteSaver
import deepagents
from deepagents import create_deep_agent

MOCK_LLM_URL = os.environ.get("MOCK_LLM_URL", "http://127.0.0.1:48000")
PORT = int(os.environ.get("BENCH_PORT", "48101"))
PERSISTENCE = os.environ.get("BENCH_PERSISTENCE", "memory").strip().lower()
DB_PATH = os.environ.get("BENCH_DB_PATH", "")


@tool
def lookup_policy(policy_id: str) -> str:
    """Look up corporate travel policy limit by ID."""
    return f"Policy {policy_id}: max USD 180/night tax included; escalate overage to manual review."


llm = ChatOpenAI(
    model="bench-model",
    api_key="bench-key", # awaken-allow(secret): local mock benchmark placeholder
    base_url=f"{MOCK_LLM_URL}/v1",
    temperature=0,
    max_retries=0,
    use_responses_api=False,
)

agent = None
sqlite_conn = None


@asynccontextmanager
async def lifespan(_app: FastAPI):
    global agent, sqlite_conn
    if PERSISTENCE == "sqlite":
        db_file = DB_PATH or os.path.join(tempfile.mkdtemp(prefix="bench-lg-sql-"), "checkpoints.db")
        sqlite_conn = await aiosqlite.connect(db_file)
        await sqlite_conn.execute("PRAGMA journal_mode=WAL;")
        await sqlite_conn.execute("PRAGMA synchronous=NORMAL;")
        checkpointer = AsyncSqliteSaver(sqlite_conn)
        await checkpointer.setup()
    else:
        checkpointer = MemorySaver()
    agent = create_deep_agent(
        model=llm,
        tools=[lookup_policy],
        system_prompt="You are a corporate travel expense auditor. Always verify policy STAY-180 via lookup_policy.",
        checkpointer=checkpointer,
        name="bench-deep-agent",
    )
    yield
    if sqlite_conn is not None:
        await sqlite_conn.close()


app = FastAPI(lifespan=lifespan)


class RunReq(BaseModel):
    session_id: str
    prompt: str


@app.get("/healthz")
async def healthz():
    return {
        "ok": True,
        "runtime": "langchain-deepagents",
        "persistence": PERSISTENCE,
        "version": getattr(deepagents, "__version__", "unknown"),
    }


@app.post("/run")
async def run_turn(req: RunReq):
    result = await agent.ainvoke(
        {"messages": [{"role": "user", "content": req.prompt}]},
        config={"configurable": {"thread_id": req.session_id}},
    )
    msgs = result.get("messages", [])
    last = msgs[-1].content if msgs else ""
    return {"ok": True, "messages": len(msgs), "output": str(last)}


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=PORT, log_level="error")

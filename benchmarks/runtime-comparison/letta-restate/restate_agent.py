"""
Restate 1.8.2 (Rust Durable Execution Server) + restate-sdk 1.6.0 VirtualObject Agent Harness.
Matches the exact 2-turn tool-calling benchmark workflow:
  - Per-session durable VirtualObject ("AgentSession", key = session_id)
  - Durable journaled steps: ctx.run("llm_step_1", ...) -> ctx.run("tool_exec", ...) -> ctx.run("llm_step_2", ...)
  - Durable state persisted in Restate's RocksDB/Bifrost log (ctx.get/ctx.set("history", ...))
  - Full SIGKILL recovery test: kill -9 restate-server, restart, verify all 10 sessions' history survived!
"""
import os
import httpx
import restate

MOCK_LLM_URL = os.environ["MOCK_LLM_BASE_URL"].rstrip("/")

session = restate.VirtualObject("AgentSession")


async def _call_llm(messages: list[dict], with_tools: bool) -> dict:
    payload = {
        "model": "bench-model",
        "max_tokens": 256,
        "messages": messages,
    }
    if with_tools:
        payload["tools"] = [
            {
                "name": "lookup_booking",
                "description": "Look up a booking by id",
                "input_schema": {
                    "type": "object",
                    "properties": {"booking_id": {"type": "string"}},
                    "required": ["booking_id"],
                },
            }
        ]
    async with httpx.AsyncClient(timeout=15.0) as client:
        resp = await client.post(f"{MOCK_LLM_URL}/v1/messages", json=payload)
        resp.raise_for_status()
        return resp.json()


def _exec_tool(name: str, args: dict) -> str:
    bid = args.get("booking_id", "STAY-180")
    return f"Booking {bid}: confirmed, total USD 210, guest verified."


@session.handler()
async def run_turn(ctx: restate.ObjectContext, prompt: str) -> dict:
    history: list[dict] = (await ctx.get("history")) or []
    history.append({"role": "user", "content": prompt})

    # Step 1: Durable LLM call (may request tool_use)
    async def step1():
        return await _call_llm(history, with_tools=True)

    r1 = await ctx.run_typed("llm_step_1", step1)
    content1 = r1.get("content", [])
    tool_use = next((b for b in content1 if b.get("type") == "tool_use"), None)

    if tool_use is not None:
        history.append({"role": "assistant", "content": content1})

        async def run_tool():
            return _exec_tool(tool_use.get("name", "lookup_booking"), tool_use.get("input", {}))

        tool_out = await ctx.run_typed("tool_exec", run_tool)
        history.append(
            {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": tool_use.get("id", "toolu_1"),
                        "content": tool_out,
                    }
                ],
            }
        )

        async def step2():
            return await _call_llm(history, with_tools=False)

        r2 = await ctx.run_typed("llm_step_2", step2)
        content2 = r2.get("content", [])
        text = "".join(b.get("text", "") for b in content2 if b.get("type") == "text")
        history.append({"role": "assistant", "content": content2})
    else:
        text = "".join(b.get("text", "") for b in content1 if b.get("type") == "text")
        history.append({"role": "assistant", "content": content1})

    ctx.set("history", history)
    return {"reply": text, "turns": len(history)}


@session.handler(kind="shared")
async def get_history(ctx: restate.ObjectSharedContext) -> dict:
    history: list[dict] = (await ctx.get("history")) or []
    return {"exists": len(history) > 0, "turns": len(history)}


app = restate.app([session])

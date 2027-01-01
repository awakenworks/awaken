"""Official Python `anthropic` and `openai` SDK E2E driver for Awaken's Stateless LLM Gateway."""

from __future__ import annotations

import asyncio
import os

import anthropic
import openai


BASE_URL = os.environ["AWAKEN_GATEWAY_BASE_URL"].rstrip("/")
ADMIN_TOKEN = os.environ["AWAKEN_GATEWAY_ADMIN_TOKEN"]
RO_TOKEN = os.environ["AWAKEN_GATEWAY_RO_TOKEN"]
REVOKED_TOKEN = os.environ["AWAKEN_GATEWAY_REVOKED_TOKEN"]

ANTHROPIC_TOOL = {
    "name": "get_weather",
    "description": "Look up city weather",
    "input_schema": {
        "type": "object",
        "properties": {"city": {"type": "string"}},
        "required": ["city"],
    },
}

OPENAI_CHAT_TOOL = {
    "type": "function",
    "function": {
        "name": "get_weather",
        "description": "Look up city weather",
        "parameters": {
            "type": "object",
            "properties": {"city": {"type": "string"}},
            "required": ["city"],
        },
    },
}

OPENAI_RESPONSES_TOOL = {
    "type": "function",
    "name": "get_weather",
    "description": "Look up city weather",
    "parameters": {
        "type": "object",
        "properties": {"city": {"type": "string"}},
        "required": ["city"],
    },
}


def assert_raises(exc_type, status_code: int, fn, label: str) -> None:
    try:
        fn()
    except exc_type as err:
        assert err.status_code == status_code, f"{label}: expected {status_code}, got {err.status_code}"
        return
    raise AssertionError(f"{label}: expected {exc_type.__name__} ({status_code}), but call succeeded")


def exercise_anthropic_sync() -> None:
    client = anthropic.Anthropic(base_url=BASE_URL, api_key=ADMIN_TOKEN, max_retries=0)

    # 1. Same-dialect non-streaming with system block array
    msg = client.messages.create(
        model="claude-sonnet-4-5",
        max_tokens=64,
        system=[{"type": "text", "text": "Be concise."}],
        messages=[{"role": "user", "content": "Hello from Python anthropic SDK"}],
    )
    assert msg.type == "message"
    assert msg.content[0].type == "text"
    assert msg.content[0].text == "py-anthropic-ok"
    assert msg.usage.input_tokens == 11

    # 2. Same-dialect SSE streaming
    with client.messages.stream(
        model="claude-sonnet-4-5",
        max_tokens=64,
        messages=[{"role": "user", "content": "Stream please"}],
    ) as stream:
        chunks = list(stream.text_stream)
        final_msg = stream.get_final_message()
    assert "".join(chunks) == "py-ant-stream-ok"
    assert final_msg.stop_reason == "end_turn"
    assert final_msg.usage.input_tokens == 14
    assert final_msg.usage.output_tokens == 6

    # 3. Same-dialect multi-turn tool use -> tool_result
    t1 = client.messages.create(
        model="claude-sonnet-4-5",
        max_tokens=64,
        tools=[ANTHROPIC_TOOL],
        messages=[{"role": "user", "content": "Weather in Tokyo?"}],
    )
    assert t1.stop_reason == "tool_use"
    assert t1.content[0].type == "tool_use"
    assert t1.content[0].name == "get_weather"
    t2 = client.messages.create(
        model="claude-sonnet-4-5",
        max_tokens=64,
        tools=[ANTHROPIC_TOOL],
        messages=[
            {"role": "user", "content": "Weather in Tokyo?"},
            {"role": "assistant", "content": t1.content},
            {
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": t1.content[0].id, "content": "22C"}
                ],
            },
        ],
    )
    assert t2.content[0].text == "py-anthropic-tool-final:Tokyo=22C"

    # 4. count_tokens same-dialect OK, cross-dialect fails closed 400
    counted = client.messages.count_tokens(
        model="claude-sonnet-4-5",
        messages=[{"role": "user", "content": "Count me"}],
    )
    assert counted.input_tokens == 42
    assert_raises(
        anthropic.BadRequestError,
        400,
        lambda: client.messages.count_tokens(
            model="gpt-4.1",
            messages=[{"role": "user", "content": "Cross-dialect count"}],
        ),
        "cross-dialect count_tokens",
    )

    # 5. Cross-dialect Anthropic SDK -> OpenAI Chat (sync + stream + tool_use)
    cross_sync = client.messages.create(
        model="gpt-4.1",
        max_tokens=64,
        messages=[{"role": "user", "content": "Cross dialect sync"}],
    )
    assert cross_sync.content[0].text == "py-openai-chat-ok"

    with client.messages.stream(
        model="gpt-4.1",
        max_tokens=64,
        messages=[{"role": "user", "content": "Cross dialect stream"}],
    ) as cstream:
        cchunks = list(cstream.text_stream)
        cfinal = cstream.get_final_message()
    assert "".join(cchunks) == "py-oai-stream-ok"
    assert cfinal.stop_reason == "end_turn"

    cross_tool = client.messages.create(
        model="gpt-4.1",
        max_tokens=64,
        tools=[ANTHROPIC_TOOL],
        messages=[{"role": "user", "content": "Cross dialect tool"}],
    )
    assert cross_tool.stop_reason == "tool_use"
    assert cross_tool.content[0].type == "tool_use"
    assert cross_tool.content[0].name == "get_weather"

    # 6. Error envelope parsing (429 + 400 ACP + 401 + 403)
    assert_raises(
        anthropic.RateLimitError,
        429,
        lambda: client.messages.create(
            model="claude-sonnet-4-5",
            max_tokens=16,
            messages=[{"role": "user", "content": "__trigger_429__"}],
        ),
        "Anthropic 429",
    )
    assert_raises(
        anthropic.BadRequestError,
        400,
        lambda: client.messages.create(
            model="acp:agy",
            max_tokens=16,
            messages=[{"role": "user", "content": "acp rejected"}],
        ),
        "Anthropic ACP 400",
    )
    ro_client = anthropic.Anthropic(base_url=BASE_URL, api_key=RO_TOKEN, max_retries=0)
    assert_raises(
        anthropic.PermissionDeniedError,
        403,
        lambda: ro_client.messages.create(
            model="claude-sonnet-4-5",
            max_tokens=16,
            messages=[{"role": "user", "content": "ro denied"}],
        ),
        "Anthropic read-only 403",
    )
    revoked_client = anthropic.Anthropic(base_url=BASE_URL, api_key=REVOKED_TOKEN, max_retries=0)
    assert_raises(
        anthropic.AuthenticationError,
        401,
        lambda: revoked_client.messages.create(
            model="claude-sonnet-4-5",
            max_tokens=16,
            messages=[{"role": "user", "content": "revoked"}],
        ),
        "Anthropic revoked 401",
    )


def exercise_openai_sync() -> None:
    client = openai.OpenAI(base_url=f"{BASE_URL}/openai/v1", api_key=ADMIN_TOKEN, max_retries=0)
    canonical = openai.OpenAI(base_url=f"{BASE_URL}/v1/openai", api_key=ADMIN_TOKEN, max_retries=0)

    # 1. Models list + retrieve on both /openai/v1 and /v1/openai
    ids_alias = [m.id for m in client.models.list().data]
    ids_canonical = [m.id for m in canonical.models.list().data]
    assert ids_alias == ids_canonical
    for expected in ("claude-sonnet-4-5", "gpt-4.1", "gpt-5"):
        assert expected in ids_alias, f"missing {expected} in {ids_alias}"

    model_obj = client.models.retrieve("gpt-4.1")
    assert model_obj.id == "gpt-4.1"
    assert model_obj.object == "model"
    assert_raises(
        openai.NotFoundError,
        404,
        lambda: client.models.retrieve("does-not-exist"),
        "OpenAI missing model 404",
    )

    # 2. Same-dialect Chat Completions: sync, developer message, tool calling, streaming + include_usage
    chat = client.chat.completions.create(
        model="gpt-4.1",
        messages=[
            {"role": "developer", "content": "Be brief."},
            {"role": "user", "content": "Hello from Python openai SDK"},
        ],
    )
    assert chat.choices[0].message.content == "py-openai-chat-ok"
    assert chat.usage is not None and chat.usage.total_tokens == 13

    ct1 = client.chat.completions.create(
        model="gpt-4.1",
        tools=[OPENAI_CHAT_TOOL],
        messages=[{"role": "user", "content": "Weather in Tokyo?"}],
    )
    assert ct1.choices[0].finish_reason == "tool_calls"
    tc = ct1.choices[0].message.tool_calls[0]
    assert tc.function.name == "get_weather"
    ct2 = client.chat.completions.create(
        model="gpt-4.1",
        tools=[OPENAI_CHAT_TOOL],
        messages=[
            {"role": "user", "content": "Weather in Tokyo?"},
            {
                "role": "assistant",
                "content": None,
                "tool_calls": [
                    {
                        "id": tc.id,
                        "type": "function",
                        "function": {"name": tc.function.name, "arguments": tc.function.arguments},
                    }
                ],
            },
            {"role": "tool", "tool_call_id": tc.id, "content": "22C"},
        ],
    )
    assert ct2.choices[0].message.content == "py-openai-tool-final:Tokyo=22C"

    chat_stream = canonical.chat.completions.create(
        model="gpt-4.1",
        stream=True,
        stream_options={"include_usage": True},
        messages=[{"role": "user", "content": "Stream chat"}],
    )
    text_parts: list[str] = []
    stream_usage = None
    for chunk in chat_stream:
        if chunk.choices and chunk.choices[0].delta.content:
            text_parts.append(chunk.choices[0].delta.content)
        if chunk.usage is not None:
            stream_usage = chunk.usage
    assert "".join(text_parts) == "py-oai-stream-ok"
    assert stream_usage is not None and stream_usage.total_tokens == 13

    # 3. Same-dialect Responses API: sync, streaming, multi-turn function_call
    resp = client.responses.create(
        model="gpt-5",
        instructions="Be brief.",
        input="Hello Responses",
    )
    assert resp.status == "completed"
    assert resp.output_text == "py-responses-ok"
    assert resp.usage is not None and resp.usage.total_tokens == 10

    rstream = client.responses.create(
        model="gpt-5",
        stream=True,
        input="Stream Responses",
    )
    rtext: list[str] = []
    saw_completed = False
    for evt in rstream:
        if evt.type == "response.output_text.delta":
            rtext.append(evt.delta)
        elif evt.type == "response.completed":
            saw_completed = True
    assert "".join(rtext) == "py-responses-sse-ok"
    assert saw_completed

    rt1 = client.responses.create(
        model="gpt-5",
        tools=[OPENAI_RESPONSES_TOOL],
        input="Weather in Tokyo?",
    )
    fc = next(item for item in rt1.output if item.type == "function_call")
    assert fc.name == "get_weather"
    rt2 = client.responses.create(
        model="gpt-5",
        tools=[OPENAI_RESPONSES_TOOL],
        input=[
            {"type": "message", "role": "user", "content": "Weather in Tokyo?"},
            {"type": "function_call", "call_id": fc.call_id, "name": fc.name, "arguments": fc.arguments},
            {"type": "function_call_output", "call_id": fc.call_id, "output": "22C"},
        ],
    )
    assert rt2.output_text == "py-responses-tool-final:Tokyo=22C"

    # 4. Cross-dialect OpenAI SDK -> Anthropic (Chat + Responses, sync + stream + tools)
    xchat = client.chat.completions.create(
        model="claude-sonnet-4-5",
        messages=[
            {"role": "developer", "content": "Be brief."},
            {"role": "user", "content": "Cross dialect Chat -> Anthropic"},
        ],
    )
    assert xchat.choices[0].message.content == "py-anthropic-ok"

    xchat_stream = client.chat.completions.create(
        model="claude-sonnet-4-5",
        stream=True,
        stream_options={"include_usage": True},
        messages=[{"role": "user", "content": "Cross dialect Chat stream"}],
    )
    xchat_parts: list[str] = []
    xchat_usage = None
    for chunk in xchat_stream:
        if chunk.choices and chunk.choices[0].delta.content:
            xchat_parts.append(chunk.choices[0].delta.content)
        if chunk.usage is not None:
            xchat_usage = chunk.usage
    assert "".join(xchat_parts) == "py-ant-stream-ok"
    assert xchat_usage is not None and xchat_usage.total_tokens > 0

    xct1 = client.chat.completions.create(
        model="claude-sonnet-4-5",
        tools=[OPENAI_CHAT_TOOL],
        messages=[{"role": "user", "content": "Cross dialect tool"}],
    )
    assert xct1.choices[0].finish_reason == "tool_calls"
    xtc = xct1.choices[0].message.tool_calls[0]
    xct2 = client.chat.completions.create(
        model="claude-sonnet-4-5",
        tools=[OPENAI_CHAT_TOOL],
        messages=[
            {"role": "user", "content": "Cross dialect tool"},
            {
                "role": "assistant",
                "content": None,
                "tool_calls": [
                    {
                        "id": xtc.id,
                        "type": "function",
                        "function": {"name": xtc.function.name, "arguments": xtc.function.arguments},
                    }
                ],
            },
            {"role": "tool", "tool_call_id": xtc.id, "content": "22C"},
        ],
    )
    assert xct2.choices[0].message.content == "py-anthropic-tool-final:Tokyo=22C"

    xresp = client.responses.create(
        model="claude-sonnet-4-5",
        instructions="Be brief.",
        input="Cross dialect Responses -> Anthropic",
    )
    assert xresp.status == "completed"
    assert xresp.output_text == "py-anthropic-ok"

    xrstream = client.responses.create(
        model="claude-sonnet-4-5",
        stream=True,
        input="Cross dialect Responses stream",
    )
    xrtext: list[str] = []
    xrcompleted = None
    for evt in xrstream:
        if evt.type == "response.output_text.delta":
            xrtext.append(evt.delta)
        elif evt.type == "response.completed":
            xrcompleted = evt.response
    assert "".join(xrtext) == "py-ant-stream-ok"
    assert xrcompleted is not None and xrcompleted.status == "completed"

    xrt1 = client.responses.create(
        model="claude-sonnet-4-5",
        tools=[OPENAI_RESPONSES_TOOL],
        input="Cross dialect Responses tool",
    )
    xfc = next(item for item in xrt1.output if item.type == "function_call")
    xrt2 = client.responses.create(
        model="claude-sonnet-4-5",
        tools=[OPENAI_RESPONSES_TOOL],
        input=[
            {"type": "message", "role": "user", "content": "Cross dialect Responses tool"},
            {"type": "function_call", "call_id": xfc.call_id, "name": xfc.name, "arguments": xfc.arguments},
            {"type": "function_call_output", "call_id": xfc.call_id, "output": "22C"},
        ],
    )
    assert xrt2.output_text == "py-anthropic-tool-final:Tokyo=22C"

    # 5. Error classes (429, 400 unsupported feature, 400 ACP, 403 read-only, 401 revoked)
    assert_raises(
        openai.RateLimitError,
        429,
        lambda: client.chat.completions.create(
            model="gpt-4.1",
            messages=[{"role": "user", "content": "__trigger_429__"}],
        ),
        "OpenAI 429",
    )
    assert_raises(
        openai.BadRequestError,
        400,
        lambda: client.chat.completions.create(
            model="claude-sonnet-4-5",
            n=2,
            messages=[{"role": "user", "content": "unsupported n>1"}],
        ),
        "OpenAI unsupported cross-dialect 400",
    )
    assert_raises(
        openai.BadRequestError,
        400,
        lambda: client.chat.completions.create(
            model="acp:agy",
            messages=[{"role": "user", "content": "acp rejected"}],
        ),
        "OpenAI ACP 400",
    )
    ro_client = openai.OpenAI(base_url=f"{BASE_URL}/openai/v1", api_key=RO_TOKEN, max_retries=0)
    assert len(ro_client.models.list().data) >= 3
    assert_raises(
        openai.PermissionDeniedError,
        403,
        lambda: ro_client.chat.completions.create(
            model="gpt-4.1",
            messages=[{"role": "user", "content": "ro denied"}],
        ),
        "OpenAI read-only 403",
    )
    revoked_client = openai.OpenAI(
        base_url=f"{BASE_URL}/openai/v1", api_key=REVOKED_TOKEN, max_retries=0
    )
    assert_raises(
        openai.AuthenticationError,
        401,
        lambda: revoked_client.models.list(),
        "OpenAI revoked 401",
    )


async def exercise_async_clients() -> None:
    async with anthropic.AsyncAnthropic(
        base_url=BASE_URL, api_key=ADMIN_TOKEN, max_retries=0
    ) as aclient:
        msg = await aclient.messages.create(
            model="claude-sonnet-4-5",
            max_tokens=32,
            messages=[{"role": "user", "content": "Async Anthropic"}],
        )
        assert msg.content[0].text == "py-anthropic-ok"

    async with openai.AsyncOpenAI(
        base_url=f"{BASE_URL}/openai/v1", api_key=ADMIN_TOKEN, max_retries=0
    ) as oclient:
        chat = await oclient.chat.completions.create(
            model="gpt-4.1",
            messages=[{"role": "user", "content": "Async OpenAI"}],
        )
        assert chat.choices[0].message.content == "py-openai-chat-ok"


def main() -> None:
    exercise_anthropic_sync()
    exercise_openai_sync()
    asyncio.run(exercise_async_clients())
    print("PYTHON PASS: anthropic + openai official SDK stateless LLM Gateway checks succeeded.")


if __name__ == "__main__":
    main()

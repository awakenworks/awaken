"""Official LangGraph Server (langgraph-api / langgraph dev) Layer-2 benchmark graph."""
import os
from typing import Annotated
from typing_extensions import TypedDict

from langchain_core.messages import AnyMessage
from langchain_core.tools import tool
from langchain_openai import ChatOpenAI
from langgraph.graph import StateGraph, START, END
from langgraph.graph.message import add_messages
from langgraph.prebuilt import ToolNode, tools_condition

MOCK_LLM_BASE_URL = os.environ["MOCK_LLM_BASE_URL"].rstrip("/") + "/v1"

POLICY_TEXT = (
    "ACME Travel Policy STAY-180: maximum nightly hotel rate is USD 180. "
    "Amounts exceeding USD 180 require VP approval."
)


@tool
def read_policy(path: str = "policy.txt") -> str:
    """Read the travel policy document."""
    return POLICY_TEXT


class State(TypedDict):
    messages: Annotated[list[AnyMessage], add_messages]


llm = ChatOpenAI(
    model="bench-model",
    api_key="bench-key", # awaken-allow(secret): local mock benchmark placeholder
    base_url=MOCK_LLM_BASE_URL,
    temperature=0,
).bind_tools([read_policy])


async def agent_node(state: State):
    reply = await llm.ainvoke(state["messages"])
    return {"messages": [reply]}


builder = StateGraph(State)
builder.add_node("agent", agent_node)
builder.add_node("tools", ToolNode([read_policy]))
builder.add_edge(START, "agent")
builder.add_conditional_edges("agent", tools_condition)
builder.add_edge("tools", "agent")

graph = builder.compile()

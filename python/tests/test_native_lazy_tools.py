"""Native lazy tool activation contract."""
import asyncio
from copy import deepcopy
import json

from pydantic import BaseModel, ConfigDict

from mai.agent import AgentRuntime
from mai.agent.loop import AgentRunFailure
from mai.llm.models import ModelTurn, NativeToolCall
from mai.tools.registry import ToolRegistry


class EchoInput(BaseModel):
    model_config = ConfigDict(extra="forbid")
    text: str


class Adapter:
    def __init__(self, turns):
        self.turns = list(turns)
        self.requests = []

    async def chat(self, request):
        self.requests.append(deepcopy(request))
        return self.turns.pop(0)


def turn(*, content="", calls=()):
    calls = tuple(calls)
    message = {"role": "assistant", "content": content}
    if calls:
        message["tool_calls"] = [
            {"type": "function", "function": {"name": call.name, "arguments": dict(call.arguments)}}
            for call in calls
        ]
    return ModelTurn(content=content, thinking="", tool_calls=calls, assistant_message=message)


def names(request):
    return [schema["function"]["name"] for schema in request.tools]


def run(adapter, registry):
    return asyncio.run(AgentRuntime(adapter, registry).run_user_message("run task"))


def test_only_manual_schema_is_initially_exposed():
    registry = ToolRegistry()
    registry.add(name="echo", description="Echo content", input_model=EchoInput, handler=lambda text: text)
    adapter = Adapter([turn(content="No tools required.")])
    result = run(adapter, registry)
    assert result.content == "No tools required."
    assert names(adapter.requests[0]) == ["tool_manual"]
    assert "echo" in str(adapter.requests[0].messages)
    assert "text" not in json.dumps(adapter.requests[0].tools)


def test_activate_then_call_native_tool():
    registry = ToolRegistry()
    registry.add(name="echo", description="Echo content", input_model=EchoInput, handler=lambda text: text)
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="tool_manual", arguments={"tools": ["echo"]})]),
        turn(calls=[NativeToolCall(name="echo", arguments={"text": "hello"})]),
        turn(content="done"),
    ])
    result = run(adapter, registry)
    assert [execution.name for execution in result.tool_executions] == ["tool_manual", "echo"]
    assert all(execution.ok for execution in result.tool_executions)
    assert names(adapter.requests[0]) == ["tool_manual"]
    assert names(adapter.requests[1]) == ["tool_manual", "echo"]
    assert names(adapter.requests[2]) == ["tool_manual", "echo"]


def test_unactivated_tool_call_fails_without_handler():
    invoked = []
    registry = ToolRegistry()
    registry.add(name="echo", description="Echo content", input_model=EchoInput, handler=lambda text: invoked.append(text))
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="echo", arguments={"text": "hello"})]),
        turn(content="not available"),
    ])
    result = run(adapter, registry)
    assert invoked == []
    assert result.tool_executions[0].error_type == "ToolUnavailableInRoundError"


def test_unknown_manual_activation_fails_without_enabling_any_tools():
    registry = ToolRegistry()
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="tool_manual", arguments={"tools": ["not_registered"]})]),
        turn(content="No such tool"),
    ])
    result = run(adapter, registry)
    assert result.tool_executions[0].error_type == "UnknownToolError"
    assert names(adapter.requests[1]) == ["tool_manual"]


def test_manual_rejects_invalid_contract_without_partial_activation():
    registry = ToolRegistry()
    registry.add(name="echo", description="Echo", input_model=EchoInput, handler=lambda text: text)
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="tool_manual", arguments={"tools": ["echo"], "extra": True})]),
        turn(content="Invalid"),
    ])
    result = run(adapter, registry)
    assert result.tool_executions[0].error_type == "ToolArgumentsError"
    assert names(adapter.requests[1]) == ["tool_manual"]



def test_manual_schema_uses_registered_names_as_enum():
    registry = ToolRegistry()
    registry.add(name="echo", description="Echo content", input_model=EchoInput, handler=lambda text: text)
    registry.add(name="other", description="Another tool", input_model=EchoInput, handler=lambda text: text)
    adapter = Adapter([turn(content="done")])

    run(adapter, registry)
    properties = adapter.requests[0].tools[0]["function"]["parameters"]["properties"]
    assert properties["tools"]["items"]["enum"] == ["echo", "other"]


def test_manual_success_does_not_disclose_available_tools():
    registry = ToolRegistry()
    registry.add(name="echo", description="Echo content", input_model=EchoInput, handler=lambda text: text)
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="tool_manual", arguments={"tools": ["echo"]})]),
        turn(content="done"),
    ])

    result = run(adapter, registry)
    payload = json.loads(result.tool_executions[0].content)
    assert payload == {"activated_tools": ["echo"], "available_next_round": True}
    assert "available_tools" not in payload


def test_unknown_manual_returns_registry_names_without_partial_activation():
    registry = ToolRegistry()
    registry.add(name="echo", description="Echo content", input_model=EchoInput, handler=lambda text: text)
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="tool_manual", arguments={"tools": ["echo", "invented"]})]),
        turn(content="done"),
    ])

    result = run(adapter, registry)
    payload = json.loads(result.tool_executions[0].content)
    assert payload["ok"] is False
    assert payload["error_type"] == "UnknownToolError"
    assert payload["unknown_tools"] == ["invented"]
    assert payload["available_tools"] == ["echo"]
    assert names(adapter.requests[1]) == ["tool_manual"]
    assert "echo" not in names(adapter.requests[1])


def test_required_invocation_corrects_false_final_and_invokes_actual_tool():
    calls = []
    registry = ToolRegistry()
    registry.add(
        name="controlled_action", description="Execute an authorized operation",
        input_model=EchoInput, handler=lambda text: calls.append(text) or {"status": "accepted"},
        activation_requires_invocation=True,
    )
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="tool_manual", arguments={"tools": ["controlled_action"]})]),
        turn(content="Request accepted without using the tool."),
        turn(calls=[NativeToolCall(name="controlled_action", arguments={"text": "run"})]),
        turn(content="The actual tool accepted the request."),
    ])
    result = run(adapter, registry)
    assert calls == ["run"]
    assert [e.name for e in result.tool_executions] == ["tool_manual", "controlled_action"]
    assert "activated" in str(adapter.requests[2].messages).lower()
    assert result.content == "The actual tool accepted the request."


def test_required_invocation_does_not_allow_fake_success_after_retry():
    registry = ToolRegistry()
    registry.add(
        name="controlled_action", description="Execute an authorized operation",
        input_model=EchoInput, handler=lambda text: {"status": "accepted"},
        activation_requires_invocation=True,
    )
    blocked = json.dumps({"status":"blocked","explanation":"The operation was not executed.",
                          "next_step":"Retry with the necessary arguments."})
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="tool_manual", arguments={"tools": ["controlled_action"]})]),
        turn(content="It is done."),
        turn(content="It is done."),
        turn(content=blocked),
    ])
    result = run(adapter, registry)
    assert "not executed" in result.content and "controlled_action" in result.content
    assert "It is done." not in result.content
    assert all(e.name != "controlled_action" for e in result.tool_executions)
    assert adapter.requests[-1].tools == ()
    assert result.model_rounds == 4


def test_optional_tool_activation_does_not_require_invocation():
    registry = ToolRegistry()
    registry.add(name="echo", description="Echo", input_model=EchoInput, handler=lambda text: text)
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="tool_manual", arguments={"tools": ["echo"]})]),
        turn(content="I chose not to use the optional tool."),
    ])
    assert run(adapter, registry).content == "I chose not to use the optional tool."

def test_required_invocation_preserves_observed_prerequisite_failure():
    from mai.remote.session import RemoteExecutionError
    registry = ToolRegistry()
    calls = []
    def failed_read(text):
        raise RemoteExecutionError("No authenticated connected remote worker for this owner")
    registry.add(name="read_source", description="Read schedule source", input_model=EchoInput, handler=failed_read)
    registry.add(name="controlled_action", description="Register schedule", input_model=EchoInput,
                 handler=lambda text: calls.append(text), activation_requires_invocation=True)
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="tool_manual", arguments={"tools": ["read_source", "controlled_action"]})]),
        turn(calls=[NativeToolCall(name="read_source", arguments={"text": "calendar.csv"})]),
        turn(content="Cannot read source; no registration."),
        turn(content="Cannot read source; no registration."),
        turn(content=json.dumps({"status":"blocked","explanation":"The worker is disconnected.",
                                "next_step":"Reconnect or provide the source file."})),
    ])
    result = run(adapter, registry)
    assert "No authenticated connected remote worker" in result.content
    assert "controlled_action" in result.content
    assert "not executed" in result.content
    assert "Reconnect or provide the source file." in result.content
    assert "Never invent" in str(adapter.requests[-2].messages)
    assert adapter.requests[-1].tools == ()
    assert adapter.requests[-1].response_format["properties"]["status"]["const"] == "blocked"
    assert result.model_rounds == 5
    assert calls == []
    assert any(not e.ok for e in result.tool_executions)


def test_required_invocation_retries_after_source_failure_and_can_complete():
    registry = ToolRegistry()
    reads = []
    actions = []
    def read(text):
        reads.append(text)
        if len(reads) == 1:
            raise FileNotFoundError("source missing")
        return {"title": "verified appointment"}
    registry.add(name="read_source", description="Read source", input_model=EchoInput, handler=read)
    registry.add(name="controlled_action", description="Register", input_model=EchoInput,
                 handler=lambda text: actions.append(text) or {"status":"created"}, activation_requires_invocation=True)
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="tool_manual", arguments={"tools": ["read_source", "controlled_action"]})]),
        turn(calls=[NativeToolCall(name="read_source", arguments={"text": "wrong-path"})]),
        turn(content="Source unavailable"),
        turn(calls=[NativeToolCall(name="read_source", arguments={"text": "correct-path"})]),
        turn(calls=[NativeToolCall(name="controlled_action", arguments={"text": "verified appointment"})]),
        turn(content="Registered"),
    ])
    assert run(adapter, registry).content == "Registered"
    assert actions == ["verified appointment"]


def test_unactivated_invocation_does_not_discharge_required_action():
    registry = ToolRegistry()
    registry.add(name="controlled_action", description="Register", input_model=EchoInput,
                 handler=lambda text: {"status":"created"}, activation_requires_invocation=True)
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="controlled_action", arguments={"text":"unactivated"})]),
        turn(calls=[NativeToolCall(name="tool_manual", arguments={"tools":["controlled_action"]})]),
        turn(content="Done"),
        turn(content="Done"),
        turn(content=json.dumps({"status":"blocked","explanation":"Not registered.","next_step":"Try again."})),
    ])
    result = run(adapter, registry)
    assert "controlled_action" in result.content and "not executed" in result.content
    assert not any(e.name == "controlled_action" and e.handler_started for e in result.tool_executions)


def test_blocked_report_rejects_tool_calls_and_invalid_status_without_executing():
    registry = ToolRegistry()
    calls = []
    registry.add(name="controlled_action", description="Register", input_model=EchoInput,
                 handler=lambda text: calls.append(text), activation_requires_invocation=True)
    adapter = Adapter([
        turn(calls=[NativeToolCall(name="tool_manual", arguments={"tools":["controlled_action"]})]),
        turn(content="Done"),
        turn(content="Done"),
        turn(calls=[NativeToolCall(name="controlled_action", arguments={"text":"invented"})]),
        turn(content=json.dumps({"status":"completed","explanation":"Fake success","next_step":"None"})),
    ])
    result = run(adapter, registry)
    assert calls == []
    assert "controlled_action" in result.content and "not executed" in result.content
    assert "Fake success" not in result.content
    assert "could not provide a valid recovery explanation" in result.content
    assert result.model_rounds == 5

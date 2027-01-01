import asyncio
import json
from pathlib import Path

import httpx
import pytest

from mai.tools import google_workspace as g
from mai.tools.registry import ToolRegistry


@pytest.fixture
def connected(tmp_path, monkeypatch):
    path = g.credentials_path(tmp_path, "owner1")
    path.parent.mkdir(parents=True)
    path.write_text(json.dumps({"client_id":"id","client_secret":"secret","refresh_token":"refresh"}))
    calls = []
    def handle(request):
        calls.append(request)
        if str(request.url) == g.TOKEN_URL:
            assert b"refresh_token=refresh" in request.content
            return httpx.Response(200, json={"access_token":"access"})
        assert request.headers["Authorization"] == "Bearer access"
        if request.method == "DELETE":
            return httpx.Response(204)
        return httpx.Response(200, json={"id":"returned", "nextPageToken":"next"})
    real = httpx.Client
    monkeypatch.setattr(g.httpx, "Client", lambda **kwargs: real(transport=httpx.MockTransport(handle), **kwargs))
    registry = ToolRegistry()
    g.register_google_tools(registry, tmp_path, owner="owner1")
    return registry, calls


@pytest.mark.parametrize("tool,args,verb,path", [
    ("google_drive", {"action":"list"}, "GET", "/drive/v3/files"),
    ("google_drive", {"action":"update","file_id":"a","body":{"name":"B"}}, "PATCH", "/drive/v3/files/a"),
    ("google_sheets", {"action":"read_values","spreadsheet_id":"a","range":"Sheet 1!A1:B2"}, "GET", "/v4/spreadsheets/a/values/Sheet 1!A1:B2"),
    ("google_sheets", {"action":"append_values","spreadsheet_id":"a","range":"A1","body":{"values":[[1]]}}, "POST", "/v4/spreadsheets/a/values/A1:append"),
    ("google_docs", {"action":"batch_update","document_id":"a","body":{"requests":[]}}, "POST", "/v1/documents/a:batchUpdate"),
    ("google_calendar", {"action":"list_events","query":{"timeMin":"2027-01-01T00:00:00+09:00"}}, "GET", "/calendar/v3/calendars/primary/events"),
    ("google_calendar", {"action":"delete_event","event_id":"e"}, "DELETE", "/calendar/v3/calendars/primary/events/e"),
    ("google_gmail", {"action":"list_messages","query":{"q":"is:unread"}}, "GET", "/gmail/v1/users/me/messages"),
    ("google_gmail", {"action":"send_draft","draft_id":"d"}, "POST", "/gmail/v1/users/me/drafts/send"),
    ("google_tasks", {"action":"list_lists"}, "GET", "/tasks/v1/users/@me/lists"),
    ("google_tasks", {"action":"update_task","task_id":"t","body":{"status":"completed"}}, "PATCH", "/tasks/v1/lists/@default/tasks/t"),
])
def test_routes(connected, tool, args, verb, path):
    registry, calls = connected
    definition = registry.get(tool)
    result = asyncio.run(definition.invoke(args))
    assert calls[-1].method == verb
    assert calls[-1].url.path == path
    assert "access" not in str(result)
    if verb == "DELETE":
        assert result == {"success":True}


def test_all_six_are_lazy(connected):
    registry, _ = connected
    assert set(registry.names()) == {"google_drive","google_sheets","google_docs","google_calendar","google_tasks","google_gmail"}
    assert all(t.activation_requires_invocation for t in registry._definitions.values())


def test_owner_isolation(connected, tmp_path):
    registry = ToolRegistry()
    g.register_google_tools(registry, tmp_path, owner="owner2")
    with pytest.raises(RuntimeError, match="not connected"):
        asyncio.run(registry.get("google_drive").invoke({"action":"list"}))
    assert g.credentials_path(tmp_path,"../owner").parent == tmp_path / ".mai-local" / "google"


def test_invalid_input_no_api_call(connected):
    registry, calls = connected
    with pytest.raises(ValueError, match="file_id"):
        asyncio.run(registry.get("google_drive").invoke({"action":"get"}))
    with pytest.raises(ValueError, match="Credential"):
        asyncio.run(registry.get("google_drive").invoke({"action":"list","query":{"access_token":"x"}}))
    assert calls == []

def test_gmail_draft_mime(connected):
    import base64
    from email import message_from_bytes
    registry, calls = connected
    asyncio.run(registry.get("google_gmail").invoke({"action":"create_draft","body":{"to":"user@example.com","subject":"Test","text":"Hello"}}))
    data = json.loads(calls[-1].content)
    msg = message_from_bytes(base64.urlsafe_b64decode(data["message"]["raw"]))
    assert msg["To"] == "user@example.com"
    assert msg["Subject"] == "Test"
    assert calls[-1].url.path.endswith("/drafts")


def test_gmail_decodes_body():
    result = {"payload":{"mimeType":"text/plain","body":{"data":"SGVsbG8"}}}
    assert g.gmail_decode(result)["payload"]["body"] == {"text":"Hello"}

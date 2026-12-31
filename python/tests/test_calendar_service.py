from datetime import date
import asyncio
import sqlite3

import pytest

from mai.calendar import CalendarService
from mai.tools.calendar import register_calendar_tools
from mai.tools.registry import ToolRegistry, ToolArgumentsError


def at(day, time="10:00:00"):
    return f"{day}T{time}+09:00"


def test_window_rolls_promotes_reservations_and_expires_old_month(tmp_path):
    today = [date(2026, 12, 31)]
    service = CalendarService(tmp_path / "calendar.sqlite3", today=lambda: today[0])
    assert service.refresh("owner") == {"start_date": "2026-01-01", "end_date_exclusive": "2028-01-01"}
    old = service.create("owner", "old", at("2026-01-01"), at("2026-01-01", "11:00:00"))
    reserved = service.create("owner", "future", at("2028-01-05"), at("2028-01-05", "11:00:00"))
    assert reserved["future_reservation"]
    assert len(service.list_future("owner")["events"]) == 1
    today[0] = date(2027, 1, 1)
    assert service.refresh("owner") == {"start_date": "2026-02-01", "end_date_exclusive": "2028-02-01"}
    with pytest.raises(KeyError):
        service.get("owner", old["id"])
    assert service.get("owner", reserved["id"])["future_reservation"] is False
    assert not service.list_future("owner")["events"]
    assert len(service.list("owner", at("2028-01-01"), at("2028-02-01", "00:00:00"))["events"]) == 1
    service.refresh("owner")
    with sqlite3.connect(service.path) as db:
        assert db.execute("SELECT COUNT(*) FROM calendar_events").fetchone()[0] == 1


def test_recurrence_materializes_new_month_without_duplicates(tmp_path):
    today = [date(2026, 12, 31)]
    service = CalendarService(tmp_path / "calendar.sqlite3", today=lambda: today[0])
    rule = service.create_rule("owner", "monthly", at("2026-12-31"), at("2026-12-31", "11:00:00"), "monthly")
    assert service.list("owner", at("2027-02-01", "00:00:00"), at("2027-03-01", "00:00:00"))["events"] == []
    today[0] = date(2027, 1, 1)
    service.refresh("owner")
    service.refresh("owner")
    events = service.list("owner", at("2028-01-01", "00:00:00"), at("2028-02-01", "00:00:00"))["events"]
    assert len(events) == 1 and events[0]["rule_id"] == rule["id"]
    service.delete_rule("owner", rule["id"])
    assert service.list("owner", at("2028-01-01", "00:00:00"), at("2028-02-01", "00:00:00"))["events"] == []
    assert len(service.list("owner", at("2026-12-01", "00:00:00"), at("2027-01-01", "00:00:00"))["events"]) == 1


def test_registry_account_scope_crud_and_failure_contract(tmp_path):
    service = CalendarService(tmp_path / "calendar.sqlite3", today=lambda: date(2026, 12, 31))
    registry, other = ToolRegistry(), ToolRegistry()
    register_calendar_tools(registry, service, owner="one")
    register_calendar_tools(other, service, owner="two")
    invoke = lambda r, name, args: asyncio.run(r.get(name).invoke(args))
    event = invoke(registry, "calendar_create_event", {"title": "shift", "start": at("2027-01-03"), "end": at("2027-01-03", "19:00:00")})
    assert invoke(registry, "calendar_update_event", {"event_id": event["id"], "title": "changed"})["title"] == "changed"
    with pytest.raises(KeyError):
        invoke(other, "calendar_get_event", {"event_id": event["id"]})
    with pytest.raises(ToolArgumentsError):
        invoke(registry, "calendar_get_event", {"event_id": event["id"], "owner": "two"})
    with pytest.raises(ValueError):
        invoke(registry, "calendar_create_event", {"title": "bad", "start": "2027-01-03T10:00:00", "end": at("2027-01-03", "19:00:00")})
    assert invoke(registry, "calendar_delete_event", {"event_id": event["id"]})["deleted_id"] == event["id"]
    with pytest.raises(KeyError):
        invoke(registry, "calendar_get_event", {"event_id": event["id"]})


def test_future_update_and_pagination_persist(tmp_path):
    path = tmp_path / "calendar.sqlite3"
    service = CalendarService(path, today=lambda: date(2026, 12, 31))
    event = service.create("owner", "event", at("2027-02-01"), at("2027-02-01", "19:00:00"))
    moved = service.update("owner", event["id"], start=at("2028-03-01"), end=at("2028-03-01", "19:00:00"))
    assert moved["future_reservation"]
    other = CalendarService(path, today=lambda: date(2026, 12, 31))
    other.create("owner", "another", at("2029-01-01"), at("2029-01-01", "19:00:00"))
    assert other.list_future("owner", limit=1)["next_offset"] == 1
    assert other.get("owner", event["id"]) == moved

def test_free_time_merges_conflicting_events(tmp_path):
    service = CalendarService(tmp_path / "calendar.sqlite3", today=lambda: date(2026,12,31))
    date_string = "2027-01-05"
    service.create("owner", "one", at(date_string,"10:00:00"), at(date_string,"12:00:00"))
    service.create("owner", "two", at(date_string,"11:00:00"), at(date_string,"13:00:00"))
    result = service.free_time("owner", at(date_string,"09:00:00"), at(date_string,"14:00:00"), 60)
    assert result["free_intervals"] == [
        {"start": at(date_string,"09:00:00"), "end": at(date_string,"10:00:00"), "minutes": 60},
        {"start": at(date_string,"13:00:00"), "end": at(date_string,"14:00:00"), "minutes": 60},
    ]

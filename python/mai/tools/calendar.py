"""Native calendar tools. The authenticated account is bound by the host runtime."""
from __future__ import annotations

from functools import partial
from typing import Literal

from pydantic import BaseModel, ConfigDict, Field

from ..calendar import CalendarService
from .registry import EmptyToolInput, ToolRegistry


class Input(BaseModel):
    model_config = ConfigDict(extra="forbid")


class EventInput(Input):
    title: str = Field(min_length=1)
    start: str = Field(description="ISO 8601 with explicit UTC offset, e.g. 2027-01-01T10:00:00+09:00")
    end: str = Field(description="Exclusive end, ISO 8601 with explicit UTC offset.")
    notes: str = ""
    all_day: bool = Field(default=False, description="For all-day events set both times to midnight; end date is exclusive.")


class EventID(Input):
    event_id: str = Field(min_length=1)


class UpdateInput(EventID):
    title: str | None = None
    start: str | None = None
    end: str | None = None
    notes: str | None = None
    all_day: bool | None = None


class PageInput(Input):
    limit: int = Field(default=50, ge=1, le=100)
    offset: int = Field(default=0, ge=0)


class ListInput(PageInput):
    start: str = Field(description="Inclusive range start, ISO 8601 with explicit UTC offset.")
    end: str = Field(description="Exclusive range end, ISO 8601 with explicit UTC offset.")


class FreeTimeInput(Input):
    start: str = Field(description="Inclusive range start, ISO 8601 with explicit UTC offset.")
    end: str = Field(description="Exclusive range end, ISO 8601 with explicit UTC offset.")
    minimum_minutes: int = Field(default=1, ge=1)


class RecurrenceInput(EventInput):
    frequency: Literal["daily", "weekly", "monthly", "yearly"]
    interval: int = Field(default=1, ge=1)
    until_date: str | None = Field(default=None, description="Inclusive last occurrence date YYYY-MM-DD; null repeats indefinitely.")


class RuleID(Input):
    rule_id: str = Field(min_length=1)


def register_calendar_tools(registry: ToolRegistry, service: CalendarService, *, owner: str):
    """The model selects native tools; account identity cannot be supplied by the model."""
    items = (
        ("calendar_window", "Read the calendar's current rolling 24-month retention window.", EmptyToolInput, service.refresh),
        ("calendar_list_events", "Read actual personal schedules, appointments and work shifts in a date/time range. Returns overlapping events and a next_offset for pagination; use this before claiming that a date is free or an event does not exist.", ListInput, service.list),
        ("calendar_check_conflicts", "Read all existing events that overlap a proposed schedule time range. Use next_offset to inspect additional conflicts.", ListInput, service.list),
        ("calendar_find_free_time", "Calculate free intervals within a specified calendar time range, using actual stored events and a minimum duration in minutes.", FreeTimeInput, service.free_time),
        ("calendar_get_event", "Get the personal calendar event or future reservation by its returned event ID.", EventID, service.get),
        ("calendar_create_event", "Save a one-time appointment, work shift or schedule. Beyond the current calendar window it becomes a future reservation automatically. Only use for a requested registration.", EventInput, service.create),
        ("calendar_update_event", "Modify a one-time calendar event by its ID. Omitted/null fields remain unchanged; empty notes clear notes. Find the actual ID by listing or getting the event first.", UpdateInput, service.update),
        ("calendar_delete_event", "Delete the specified one-time calendar event by its actual ID, including future reservations. Only use for a requested deletion.", EventID, service.delete),
        ("calendar_list_future", "List personal one-time reservations beyond the rolling calendar window, not the ordinary calendar events.", PageInput, service.list_future),
        ("calendar_create_recurrence", "Register a recurring personal schedule separately from one-time events. Daily, weekly, monthly and yearly repeat from the initial date; missing dates are skipped. Occurrences are automatically materialized in the rolling window. Use only for a requested recurring registration.", RecurrenceInput, service.create_rule),
        ("calendar_list_recurrences", "List the persistent repeating schedule rules, including those outside the current event window.", PageInput, service.list_rules),
        ("calendar_delete_recurrence", "Stop the recurring schedule by its rule ID. Removes occurrences from today onward; earlier occurrences remain until expiry. Only use for a requested cancellation.", RuleID, service.delete_rule),
    )
    for name, description, schema, handler in items:
        registry.add(name=name, description=description, input_model=schema,
                     handler=partial(handler, owner), category="calendar",
                     activation_requires_invocation=True)

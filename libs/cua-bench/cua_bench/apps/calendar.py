"""Apple Calendar app definition for macOS."""

from __future__ import annotations

from typing import TYPE_CHECKING, List, Optional

from . import _applescript
from .registry import App, launch

if TYPE_CHECKING:
    from .registry import BoundApp


class Calendar(App):
    """Apple Calendar - macOS first-party calendar application.

    Provides getters for retrieving calendar data via AppleScript/osascript.
    Calendar is pre-installed on macOS, so no install method is needed.

    Launch options:
        - None (just opens the app)

    Custom getters (macOS only):
        - get_calendars(): Get list of calendar names
        - get_events_today(): Get events for today
        - get_events_in_calendar(calendar): Get events in a specific calendar
        - get_event_by_title(title): Get a specific event by title
    """

    name = "calendar"
    description = "Apple Calendar - macOS calendar application"

    @launch("macos")
    async def launch_macos(self: "BoundApp") -> None:
        """Launch Calendar on macOS."""
        await self.session.run_command('open -a "Calendar"', check=False)

    async def get_calendars(self: "BoundApp") -> List[str]:
        """Get list of calendar names.

        Returns:
            List of calendar names.
        """
        script = """
tell application "Calendar"
    set calNames to {}
    repeat with c in calendars
        set end of calNames to name of c
    end repeat
    return calNames
end tell
"""
        return await _applescript.fetch(self.session, script) or []

    async def get_events_today(self: "BoundApp") -> List[dict]:
        """Get all events for today.

        Returns:
            List of dicts with 'summary', 'start_date', 'end_date', 'calendar' keys.
        """
        script = """
tell application "Calendar"
    set todayStart to current date
    set hours of todayStart to 0
    set minutes of todayStart to 0
    set seconds of todayStart to 0
    set todayEnd to todayStart + (1 * days)

    set eventList to {}
    repeat with c in calendars
        set calName to name of c
        set todayEvents to (events of c whose start date >= todayStart and start date < todayEnd)
        repeat with e in todayEvents
            set eventSummary to summary of e
            set eventStart to start date of e as string
            set eventEnd to end date of e as string
            set end of eventList to {eventSummary, eventStart, eventEnd, calName}
        end repeat
    end repeat
    return eventList
end tell
"""
        return await _applescript.fetch_records(
            self.session, script, ("summary", "start_date", "end_date", "calendar")
        )

    async def get_events_in_calendar(self: "BoundApp", *, calendar_name: str) -> List[dict]:
        """Get all events in a specific calendar.

        Args:
            calendar_name: Name of the calendar.

        Returns:
            List of dicts with 'summary', 'start_date', 'end_date' keys.
        """
        script = f"""
tell application "Calendar"
    set eventList to {{}}
    set targetCal to calendar {_applescript.text(calendar_name)}
    repeat with e in events of targetCal
        set eventSummary to summary of e
        set eventStart to start date of e as string
        set eventEnd to end date of e as string
        set end of eventList to {{eventSummary, eventStart, eventEnd}}
    end repeat
    return eventList
end tell
"""
        return await _applescript.fetch_records(
            self.session, script, ("summary", "start_date", "end_date")
        )

    async def get_event_by_title(self: "BoundApp", *, title: str) -> Optional[dict]:
        """Get a specific event by its title/summary.

        Args:
            title: The title/summary of the event to find.

        Returns:
            Dict with 'summary', 'start_date', 'end_date', 'calendar' or None if not found.
        """
        script = f"""
tell application "Calendar"
    repeat with c in calendars
        set calName to name of c
        set matchingEvents to (events of c whose summary is {_applescript.text(title)})
        if (count of matchingEvents) > 0 then
            set e to item 1 of matchingEvents
            return {{summary of e, (start date of e as string), (end date of e as string), calName}}
        end if
    end repeat
    return missing value
end tell
"""
        event = await _applescript.fetch(self.session, script)
        if not event:
            return None
        return dict(zip(("summary", "start_date", "end_date", "calendar"), event, strict=True))

    async def get_events_in_range(
        self: "BoundApp",
        *,
        start_date: str,
        end_date: str,
    ) -> List[dict]:
        """Get events within a date range.

        Args:
            start_date: Start date string (e.g., "January 1, 2025").
            end_date: End date string (e.g., "January 31, 2025").

        Returns:
            List of dicts with 'summary', 'start_date', 'end_date', 'calendar' keys.
        """
        script = f"""
tell application "Calendar"
    set rangeStart to date {_applescript.text(start_date)}
    set rangeEnd to date {_applescript.text(end_date)}

    set eventList to {{}}
    repeat with c in calendars
        set calName to name of c
        set rangeEvents to (events of c whose start date >= rangeStart and start date <= rangeEnd)
        repeat with e in rangeEvents
            set eventSummary to summary of e
            set eventStart to start date of e as string
            set eventEnd to end date of e as string
            set end of eventList to {{eventSummary, eventStart, eventEnd, calName}}
        end repeat
    end repeat
    return eventList
end tell
"""
        return await _applescript.fetch_records(
            self.session, script, ("summary", "start_date", "end_date", "calendar")
        )

    async def create_event(
        self: "BoundApp",
        *,
        summary: str,
        start_date: str,
        end_date: str,
        calendar_name: str = "Calendar",
    ) -> bool:
        """Create a new calendar event.

        Args:
            summary: Title of the event.
            start_date: Start date/time string (e.g., "January 15, 2025 at 2:00 PM").
            end_date: End date/time string (e.g., "January 15, 2025 at 3:00 PM").
            calendar_name: Name of the calendar to add to.

        Returns:
            True if created successfully.
        """
        script = f"""
tell application "Calendar"
    tell calendar {_applescript.text(calendar_name)}
        make new event with properties {{summary:{_applescript.text(summary)}, start date:date {_applescript.text(start_date)}, end date:date {_applescript.text(end_date)}}}
    end tell
end tell
"""
        return await _applescript.succeeds(self.session, script)

    async def delete_event(
        self: "BoundApp", *, title: str, calendar_name: Optional[str] = None
    ) -> bool:
        """Delete an event by title.

        Args:
            title: Title of the event to delete.
            calendar_name: Optional calendar name (searches all if not specified).

        Returns:
            True if deleted successfully.
        """
        if calendar_name:
            script = f"""
tell application "Calendar"
    tell calendar {_applescript.text(calendar_name)}
        delete (first event whose summary is {_applescript.text(title)})
    end tell
    return true
end tell
"""
        else:
            script = f"""
tell application "Calendar"
    repeat with c in calendars
        try
            delete (first event of c whose summary is {_applescript.text(title)})
            return true
        end try
    end repeat
    return false
end tell
"""
        return await _applescript.fetch(self.session, script) is True

"""Apple Reminders app definition for macOS."""

from __future__ import annotations

from typing import TYPE_CHECKING, List, Optional

from . import _applescript
from .registry import App, launch

if TYPE_CHECKING:
    from .registry import BoundApp


class Reminders(App):
    """Apple Reminders - macOS first-party reminders application.

    Provides getters for retrieving reminders data via AppleScript/osascript.
    Reminders is pre-installed on macOS, so no install method is needed.

    Launch options:
        - None (just opens the app)

    Custom getters (macOS only):
        - get_all_reminders(): Get all reminders
        - get_lists(): Get list of reminder lists
        - get_reminders_in_list(list_name): Get reminders in a specific list
        - get_completed_reminders(): Get completed reminders
        - get_incomplete_reminders(): Get incomplete reminders
    """

    name = "reminders"
    description = "Apple Reminders - macOS reminders application"

    @launch("macos")
    async def launch_macos(self: "BoundApp") -> None:
        """Launch Reminders on macOS."""
        await self.session.run_command('open -a "Reminders"', check=False)

    async def get_all_reminders(self: "BoundApp") -> List[dict]:
        """Get all reminders with their details.

        Returns:
            List of dicts with 'name', 'completed', 'list', 'due_date' keys.
        """
        script = """
tell application "Reminders"
    set reminderList to {}
    repeat with l in lists
        set listName to name of l
        repeat with r in reminders of l
            set reminderName to name of r
            set isCompleted to completed of r
            try
                set dueDate to due date of r as string
            on error
                set dueDate to ""
            end try
            set end of reminderList to {reminderName, isCompleted, listName, dueDate}
        end repeat
    end repeat
    return reminderList
end tell
"""
        return await _applescript.fetch_records(
            self.session, script, ("name", "completed", "list", "due_date")
        )

    async def get_lists(self: "BoundApp") -> List[str]:
        """Get list of reminder list names.

        Returns:
            List of list names.
        """
        script = """
tell application "Reminders"
    set listNames to {}
    repeat with l in lists
        set end of listNames to name of l
    end repeat
    return listNames
end tell
"""
        return await _applescript.fetch(self.session, script) or []

    async def get_reminders_in_list(self: "BoundApp", *, list_name: str) -> List[dict]:
        """Get all reminders in a specific list.

        Args:
            list_name: Name of the reminder list.

        Returns:
            List of dicts with 'name', 'completed', 'due_date' keys.
        """
        script = f"""
tell application "Reminders"
    set reminderList to {{}}
    set targetList to list {_applescript.text(list_name)}
    repeat with r in reminders of targetList
        set reminderName to name of r
        set isCompleted to completed of r
        try
            set dueDate to due date of r as string
        on error
            set dueDate to ""
        end try
        set end of reminderList to {{reminderName, isCompleted, dueDate}}
    end repeat
    return reminderList
end tell
"""
        return await _applescript.fetch_records(
            self.session, script, ("name", "completed", "due_date")
        )

    async def get_completed_reminders(self: "BoundApp") -> List[dict]:
        """Get all completed reminders.

        Returns:
            List of dicts with 'name', 'list' keys.
        """
        script = """
tell application "Reminders"
    set reminderList to {}
    repeat with l in lists
        set listName to name of l
        repeat with r in (reminders of l whose completed is true)
            set end of reminderList to {name of r, listName}
        end repeat
    end repeat
    return reminderList
end tell
"""
        return await _applescript.fetch_records(self.session, script, ("name", "list"))

    async def get_incomplete_reminders(self: "BoundApp") -> List[dict]:
        """Get all incomplete reminders.

        Returns:
            List of dicts with 'name', 'list', 'due_date' keys.
        """
        script = """
tell application "Reminders"
    set reminderList to {}
    repeat with l in lists
        set listName to name of l
        repeat with r in (reminders of l whose completed is false)
            set reminderName to name of r
            try
                set dueDate to due date of r as string
            on error
                set dueDate to ""
            end try
            set end of reminderList to {reminderName, listName, dueDate}
        end repeat
    end repeat
    return reminderList
end tell
"""
        return await _applescript.fetch_records(self.session, script, ("name", "list", "due_date"))

    async def create_reminder(
        self: "BoundApp",
        *,
        name: str,
        list_name: str = "Reminders",
        due_date: Optional[str] = None,
    ) -> bool:
        """Create a new reminder.

        Args:
            name: Name of the reminder.
            list_name: Name of the list to add to (default "Reminders").
            due_date: Optional due date string (e.g., "January 1, 2025 at 9:00 AM").

        Returns:
            True if created successfully.
        """

        if due_date:
            script = f"""
tell application "Reminders"
    tell list {_applescript.text(list_name)}
        make new reminder with properties {{name:{_applescript.text(name)}, due date:date {_applescript.text(due_date)}}}
    end tell
end tell
"""
        else:
            script = f"""
tell application "Reminders"
    tell list {_applescript.text(list_name)}
        make new reminder with properties {{name:{_applescript.text(name)}}}
    end tell
end tell
"""
        return await _applescript.succeeds(self.session, script)

    async def complete_reminder(
        self: "BoundApp", *, name: str, list_name: str = "Reminders"
    ) -> bool:
        """Mark a reminder as completed.

        Args:
            name: Name of the reminder.
            list_name: Name of the list containing the reminder.

        Returns:
            True if completed successfully.
        """
        script = f"""
tell application "Reminders"
    tell list {_applescript.text(list_name)}
        set completed of (first reminder whose name is {_applescript.text(name)}) to true
    end tell
end tell
"""
        return await _applescript.succeeds(self.session, script)

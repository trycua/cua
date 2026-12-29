"""Apple Notes app definition for macOS."""

from __future__ import annotations

from typing import TYPE_CHECKING, List, Optional

from . import _applescript
from .registry import App, launch

if TYPE_CHECKING:
    from .registry import BoundApp


class Notes(App):
    """Apple Notes - macOS first-party notes application.

    Provides getters for retrieving notes data via AppleScript/osascript.
    Notes is pre-installed on macOS, so no install method is needed.

    Launch options:
        - None (just opens the app)

    Custom getters (macOS only):
        - get_all_notes(): Get all notes with titles and bodies
        - get_note_by_title(title): Get a specific note by title
        - get_folders(): Get list of note folders
        - get_notes_in_folder(folder): Get notes in a specific folder
    """

    name = "notes"
    description = "Apple Notes - macOS notes application"

    @launch("macos")
    async def launch_macos(self: "BoundApp") -> None:
        """Launch Notes on macOS."""
        await self.session.run_command('open -a "Notes"', check=False)

    async def get_all_notes(self: "BoundApp") -> List[dict]:
        """Get all notes with their titles and bodies.

        Returns:
            List of dicts with 'title', 'body', and 'folder' keys.
        """
        script = """
tell application "Notes"
    set noteList to {}
    repeat with f in folders
        set folderName to name of f
        repeat with n in notes of f
            set noteTitle to name of n
            set noteBody to plaintext of n
            set end of noteList to {noteTitle, noteBody, folderName}
        end repeat
    end repeat
    return noteList
end tell
"""
        return await _applescript.fetch_records(self.session, script, ("title", "body", "folder"))

    async def get_note_by_title(self: "BoundApp", *, title: str) -> Optional[dict]:
        """Get a specific note by its title.

        Args:
            title: The title of the note to find.

        Returns:
            Dict with 'title', 'body', 'folder' or None if not found.
        """
        script = f"""
tell application "Notes"
    repeat with f in folders
        set folderName to name of f
        repeat with n in notes of f
            if name of n is {_applescript.text(title)} then
                return {{name of n, plaintext of n, folderName}}
            end if
        end repeat
    end repeat
    return missing value
end tell
"""
        note = await _applescript.fetch(self.session, script)
        return dict(zip(("title", "body", "folder"), note, strict=True)) if note else None

    async def get_folders(self: "BoundApp") -> List[str]:
        """Get list of note folder names.

        Returns:
            List of folder names.
        """
        script = """
tell application "Notes"
    set folderNames to {}
    repeat with f in folders
        set end of folderNames to name of f
    end repeat
    return folderNames
end tell
"""
        return await _applescript.fetch(self.session, script) or []

    async def get_notes_in_folder(self: "BoundApp", *, folder: str) -> List[dict]:
        """Get all notes in a specific folder.

        Args:
            folder: Name of the folder.

        Returns:
            List of dicts with 'title' and 'body' keys.
        """
        script = f"""
tell application "Notes"
    set noteList to {{}}
    set targetFolder to folder {_applescript.text(folder)}
    repeat with n in notes of targetFolder
        set end of noteList to {{name of n, plaintext of n}}
    end repeat
    return noteList
end tell
"""
        return await _applescript.fetch_records(self.session, script, ("title", "body"))

    async def create_note(
        self: "BoundApp",
        *,
        title: str,
        body: str,
        folder: str = "Notes",
    ) -> bool:
        """Create a new note.

        Args:
            title: Title of the note.
            body: Body content of the note.
            folder: Folder to create the note in (default "Notes").

        Returns:
            True if created successfully.
        """
        script = f"""
tell application "Notes"
    tell folder {_applescript.text(folder)}
        make new note with properties {{name:{_applescript.text(title)}, body:{_applescript.text(body)}}}
    end tell
end tell
"""
        return await _applescript.succeeds(self.session, script)

"""Async Chrome browser getters."""

import json
import sqlite3
from contextlib import closing
from typing import Any, Dict, List, Optional

from .base import run_powershell


async def _get_chrome_profile_path(session) -> str:
    """Get the Chrome profile path on the VM."""
    result = await run_powershell(
        session, "$env:USERPROFILE + '\\AppData\\Local\\Google\\Chrome\\User Data\\Default'"
    )
    if result["exit_code"] == 0:
        return result["stdout"].strip()
    return r"C:\Users\Docker\AppData\Local\Google\Chrome\User Data\Default"


async def _query(session, vm_path: str, sql: str, parameters: tuple) -> Optional[List[tuple]]:
    """Rows of a query on a private copy of a SQLite file; None if it is missing."""
    content = await session.read_bytes(vm_path)
    if content is None:
        return None
    local_path = session.new_file(vm_path)
    local_path.write_bytes(content)
    with closing(sqlite3.connect(local_path)) as connection:
        return connection.execute(sql, parameters).fetchall()


async def get_enable_do_not_track(session, config: Dict[str, Any]) -> str:
    """Check if Chrome's Do Not Track is enabled.

    Returns:
        'true' if enabled, 'false' otherwise
    """
    profile_path = await _get_chrome_profile_path(session)
    prefs_path = f"{profile_path}\\Preferences"

    content = await session.read_text(prefs_path)
    if not content:
        return "false"
    return "true" if json.loads(content).get("enable_do_not_track", False) else "false"


async def get_bookmarks(session, config: Dict[str, Any]) -> Optional[Dict]:
    """Get Chrome bookmarks.

    Returns:
        Bookmarks dict or None
    """
    profile_path = await _get_chrome_profile_path(session)
    bookmarks_path = f"{profile_path}\\Bookmarks"

    content = await session.read_text(bookmarks_path)
    return json.loads(content) if content else None


async def get_history(session, config: Dict[str, Any]) -> Optional[List[Dict]]:
    """Get Chrome browsing history.

    Config:
        limit (int): Maximum number of entries (default: 100)

    Returns:
        List of history entries or None
    """
    profile_path = await _get_chrome_profile_path(session)
    history_path = f"{profile_path}\\History"

    rows = await _query(
        session,
        history_path,
        """
        SELECT url, title, visit_count, last_visit_time
        FROM urls
        ORDER BY last_visit_time DESC
        LIMIT ?
        """,
        (config.get("limit", 100),),
    )
    if rows is None:
        return None
    keys = ("url", "title", "visit_count", "last_visit_time")
    return [dict(zip(keys, row)) for row in rows]


async def get_cookie_data(session, config: Dict[str, Any]) -> Optional[List[Dict]]:
    """Get Chrome cookies.

    Config:
        domain (str): Optional domain filter

    Returns:
        List of cookie entries or None
    """
    profile_path = await _get_chrome_profile_path(session)
    cookies_path = f"{profile_path}\\Network\\Cookies"

    rows = await _query(
        session,
        cookies_path,
        """
        SELECT host_key, name, path, expires_utc, is_secure
        FROM cookies
        WHERE host_key LIKE ?
        """,
        (f"%{config.get('domain', '')}%",),
    )
    if rows is None:
        return None
    keys = ("host_key", "name", "path", "expires_utc", "is_secure")
    return [dict(zip(keys, row)) for row in rows]


async def get_open_tabs_info(session, config: Dict[str, Any]) -> Optional[List[Dict]]:
    """Get information about open Chrome tabs.

    Note: This requires Chrome to be running with --remote-debugging-port.
    """
    raise NotImplementedError("open_tabs_info needs Chrome's remote debugging port")


async def get_default_search_engine(session, config: Dict[str, Any]) -> Optional[str]:
    """Get Chrome's default search engine.

    Returns:
        Search engine name or None
    """
    profile_path = await _get_chrome_profile_path(session)
    prefs_path = f"{profile_path}\\Preferences"

    content = await session.read_text(prefs_path)
    if not content:
        return None
    return json.loads(content).get("default_search_provider_data", {}).get("short_name")

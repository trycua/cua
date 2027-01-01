"""Async misc getters - rules, accessibility tree."""

import copy
import json
from datetime import datetime, timedelta
from typing import Any, Dict

_DAYS = ("Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun")
_MONTHS = (
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
)


async def get_rule(session, config: Dict[str, Any]) -> Dict[str, Any]:
    """Return inline rules from config.

    This is a pass-through getter for inline expected values.

    Config:
        rules (dict): The rules to return

    Returns:
        The rules dict
    """
    return config.get("rules", {})


async def get_accessibility_tree(session, config: Dict[str, Any]) -> str:
    """Get the accessibility tree from the VM.

    Returns:
        Accessibility tree as JSON string
    """
    tree = await session.get_accessibility_tree()
    if not tree:
        raise RuntimeError("the session has no accessibility tree")
    return json.dumps(tree) if isinstance(tree, dict) else str(tree)


def _in_months(now: datetime, months: int, day: int) -> datetime:
    years, month = divmod(now.month - 1 + months, 12)
    return datetime(now.year + years, month + 1, day)


def _absolute_day(when: str, now: datetime, start: str = "") -> datetime:
    """The day WAA means by ``when``; ``start`` is the other end of a range."""
    weekday = now.weekday()  # Monday is 0
    if when == "tomorrow":
        return now + timedelta(days=1)
    if when == "this month":
        return now
    if when in ("5th next month", "10th next month", "11th next month"):
        return _in_months(now, 1, int(when.split("th")[0]))
    if when == "this Saturday":
        return now + timedelta(days=5 - weekday)
    if when == "this Sunday":
        return now + timedelta(days=6 - weekday)
    if when == "next Monday":
        return now + timedelta(days=7 - weekday)
    if when == "next Friday":
        days = (4 - weekday) % 7 or 7
        # "next Monday" to "next Friday" is one week, not this Friday.
        return now + timedelta(days=days + 7 if weekday < 4 and start == "next Monday" else days)
    if when == "first monday four months later":
        first = _in_months(now, 4, 1)
        return first + timedelta(days=-first.weekday() % 7)
    raise ValueError(f"unknown relative time {when!r}")


def _format_day(template: str, day: datetime) -> str:
    for field, value in {
        "{DoW}": _DAYS[day.weekday()],
        "{Month}": _MONTHS[day.month - 1][:3],
        "{DayD}": str(day.day),
        "{Year}": str(day.year),
        "{Month0D}": f"{day.month:02}",
        "{month}": _MONTHS[day.month - 1].lower(),
        "{MonthFull}": _MONTHS[day.month - 1],
        "{Day0D}": f"{day.day:02}",
    }.items():
        template = template.replace(field, value)
    return template


async def get_rule_relativeTime(session, config: Dict[str, Any]) -> Dict[str, Any]:
    """Return the rules with their time templates filled in for today.

    Config:
        rules (dict): ``relativeTime`` ({"from": ..., "to": ... (optional)}) and
            ``expected``, whose "time" (or "from" and "to") are templates
    """
    rules = copy.deepcopy(config["rules"])
    relative, expected = rules["relativeTime"], rules["expected"]
    now = datetime.now()
    start = relative["from"]
    if "to" not in relative:
        expected["time"] = _format_day(expected["time"], _absolute_day(start, now))
    else:
        expected["from"] = _format_day(expected["from"], _absolute_day(start, now))
        expected["to"] = _format_day(expected["to"], _absolute_day(relative["to"], now, start))
    return rules


async def get_time_diff_range(session, config: Dict[str, Any]) -> str:
    """Return the allowed time difference (``diff_range_in_minutes``)."""
    return config["diff_range_in_minutes"]

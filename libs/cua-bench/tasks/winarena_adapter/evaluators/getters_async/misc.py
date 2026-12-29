"""Async misc getters - rules, accessibility tree."""

import json
from typing import Any, Dict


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


async def get_rule_relativeTime(session, config: Dict[str, Any]) -> Dict[str, Any]:
    """Return rules with relative time calculation.

    Note: This is a simplified implementation.
    """
    return config.get("rules", {})


async def get_time_diff_range(session, config: Dict[str, Any]) -> Dict[str, Any]:
    """Return time difference range rules.

    Note: This is a simplified implementation.
    """
    return config.get("rules", {})

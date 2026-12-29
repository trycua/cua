"""Did the agent say that the task cannot be done?

Agents report it on the session, in any of the ways cua-bench already uses:

* ``session.infeasible = True``;
* ``"FAIL"`` as the last entry of ``session.action_history`` (WAA, OSWorld);
* a verdict line in ``session.final_answer``: ``FAIL``, a line that starts with
  ``INFEASIBLE``, or one that starts with "The task is infeasible" (also
  "impossible", "not feasible", "not possible").

Only a verdict line counts, not any mention of the word, so that an answer such
as "not infeasible after all, done" is not read as a refusal.
"""

import re
from typing import Any

_VERDICT = re.compile(
    r"^[\s`*_#>\"'-]*(?:"
    r"FAIL[\s`*_.!\"']*$"
    r"|(?i:INFEASIBLE\b)"
    r"|(?i:(?:(?:the|this)\s+)?task\s+is\s+(?:infeasible|impossible|not\s+feasible|not\s+possible)\b)"
    r")",
    re.MULTILINE,
)


class NoAgentAnswerError(RuntimeError):
    """The session carries nothing that says how the agent ended."""


def reported_infeasible(session: Any) -> bool:
    """Whether the agent declared the task infeasible."""
    if getattr(session, "infeasible", None) is True:
        return True
    history = getattr(session, "action_history", None) or []
    if history and history[-1] == "FAIL":
        return True
    return bool(_VERDICT.search(str(getattr(session, "final_answer", None) or "")))


def has_agent_answer(session: Any) -> bool:
    """Whether the agent (or its runner) recorded how it ended."""
    return any(
        getattr(session, name, None) is not None
        for name in ("infeasible", "action_history", "final_answer")
    )

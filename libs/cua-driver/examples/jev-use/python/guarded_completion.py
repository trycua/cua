"""Narrow caller-side guarded completion for the built-in browser fixture.

This is intentionally recipe-local. A provider still chooses the first mutation.
After that mutation, the caller may skip exactly one provider decision only when
all of the completion facts are re-proven from a fresh read of the fixture controls.

The plan binds the Cua session plus the logical completion target. It never
carries a CDP object ID forward as action authority: the second action must use the
new handle from the post-mutation read.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Mapping

from sources import Candidate, fixture_action
from tasks import FIXTURE_TASK_ID, SUBMIT_NAME, Task, TaskSources

TYPE_CANDIDATE_ID = "type-verification-value"
SUBMIT_CANDIDATE_ID = "submit-form"


@dataclass(frozen=True)
class GuardedCompletionPlan:
    session: str
    first_candidate_id: str
    completion_candidate_id: str
    target_role: str
    target_name: str
    target_id: str
    tab_id: str
    prior_object_id: str


@dataclass(frozen=True)
class GuardedCompletionResult:
    candidate: Candidate | None
    telemetry: dict[str, Any]


def _matching_controls(
    snapshot: Mapping[str, Any],
    *,
    role: str,
    name: str,
) -> list[Mapping[str, Any]]:
    refs = snapshot.get("controls") or []
    if not isinstance(refs, list):
        return []
    return [
        ref
        for ref in refs
        if isinstance(ref, Mapping)
        and ref.get("role") == role
        and ref.get("name") == name
        and isinstance(ref.get("objectId"), str)
        and bool(ref.get("objectId"))
    ]


def plan_guarded_completion(
    task: Task,
    sources: TaskSources,
    selected: Candidate,
    *,
    session: str,
) -> GuardedCompletionPlan | None:
    """Bind one known completion after the provider selects the first mutation."""
    if (
        not session
        or task.id != FIXTURE_TASK_ID
        or selected.id != TYPE_CANDIDATE_ID
        or selected.tool != "browser_cdp"
        or selected.source != "page"
        or sources.page is None
    ):
        return None
    matches = _matching_controls(sources.page.snapshot, role="button", name=SUBMIT_NAME)
    if len(matches) != 1:
        return None
    return GuardedCompletionPlan(
        session=session,
        first_candidate_id=selected.id,
        completion_candidate_id=SUBMIT_CANDIDATE_ID,
        target_role="button",
        target_name=SUBMIT_NAME,
        **sources.page.require_target(),
        prior_object_id=str(matches[0]["objectId"]),
    )


def resolve_guarded_completion(
    plan: GuardedCompletionPlan,
    task: Task,
    sources: TaskSources,
    candidates: list[Candidate],
    *,
    session: str,
) -> GuardedCompletionResult:
    """Return fresh authority and redacted proof, or a stable decline reason."""

    def declined(reason: str) -> GuardedCompletionResult:
        return GuardedCompletionResult(None, {"status": "declined", "reason": reason})

    if not session or session != plan.session:
        return declined("session_mismatch")
    if task.id != FIXTURE_TASK_ID:
        return declined("task_mismatch")
    if sources.page is None:
        return declined("page_missing")

    if sources.page.require_target() != {"target_id": plan.target_id, "tab_id": plan.tab_id}:
        return declined("tab_mismatch")
    state = task.state_summary(sources)
    if state.get("verification_field") != "contains_required_token":
        return declined("field_not_proven")

    matches = _matching_controls(
        sources.page.snapshot,
        role=plan.target_role,
        name=plan.target_name,
    )
    if len(matches) != 1:
        return declined("submit_not_unique")
    fresh_object_id = str(matches[0]["objectId"])
    if fresh_object_id == plan.prior_object_id:
        return declined("handle_reused")

    executable = [
        candidate
        for candidate in candidates
        if candidate.id == plan.completion_candidate_id
        and candidate.tool == "browser_cdp"
        and candidate.source == "page"
    ]
    if len(executable) != 1:
        return declined("candidate_not_unique")
    candidate = executable[0]
    expected = fixture_action(plan.target_id, plan.tab_id, fresh_object_id)
    if candidate.wire_arguments() != expected:
        return declined("candidate_mismatch")
    return GuardedCompletionResult(
        candidate,
        {
            "status": "accepted",
            "fresh_handle": True,
            "verification_field": "contains_required_token",
            "submit_matches": len(matches),
            "session": session,
        },
    )

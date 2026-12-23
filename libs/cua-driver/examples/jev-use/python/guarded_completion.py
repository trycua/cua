"""Narrow caller-side guarded completion for the built-in browser fixture.

This is intentionally recipe-local. A provider still chooses the first mutation.
After that mutation, the caller may skip exactly one provider decision only when
all of the completion facts are re-proven from a fresh read of the fixture controls.

The plan binds the Cua session plus the logical completion target. It never
carries a CDP object ID forward as action authority: the second action must use the
new handle from the post-mutation read.

When ``settle_ms > 0``, the caller takes a second fresh snapshot after the settle
interval and accepts only if the verification field, target/tab binding, unique
submit control, and fresh post-settle handle all agree.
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
    settle_ms: int = 0,
    settled_sources: TaskSources | None = None,
    settled_candidates: list[Candidate] | None = None,
) -> GuardedCompletionResult:
    """Return fresh authority and redacted proof, or a stable decline reason."""

    def declined(reason: str) -> GuardedCompletionResult:
        return GuardedCompletionResult(None, {"status": "declined", "reason": reason})

    if isinstance(settle_ms, bool) or not isinstance(settle_ms, int) or settle_ms < 0:
        return declined("invalid_settle_ms")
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

    if settle_ms == 0:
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

    if settled_sources is None or settled_candidates is None:
        return declined("settle_unobserved")
    if settled_sources.page is None:
        return declined("state_unstable")
    if settled_sources.page.require_target() != {
        "target_id": plan.target_id,
        "tab_id": plan.tab_id,
    }:
        return declined("tab_mismatch")

    settled_state = task.state_summary(settled_sources)
    if settled_state.get("verification_field") != "contains_required_token":
        return declined("state_unstable")

    settled_matches = _matching_controls(
        settled_sources.page.snapshot,
        role=plan.target_role,
        name=plan.target_name,
    )
    if len(settled_matches) != 1:
        return declined("state_unstable")
    settled_object_id = str(settled_matches[0]["objectId"])
    if settled_object_id == plan.prior_object_id:
        return declined("handle_reused")
    if settled_object_id == fresh_object_id:
        return declined("settle_handle_reused")

    settled_executable = [
        item
        for item in settled_candidates
        if item.id == plan.completion_candidate_id
        and item.tool == "browser_cdp"
        and item.source == "page"
    ]
    if len(settled_executable) != 1:
        return declined("candidate_not_unique")
    settled_candidate = settled_executable[0]
    settled_expected = fixture_action(plan.target_id, plan.tab_id, settled_object_id)
    if settled_candidate.wire_arguments() != settled_expected:
        return declined("candidate_mismatch")

    return GuardedCompletionResult(
        settled_candidate,
        {
            "status": "accepted",
            "fresh_handle": True,
            "settle_ms": settle_ms,
            "verification_field": "contains_required_token",
            "submit_matches": len(settled_matches),
            "session": session,
        },
    )

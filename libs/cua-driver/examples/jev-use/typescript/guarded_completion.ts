/**
 * Narrow caller-side guarded completion for the built-in browser fixture.
 *
 * The provider still chooses the first mutation. The caller may skip exactly
 * one later provider decision only when a fresh read of the fixture controls re-proves
 * the completion target. The plan binds the Cua session and logical target; it
 * never carries an old CDP object ID forward as action authority.
 */
import { isDeepStrictEqual } from 'node:util';
import type { Candidate } from './sources.js';
import { FIXTURE_TASK_ID, SUBMIT_NAME, type Task, type TaskSources } from './tasks.js';

export const TYPE_CANDIDATE_ID = 'type-verification-value';
export const SUBMIT_CANDIDATE_ID = 'submit-form';

export type GuardedCompletionPlan = Readonly<{
  session: string;
  firstCandidateId: string;
  completionCandidateId: string;
  targetRole: string;
  targetName: string;
  targetId: string;
  tabId: string;
  priorObjectId: string;
}>;

type DeclineReason =
  | 'invalid_settle_ms'
  | 'session_mismatch'
  | 'tab_mismatch'
  | 'task_mismatch'
  | 'page_missing'
  | 'field_not_proven'
  | 'submit_not_unique'
  | 'handle_reused'
  | 'candidate_not_unique'
  | 'candidate_mismatch'
  | 'settle_unobserved'
  | 'state_unstable'
  | 'settle_handle_reused';

export type GuardedCompletionSettleOptions = Readonly<{
  settleMs?: number;
  settledSources?: TaskSources;
  settledCandidates?: readonly Candidate[];
}>;

export type GuardedCompletionTelemetry = Readonly<
  | {
      status: 'accepted';
      fresh_handle: true;
      settle_ms?: number;
      verification_field: 'contains_required_token';
      submit_matches: 1;
      session: string;
    }
  | { status: 'declined'; reason: DeclineReason }
>;

export type GuardedCompletionResult = Readonly<{
  candidate: Candidate | undefined;
  telemetry: GuardedCompletionTelemetry;
}>;

function matchingControls(
  snapshot: Readonly<Record<string, unknown>>,
  role: string,
  name: string
): Readonly<Record<string, unknown>>[] {
  const refs = Array.isArray(snapshot.controls) ? snapshot.controls : [];
  return refs.filter(
    (item): item is Readonly<Record<string, unknown>> =>
      Boolean(item) &&
      typeof item === 'object' &&
      !Array.isArray(item) &&
      (item as Record<string, unknown>).role === role &&
      (item as Record<string, unknown>).name === name &&
      typeof (item as Record<string, unknown>).objectId === 'string' &&
      Boolean((item as Record<string, unknown>).objectId)
  );
}

export function planGuardedCompletion(
  task: Task,
  sources: TaskSources,
  selected: Candidate,
  session: string
): GuardedCompletionPlan | undefined {
  if (
    !session ||
    task.id !== FIXTURE_TASK_ID ||
    selected.id !== TYPE_CANDIDATE_ID ||
    selected.tool !== 'browser_cdp' ||
    selected.source !== 'page' ||
    !sources.page
  ) {
    return undefined;
  }
  const matches = matchingControls(sources.page.snapshot, 'button', SUBMIT_NAME);
  if (matches.length !== 1) return undefined;
  return Object.freeze({
    session,
    firstCandidateId: selected.id,
    completionCandidateId: SUBMIT_CANDIDATE_ID,
    targetRole: 'button',
    targetName: SUBMIT_NAME,
    targetId: sources.page.snapshot.target_id,
    tabId: sources.page.snapshot.tab_id,
    priorObjectId: String(matches[0].objectId),
  });
}

export function resolveGuardedCompletion(
  plan: GuardedCompletionPlan,
  task: Task,
  sources: TaskSources,
  candidates: readonly Candidate[],
  session: string,
  options?: GuardedCompletionSettleOptions
): GuardedCompletionResult {
  const decline = (reason: DeclineReason): GuardedCompletionResult => ({
    candidate: undefined,
    telemetry: { status: 'declined', reason },
  });
  const settleMs = options?.settleMs ?? 0;
  if (!Number.isInteger(settleMs) || settleMs < 0) return decline('invalid_settle_ms');
  if (!session || session !== plan.session) {
    return decline('session_mismatch');
  }
  if (task.id !== FIXTURE_TASK_ID) return decline('task_mismatch');
  if (!sources.page) return decline('page_missing');
  if (
    sources.page.snapshot.target_id !== plan.targetId ||
    sources.page.snapshot.tab_id !== plan.tabId
  ) {
    return decline('tab_mismatch');
  }
  const state = task.stateSummary(sources);
  if (state.verification_field !== 'contains_required_token') return decline('field_not_proven');

  const matches = matchingControls(sources.page.snapshot, plan.targetRole, plan.targetName);
  if (matches.length !== 1) return decline('submit_not_unique');
  const freshObjectId = String(matches[0].objectId);
  if (freshObjectId === plan.priorObjectId) return decline('handle_reused');

  const executable = candidates.filter(
    (candidate) =>
      candidate.id === plan.completionCandidateId &&
      candidate.tool === 'browser_cdp' &&
      candidate.source === 'page'
  );
  if (executable.length !== 1) return decline('candidate_not_unique');
  const candidate = executable[0];
  const button = sources.page.find(plan.targetRole, plan.targetName);
  if (
    !button ||
    !isDeepStrictEqual(
      candidate.arguments,
      sources.page.click(button, candidate.id, candidate.description).arguments
    )
  )
    return decline('candidate_mismatch');

  if (settleMs === 0) {
    return {
      candidate,
      telemetry: {
        status: 'accepted',
        fresh_handle: true,
        verification_field: 'contains_required_token',
        submit_matches: 1,
        session,
      },
    };
  }

  const settledSources = options?.settledSources;
  const settledCandidates = options?.settledCandidates;
  if (!settledSources || !settledCandidates) return decline('settle_unobserved');
  if (!settledSources.page) return decline('state_unstable');
  if (
    settledSources.page.snapshot.target_id !== plan.targetId ||
    settledSources.page.snapshot.tab_id !== plan.tabId
  ) {
    return decline('tab_mismatch');
  }

  const settledState = task.stateSummary(settledSources);
  if (settledState.verification_field !== 'contains_required_token') {
    return decline('state_unstable');
  }

  const settledMatches = matchingControls(
    settledSources.page.snapshot,
    plan.targetRole,
    plan.targetName
  );
  if (settledMatches.length !== 1) return decline('state_unstable');
  const settledObjectId = String(settledMatches[0].objectId);
  if (settledObjectId === plan.priorObjectId) return decline('handle_reused');
  if (settledObjectId === freshObjectId) return decline('settle_handle_reused');

  const settledExecutable = settledCandidates.filter(
    (item) =>
      item.id === plan.completionCandidateId &&
      item.tool === 'browser_cdp' &&
      item.source === 'page'
  );
  if (settledExecutable.length !== 1) return decline('candidate_not_unique');
  const settledCandidate = settledExecutable[0];
  const settledButton = settledSources.page.find(plan.targetRole, plan.targetName);
  if (
    !settledButton ||
    !isDeepStrictEqual(
      settledCandidate.arguments,
      settledSources.page.click(settledButton, settledCandidate.id, settledCandidate.description)
        .arguments
    )
  ) {
    return decline('candidate_mismatch');
  }

  return {
    candidate: settledCandidate,
    telemetry: {
      status: 'accepted',
      fresh_handle: true,
      settle_ms: settleMs,
      verification_field: 'contains_required_token',
      submit_matches: 1,
      session,
    },
  };
}

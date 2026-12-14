/**
 * Narrow caller-side guarded completion for the built-in browser fixture.
 *
 * The provider still chooses the first mutation. The caller may skip exactly
 * one later provider decision only when a fresh semantic snapshot re-proves
 * the completion target. The plan binds the Cua session and logical target; it
 * never carries an old page ref forward as action authority.
 */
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
  priorRef: string;
}>;

type DeclineReason =
  | 'invalid_settle_ms'
  | 'session_mismatch'
  | 'task_mismatch'
  | 'page_missing'
  | 'field_not_proven'
  | 'submit_not_unique'
  | 'ref_reused'
  | 'candidate_not_unique'
  | 'candidate_mismatch'
  | 'settle_unobserved'
  | 'state_unstable'
  | 'settle_ref_reused';

export type GuardedCompletionSettleOptions = Readonly<{
  settleMs?: number;
  settledSources?: TaskSources;
  settledCandidates?: readonly Candidate[];
}>;

export type GuardedCompletionTelemetry = Readonly<
  | {
      status: 'accepted';
      prior_ref: string;
      initial_fresh_ref?: string;
      fresh_ref: string;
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

function matchingRefs(
  snapshot: Readonly<Record<string, unknown>>,
  role: string,
  name: string
): Readonly<Record<string, unknown>>[] {
  const refs = Array.isArray(snapshot.refs) ? snapshot.refs : [];
  return refs.filter(
    (item): item is Readonly<Record<string, unknown>> =>
      Boolean(item) &&
      typeof item === 'object' &&
      !Array.isArray(item) &&
      (item as Record<string, unknown>).role === role &&
      (item as Record<string, unknown>).name === name &&
      typeof (item as Record<string, unknown>).ref === 'string' &&
      Boolean((item as Record<string, unknown>).ref)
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
    selected.tool !== 'browser_type' ||
    selected.source !== 'page' ||
    !sources.page
  ) {
    return undefined;
  }
  const matches = matchingRefs(sources.page.snapshot, 'button', SUBMIT_NAME);
  if (matches.length !== 1) return undefined;
  return Object.freeze({
    session,
    firstCandidateId: selected.id,
    completionCandidateId: SUBMIT_CANDIDATE_ID,
    targetRole: 'button',
    targetName: SUBMIT_NAME,
    priorRef: String(matches[0].ref),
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
  const state = task.stateSummary(sources);
  if (state.verification_field !== 'contains_required_token') return decline('field_not_proven');

  const matches = matchingRefs(sources.page.snapshot, plan.targetRole, plan.targetName);
  if (matches.length !== 1) return decline('submit_not_unique');
  const freshRef = String(matches[0].ref);
  if (freshRef === plan.priorRef) return decline('ref_reused');

  const executable = candidates.filter(
    (candidate) =>
      candidate.id === plan.completionCandidateId &&
      candidate.tool === 'browser_click' &&
      candidate.source === 'page'
  );
  if (executable.length !== 1) return decline('candidate_not_unique');
  const candidate = executable[0];
  if (candidate.arguments.ref !== freshRef) return decline('candidate_mismatch');

  if (settleMs === 0) {
    return {
      candidate,
      telemetry: {
        status: 'accepted',
        prior_ref: plan.priorRef,
        fresh_ref: freshRef,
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

  const settledState = task.stateSummary(settledSources);
  if (settledState.verification_field !== 'contains_required_token') {
    return decline('state_unstable');
  }

  const settledMatches = matchingRefs(
    settledSources.page.snapshot,
    plan.targetRole,
    plan.targetName
  );
  if (settledMatches.length !== 1) return decline('state_unstable');
  const settledRef = String(settledMatches[0].ref);
  if (settledRef === plan.priorRef) return decline('ref_reused');
  if (settledRef === freshRef) return decline('settle_ref_reused');

  const settledExecutable = settledCandidates.filter(
    (item) =>
      item.id === plan.completionCandidateId &&
      item.tool === 'browser_click' &&
      item.source === 'page'
  );
  if (settledExecutable.length !== 1) return decline('candidate_not_unique');
  const settledCandidate = settledExecutable[0];
  if (settledCandidate.arguments.ref !== settledRef) return decline('candidate_mismatch');

  return {
    candidate: settledCandidate,
    telemetry: {
      status: 'accepted',
      prior_ref: plan.priorRef,
      initial_fresh_ref: freshRef,
      fresh_ref: settledRef,
      settle_ms: settleMs,
      verification_field: 'contains_required_token',
      submit_matches: 1,
      session,
    },
  };
}

import assert from 'node:assert/strict';
import test from 'node:test';

import type { BrowserSnapshot } from './core.js';
import { planGuardedCompletion, resolveGuardedCompletion } from './guarded_completion.js';
import { FixtureFormTask, fixtureSources } from './tasks.js';

const SESSION = 'session-conformance';

function snapshot(value: string, submitObjectIds: string[]): BrowserSnapshot {
  return {
    target_id: 'target',
    tab_id: 'tab',
    controls: [
      { role: 'textbox', name: 'verification value', objectId: 'p1:0', value },
      ...submitObjectIds.map((objectId) => ({ role: 'button', name: 'Submit', objectId })),
    ],
  };
}

function declined(reason: string) {
  return { candidate: undefined, telemetry: { status: 'declined', reason } };
}

function fixtureState() {
  const task = new FixtureFormTask('proof-token-secret');
  const initial = fixtureSources(snapshot('', ['p1:1']));
  const plan = planGuardedCompletion(task, initial, task.candidates(initial)[0], SESSION);
  assert.ok(plan);
  const t0Sources = fixtureSources(snapshot('proof-token-secret', ['p2:1']));
  const t0Candidates = task.candidates(t0Sources);
  const resolve = (
    settleMs: number,
    settledSources?: ReturnType<typeof fixtureSources>,
    settledCandidates = settledSources ? task.candidates(settledSources) : undefined
  ) =>
    resolveGuardedCompletion(plan, task, t0Sources, t0Candidates, SESSION, {
      settleMs,
      ...(settledSources ? { settledSources, settledCandidates } : {}),
    });
  return { task, plan, t0Sources, t0Candidates, resolve };
}

test('guarded settle: delayed dom_field_reset fails closed with state_unstable when settleMs > 0', () => {
  const { resolve } = fixtureState();

  const immediate = resolve(0);
  assert.ok(immediate.candidate);
  assert.equal(immediate.telemetry.status, 'accepted');

  assert.deepEqual(resolve(50, fixtureSources(snapshot('', ['p3:1']))), declined('state_unstable'));
});

for (const submitIds of [[], ['p3:1', 'p3:2']]) {
  test(`guarded settle: decoy or missing submit handles ${JSON.stringify(submitIds)} during settle fail closed`, () => {
    const { resolve } = fixtureState();
    assert.deepEqual(
      resolve(50, fixtureSources(snapshot('proof-token-secret', submitIds))),
      declined('state_unstable')
    );
  });
}

test('guarded settle: window or tab change during settle fails closed with tab_mismatch', () => {
  const { resolve } = fixtureState();
  for (const key of ['target_id', 'tab_id'] as const) {
    const settled = fixtureSources({ ...snapshot('proof-token-secret', ['p3:1']), [key]: 'other' });
    assert.deepEqual(resolve(50, settled), declined('tab_mismatch'));
  }
});

test('guarded settle: replaying the first snapshot or prior handle cannot spoof post-settle confirmation', () => {
  const { plan, resolve, t0Sources, t0Candidates } = fixtureState();
  assert.deepEqual(resolve(50, t0Sources, t0Candidates), declined('settle_handle_reused'));
  assert.deepEqual(
    resolve(50, fixtureSources(snapshot('proof-token-secret', [plan.priorObjectId]))),
    declined('handle_reused')
  );
});

test('guarded settle: unobserved settle or invalid settleMs fails closed', () => {
  const { resolve } = fixtureState();
  assert.deepEqual(resolve(50), declined('settle_unobserved'));
  assert.deepEqual(resolve(-5), declined('invalid_settle_ms'));
});

test('guarded settle: healthy three-generation p1->p2->p3 settled promotion uses only p3:1 with redacted telemetry', () => {
  const { task, resolve } = fixtureState();
  const t1Stable = fixtureSources(snapshot('proof-token-secret', ['p3:1']));
  const t1Candidates = task.candidates(t1Stable);
  const settled = resolve(50, t1Stable, t1Candidates);
  assert.equal(settled.candidate, t1Candidates[0]);
  assert.equal((settled.candidate?.arguments.params as { objectId: string }).objectId, 'p3:1');
  assert.deepEqual(settled.telemetry, {
    status: 'accepted',
    fresh_handle: true,
    settle_ms: 50,
    verification_field: 'contains_required_token',
    submit_matches: 1,
    session: SESSION,
  });
  const telemetryJson = JSON.stringify(settled.telemetry);
  assert.ok(!telemetryJson.includes(task.token));
  for (const handle of ['p1:1', 'p2:1', 'p3:1']) {
    assert.ok(!telemetryJson.includes(handle));
  }
});

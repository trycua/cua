import { FIXTURE_ACTION } from './sources.js';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { TypeSafeClient } from '@typesafe-ai/sdk';

import {
  buildCandidates,
  chooseMock,
  classify,
  hasExecutableCandidate,
  parseVisualRegions,
  validateChoice,
  type Candidate,
} from './core.js';
import {
  backgroundRefusalCode,
  candidatesForStep,
  Driver,
  DriverToolError,
  observeVisual,
  optionalVisualObservation,
  selectTabId,
  supportsCaptureBoundClick,
  validateFixtureUrl,
} from './run.js';
import { chooseWithTypeSafe } from './jev_adapter.js';

function snapshot(value: string | null = null) {
  return {
    target_id: 'target',
    tab_id: 'tab',
    controls: [
      { role: 'textbox', name: 'verification value', objectId: 'p1:0', value },
      { role: 'button', name: 'Submit', objectId: 'p1:1' },
    ],
  };
}

function fixture(name: string): any {
  return JSON.parse(readFileSync(new URL(`../fixtures/${name}`, import.meta.url), 'utf8'));
}

test('mock types before submitting', () => {
  const candidates = buildCandidates(snapshot(), 'expected');
  assert.equal(chooseMock(candidates).choice, 'type-verification-value');
  assert.equal((candidates[0].arguments.params as { objectId: string }).objectId, 'p1:0');
});

test('mock submits once the value matches', () => {
  const candidates = buildCandidates(snapshot('expected'), 'expected');
  assert.equal(chooseMock(candidates).choice, 'submit-form');
});

test('unknown or stale choices fail closed', () => {
  assert.throws(() => validateChoice('stale-action', buildCandidates(snapshot(), 'expected')));
});

test('selected id resolves to the original immutable candidate arguments', () => {
  const candidates = buildCandidates(snapshot(), 'expected');
  const selected = validateChoice('type-verification-value', candidates);
  assert.equal(selected, candidates[0]);
  assert.deepEqual(selected.arguments, {
    target_id: 'target',
    tab_id: 'tab',
    method: 'Runtime.callFunctionOn',
    params: {
      objectId: 'p1:0',
      functionDeclaration: FIXTURE_ACTION,
      arguments: [{ value: 'expected' }],
    },
  });
  assert.throws(() => Object.assign(selected.arguments.params as object, { objectId: 'changed' }));
  assert.throws(() => Object.assign(selected, { captureId: 'changed' }));
});

test('reserved candidates are always available', () => {
  const candidates = buildCandidates(
    { target_id: 'target', tab_id: 'tab', controls: [] },
    'expected'
  );
  assert.deepEqual(
    candidates.map((candidate) => candidate.id),
    ['reobserve', 'abstain']
  );
  assert.equal(chooseMock(candidates).choice, 'reobserve');
});

test('visual fixture builds a candidate without claiming interactivity', () => {
  const payload = fixture('parse-visual-regions-submit-v1.json');
  payload.regions[0].interactive = false;
  const visual = parseVisualRegions(payload, 'capture-submit', 7, 9);
  const page = snapshot('expected');
  page.controls = page.controls.slice(0, 1);
  const selected = validateChoice(
    'submit-form',
    buildCandidates(page, 'expected', visual, true),
    'capture-submit'
  );
  assert.equal(selected.id, 'submit-form');
  assert.equal(selected.captureId, 'capture-submit');
  assert.equal(selected.screenshotReference, 'png-sha256:submit-fixture');
  assert.deepEqual(selected.arguments, {
    pid: 7,
    window_id: 9,
    x: 350,
    y: 260,
    capture_id: 'capture-submit',
    delivery_mode: 'background',
  });
});

test('Retina affine mapping keeps the original screenshot point (#4289)', () => {
  // Driver reports a non-identity capture as `affine` (never `scaled_top_left`).
  // A Retina-like 2x capture of a window at (100, 200) maps pixels to points
  // with scale 0.5 plus that offset.
  const payload = fixture('parse-visual-regions-submit-v1.json');
  assert.equal(payload.capture.action_coordinate_space.kind, 'affine');
  const visual = parseVisualRegions(payload, 'capture-submit', 7, 9);
  assert.deepEqual(visual.screenshotToAction, [0.5, 0, 0, 0.5, 100, 200]);
  const page = snapshot('expected');
  page.controls = page.controls.slice(0, 1);
  const selected = validateChoice(
    'submit-form',
    buildCandidates(page, 'expected', visual, true),
    'capture-submit'
  );
  // Driver applies the mapping for the capture ID, so the click carries the
  // region center in screenshot pixels, not the mapped (275, 330).
  assert.deepEqual(
    [selected.arguments.x, selected.arguments.y, selected.arguments.capture_id],
    [350, 260, 'capture-submit']
  );

  // The reporter's observed macOS Retina mapping from #4289.
  payload.capture.action_coordinate_space = {
    kind: 'affine',
    m11: 1.530612244897959,
    m12: 0,
    m21: 0,
    m22: 1.5304487179487178,
    tx: 0,
    ty: 0,
  };
  assert.equal(
    parseVisualRegions(payload, 'capture-submit', 7, 9).screenshotToAction[0],
    1.530612244897959
  );
});

test('identity screenshot_pixels mapping', () => {
  const visual = parseVisualRegions(
    fixture('parse-visual-regions-ambiguous-v1.json'),
    'capture-ambiguous',
    7,
    9
  );
  assert.deepEqual(visual.screenshotToAction, [1, 0, 0, 1, 0, 0]);
});

test('unrepresentable coordinate mappings fail closed', () => {
  const affine = fixture('parse-visual-regions-submit-v1.json').capture.action_coordinate_space;
  const { ty: _ty, ...missing } = affine;
  const cases: Record<string, unknown> = {
    'non-invertible': { ...affine, m11: 0, m22: 0 },
    singular: { ...affine, m11: 1, m12: 2, m21: 2, m22: 4 },
    nan: { ...affine, m11: Number.NaN },
    infinite: { ...affine, tx: Number.POSITIVE_INFINITY },
    'missing coefficient': missing,
    'boolean coefficient': { ...affine, m12: false },
    'string coefficient': { ...affine, m12: '0' },
    overflowing: { ...affine, m11: 1e308, m22: 1e308 },
    scaled_top_left: {
      kind: 'scaled_top_left',
      action_origin_x: 100,
      action_origin_y: 200,
      action_units_per_pixel_x: 0.5,
      action_units_per_pixel_y: 0.5,
    },
    'unknown kind': { kind: 'projective' },
    absent: undefined,
  };
  for (const [name, space] of Object.entries(cases)) {
    const payload = fixture('parse-visual-regions-submit-v1.json');
    payload.capture.action_coordinate_space = space;
    assert.throws(() => parseVisualRegions(payload, 'capture-submit', 7, 9), /coordinate/, name);
  }
});

test('submit path depends on the DOM button ref', () => {
  const visual = parseVisualRegions(
    fixture('parse-visual-regions-submit-v1.json'),
    'capture-submit',
    7,
    9
  );
  const withRef = buildCandidates(snapshot('expected'), 'expected', visual, true);
  assert.equal(withRef[0].id, 'submit-form');
  assert.equal(withRef[0].tool, 'browser_cdp');
  assert.equal(withRef[0].captureId, undefined);

  const page = snapshot('expected');
  page.controls = page.controls.slice(0, 1);
  const withoutRef = buildCandidates(page, 'expected', visual, true);
  assert.equal(withoutRef[0].id, 'submit-form');
  assert.equal(withoutRef[0].tool, 'click');
  assert.equal(withoutRef[0].captureId, 'capture-submit');
  assert.deepEqual(
    buildCandidates(page, 'expected', undefined, true).map((candidate) => candidate.id),
    ['reobserve', 'abstain']
  );
});

test('visual input does not change a semantic executable candidate set', () => {
  // Salvaged from #4165: when the page structure already offers an executable
  // action, a visual observation cannot change the candidates.
  const visual = parseVisualRegions(
    fixture('parse-visual-regions-submit-v1.json'),
    'capture-submit',
    7,
    9
  );
  for (const value of [null, 'expected']) {
    const withoutVisual = buildCandidates(snapshot(value), 'expected', undefined, true);
    const withVisual = buildCandidates(snapshot(value), 'expected', visual, true);
    assert.deepEqual(withVisual, withoutVisual);
    assert.ok(hasExecutableCandidate(withoutVisual));
  }
});

test('foreground escalation is a distinct visual candidate', () => {
  const visual = parseVisualRegions(
    fixture('parse-visual-regions-submit-v1.json'),
    'capture-submit',
    7,
    9
  );
  const page = snapshot('expected');
  page.controls = page.controls.slice(0, 1);
  const candidates = buildCandidates(page, 'expected', visual, true, 'foreground');
  assert.deepEqual(
    candidates.map((candidate) => candidate.id),
    ['submit-form-foreground', 'reobserve', 'abstain']
  );
  assert.equal(candidates[0].tool, 'click');
  assert.equal(candidates[0].arguments.delivery_mode, 'foreground');
  assert.equal(candidates[0].arguments.capture_id, 'capture-submit');
  assert.match(candidates[0].description, /foreground/);
  assert.equal(chooseMock(candidates).choice, 'submit-form-foreground');
  assert.equal(
    buildCandidates(snapshot('expected'), 'expected', visual, true, 'foreground')[0].tool,
    'browser_cdp'
  );
});

test('ambiguous visual regions offer only reobserve and abstain', () => {
  const payload = fixture('parse-visual-regions-ambiguous-v1.json');
  for (const region of payload.regions) region.interactive = false;
  const visual = parseVisualRegions(payload, 'capture-ambiguous', 7, 9);
  const page = snapshot('expected');
  page.controls = page.controls.slice(0, 1);
  assert.deepEqual(
    buildCandidates(page, 'expected', visual, true).map((candidate) => candidate.id),
    ['reobserve', 'abstain']
  );
});

test('non-Submit visual observation offers only reobserve and abstain', () => {
  const payload = fixture('parse-visual-regions-submit-v1.json');
  payload.regions[0].text = 'Continue';
  payload.regions[0].interactive = true;
  const visual = parseVisualRegions(payload, 'capture-submit', 7, 9);
  const page = snapshot('expected');
  page.controls = page.controls.slice(0, 1);
  assert.deepEqual(
    buildCandidates(page, 'expected', visual, true).map((candidate) => candidate.id),
    ['reobserve', 'abstain']
  );
});

test('visual candidate requires the capture-bound click contract', () => {
  const visual = parseVisualRegions(
    fixture('parse-visual-regions-submit-v1.json'),
    'capture-submit',
    7,
    9
  );
  const page = snapshot('expected');
  page.controls = page.controls.slice(0, 1);
  assert.deepEqual(
    buildCandidates(page, 'expected', visual).map((candidate) => candidate.id),
    ['reobserve', 'abstain']
  );
});

test('null optionals and ASCII case rules match Python', () => {
  const visual = parseVisualRegions(
    fixture('parse-visual-regions-null-and-case-v1.json'),
    'capture-edge',
    7,
    9
  );
  const page = snapshot('expected');
  page.controls = page.controls.slice(0, 1);
  const selected = validateChoice(
    'submit-form',
    buildCandidates(page, 'expected', visual, true),
    'capture-edge'
  );
  assert.equal(selected.arguments.x, 140);
  assert.equal(selected.arguments.capture_id, 'capture-edge');
});

test('stale, malformed, and duplicate visual selections fail closed', () => {
  const payload = fixture('parse-visual-regions-submit-v1.json');
  assert.throws(() => parseVisualRegions(payload, 'new-capture', 7, 9), /stale/);
  payload.regions[0].bounds.width = 900;
  assert.throws(() => parseVisualRegions(payload, 'capture-submit', 7, 9), /outside/);
  const duplicate: Candidate = Object.freeze({
    id: 'duplicate',
    description: 'duplicate',
    tool: null,
    arguments: Object.freeze({}),
  });
  assert.throws(() => validateChoice('duplicate', [duplicate, duplicate]), /duplicate/);
});

test('capture-bound selection rejects a newer capture', () => {
  const visual = parseVisualRegions(
    fixture('parse-visual-regions-submit-v1.json'),
    'capture-submit',
    7,
    9
  );
  const page = snapshot('expected');
  page.controls = page.controls.slice(0, 1);
  assert.throws(
    () =>
      validateChoice('submit-form', buildCandidates(page, 'expected', visual, true), 'new-capture'),
    /stale/
  );
});

test('only the external oracle can verify completion', () => {
  assert.equal(classify('expected', 'expected', 1, 4), 'verified');
  assert.equal(classify('wrong', 'expected', 1, 4), 'refuted');
  assert.equal(classify(null, 'expected', 4, 4), 'budget_exhausted');
});

test('live adapter sends one Choice keyed by executable candidate id', async () => {
  let requestBody: Record<string, any> | undefined;
  const client = new TypeSafeClient({
    apiKey: 'test-key',
    baseURL: 'http://provider.test',
    fetch: async (_input, init) => {
      requestBody = JSON.parse(String(init?.body));
      return new Response(
        JSON.stringify({
          model: 'jev-latest',
          usage: { input_tokens: 10, output_tokens: 2 },
          answers: {
            driver_action: {
              type: 'choice',
              choice: 'submit-form',
              confidence: 0.9,
              probabilities: { 'submit-form': 0.9 },
            },
          },
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } }
      );
    },
  });
  const page = snapshot('expected');
  page.controls = page.controls.slice(0, 1);
  const visual = parseVisualRegions(
    fixture('parse-visual-regions-submit-v1.json'),
    'capture-submit',
    7,
    9
  );
  const candidates = buildCandidates(page, 'expected', visual, true);
  const answer = await chooseWithTypeSafe(client, candidates, page, visual, [], 'expected');

  assert.equal(answer.choice, 'submit-form');
  assert.deepEqual(
    new Set(Object.keys(requestBody?.questions.driver_action.criteria)),
    new Set(['submit-form', 'reobserve', 'abstain'])
  );
  const sentVisual = JSON.parse(requestBody?.state.observation.visual);
  assert.equal(sentVisual.capture_id, 'capture-submit');
  assert.equal(sentVisual.regions[0].id, 'submit-text');
  const sentForm = JSON.parse(requestBody?.state.observation.form);
  assert.equal(sentForm.verification_field, 'contains_required_token');
  assert.equal(JSON.stringify(requestBody?.state).includes('expected'), false);
});

test('live adapter rejects an id outside the supplied table', async () => {
  const client = {
    systemOne: async () => ({
      answers: {
        driver_action: {
          type: 'choice' as const,
          choice: 'invented',
          confidence: 1,
          probabilities: { invented: 1 },
        },
      },
    }),
  };
  const page = snapshot();
  const candidates = buildCandidates(page, 'expected');
  await assert.rejects(
    () => chooseWithTypeSafe(client as never, candidates, page, undefined, [], 'expected'),
    /unknown candidate/
  );
});

test('driver repeats the explicit session label', async () => {
  const calls: unknown[] = [];
  const client = {
    callTool: async (request: unknown) => {
      calls.push(request);
      return { isError: false, structuredContent: { status: 'ok' } };
    },
  };
  const driver = new Driver(client as never, 'jev-test');
  await driver.call('browser_cdp', { objectId: 'p2:0' });
  assert.deepEqual(calls, [
    { name: 'browser_cdp', arguments: { objectId: 'p2:0', session: 'jev-test' } },
  ]);
});

test('visual tool is optional and uses the public contract when advertised', async () => {
  const calls: any[] = [];
  const responses = [
    { capture_id: 'capture-submit' },
    fixture('parse-visual-regions-submit-v1.json'),
  ];
  const client = {
    callTool: async (request: unknown) => {
      calls.push(request);
      return {
        isError: false,
        structuredContent: responses.shift(),
      };
    },
  };
  const driver = new Driver(client as never, 'jev-test');
  assert.equal(
    await optionalVisualObservation(
      driver,
      7,
      9,
      new Set(['get_window_state', 'parse_visual_regions', 'click']),
      false
    ),
    undefined
  );
  const visual = await optionalVisualObservation(
    driver,
    7,
    9,
    new Set(['get_window_state', 'parse_visual_regions', 'click']),
    true
  );
  assert.equal(visual?.captureId, 'capture-submit');
  assert.deepEqual(calls, [
    {
      name: 'get_window_state',
      arguments: {
        pid: 7,
        window_id: 9,
        include_accessibility_tree: false,
        session: 'jev-test',
      },
    },
    {
      name: 'parse_visual_regions',
      arguments: {
        capture_id: 'capture-submit',
        options: { kinds: ['text', 'icon'], min_confidence: 0.8, max_regions: 100 },
        session: 'jev-test',
      },
    },
  ]);
});

test('visual status is logged for ok, not_installed, and error', async () => {
  const tools = new Set(['get_window_state', 'parse_visual_regions', 'click']);
  const payload = fixture('parse-visual-regions-submit-v1.json');
  function scripted(parseResult: unknown) {
    const calls: string[] = [];
    const client = {
      callTool: async (request: { name: string }) => {
        calls.push(request.name);
        if (request.name === 'get_window_state') {
          return { isError: false, structuredContent: { capture_id: 'capture-submit' } };
        }
        return parseResult;
      },
    };
    return { driver: new Driver(client as never, 'jev-test'), calls };
  }

  const ok = await observeVisual(
    scripted({ isError: false, structuredContent: payload }).driver,
    7,
    9,
    tools,
    true
  );
  assert.equal(ok.visual?.captureId, 'capture-submit');
  assert.deepEqual(ok.status, {
    status: 'ok',
    capture_id: 'capture-submit',
    region_count: ok.visual?.regions.length,
  });

  const notInstalled = await observeVisual(
    scripted({ isError: true, structuredContent: { code: 'not_installed' }, content: [] }).driver,
    7,
    9,
    tools,
    true
  );
  assert.equal(notInstalled.visual, undefined);
  assert.deepEqual(notInstalled.status, { status: 'not_installed', error_code: 'not_installed' });

  const workerFailed = await observeVisual(
    scripted({ isError: true, structuredContent: { code: 'worker_failed' }, content: [] }).driver,
    7,
    9,
    tools,
    true
  );
  assert.deepEqual(workerFailed.status, { status: 'error', error_code: 'worker_failed' });

  const stalePayload = structuredClone(payload);
  stalePayload.capture.capture_id = 'older-capture';
  const stale = await observeVisual(
    scripted({ isError: false, structuredContent: stalePayload }).driver,
    7,
    9,
    tools,
    true
  );
  assert.equal(stale.visual, undefined);
  assert.deepEqual(stale.status, { status: 'error', error_code: 'capture_mismatch' });

  const malformed = await observeVisual(
    scripted({ isError: false, structuredContent: { ...payload, regions: 'bad' } }).driver,
    7,
    9,
    tools,
    true
  );
  assert.deepEqual(malformed.status, { status: 'error', error_code: 'invalid_visual_result' });

  const uncoded = await observeVisual(
    scripted({ isError: true, content: [] }).driver,
    7,
    9,
    tools,
    true
  );
  assert.deepEqual(uncoded.status, { status: 'error', error_code: 'driver_error' });

  const idle = scripted({ isError: false, structuredContent: payload });
  assert.deepEqual((await observeVisual(idle.driver, 7, 9, new Set(['click']), true)).status, {
    status: 'unavailable',
    error_code: 'tool_not_advertised',
  });
  assert.deepEqual((await observeVisual(idle.driver, 7, 9, tools, false)).status, {
    status: 'unavailable',
    error_code: 'capture_bound_click_unsupported',
  });
  assert.deepEqual(idle.calls, []);
});

test('driver errors carry the structured error code', async () => {
  const client = {
    callTool: async () => ({
      isError: true,
      structuredContent: { code: 'not_installed' },
      content: [],
    }),
  };
  await assert.rejects(
    () => new Driver(client as never, 'jev-test').call('parse_visual_regions', {}),
    (error: unknown) => error instanceof DriverToolError && error.code === 'not_installed'
  );
});

function pageWith(submitRef: boolean) {
  const controls: { role: string; name: string; objectId: string; value?: string }[] = [
    { role: 'textbox', name: 'verification value', objectId: 'p1:0', value: 'expected' },
  ];
  if (submitRef) controls.push({ role: 'button', name: 'Submit', objectId: 'p1:1' });
  return { target_id: 'target', tab_id: 'tab', controls };
}

function recordingDriver(responses: unknown[] = []) {
  const calls: string[] = [];
  const client = {
    callTool: async (request: { name: string }) => {
      calls.push(request.name);
      return { isError: false, structuredContent: responses.shift() ?? { status: 'ok' } };
    },
  };
  return { driver: new Driver(client as never, 'jev-test'), calls };
}

test('visual parse runs only when it can contribute a candidate', async () => {
  const tools = new Set(['get_window_state', 'parse_visual_regions', 'click']);
  const payload = () => fixture('parse-visual-regions-submit-v1.json');

  let rec = recordingDriver();
  let step = await candidatesForStep(rec.driver, pageWith(true), 'expected', 7, 9, tools, true);
  assert.equal(step.candidates[0].tool, 'browser_cdp');
  assert.equal(step.visual, undefined);
  assert.deepEqual(step.status, { status: 'skipped', reason: 'page_structure_candidate' });
  step = await candidatesForStep(rec.driver, pageWith(false), 'expected', 7, 9, tools, true, 'off');
  assert.deepEqual(step.status, { status: 'skipped', reason: 'disabled' });
  assert.deepEqual(rec.calls, []);

  rec = recordingDriver([{ capture_id: 'capture-submit' }, payload()]);
  step = await candidatesForStep(rec.driver, pageWith(false), 'expected', 7, 9, tools, true);
  assert.deepEqual(rec.calls, ['get_window_state', 'parse_visual_regions']);
  assert.equal(step.status.status, 'ok');
  assert.equal(step.candidates[0].tool, 'click');
  assert.equal(step.candidates[0].arguments.delivery_mode, 'background');

  rec = recordingDriver([{ capture_id: 'capture-submit' }, payload()]);
  step = await candidatesForStep(
    rec.driver,
    pageWith(true),
    'expected',
    7,
    9,
    tools,
    true,
    'always'
  );
  assert.equal(step.status.status, 'ok');
  assert.equal(step.visual?.captureId, 'capture-submit');
  assert.equal(step.candidates[0].tool, 'browser_cdp');

  rec = recordingDriver([{ capture_id: 'capture-submit' }, payload()]);
  step = await candidatesForStep(
    rec.driver,
    pageWith(false),
    'expected',
    7,
    9,
    tools,
    true,
    'auto',
    'foreground'
  );
  assert.equal(step.candidates[0].id, 'submit-form-foreground');
  assert.equal(step.candidates[0].arguments.delivery_mode, 'foreground');
});

test('structured background refusal escalates but other errors do not', async () => {
  const args = { pid: 7, window_id: 9, x: 1, y: 1, capture_id: 'c' };
  const background = {
    id: 'submit-form',
    description: 'visual',
    tool: 'click',
    arguments: { ...args, delivery_mode: 'background' },
    captureId: 'c',
  };
  const foreground = {
    ...background,
    id: 'submit-form-foreground',
    arguments: { ...args, delivery_mode: 'foreground' },
  };
  const dom = {
    id: 'submit-form',
    description: 'dom',
    tool: 'browser_cdp',
    arguments: { objectId: 'p1:1' },
  };
  assert.equal(
    backgroundRefusalCode(background, new DriverToolError('refused', 'background_unavailable')),
    'background_unavailable'
  );
  assert.equal(
    backgroundRefusalCode(background, new DriverToolError('refused', 'background_occluded')),
    'background_occluded'
  );
  assert.equal(
    backgroundRefusalCode(
      background,
      new DriverToolError('refused', 'some_new_code', 'foreground')
    ),
    'some_new_code'
  );
  assert.equal(
    backgroundRefusalCode(background, new DriverToolError('stale', 'capture_generation_mismatch')),
    undefined
  );
  assert.equal(backgroundRefusalCode(background, new Error('background_unavailable')), undefined);
  assert.equal(
    backgroundRefusalCode(foreground, new DriverToolError('refused', 'background_unavailable')),
    undefined
  );
  assert.equal(
    backgroundRefusalCode(dom, new DriverToolError('refused', 'background_unavailable')),
    undefined
  );

  const client = {
    callTool: async () => ({
      isError: true,
      structuredContent: {
        code: 'background_unavailable',
        escalation: { recommended: 'foreground', reason: 'chromium' },
      },
      content: [],
    }),
  };
  await assert.rejects(
    () => new Driver(client as never, 'jev-test').call('click', background.arguments),
    (error: unknown) =>
      error instanceof DriverToolError &&
      error.recommendedDelivery === 'foreground' &&
      backgroundRefusalCode(background, error) === 'background_unavailable'
  );
});

test('capture-bound click requires capture_id in the advertised schema', () => {
  assert.equal(
    supportsCaptureBoundClick([{ name: 'click', inputSchema: { properties: { x: {} } } }]),
    false
  );
  assert.equal(
    supportsCaptureBoundClick([{ name: 'click', inputSchema: { properties: { capture_id: {} } } }]),
    true
  );
});

test('provider delay then capture change refuses without an unbound retry', async () => {
  const calls: any[] = [];
  const client = {
    callTool: async (request: any) => {
      calls.push(request);
      if (request.name === 'get_window_state') {
        return { isError: false, structuredContent: { capture_id: 'capture-submit' } };
      }
      if (request.name === 'parse_visual_regions') {
        return {
          isError: false,
          structuredContent: fixture('parse-visual-regions-submit-v1.json'),
        };
      }
      if (request.name === 'click') {
        return {
          isError: true,
          structuredContent: { code: 'capture_generation_mismatch' },
          content: [{ type: 'text', text: 'capture changed while provider was deciding' }],
        };
      }
      throw new Error(request.name);
    },
  };
  const driver = new Driver(client as never, 'jev-test');
  const visual = await optionalVisualObservation(
    driver,
    7,
    9,
    new Set(['get_window_state', 'parse_visual_regions', 'click']),
    true
  );
  const page = snapshot('expected');
  page.controls = page.controls.slice(0, 1);
  const candidate = validateChoice(
    'submit-form',
    buildCandidates(page, 'expected', visual, true),
    'capture-submit'
  );
  await new Promise((resolve) => setTimeout(resolve, 0));
  await assert.rejects(() => driver.call(candidate.tool!, candidate.arguments), /click failed/);
  const clickCalls = calls.filter((call) => call.name === 'click');
  assert.equal(clickCalls.length, 1);
  assert.equal(clickCalls[0].arguments.capture_id, 'capture-submit');
});

test('fixture URL is confined to loopback HTTP', () => {
  assert.equal(validateFixtureUrl('http://127.0.0.1:8765'), 'http://127.0.0.1:8765/');
  for (const value of ['https://127.0.0.1/', 'http://example.com/', 'http://localhost/api/']) {
    assert.throws(() => validateFixtureUrl(value));
  }
});

test('tab selection accepts unknown active state', () => {
  assert.equal(selectTabId([{ tab_id: 'first', active: null }]), 'first');
  assert.equal(
    selectTabId([
      { tab_id: 'first', active: false },
      { tab_id: 'second', active: true },
    ]),
    'second'
  );
  assert.throws(() => selectTabId([]));
});

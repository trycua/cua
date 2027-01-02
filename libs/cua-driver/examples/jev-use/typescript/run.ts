import { readFileSync } from 'node:fs';
import { appendFile, writeFile } from 'node:fs/promises';
import process from 'node:process';
import { randomUUID } from 'node:crypto';
import { pathToFileURL } from 'node:url';

import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import {
  hasExecutableCandidate,
  parseVisualRegions,
  validateChoice,
  VisualObservationError,
  type BrowserSnapshot,
  type Candidate,
  type HistoryEntry,
  type VisualDelivery,
  type Outcome,
  type VisualObservation,
} from './core.js';
import { DRIVER_ARGS, driverEnvironment } from './driver_env.js';
import {
  planGuardedCompletion,
  resolveGuardedCompletion,
  type GuardedCompletionPlan,
  type GuardedCompletionTelemetry,
} from './guarded_completion.js';
import {
  BACKENDS,
  browserDecisionRequest,
  isBrowserProvider,
  type Backend,
  type BrowserProvider,
} from './browser_provider.js';
import { chooseLiveForTask, chooseMockForTask } from './jev_adapter.js';
import { chooseS1Service, s1ServiceUrl } from './s1_service.js';
import { FixtureFormTask, fixtureSources, type Task, type TaskSources } from './tasks.js';

type VisualMode = 'auto' | 'always' | 'off';

type Arguments = {
  provider: BrowserProvider;
  visualObservation: VisualMode;
  fixtureUrl: string;
  token?: string;
  maxSteps: number;
  dryRun: boolean;
  guardedCompletion: boolean;
  guardedSettleMs?: number;
  log?: string;
};

function parseArgs(argv: string[]): Arguments {
  const result: Arguments = {
    provider: 'mock',
    visualObservation: 'auto',
    fixtureUrl: 'http://127.0.0.1:8765/',
    maxSteps: 4,
    dryRun: false,
    guardedCompletion: false,
    guardedSettleMs: 0,
  };
  for (let index = 0; index < argv.length; index += 1) {
    const value = argv[index];
    if (value === '--provider') result.provider = argv[++index] as Arguments['provider'];
    else if (value === '--fixture-url') result.fixtureUrl = argv[++index];
    else if (value === '--token') result.token = argv[++index];
    else if (value === '--max-steps') result.maxSteps = Number(argv[++index]);
    else if (value === '--dry-run') result.dryRun = true;
    else if (value === '--guarded-completion') result.guardedCompletion = true;
    else if (value === '--guarded-settle-ms') result.guardedSettleMs = Number(argv[++index]);
    else if (value === '--log') result.log = argv[++index];
    else if (value === '--visual-observation') {
      const mode = argv[++index];
      if (mode !== 'auto' && mode !== 'always' && mode !== 'off') {
        throw new Error('--visual-observation must be auto, always, or off');
      }
      result.visualObservation = mode;
    } else throw new Error(`unknown argument: ${value}`);
  }
  if (!Number.isInteger(result.maxSteps) || result.maxSteps < 1) {
    throw new Error('--max-steps must be a positive integer');
  }
  const parsedSettleMs = result.guardedSettleMs ?? 0;
  if (!Number.isInteger(parsedSettleMs) || parsedSettleMs < 0) {
    throw new Error('--guarded-settle-ms must be a non-negative integer');
  }
  if (!isBrowserProvider(result.provider)) {
    throw new Error(`--provider must be one of ${Object.keys(BACKENDS).join(', ')}`);
  }
  result.fixtureUrl = validateFixtureUrl(result.fixtureUrl);
  return result;
}

export function validateFixtureUrl(value: string): string {
  const parsed = new URL(value);
  const loopback = new Set(['127.0.0.1', 'localhost', '[::1]']);
  if (
    parsed.protocol !== 'http:' ||
    !loopback.has(parsed.hostname) ||
    parsed.username ||
    parsed.password ||
    (parsed.pathname !== '' && parsed.pathname !== '/') ||
    parsed.search ||
    parsed.hash
  ) {
    throw new Error('fixture URL must be an HTTP loopback origin such as http://127.0.0.1:8765/');
  }
  parsed.pathname = '/';
  return parsed.toString();
}

export function selectTabId(tabs: Record<string, any>[]): string {
  if (!tabs.length) throw new Error('isolated browser has no tabs');
  return String(tabs.find((tab) => tab.active)?.tab_id ?? tabs[0].tab_id);
}

export class DriverToolError extends Error {
  constructor(
    message: string,
    readonly code?: string,
    readonly recommendedDelivery?: string
  ) {
    super(message);
    this.name = 'DriverToolError';
  }
}

export class Driver {
  constructor(
    private readonly client: Client,
    private readonly session: string
  ) {}

  get sessionLabel(): string {
    return this.session;
  }

  async call(name: string, args: Record<string, unknown>): Promise<Record<string, any>> {
    const result = await this.client.callTool({
      name,
      arguments: { ...args, session: this.session },
    });
    const data = result.structuredContent as Record<string, any> | undefined;
    // All refusal envelopes must preserve the same recovery metadata.
    const failed = Boolean(result.isError) || data?.effect === 'refused';
    if (failed || data?.status === 'refused' || data?.refusal) {
      const canonicalCode = (data?.error as Record<string, unknown> | undefined)?.code;
      const refusalCode = (data?.refusal as Record<string, unknown> | undefined)?.code;
      const code = [canonicalCode, data?.code, refusalCode].find(
        (value): value is string => typeof value === 'string' && value.length > 0
      );
      const escalation = data?.escalation as Record<string, unknown> | undefined;
      // A present canonical target wins; never turn an invalid/session target
      // into a legacy foreground hint.
      const target =
        escalation && Object.prototype.hasOwnProperty.call(escalation, 'target')
          ? escalation.target
          : escalation?.recommended;
      const recommended = typeof target === 'string' && target ? target : undefined;
      const message = failed
        ? `${name} failed: ${JSON.stringify(result.content)}`
        : `${name} refused: ${JSON.stringify(data?.refusal ?? data)}`;
      throw new DriverToolError(message, code, recommended);
    }
    if (!data) throw new Error(`${name} returned no structured result`);
    return data;
  }
}

const FIXTURE_CONTROLS = readFileSync(new URL('../fixture_controls.js', import.meta.url), 'utf8');

async function observeFixture(
  driver: Driver,
  target_id: string,
  tab_id: string,
  url: string
): Promise<BrowserSnapshot> {
  const target = { target_id, tab_id };
  const cdp = async (method: string, params: Record<string, unknown>) => {
    const reply = await driver.call('browser_cdp', { ...target, method, params });
    return reply.result as Record<string, any>;
  };
  await cdp('Runtime.releaseObjectGroup', { objectGroup: 'jev-fixture' });
  const page = await cdp('Runtime.evaluate', {
    expression: 'location.href === ' + JSON.stringify(url) + ' && (\n' + FIXTURE_CONTROLS + '\n)',
    objectGroup: 'jev-fixture',
  });
  const objectId = page.result.objectId;
  if (!objectId) throw new Error('the tab is no longer on the requested fixture');
  const props = await cdp('Runtime.getProperties', { objectId, ownProperties: true });
  const values = new Map<string, Record<string, unknown>>(
    props.result.map((item: { name: string; value?: unknown }) => [item.name, item.value ?? {}])
  );
  const controls: NonNullable<BrowserSnapshot['controls']> = [];
  for (const [key, item] of values) {
    if (item.subtype !== 'node' || typeof item.objectId !== 'string') continue;
    if (key === 'field') {
      const value = values.get('value')?.value;
      controls.push({
        role: 'textbox',
        name: 'verification value',
        objectId: item.objectId,
        value: typeof value === 'string' ? value : null,
      });
    } else if (key.startsWith('submit')) {
      controls.push({ role: 'button', name: 'Submit', objectId: item.objectId });
    }
  }
  return {
    ...target,
    controls,
    page: { title: values.get('title')?.value, url },
    outline: String(values.get('text')?.value ?? ''),
  };
}

export function supportsCaptureBoundClick(
  tools: readonly { name: string; inputSchema?: Record<string, any> }[]
): boolean {
  const click = tools.find((tool) => tool.name === 'click');
  return Boolean(click?.inputSchema?.properties?.capture_id);
}

/**
 * Return Driver's code when it refused a background visual click. Only a
 * structured refusal counts: a background_* error code or an explicit
 * foreground target (escalation.target or legacy recommended). Anything else
 * stays a failure.
 */
export function backgroundRefusalCode(candidate: Candidate, error: unknown): string | undefined {
  if (candidate.tool !== 'click' || candidate.arguments.delivery_mode !== 'background') {
    return undefined;
  }
  if (!(error instanceof DriverToolError)) return undefined;
  if (error.code?.startsWith('background_')) return error.code;
  if (error.recommendedDelivery === 'foreground') return error.code ?? 'foreground_recommended';
  return undefined;
}

export type VisualStatus = {
  status: 'ok' | 'not_installed' | 'error' | 'unavailable' | 'skipped';
  reason?: string;
  error_code?: string;
  capture_id?: string;
  region_count?: number;
};

export type CandidatePhaseTiming = {
  visualObserveMs: number;
  candidateBuildMs: number;
};

/**
 * Build the redacted per-step visual record written to the JSONL log. It never
 * contains screenshots, screenshot references, region text, or secrets.
 */
export function visualStatus(
  status: VisualStatus['status'],
  errorCode?: string,
  visual?: VisualObservation,
  reason?: string
): VisualStatus {
  const result: VisualStatus = { status };
  if (reason) result.reason = reason;
  if (errorCode) result.error_code = errorCode;
  if (visual) {
    result.capture_id = visual.captureId;
    result.region_count = visual.regions.length;
  }
  return result;
}

/**
 * Take an optional visual observation and report what happened. Failures never
 * stop the run: the caller continues on the page-structure path, but the
 * returned status makes the fallback observable.
 */
export async function observeVisual(
  driver: Driver,
  pid: number,
  windowId: number,
  availableTools: ReadonlySet<string>,
  captureBoundClick: boolean
): Promise<{ visual?: VisualObservation; status: VisualStatus }> {
  if (!captureBoundClick) {
    return { status: visualStatus('unavailable', 'capture_bound_click_unsupported') };
  }
  if (!availableTools.has('get_window_state') || !availableTools.has('parse_visual_regions')) {
    return { status: visualStatus('unavailable', 'tool_not_advertised') };
  }
  try {
    const capture = await driver.call('get_window_state', {
      pid,
      window_id: windowId,
      include_accessibility_tree: false,
    });
    if (typeof capture.capture_id !== 'string') {
      return { status: visualStatus('error', 'capture_missing') };
    }
    const result = await driver.call('parse_visual_regions', {
      capture_id: capture.capture_id,
      options: { kinds: ['text', 'icon'], min_confidence: 0.8, max_regions: 100 },
    });
    const visual = parseVisualRegions(result, capture.capture_id, pid, windowId);
    return { visual, status: visualStatus('ok', undefined, visual) };
  } catch (error: unknown) {
    if (error instanceof DriverToolError) {
      if (error.code === 'not_installed') {
        return { status: visualStatus('not_installed', 'not_installed') };
      }
      return { status: visualStatus('error', error.code ?? 'driver_error') };
    }
    if (error instanceof VisualObservationError) {
      return { status: visualStatus('error', error.code) };
    }
    // parseVisualRegions reports other contract violations as plain errors.
    if (
      error instanceof Error &&
      /^(visual (result|region)|unsupported visual)/.test(error.message)
    ) {
      return { status: visualStatus('error', 'invalid_visual_result') };
    }
    return { status: visualStatus('error', 'driver_error') };
  }
}

export async function optionalVisualObservation(
  driver: Driver,
  pid: number,
  windowId: number,
  availableTools: ReadonlySet<string>,
  captureBoundClick: boolean
): Promise<VisualObservation | undefined> {
  return (await observeVisual(driver, pid, windowId, availableTools, captureBoundClick)).visual;
}

/**
 * Build one step's sources and candidates, parsing visual regions only when
 * useful. In auto mode the capture and parse run only when the page structure
 * offers no executable candidate, because only then can a visual region add
 * one. always restores the per-step parse; off never parses.
 */
export async function taskCandidatesForStep(
  driver: Driver,
  task: Task,
  snapshot: BrowserSnapshot,
  pid: number,
  windowId: number,
  availableTools: ReadonlySet<string>,
  captureBoundClick: boolean,
  visualMode: VisualMode = 'auto',
  visualDelivery: VisualDelivery = 'background'
): Promise<{
  candidates: Candidate[];
  sources: TaskSources;
  status: VisualStatus;
  timing: CandidatePhaseTiming;
}> {
  // Whether a control missing from the page structure can still be found
  // through a capture-bound visual region; reported in the task state.
  const visualPath = captureBoundClick && visualMode !== 'off';
  let candidateBuildStarted = performance.now();
  let sources = fixtureSources(snapshot, undefined, captureBoundClick, visualDelivery, visualPath);
  let candidates = task.candidates(sources);
  let candidateBuildMs = performance.now() - candidateBuildStarted;
  let visualObserveMs = 0;
  if (visualMode === 'off') {
    return {
      candidates,
      sources,
      status: visualStatus('skipped', undefined, undefined, 'disabled'),
      timing: { visualObserveMs, candidateBuildMs },
    };
  }
  if (visualMode === 'auto' && hasExecutableCandidate(candidates)) {
    return {
      candidates,
      sources,
      status: visualStatus('skipped', undefined, undefined, 'page_structure_candidate'),
      timing: { visualObserveMs, candidateBuildMs },
    };
  }
  const visualStarted = performance.now();
  const { visual, status } = await observeVisual(
    driver,
    pid,
    windowId,
    availableTools,
    captureBoundClick
  );
  visualObserveMs = performance.now() - visualStarted;
  if (visual) {
    candidateBuildStarted = performance.now();
    sources = fixtureSources(snapshot, visual, captureBoundClick, visualDelivery, visualPath);
    candidates = task.candidates(sources);
    candidateBuildMs += performance.now() - candidateBuildStarted;
  }
  return { candidates, sources, status, timing: { visualObserveMs, candidateBuildMs } };
}

/** Build one step's fixture-task candidates; see taskCandidatesForStep. */
export async function candidatesForStep(
  driver: Driver,
  snapshot: BrowserSnapshot,
  token: string,
  pid: number,
  windowId: number,
  availableTools: ReadonlySet<string>,
  captureBoundClick: boolean,
  visualMode: VisualMode = 'auto',
  visualDelivery: VisualDelivery = 'background'
): Promise<{ candidates: Candidate[]; visual?: VisualObservation; status: VisualStatus }> {
  const { candidates, sources, status } = await taskCandidatesForStep(
    driver,
    new FixtureFormTask(token),
    snapshot,
    pid,
    windowId,
    availableTools,
    captureBoundClick,
    visualMode,
    visualDelivery
  );
  return { candidates, visual: sources.visual?.observation, status };
}

async function waitForWindow(driver: Driver, pid: number) {
  for (let attempt = 0; attempt < 40; attempt += 1) {
    const response = await driver.call('list_windows', { pid });
    const visible = (response.windows as Record<string, any>[]).filter(
      (window) => window.is_on_screen
    );
    if (visible.length) {
      return visible.sort(
        (left, right) =>
          right.bounds.width * right.bounds.height - left.bounds.width * left.bounds.height
      )[0];
    }
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
  throw new Error('isolated browser window did not become ready');
}

async function writeEvent(path: string | undefined, event: Record<string, unknown>) {
  const line = JSON.stringify(event);
  console.log(line);
  if (path) await appendFile(path, `${line}\n`, 'utf8');
}

export function decisionTimingFields(args: {
  decisionMs: number;
  semanticObserveMs: number;
  visualObserveMs: number;
  candidateBuildMs: number;
  providerDecisionMs: number;
}): Record<string, number> {
  return {
    decision_ms: args.decisionMs,
    semantic_observe_ms: Math.round(args.semanticObserveMs * 100) / 100,
    visual_observe_ms: Math.round(args.visualObserveMs * 100) / 100,
    candidate_build_ms: Math.round(args.candidateBuildMs * 100) / 100,
    provider_decision_ms: Math.round(args.providerDecisionMs * 100) / 100,
  };
}

async function run(args: Arguments): Promise<Outcome> {
  const token = args.token ?? `jev-${randomUUID().replaceAll('-', '').slice(0, 10)}`;
  const task: Task = new FixtureFormTask(token, args.fixtureUrl, args.maxSteps);
  const transport = new StdioClientTransport({
    command: process.env.CUA_DRIVER_BIN ?? 'cua-driver',
    args: [...DRIVER_ARGS],
    env: driverEnvironment(),
  });
  const client = new Client({ name: 'cua-driver-jev-use-example', version: '0.1.0' });
  // Compact what-happened record for the decision model. The full telemetry
  // events (timings, probabilities) go only to the JSONL log.
  const history: HistoryEntry[] = [];
  let visualDelivery: VisualDelivery = 'background';
  let pendingCompletion: GuardedCompletionPlan | undefined;
  if (args.log) await writeFile(args.log, '', 'utf8');
  await task.reset();

  try {
    await client.connect(transport);
    const advertisedTools = (await client.listTools()).tools;
    const availableTools = new Set(advertisedTools.map((tool) => tool.name));
    const captureBoundClick = supportsCaptureBoundClick(advertisedTools);
    const driver = new Driver(client, `jev-typescript-${randomUUID().slice(0, 8)}`);
    const prepared = await driver.call('browser_prepare', {
      allow_launch: true,
      profile: { mode: 'isolated_new' },
    });
    const pid = Number(prepared.prepared_pid);
    const window = await waitForWindow(driver, pid);
    const bound = await driver.call('get_browser_state', {
      pid,
      window_id: window.window_id,
    });
    const targetId = String(bound.target_id);
    const tabId = selectTabId(bound.tabs as Record<string, any>[]);
    await driver.call('browser_cdp', {
      target_id: targetId,
      tab_id: tabId,
      method: 'Page.navigate',
      params: { url: args.fixtureUrl },
    });

    for (let step = 1; step <= task.maxSteps; step += 1) {
      const current = task.classify(await task.readOracle(), step - 1);
      if (current === 'verified' || current === 'refuted') {
        await writeEvent(args.log, { event: 'outcome', outcome: current });
        return current;
      }

      const decisionStarted = performance.now();
      const semanticStarted = performance.now();
      const snapshot = await observeFixture(driver, targetId, tabId, args.fixtureUrl);
      let semanticObserveMs = performance.now() - semanticStarted;
      const {
        candidates,
        sources,
        status: visualRecord,
        timing: candidateTiming,
      } = await taskCandidatesForStep(
        driver,
        task,
        snapshot,
        pid,
        Number(window.window_id),
        availableTools,
        captureBoundClick,
        args.visualObservation,
        visualDelivery
      );
      if (!candidates.length) {
        await writeEvent(args.log, {
          event: 'outcome',
          outcome: 'abstained',
          step,
          visual: visualRecord,
        });
        return 'abstained';
      }
      let visual = sources.visual?.observation;
      let activeSources = sources;
      let activeCandidates = candidates;
      let activeVisualRecord = visualRecord;
      let activeVisualObserveMs = candidateTiming.visualObserveMs;
      let activeCandidateBuildMs = candidateTiming.candidateBuildMs;
      let guardedCandidate: Candidate | undefined;
      let guardedTelemetry: GuardedCompletionTelemetry | undefined;
      if (args.guardedCompletion && pendingCompletion) {
        const settleMs = args.guardedSettleMs ?? 0;
        let resolution = resolveGuardedCompletion(
          pendingCompletion,
          task,
          activeSources,
          activeCandidates,
          driver.sessionLabel
        );
        if (resolution.candidate && settleMs > 0) {
          await new Promise((resolve) => setTimeout(resolve, settleMs));
          const settleSemanticStarted = performance.now();
          const settledSnapshot = await observeFixture(driver, targetId, tabId, args.fixtureUrl);
          semanticObserveMs += performance.now() - settleSemanticStarted;
          const settled = await taskCandidatesForStep(
            driver,
            task,
            settledSnapshot,
            pid,
            Number(window.window_id),
            availableTools,
            captureBoundClick,
            args.visualObservation,
            visualDelivery
          );
          activeVisualObserveMs += settled.timing.visualObserveMs;
          activeCandidateBuildMs += settled.timing.candidateBuildMs;
          resolution = resolveGuardedCompletion(
            pendingCompletion,
            task,
            activeSources,
            activeCandidates,
            driver.sessionLabel,
            {
              settleMs,
              settledSources: settled.sources,
              settledCandidates: settled.candidates,
            }
          );
          activeSources = settled.sources;
          activeCandidates = settled.candidates;
          activeVisualRecord = settled.status;
          visual = activeSources.visual?.observation;
        } else if (settleMs < 0) {
          resolution = resolveGuardedCompletion(
            pendingCompletion,
            task,
            activeSources,
            activeCandidates,
            driver.sessionLabel,
            { settleMs }
          );
        }
        guardedCandidate = resolution.candidate;
        guardedTelemetry = resolution.telemetry;
        // A failed proof never keeps authority alive. The ordinary chooser
        // handles this fresh step instead.
        pendingCompletion = undefined;
      }
      const guardedFields = guardedTelemetry ? { guarded_completion: guardedTelemetry } : {};

      let candidate: Candidate;
      let confidence: number | null;
      let probabilities: Record<string, number> | null;
      let decisionRoute: 'provider' | 'guarded-completion';
      let backend: Backend | null = null;
      let providerDecisionMs = 0;
      if (guardedCandidate) {
        candidate = guardedCandidate;
        confidence = null;
        probabilities = null;
        decisionRoute = 'guarded-completion';
      } else {
        backend = BACKENDS[args.provider];
        const providerStarted = performance.now();
        try {
          const answer =
            args.provider === 'mock'
              ? chooseMockForTask(task, activeSources, activeCandidates, history)
              : args.provider === 's1'
                ? await chooseS1Service(
                    browserDecisionRequest(task, activeSources, activeCandidates, history)
                  )
                : await chooseLiveForTask(task, activeSources, activeCandidates, history);
          providerDecisionMs = performance.now() - providerStarted;
          if (!answer.choice) {
            await writeEvent(args.log, {
              event: 'outcome',
              outcome: 'abstained',
              decision_route: 'provider',
              backend,
              step,
              visual: activeVisualRecord,
              ...guardedFields,
            });
            return 'abstained';
          }
          candidate = validateChoice(answer.choice, activeCandidates, visual?.captureId);
          confidence = answer.confidence;
          probabilities = answer.probabilities;
          decisionRoute = 'provider';
        } catch (error: unknown) {
          // No action was dispatched; fail closed with a logged outcome that
          // names only the error class.
          await writeEvent(args.log, {
            event: 'outcome',
            outcome: 'unknown',
            step,
            phase: 'provider',
            decision_route: 'provider',
            backend,
            error: error instanceof Error ? error.name : 'UnknownError',
            visual: activeVisualRecord,
            ...guardedFields,
          });
          return 'unknown';
        }
      }
      const nextCompletion =
        args.guardedCompletion && decisionRoute === 'provider'
          ? planGuardedCompletion(task, activeSources, candidate, driver.sessionLabel)
          : undefined;
      const decisionMs = Math.round((performance.now() - decisionStarted) * 100) / 100;
      const timing = decisionTimingFields({
        decisionMs,
        semanticObserveMs,
        visualObserveMs: activeVisualObserveMs,
        candidateBuildMs: activeCandidateBuildMs,
        providerDecisionMs,
      });

      if (candidate.id === 'reobserve') {
        const event = {
          event: 'step',
          step,
          candidate: candidate.id,
          confidence,
          probabilities,
          ...timing,
          action_ms: 0,
          total_step_ms: Math.round((performance.now() - decisionStarted) * 100) / 100,
          dry_run: args.dryRun,
          tool: null,
          decision_route: decisionRoute,
          backend,
          visual: activeVisualRecord,
          ...guardedFields,
        };
        history.push(task.historyEntry(step, candidate.id));
        await writeEvent(args.log, event);
        continue;
      }

      if (candidate.id === 'abstain') {
        await writeEvent(args.log, {
          event: 'outcome',
          outcome: 'abstained',
          decision_route: decisionRoute,
          backend,
          step,
          confidence,
          probabilities,
          visual: activeVisualRecord,
          ...guardedFields,
        });
        return 'abstained';
      }

      let actionMs = 0;
      if (!args.dryRun) {
        const actionStarted = performance.now();
        try {
          if (!candidate.tool) throw new Error('selected candidate has no executable tool');
          await driver.call(candidate.tool, candidate.arguments);
        } catch (error: unknown) {
          const refusal = backgroundRefusalCode(candidate, error);
          if (refusal) {
            // Do not retry background. The next step takes a fresh capture and
            // offers a distinct foreground candidate.
            visualDelivery = 'foreground';
            const event = {
              event: 'step',
              step,
              candidate: candidate.id,
              confidence,
              probabilities,
              ...timing,
              decision_route: decisionRoute,
              backend,
              action_ms: Math.round((performance.now() - actionStarted) * 100) / 100,
              total_step_ms: Math.round((performance.now() - decisionStarted) * 100) / 100,
              dry_run: args.dryRun,
              tool: candidate.tool,
              delivery_mode: 'background',
              action_error: refusal,
              escalation: { from: 'background', to: 'foreground', reason: refusal },
              visual: activeVisualRecord,
              ...guardedFields,
            };
            history.push(task.historyEntry(step, candidate.id, refusal));
            await writeEvent(args.log, event);
            continue;
          }
          await writeEvent(args.log, {
            event: 'outcome',
            outcome: 'unknown',
            step,
            phase: 'action',
            decision_route: decisionRoute,
            backend,
            error: error instanceof Error ? error.name : 'UnknownError',
            tool: candidate.tool,
            visual: activeVisualRecord,
            ...guardedFields,
          });
          return 'unknown';
        }
        actionMs = Math.round((performance.now() - actionStarted) * 100) / 100;
        pendingCompletion = nextCompletion;
      }
      const event = {
        event: 'step',
        step,
        candidate: candidate.id,
        confidence,
        probabilities,
        ...timing,
        action_ms: actionMs,
        total_step_ms: Math.round((performance.now() - decisionStarted) * 100) / 100,
        dry_run: args.dryRun,
        tool: candidate.tool,
        delivery_mode: candidate.arguments.delivery_mode ?? null,
        decision_route: decisionRoute,
        backend,
        visual: activeVisualRecord,
        ...guardedFields,
      };
      history.push(task.historyEntry(step, candidate.id));
      await writeEvent(args.log, event);
      if (args.dryRun) return 'unknown';
      if (task.completionCandidateIds.has(candidate.id)) {
        for (let attempt = 0; attempt < 20; attempt += 1) {
          const outcome = task.classify(await task.readOracle(), step);
          if (outcome === 'verified' || outcome === 'refuted') {
            await writeEvent(args.log, { event: 'outcome', outcome });
            return outcome;
          }
          await new Promise((resolve) => setTimeout(resolve, 100));
        }
      }
    }

    const outcome = task.classify(await task.readOracle(), task.maxSteps);
    await writeEvent(args.log, { event: 'outcome', outcome });
    return outcome;
  } finally {
    await client.close();
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const args = parseArgs(process.argv.slice(2));
  // Fail before touching the browser when the S1 service is not configured.
  if (args.provider === 's1') s1ServiceUrl();
  run(args)
    .then((outcome) => {
      process.exitCode = outcome === 'verified' || args.dryRun ? 0 : 1;
    })
    .catch((error: unknown) => {
      console.error(error instanceof Error ? error.message : error);
      process.exitCode = 1;
    });
}

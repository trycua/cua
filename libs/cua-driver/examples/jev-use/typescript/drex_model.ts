/**
 * nace.ai Drex adapter for the current jev-use request contract.
 *
 * Drex serves the System One request and response over plain HTTP. This module
 * sends the same provider observation and closed `choice` question as the
 * TypeSafe Jev path, optionally with one caller-supplied screenshot in the
 * top-level `images` array, and scores only caller-supplied candidate IDs. It
 * reuses the OpenJev HTTP transport, so redirects, oversized bodies, and
 * timeouts fail the same way.
 */
import { providerObservation, validateRequest } from './choose_action.js';
import {
  defaultOpenJevTransport,
  MAX_OPENJEV_TIMEOUT_MS,
  OpenJevError,
  openJevSystemOneUrl,
  validateOpenJevBaseUrl,
  type OpenJevTransport,
} from './openjev_model.js';

export const DEFAULT_DREX_BASE_URL = 'https://console.nace.ai';
export const DEFAULT_DREX_MODEL = 'drex-max';
export const DEFAULT_DREX_TIMEOUT_MS = 30000;

export type DrexConfig = Readonly<{
  apiKey: string;
  baseUrl: string;
  model: string;
  timeoutMs: number;
}>;

export type DrexChoice = Readonly<{
  selectedId: string;
  confidence: number;
  probabilities: Readonly<Record<string, number>>;
  model: string;
}>;

export function readDrexConfig(
  env: Readonly<Record<string, string | undefined>> = process.env
): DrexConfig {
  const rawTimeout = Number.parseInt((env.DREX_TIMEOUT_MS ?? '').trim(), 10);
  const timeoutMs = Number.isFinite(rawTimeout)
    ? Math.min(MAX_OPENJEV_TIMEOUT_MS, Math.max(100, rawTimeout))
    : DEFAULT_DREX_TIMEOUT_MS;
  return Object.freeze({
    apiKey: (env.NACE_API_KEY ?? '').trim(),
    baseUrl: (env.DREX_BASE_URL ?? '').trim() || DEFAULT_DREX_BASE_URL,
    model: (env.DREX_MODEL ?? '').trim() || DEFAULT_DREX_MODEL,
    timeoutMs,
  });
}

/** Return the System One URL, refusing a missing key or a non-HTTPS endpoint. */
export function validateDrexConfig(config: DrexConfig): string {
  if (!config.apiKey) throw new Error('NACE_API_KEY is not set');
  return openJevSystemOneUrl(
    validateOpenJevBaseUrl(config.baseUrl, true, 'DREX_BASE_URL', 'NACE_API_KEY')
  );
}

/** Encode a PNG, JPEG, or WebP screenshot as a data URL for `images`. */
export function imageDataUrl(data: Uint8Array): string {
  const bytes = Buffer.from(data);
  let mediaType: string;
  if (bytes.subarray(0, 8).equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]))) {
    mediaType = 'image/png';
  } else if (bytes.subarray(0, 3).equals(Buffer.from([0xff, 0xd8, 0xff]))) {
    mediaType = 'image/jpeg';
  } else if (
    bytes.subarray(0, 4).toString('latin1') === 'RIFF' &&
    bytes.subarray(8, 12).toString('latin1') === 'WEBP'
  ) {
    mediaType = 'image/webp';
  } else {
    throw new Error('the screenshot must be a PNG, JPEG, or WebP image');
  }
  return `data:${mediaType};base64,${bytes.toString('base64')}`;
}

/** The System One body: Jev's observation state and one closed choice. */
export function drexPayload(
  goal: string,
  observation: Readonly<Record<string, unknown>>,
  criteria: Readonly<Record<string, string>>,
  model: string,
  images: readonly string[] = []
): Record<string, unknown> {
  return {
    model,
    state: { observation: JSON.stringify(observation) },
    questions: {
      candidate: { type: 'choice', instructions: goal, criteria: { ...criteria } },
    },
    ...(images.length ? { images: [...images] } : {}),
  };
}

function record(value: unknown, message: string): Record<string, unknown> {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new OpenJevError('invalid_response', message);
  }
  return value as Record<string, unknown>;
}

function finiteUnit(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 && value <= 1;
}

/**
 * Score a bounded request through Drex: the twin of chooseBoundedWithTypeSafe.
 * The selection must be a supplied ID and the unique probability argmax, and
 * the probabilities must cover exactly the supplied IDs with mass near one.
 */
export async function chooseBoundedWithDrex(
  config: DrexConfig,
  goal: string,
  observation: Readonly<Record<string, unknown>>,
  criteria: Readonly<Record<string, string>>,
  options: { images?: readonly string[]; transport?: OpenJevTransport } = {}
): Promise<DrexChoice> {
  const url = validateDrexConfig(config);
  const response = record(
    await (options.transport ?? defaultOpenJevTransport)(
      url,
      drexPayload(goal, observation, criteria, config.model, options.images),
      {
        Accept: 'application/json',
        'Content-Type': 'application/json',
        Authorization: 'Bearer ' + config.apiKey,
      },
      config.timeoutMs
    ),
    'Drex response is not an object'
  );
  const answers = record(response.answers, 'Drex response has no answers object');
  const answer = record(answers.candidate, 'Drex candidate answer is not an object');
  if (answer.type !== 'choice') {
    throw new OpenJevError('invalid_response', 'Drex candidate answer is not a choice');
  }
  if (typeof answer.choice !== 'string' || !Object.hasOwn(criteria, answer.choice)) {
    throw new OpenJevError('invalid_response', 'Drex selected an unknown candidate');
  }
  if (!finiteUnit(answer.confidence)) {
    throw new OpenJevError('invalid_response', 'Drex confidence is invalid');
  }
  const probabilities = record(answer.probabilities, 'Drex probabilities are missing');
  const ids = Object.keys(criteria);
  if (
    Object.keys(probabilities).length !== ids.length ||
    !ids.every((id) => Object.hasOwn(probabilities, id) && finiteUnit(probabilities[id]))
  ) {
    throw new OpenJevError(
      'invalid_response',
      'Drex probabilities do not match the candidate set'
    );
  }
  const numeric = Object.fromEntries(ids.map((id) => [id, probabilities[id] as number]));
  const mass = Object.values(numeric).reduce((sum, value) => sum + value, 0);
  if (Math.abs(mass - 1) > 0.02) {
    throw new OpenJevError('invalid_response', 'Drex probability mass is invalid');
  }
  const top = Math.max(...Object.values(numeric));
  const winners = ids.filter((id) => numeric[id] === top);
  if (winners.length !== 1 || winners[0] !== answer.choice) {
    throw new OpenJevError('invalid_response', 'Drex choice is not the unique probability argmax');
  }
  const model =
    typeof response.model === 'string' && response.model.trim()
      ? response.model.slice(0, 128)
      : config.model;
  return Object.freeze({
    selectedId: answer.choice,
    confidence: answer.confidence,
    probabilities: Object.freeze(numeric),
    model,
  });
}

/**
 * DecisionModel over a `cua.jev_choice_request_v1|v2` request. A screenshot is
 * attached only when the caller binds it to the request's capture ID.
 */
export class DrexDecisionModel {
  readonly name = 'drex';

  constructor(
    readonly config: DrexConfig = readDrexConfig(),
    private readonly screenshot?: Readonly<{ data: Uint8Array; captureId: string }>,
    private readonly transport?: OpenJevTransport
  ) {}

  async score(request: unknown): Promise<DrexChoice> {
    const validated = validateRequest(request);
    const images: string[] = [];
    if (this.screenshot) {
      if (this.screenshot.captureId !== validated.capture_id) {
        throw new Error('the Drex screenshot is not from the request capture');
      }
      images.push(imageDataUrl(this.screenshot.data));
    }
    const criteria = Object.fromEntries(
      validated.candidates.map(({ id, description }) => [id, description])
    );
    return chooseBoundedWithDrex(
      this.config,
      validated.goal,
      providerObservation(validated),
      criteria,
      { images, transport: this.transport }
    );
  }
}

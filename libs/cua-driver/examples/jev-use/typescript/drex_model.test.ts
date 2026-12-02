import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import {
  chooseBoundedWithDrex,
  DEFAULT_DREX_MODEL,
  DrexDecisionModel,
  imageDataUrl,
  readDrexConfig,
  validateDrexConfig,
  type DrexConfig,
} from './drex_model.js';
import { OpenJevError, type OpenJevTransport } from './openjev_model.js';

const FIXTURES = new URL('../fixtures/', import.meta.url);
const GOLDEN = JSON.parse(
  readFileSync(new URL('drex-systemone-request-golden-v1.json', FIXTURES), 'utf8')
) as {
  model: string;
  requests: Record<string, { fixture: string; screenshot: string | null; body: unknown }>;
};
const CONFIG: DrexConfig = Object.freeze({
  apiKey: 'test-key',
  baseUrl: 'https://console.nace.ai',
  model: DEFAULT_DREX_MODEL,
  timeoutMs: 30000,
});

function fixture(name: string): { capture_id: string; candidates: { id: string }[] } {
  return JSON.parse(readFileSync(new URL(name, FIXTURES), 'utf8'));
}

function answer(ids: string[], selected: string, probabilities?: Record<string, number>) {
  return {
    model: 'drex-max-fixture',
    answers: {
      candidate: {
        type: 'choice',
        choice: selected,
        confidence: 0.9,
        probabilities:
          probabilities ??
          Object.fromEntries(
            ids.map((id) => [id, id === selected ? 0.9 : 0.1 / (ids.length - 1)])
          ),
      },
    },
  };
}

function recorder(response: unknown) {
  const calls: { url: string; body: string; headers: Record<string, string>; timeoutMs: number }[] =
    [];
  const transport: OpenJevTransport = async (url, payload, headers, timeoutMs) => {
    calls.push({ url, body: JSON.stringify(payload), headers: { ...headers }, timeoutMs });
    return response;
  };
  return { calls, transport };
}

function digestImages(body: string): string {
  const payload = JSON.parse(body) as { images?: string[] };
  if (payload.images) {
    payload.images = payload.images.map(
      (image) => 'sha256:' + createHash('sha256').update(image, 'ascii').digest('hex')
    );
  }
  return JSON.stringify(payload);
}

test('posts the same golden System One body as the Python adapter', async () => {
  assert.equal(GOLDEN.model, DEFAULT_DREX_MODEL);
  for (const [name, item] of Object.entries(GOLDEN.requests)) {
    const request = fixture(item.fixture);
    const ids = request.candidates.map(({ id }) => id);
    const { calls, transport } = recorder(answer(ids, ids[0]));
    const screenshot = item.screenshot
      ? {
          data: readFileSync(new URL(item.screenshot, FIXTURES)),
          captureId: request.capture_id,
        }
      : undefined;
    await new DrexDecisionModel(CONFIG, screenshot, transport).score(request);
    assert.equal(calls.length, 1, name);
    assert.equal(calls[0].url, 'https://console.nace.ai/v1/systemone', name);
    assert.equal(calls[0].headers.Authorization, 'Bearer test-key', name);
    assert.equal(calls[0].timeoutMs, 30000, name);
    assert.equal(digestImages(calls[0].body), JSON.stringify(item.body), name);
  }
});

test('attaches the capture screenshot as a data URL', async () => {
  const request = fixture('jev-choice-request-v1.json');
  const png = readFileSync(new URL('jev-choice-request-v1.png', FIXTURES));
  const ids = request.candidates.map(({ id }) => id);
  const { calls, transport } = recorder(answer(ids, 'submit-form'));
  const result = await new DrexDecisionModel(
    CONFIG,
    { data: png, captureId: request.capture_id },
    transport
  ).score(request);
  assert.deepEqual(JSON.parse(calls[0].body).images, [
    'data:image/png;base64,' + png.toString('base64'),
  ]);
  assert.equal(result.selectedId, 'submit-form');
  assert.equal(result.model, 'drex-max-fixture');
});

test('refuses a screenshot from another capture before transport', async () => {
  const request = fixture('jev-choice-request-v1.json');
  const { calls, transport } = recorder({});
  await assert.rejects(
    new DrexDecisionModel(
      CONFIG,
      { data: readFileSync(new URL('jev-choice-request-v1.png', FIXTURES)), captureId: 'other' },
      transport
    ).score(request),
    /not from the request capture/
  );
  assert.equal(calls.length, 0);
});

test('rejects a choice that is not the unique argmax or not a supplied ID', async () => {
  const criteria = { submit: 'Submit.', reobserve: 'Observe again.', abstain: 'Stop.' };
  const ids = Object.keys(criteria);
  const notArgmax = recorder(answer(ids, 'submit', { submit: 0, reobserve: 0, abstain: 1 }));
  await assert.rejects(
    chooseBoundedWithDrex(CONFIG, 'Submit.', {}, criteria, { transport: notArgmax.transport }),
    /unique probability argmax/
  );
  const unknown = recorder(answer(ids, 'click-anything'));
  await assert.rejects(
    chooseBoundedWithDrex(CONFIG, 'Submit.', {}, criteria, { transport: unknown.transport }),
    /unknown candidate/
  );
  const extra = recorder(
    answer(ids, 'submit', { submit: 0.9, reobserve: 0.05, abstain: 0.05, other: 0 })
  );
  await assert.rejects(
    chooseBoundedWithDrex(CONFIG, 'Submit.', {}, criteria, { transport: extra.transport }),
    /do not match the candidate set/
  );
});

test('config defaults to drex-max and refuses a missing key or plain HTTP', () => {
  assert.deepEqual(readDrexConfig({ NACE_API_KEY: ' key ' }), {
    apiKey: 'key',
    baseUrl: 'https://console.nace.ai',
    model: 'drex-max',
    timeoutMs: 30000,
  });
  assert.throws(() => validateDrexConfig({ ...CONFIG, apiKey: '' }), /^Error: NACE_API_KEY is not set$/);
  assert.throws(
    () => validateDrexConfig({ ...CONFIG, baseUrl: 'http://drex.example' }),
    (error: unknown) =>
      error instanceof OpenJevError &&
      error.code === 'insecure_credentials' &&
      error.message === 'NACE_API_KEY may only be sent to an https:// endpoint'
  );
});

test('refuses a screenshot that is not PNG, JPEG, or WebP', () => {
  assert.throws(() => imageDataUrl(Buffer.from('GIF89a')), /PNG, JPEG, or WebP/);
});

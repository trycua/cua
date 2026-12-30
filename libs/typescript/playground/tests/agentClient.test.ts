import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { AgentRequestRejectedError, createAgentResponse } from '../src/utils/agentClient';

const URL_OK = 'https://agent.example.com';
const params = { model: 'cua/m', input: [], env: { ANTHROPIC_API_KEY: 'secret' } };
const fetchMock = vi.fn<typeof fetch>();

const run = (url = URL_OK, signal = new AbortController().signal, onRetry = vi.fn()) =>
  createAgentResponse(url, params, { idempotencyKey: 'key-1', signal, onRetry });

const status = (code: number) => new Response('{}', { status: code });

beforeEach(() => {
  vi.useFakeTimers();
  fetchMock.mockReset();
  vi.stubGlobal('fetch', fetchMock);
});

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe('createAgentResponse', () => {
  it('sends nothing over plain HTTP to a remote host', async () => {
    await expect(run('http://agent.example.com')).rejects.toThrow(/must use https/);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('sends an idempotency key and refuses redirects', async () => {
    fetchMock.mockResolvedValue(status(200));
    await run();
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe('https://agent.example.com/responses');
    expect(init?.redirect).toBe('error');
    expect(init?.headers).toMatchObject({ 'Idempotency-Key': 'key-1' });
  });

  it('does not repeat a request after a lost connection', async () => {
    fetchMock.mockRejectedValue(new TypeError('Failed to fetch'));
    await expect(run()).rejects.toThrow('Failed to fetch');
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('does not repeat a request after a timeout', async () => {
    fetchMock.mockRejectedValue(new DOMException('timed out', 'TimeoutError'));
    await expect(run()).rejects.toThrow('timed out');
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('does not repeat a request whose reply cannot be read', async () => {
    fetchMock.mockResolvedValue(new Response('{"output": [', { status: 200 }));
    await expect(run()).rejects.toThrow();
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it.each([500, 502, 504])('does not repeat a request after %i', async (code) => {
    fetchMock.mockResolvedValue(status(code));
    const error = await run().catch((e: unknown) => e);
    expect(error).toBeInstanceOf(Error);
    expect(error).not.toBeInstanceOf(AgentRequestRejectedError);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('treats a 4xx as rejected and does not repeat it', async () => {
    fetchMock.mockResolvedValue(status(401));
    await expect(run()).rejects.toBeInstanceOf(AgentRequestRejectedError);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it.each([408, 409])('does not take %i as proof that the step did not run', async (code) => {
    fetchMock.mockResolvedValue(status(code));
    const error = await run().catch((e) => e);
    expect(error).toBeInstanceOf(Error);
    expect(error).not.toBeInstanceOf(AgentRequestRejectedError);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it.each([429, 503])('retries %i with the same idempotency key', async (code) => {
    fetchMock.mockResolvedValueOnce(status(code)).mockResolvedValueOnce(status(200));
    const onRetry = vi.fn();
    const result = run(URL_OK, undefined, onRetry);
    await vi.advanceTimersByTimeAsync(1000);
    await expect(result).resolves.toEqual({});
    expect(onRetry).toHaveBeenCalledExactlyOnceWith(1, 3);
    const keys = fetchMock.mock.calls.map(
      ([, init]) => (init?.headers as Record<string, string>)['Idempotency-Key']
    );
    expect(keys).toEqual(['key-1', 'key-1']);
  });

  it('gives up after three retries', async () => {
    fetchMock.mockImplementation(async () => status(503));
    const onRetry = vi.fn();
    const result = expect(run(URL_OK, undefined, onRetry)).rejects.toBeInstanceOf(
      AgentRequestRejectedError
    );
    await vi.advanceTimersByTimeAsync(7000);
    await result;
    expect(fetchMock).toHaveBeenCalledTimes(4);
    expect(onRetry.mock.calls).toEqual([
      [1, 3],
      [2, 3],
      [3, 3],
    ]);
  });

  it.each([
    ['seconds', () => '20'],
    ['a date', () => new Date(Date.now() + 20_000).toUTCString()],
  ])('waits as long as the server asks for in %s', async (_name, retryAfter) => {
    vi.setSystemTime(new Date('2026-01-01T00:00:00Z'));
    fetchMock
      .mockResolvedValueOnce(
        new Response('{}', { status: 429, headers: { 'Retry-After': retryAfter() } })
      )
      .mockResolvedValueOnce(status(200));
    const result = run();
    await vi.advanceTimersByTimeAsync(19_999);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1);
    await expect(result).resolves.toEqual({});
  });

  it('gives up at once when the server asks for more time than a step has', async () => {
    fetchMock.mockResolvedValue(
      new Response('{}', { status: 503, headers: { 'Retry-After': '3600' } })
    );
    await expect(run()).rejects.toBeInstanceOf(AgentRequestRejectedError);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('stops waiting to retry when aborted', async () => {
    fetchMock.mockResolvedValue(status(503));
    const controller = new AbortController();
    const result = expect(run(URL_OK, controller.signal)).rejects.toThrow();
    await vi.advanceTimersByTimeAsync(500);
    controller.abort();
    await result;
    await vi.advanceTimersByTimeAsync(10000);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });
});

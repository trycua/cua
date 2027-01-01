import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createLocalAdapter } from '../src/adapters/local';
import type { ComputerInfo } from '../src/adapters/types';
import { SANDBOX_PRESETS } from '../src/constants/sandboxPresets';
import { buildAgentUrl, parseHttpUrl, requireSecureAgentUrl } from '../src/utils/endpointUrl';

const SCRIPT_URLS = ['javascript:alert(1)', 'JaVaScRiPt:alert(1)', ' javascript:alert(1)'];
const NON_HTTP_URLS = [
  ...SCRIPT_URLS,
  'data:text/html,<script>alert(1)</script>',
  'blob:https://example.com/id',
  'file:///etc/passwd',
  'ftp://example.com',
  '/relative',
  '',
];

describe('requireSecureAgentUrl', () => {
  it.each([
    ['http://localhost:8080', 'http://localhost:8080'],
    ['http://127.0.0.1:8080/', 'http://127.0.0.1:8080'],
    ['http://[::1]:8080', 'http://[::1]:8080'],
    ['https://agent.example.com/v1/', 'https://agent.example.com/v1'],
  ])('accepts %s', (input, expected) => {
    expect(requireSecureAgentUrl(input)).toBe(expected);
  });

  it.each([
    'http://agent.example.com',
    'http://192.168.1.20:3211',
    'http://0.0.0.0:8080',
    'http://localhost.example.com',
    'http://localhost@agent.example.com',
    'http://127.0.0.1.example.com',
  ])('rejects plain HTTP to %s', (url) => {
    expect(() => requireSecureAgentUrl(url)).toThrow(/must use https/);
  });

  it.each(NON_HTTP_URLS)('rejects %j', (url) => {
    expect(() => requireSecureAgentUrl(url)).toThrow(/Invalid agent URL/);
    expect(parseHttpUrl(url)).toBeNull();
  });

  it.each([
    'https://user@agent.example.com',
    'https://:pass@agent.example.com',
    'https://user:pass@agent.example.com',
    'http://user:pass@localhost:8080',
  ])('rejects embedded credentials in %s', (url) => {
    expect(() => requireSecureAgentUrl(url)).toThrow(/username and password/i);
  });

  it.each([
    'https://agent.example.com?token=1',
    'https://agent.example.com/v1?a=b',
    'https://agent.example.com?',
    'http://localhost:8080?foo=bar',
    'https://agent.example.com#frag',
    'https://agent.example.com#',
    'http://localhost:8080#section',
  ])('rejects query strings or fragments in %s', (url) => {
    expect(() => requireSecureAgentUrl(url)).toThrow(/query string and fragment/i);
  });
});

describe('preset URLs', () => {
  const preset = SANDBOX_PRESETS[0];

  it.each(['localhost', 'LOCALHOST', '127.0.0.1', '[::1]'])('uses HTTP for %s', (host) => {
    expect(buildAgentUrl(preset, host)).toBe(`http://${host}:3211`);
  });

  it('uses HTTP for bare ::1 and produces a valid URL', () => {
    const url = buildAgentUrl(preset, '::1');
    expect(url).toBe('http://[::1]:3211');
    expect(requireSecureAgentUrl(url)).toBe(url);
  });

  it.each(['::1', ' ::1 '])('recognizes bare %j as loopback', (host) => {
    const url = buildAgentUrl(preset, host);
    expect(url).toMatch(/^http:\/\//);
    expect(() => requireSecureAgentUrl(url)).not.toThrow();
  });

  it.each(['192.168.1.20', 'docker.example.com'])('uses HTTPS for %s', (host) => {
    const url = buildAgentUrl(preset, host);
    expect(url).toBe(`https://${host}:3211`);
    expect(requireSecureAgentUrl(url)).toBe(url);
  });

  it.each(SANDBOX_PRESETS)('$id publishes ports on loopback only', ({ dockerCommand, image }) => {
    const args = dockerCommand.split(' ');
    const published = args.filter((_, i) => args[i - 1] === '-p');
    expect(published.length).toBeGreaterThan(0);
    for (const port of published) {
      expect(port).toMatch(/^127\.0\.0\.1:/);
    }
    expect(args).not.toContain('-P');
    expect(args.some((arg) => arg.startsWith('--publish') || arg.startsWith('--net'))).toBe(false);
    expect(args.at(-1)).toBe(image);
  });
});

describe('local adapter', () => {
  const adapters = createLocalAdapter({ providerApiKeys: { anthropic: 'secret' } });
  const computer = (agentUrl: string, vncUrl = ''): ComputerInfo => ({
    id: 'c',
    name: 'C',
    agentUrl,
    vncUrl,
    status: 'running',
  });

  const model = { id: 'claude-sonnet-4-20250514', name: 'Claude Sonnet 4' };

  beforeEach(() => localStorage.clear());
  afterEach(() => vi.unstubAllGlobals());

  it('hands out keys only for a secure destination', async () => {
    await expect(
      adapters.inference.getConfig(computer('http://remote.example.com'), model)
    ).rejects.toThrow(/must use https/);
    await expect(
      adapters.inference.getConfig(computer('http://localhost:8080'), model)
    ).resolves.toEqual({
      baseUrl: 'http://localhost:8080',
      env: { ANTHROPIC_API_KEY: 'secret' },
    });
  });

  it('does not save a computer with an unsafe URL', async () => {
    const add = adapters.computer.addCustomComputer!;
    await expect(
      add.call(adapters.computer, computer('http://remote.example.com'))
    ).rejects.toThrow(/must use https/);
    await expect(
      add.call(adapters.computer, computer('https://remote.example.com', 'javascript:alert(1)'))
    ).rejects.toThrow(/Invalid VNC URL/);
    expect(await adapters.computer.listComputers()).toEqual([]);
  });

  it('does not contact an insecure computer for a health check', async () => {
    const fetchMock = vi.fn();
    vi.stubGlobal('fetch', fetchMock);
    localStorage.setItem(
      'playground-custom-computers',
      JSON.stringify([computer('http://remote.example.com')])
    );
    await expect(adapters.computer.checkHealth!('c')).resolves.toBe(false);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('disallows redirects during health checks', async () => {
    const fetchMock = vi.fn().mockResolvedValue(new Response(null, { status: 200 }));
    vi.stubGlobal('fetch', fetchMock);
    localStorage.setItem(
      'playground-custom-computers',
      JSON.stringify([computer('https://remote.example.com')])
    );
    await expect(adapters.computer.checkHealth!('c')).resolves.toBe(true);
    expect(fetchMock).toHaveBeenCalledWith(
      'https://remote.example.com/health',
      expect.objectContaining({ method: 'GET', redirect: 'error' })
    );
  });
});

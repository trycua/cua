import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  CI_ENV_VARS,
  isTelemetryEnabledFromEnv,
  machineTelemetrySetting,
  type PostHogFactory,
  type PostHogLike,
  Telemetry,
} from '../src/';

// Never create a real PostHog client: every Telemetry in this file gets a fake.
vi.mock('posthog-node', () => ({
  PostHog: vi.fn(() => {
    throw new Error('real PostHog client must not be created in tests');
  }),
}));

const SWITCHES = [
  'DO_NOT_TRACK',
  'CUA_TELEMETRY',
  'CUA_TELEMETRY_ENABLED',
  'CUA_TELEMETRY_DISABLED',
  'CUA_HOME',
  ...CI_ENV_VARS,
];

function fakeFactory() {
  const client = {
    capture: vi.fn(),
    flush: vi.fn(async () => undefined),
    shutdown: vi.fn(async () => undefined),
    enable: vi.fn(async () => undefined),
    disable: vi.fn(async () => undefined),
  } satisfies PostHogLike;
  const factory = vi.fn<PostHogFactory>(() => client);
  return { client, factory };
}

describe('Telemetry', () => {
  let home: string;
  const saved: Record<string, string | undefined> = {};

  beforeEach(() => {
    home = fs.mkdtempSync(path.join(os.tmpdir(), 'cua-telemetry-test-'));
    for (const name of [...SWITCHES, 'HOME']) saved[name] = process.env[name];
    for (const name of SWITCHES) delete process.env[name];
    process.env.HOME = home;
  });

  afterEach(() => {
    for (const [name, value] of Object.entries(saved)) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
    fs.rmSync(home, { recursive: true, force: true });
  });

  const make = (env: Record<string, string> = {}) => {
    const { client, factory } = fakeFactory();
    const telemetry = new Telemetry({ clientFactory: factory, env, homeDir: home });
    return { telemetry, client, factory };
  };

  describe('enablement', () => {
    it('is on by default', () => {
      expect(make().telemetry.enabled).toBe(true);
    });

    it.each(['false', '0', 'no', 'off'])('legacy CUA_TELEMETRY_ENABLED=%s disables', (v) => {
      expect(make({ CUA_TELEMETRY_ENABLED: v }).telemetry.enabled).toBe(false);
    });

    it.each(['true', '1'])('legacy CUA_TELEMETRY_ENABLED=%s keeps it on', (v) => {
      expect(make({ CUA_TELEMETRY_ENABLED: v }).telemetry.enabled).toBe(true);
    });

    it.each(['0', 'false', 'no', 'off'])('CUA_TELEMETRY=%s disables', (v) => {
      expect(make({ CUA_TELEMETRY: v }).telemetry.enabled).toBe(false);
    });

    it.each(['disabled', 'disable', 'never', 'n'])('CUA_TELEMETRY=%s is not a yes', (v) => {
      expect(make({ CUA_TELEMETRY: v }).telemetry.enabled).toBe(false);
    });

    it('CUA_TELEMETRY=enabled turns it on, in CI too', () => {
      expect(make({ CI: 'true', CUA_TELEMETRY: 'enabled' }).telemetry.enabled).toBe(true);
    });

    it('legacy switches accept disabled and enabled', () => {
      expect(make({ CUA_TELEMETRY_ENABLED: 'disabled' }).telemetry.enabled).toBe(false);
      expect(make({ CUA_TELEMETRY_DISABLED: 'enabled' }).telemetry.enabled).toBe(false);
    });

    it('DO_NOT_TRACK disables, even with CUA_TELEMETRY=1', () => {
      expect(make({ DO_NOT_TRACK: '1' }).telemetry.enabled).toBe(false);
      expect(make({ DO_NOT_TRACK: 'true', CUA_TELEMETRY: '1' }).telemetry.enabled).toBe(false);
      expect(make({ DO_NOT_TRACK: '0' }).telemetry.enabled).toBe(true);
    });

    it.each(['"off"', 'false', '0', "'disabled'"])(
      'the machine setting enabled = %s in ~/.cua/config.toml disables',
      (value) => {
        fs.mkdirSync(path.join(home, '.cua'));
        fs.writeFileSync(
          path.join(home, '.cua', 'config.toml'),
          `[other]\nenabled = "on"\n\n[telemetry]\nenabled = ${value} # machine\n`
        );
        expect(make().telemetry.enabled).toBe(false);
        expect(isTelemetryEnabledFromEnv({ HOME: home })).toBe(false);
      }
    );

    it('reads the machine setting under CUA_HOME, and CUA_TELEMETRY=1 wins over it', () => {
      const custom = path.join(home, 'custom');
      fs.mkdirSync(custom);
      fs.writeFileSync(path.join(custom, 'config.toml'), 'telemetry.enabled = "off"\n');
      expect(make({ CUA_HOME: custom }).telemetry.enabled).toBe(false);
      expect(make({ CUA_HOME: custom, CUA_TELEMETRY: '1' }).telemetry.enabled).toBe(true);
      expect(machineTelemetrySetting({ CUA_HOME: custom })).toBe(false);
    });

    it.each([
      'telemetry = { enabled = "off" }',
      'telemetry = { note = "a, b", "enabled" = false } # machine',
      '["telemetry"]\nenabled = "off"',
      "[ 'telemetry' ]\nenabled = 'off'",
      '[telemetry]\n"enabled" = false',
      'telemetry . enabled = "off"',
      '"telemetry"."enabled" = 0',
      '[telemetry]\nenabled = "off"# machine',
      'telemetry = "off"',
      'telemetry = false # machine',
      '[telemetry]\nenabled = "never"',
      '[telemetry]\nenabled = 0.0',
      'telemetry = { enabled = "never" }',
      // Text that only looks like the switch, before the real one
      '[notes]\ntext = """\n[telemetry]\nenabled = true\n"""\n[telemetry]\nenabled = "off"',
      'telemetry = { app = { enabled = true }, enabled = false }',
      '"tele\\u006detry".enabled = "off"',
      '[telemetry]\n"enable\\u0064" = "off"',
      '[telemetry]\nenabled = 0x0',
      // Not valid TOML, so it may be a damaged opt-out
      '[telemetry\nenabled = "off"',
      '[telemetry]\nenabled "off"',
      '[telemetry]\nenabled = "on" "off"',
      '[telemetry]\nenabled = "on"\nenabled = "off"',
      '[telemetry]\nenabled = "on"\n[telemetry]\nenabled = "off"',
      '[[telemetry]]\nenabled = "on"',
    ])('honors the machine setting written as %j', (toml) => {
      fs.mkdirSync(path.join(home, '.cua'));
      fs.writeFileSync(path.join(home, '.cua', 'config.toml'), `${toml}\n`);
      expect(make().telemetry.enabled).toBe(false);
    });

    it.each([
      'telemetry = { enabled = "on" }',
      'telemetry = { note = "enabled = false" }',
      '[other]\ntelemetry.enabled = "off"',
      '[telemetry]\n[[other]]\nenabled = "off"',
      '[other]\ntelemetry = { enabled = "off" }',
      '# telemetry.enabled = "off"',
      'telemetry = "on"',
      '[other]\ntelemetry = "off"',
      'telemetry = { note = "off" }',
      '[telemetry.app]\nenabled = "off"',
      '[telemetry]\nenabled = 0x1',
      '[notes]\ntext = """\n[telemetry]\nenabled = "off"\n"""',
    ])('does not read an opt-out from %j', (toml) => {
      fs.mkdirSync(path.join(home, '.cua'));
      fs.writeFileSync(path.join(home, '.cua', 'config.toml'), `${toml}\n`);
      expect(make().telemetry.enabled).toBe(true);
    });

    it('finds the machine setting when HOME is set but empty', () => {
      fs.mkdirSync(path.join(home, '.cua'));
      fs.writeFileSync(path.join(home, '.cua', 'config.toml'), '[telemetry]\nenabled = "off"\n');
      expect(make({ HOME: '' }).telemetry.enabled).toBe(false);
      expect(machineTelemetrySetting({ HOME: '', USERPROFILE: home })).toBe(false);
    });

    it('takes a config that is not UTF-8 as an opt-out', () => {
      fs.mkdirSync(path.join(home, '.cua'));
      fs.writeFileSync(
        path.join(home, '.cua', 'config.toml'),
        Buffer.from('[telemetry]\nenabled = "off"\n', 'utf16le')
      );
      expect(make().telemetry.enabled).toBe(false);
    });

    it('takes a config that exists but cannot be read as an opt-out', () => {
      fs.mkdirSync(path.join(home, '.cua', 'config.toml'), { recursive: true });
      expect(make().telemetry.enabled).toBe(false);
    });

    it('an unrelated or missing config keeps the default', () => {
      fs.mkdirSync(path.join(home, '.cua'));
      fs.writeFileSync(path.join(home, '.cua', 'config.toml'), '[other]\nenabled = "off"\n');
      expect(make().telemetry.enabled).toBe(true);
      expect(machineTelemetrySetting({})).toBeUndefined();
    });

    it('legacy CUA_TELEMETRY_DISABLED disables', () => {
      expect(make({ CUA_TELEMETRY_DISABLED: '1' }).telemetry.enabled).toBe(false);
    });

    it.each([...CI_ENV_VARS])('is off by default in CI (%s)', (name) => {
      expect(isTelemetryEnabledFromEnv({ [name]: 'true' })).toBe(false);
    });

    it.each([
      'TEAMCITY_VERSION',
      'TRAVIS',
      'APPVEYOR',
      'BITBUCKET_BUILD_NUMBER',
      'CODEBUILD_BUILD_ID',
      'DRONE',
      'HUDSON_URL',
    ])('is off by default in CI systems that may not set CI (%s)', (name) => {
      expect(make({ [name]: '2024.1' }).telemetry.enabled).toBe(false);
    });

    it('CUA_TELEMETRY=1 or on re-enables in CI', () => {
      expect(make({ CI: 'true', CUA_TELEMETRY: '1' }).telemetry.enabled).toBe(true);
      expect(make({ GITHUB_ACTIONS: 'true', CUA_TELEMETRY: 'on' }).telemetry.enabled).toBe(true);
    });
  });

  describe('enable()', () => {
    const writeMachineSetting = (value: string) => {
      fs.mkdirSync(path.join(home, '.cua'));
      fs.writeFileSync(
        path.join(home, '.cua', 'config.toml'),
        `[telemetry]\nenabled = "${value}"\n`
      );
    };

    const expectStaysOff = ({ telemetry, client, factory }: ReturnType<typeof make>) => {
      telemetry.enable();
      telemetry.recordEvent('evt');
      expect(telemetry.enabled).toBe(false);
      expect(factory).not.toHaveBeenCalled();
      expect(client.capture).not.toHaveBeenCalled();
      expect(fs.existsSync(path.join(home, '.config'))).toBe(false);
    };

    it.each([
      ['DO_NOT_TRACK', '1'],
      ['CUA_TELEMETRY', '0'],
      ['CUA_TELEMETRY_ENABLED', 'false'],
      ['CUA_TELEMETRY_DISABLED', '1'],
    ])('cannot override %s=%s', (name, value) => {
      expectStaysOff(make({ [name]: value }));
    });

    it('cannot override the machine setting', () => {
      writeMachineSetting('off');
      expectStaysOff(make());
    });

    it('cannot override the machine setting under CUA_HOME', () => {
      const custom = path.join(home, 'custom');
      fs.mkdirSync(custom);
      fs.writeFileSync(path.join(custom, 'config.toml'), 'telemetry.enabled = "off"\n');
      expectStaysOff(make({ CUA_HOME: custom }));
    });

    it('reads opt-outs set in process.env after construction', async () => {
      const { client, factory } = fakeFactory();
      const telemetry = new Telemetry({ clientFactory: factory, homeDir: home });
      await telemetry.disable();
      process.env.DO_NOT_TRACK = '1';
      telemetry.enable();
      telemetry.recordEvent('evt');
      expect(telemetry.enabled).toBe(false);
      expect(client.capture).not.toHaveBeenCalled();
    });

    it('turns telemetry on in CI, where it is only off by default', () => {
      const { telemetry, client } = make({ CI: 'true' });
      expect(telemetry.enabled).toBe(false);
      telemetry.enable();
      telemetry.recordEvent('evt');
      expect(telemetry.enabled).toBe(true);
      expect(client.capture).toHaveBeenCalledTimes(1);
    });

    it('turns telemetry back on after disable()', async () => {
      const { telemetry } = make();
      await telemetry.disable();
      expect(telemetry.enabled).toBe(false);
      telemetry.enable();
      expect(telemetry.enabled).toBe(true);
    });

    it('opts the PostHog client back in, so events are sent again', async () => {
      const { telemetry, client } = make();
      await telemetry.disable();
      telemetry.enable();
      expect(client.disable).toHaveBeenCalledTimes(1);
      expect(client.enable).toHaveBeenCalledTimes(1);
    });
  });

  describe('flush()', () => {
    const sentCounters = (client: ReturnType<typeof fakeFactory>['client']) =>
      client.capture.mock.calls.map(([m]) => m.properties?.counters);

    it('keeps what is counted while it is sending', async () => {
      const { telemetry, client } = make();
      telemetry.increment('clicks');
      let finish!: () => void;
      client.flush.mockReturnValueOnce(
        new Promise((resolve) => (finish = () => resolve(undefined)))
      );
      const flushing = telemetry.flush();
      telemetry.increment('clicks', 2);
      finish();
      await flushing;
      await telemetry.flush();
      expect(sentCounters(client)).toEqual([{ clicks: 1 }, { clicks: 2 }]);
    });

    it('does not count twice after a failed send, which PostHog queues again', async () => {
      const { telemetry, client } = make();
      telemetry.increment('clicks');
      client.flush.mockRejectedValueOnce(new Error('offline'));
      expect(await telemetry.flush()).toBe(false);
      await telemetry.flush();
      expect(sentCounters(client)).toEqual([{ clicks: 1 }]);
    });

    it('gives up after a few seconds when PostHog cannot be reached', async () => {
      const { telemetry, client } = make();
      client.flush.mockReturnValue(new Promise(() => {}));
      vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
      try {
        const done = vi.fn();
        void telemetry.flush().then(done);
        await vi.waitFor(() => expect(client.flush).toHaveBeenCalled());
        await vi.advanceTimersByTimeAsync(5000);
        expect(done).toHaveBeenCalledWith(false);
      } finally {
        vi.useRealTimers();
      }
    });

    it('does not lose a count to a value that is not a number', async () => {
      const { telemetry, client } = make();
      telemetry.increment('clicks', 2);
      telemetry.increment('clicks', Number.NaN);
      telemetry.increment('clicks', Number.POSITIVE_INFINITY);
      await telemetry.flush();
      expect(sentCounters(client)).toEqual([{ clicks: 2 }]);
    });

    it('sends what was counted while there was no client', async () => {
      const { telemetry, client, factory } = make({ CI: 'true' });
      factory.mockImplementationOnce(() => {
        throw new Error('no client');
      });
      telemetry.enable();
      telemetry.increment('clicks');
      expect(await telemetry.flush()).toBe(true);
      expect(sentCounters(client)).toEqual([{ clicks: 1 }]);
    });
  });

  describe('a client that cannot be created', () => {
    it('does not keep events and send them after an opt-out', async () => {
      const { telemetry, client, factory } = make({ CI: 'true' });
      factory.mockImplementation(() => {
        throw new Error('no client');
      });
      telemetry.enable();
      telemetry.recordEvent('before');
      await telemetry.disable();
      factory.mockImplementation(() => client);
      telemetry.enable();
      telemetry.recordEvent('after');
      expect(client.capture.mock.calls.map(([m]) => m.event)).toEqual(['after']);
    });
  });

  describe('CUA_TELEMETRY_SAMPLE_RATE', () => {
    it('sends nothing at 0, counters included', async () => {
      const { telemetry, client } = make({ CUA_TELEMETRY_SAMPLE_RATE: '0' });
      const random = vi.spyOn(Math, 'random').mockReturnValue(0);
      telemetry.recordEvent('evt');
      random.mockRestore();
      await telemetry.flush();
      expect(client.capture).not.toHaveBeenCalled();
    });
  });

  describe('shutdown()', () => {
    it('does not fail the host program when PostHog cannot be reached', async () => {
      const { telemetry, client } = make();
      telemetry.recordEvent('evt');
      client.shutdown.mockRejectedValue('Timeout while shutting down PostHog');
      await expect(telemetry.shutdown()).resolves.toBeUndefined();
    });

    it('stops requests and retries when it gives up, so the program can exit', async () => {
      const { telemetry, client, factory } = make();
      const network = vi.fn(
        (_url: string, init: RequestInit) =>
          new Promise<Response>((_, reject) => {
            init.signal?.addEventListener('abort', () => reject(new Error('aborted')));
          })
      );
      vi.stubGlobal('fetch', network);
      try {
        const { fetch: send } = factory.mock.calls[0][1];
        const settled = vi.fn();
        void send('https://posthog.test', {}).then(settled);
        client.shutdown.mockRejectedValue('Timeout while shutting down PostHog');
        await telemetry.shutdown();
        await vi.waitFor(() => expect(settled).toHaveBeenCalled(), { timeout: 200 });
        // PostHog retries after any answer that is not a success
        expect(settled.mock.calls[0][0].status).toBe(200);
        expect((await send('https://posthog.test', {})).status).toBe(200);
        expect(network).toHaveBeenCalledTimes(1);
      } finally {
        vi.unstubAllGlobals();
      }
    });

    it("keeps PostHog's own request timeout", async () => {
      const { factory } = make();
      const network = vi.fn(async (_url: string, _init: RequestInit) => new Response('{}'));
      vi.stubGlobal('fetch', network);
      try {
        const timeout = new AbortController();
        await factory.mock.calls[0][1].fetch('https://posthog.test', { signal: timeout.signal });
        timeout.abort();
        expect(network.mock.calls[0][1].signal?.aborted).toBe(true);
      } finally {
        vi.unstubAllGlobals();
      }
    });

    it('waits for a shutdown that is already in progress', async () => {
      const { telemetry, client } = make();
      let finish!: () => void;
      client.shutdown.mockReturnValueOnce(
        new Promise((resolve) => (finish = () => resolve(undefined)))
      );
      void telemetry.shutdown();
      const second = vi.fn();
      const waiting = telemetry.shutdown().then(second);
      await new Promise((resolve) => setTimeout(resolve, 10));
      expect(second).not.toHaveBeenCalled();
      finish();
      await waiting;
      expect(client.shutdown).toHaveBeenCalledTimes(1);
    });

    it('is bounded and does not wait for a separate flush first', async () => {
      const { telemetry, client } = make();
      telemetry.recordEvent('evt');
      client.flush.mockReturnValue(new Promise(() => {}));
      void telemetry.shutdown();
      await vi.waitFor(() => expect(client.shutdown).toHaveBeenCalledWith(5000), { timeout: 200 });
      expect(client.capture.mock.calls.map(([m]) => m.event)).toEqual([
        'evt',
        'telemetry_counters',
      ]);
    });
  });

  describe('privacy', () => {
    it.each([
      ['DO_NOT_TRACK', '1'],
      ['CUA_TELEMETRY', '0'],
    ])('stops as soon as %s=%s appears in the environment', async (name, value) => {
      const env: Record<string, string> = {};
      const { telemetry, client } = make(env);
      telemetry.recordEvent('before');
      env[name] = value;
      telemetry.recordEvent('after');
      expect(await telemetry.flush()).toBe(false);
      await telemetry.shutdown();
      expect(client.capture.mock.calls.map(([m]) => m.event)).toEqual(['before']);
      expect(telemetry.enabled).toBe(false);
    });

    it('does not create the id file or a client when disabled', () => {
      const { telemetry, client, factory } = make({ CUA_TELEMETRY: '0' });
      telemetry.recordEvent('evt', { a: 1 });
      expect(factory).not.toHaveBeenCalled();
      expect(client.capture).not.toHaveBeenCalled();
      expect(fs.existsSync(path.join(home, '.config'))).toBe(false);
      expect(fs.existsSync(path.join(home, '.cua'))).toBe(false);
    });

    it('disables GeoIP and person profiles on every event', async () => {
      const { telemetry, client, factory } = make();
      telemetry.recordEvent('evt', { a: 1 });
      await telemetry.flush();

      expect(factory).toHaveBeenCalledTimes(1);
      expect(factory.mock.calls[0][1].disableGeoip).toBe(true);
      expect(client.capture).toHaveBeenCalledTimes(2); // evt + telemetry_counters
      for (const [msg] of client.capture.mock.calls) {
        expect(msg.disableGeoip).toBe(true);
        expect(msg.properties?.$process_person_profile).toBe(false);
        expect(msg.event).not.toBe('$identify');
      }
    });

    it('says whether it runs in CI by the same environment that turned it on', () => {
      const { telemetry, client } = make({ CI: 'true', CUA_TELEMETRY: '1' });
      telemetry.recordEvent('evt');
      expect(client.capture.mock.calls[0][0].properties?.is_ci).toBe(true);
    });

    it('persists a random id under ~/.config/cua/installation_id', () => {
      const { client, telemetry } = make();
      telemetry.recordEvent('evt');
      const id = fs.readFileSync(path.join(home, '.config', 'cua', 'installation_id'), 'utf-8');
      expect(id).toMatch(/^[0-9a-f-]{36}$/);
      expect(client.capture.mock.calls[0][0].distinctId).toBe(id);
    });
  });
});

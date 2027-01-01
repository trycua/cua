// Programs that start together share one installation id.
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { type PostHogLike, Telemetry } from '../src/';

const OTHER_ID = '11111111-2222-4333-8444-555555555555';
const hooks = vi.hoisted(() => ({
  afterMkdir: () => {},
  linkSync: undefined as undefined | (() => void),
}));

vi.mock('node:fs', async (original) => {
  const real = await original<typeof import('node:fs')>();
  return {
    ...real,
    mkdirSync: (...args: Parameters<typeof real.mkdirSync>) => {
      const result = real.mkdirSync(...args);
      hooks.afterMkdir();
      return result;
    },
    linkSync: (...args: Parameters<typeof real.linkSync>) =>
      hooks.linkSync ? hooks.linkSync() : real.linkSync(...args),
  };
});

let home: string;
let idDir: string;
let idFile: string;

beforeEach(() => {
  home = fs.mkdtempSync(path.join(os.tmpdir(), 'cua-telemetry-test-'));
  idDir = path.join(home, '.config', 'cua');
  idFile = path.join(idDir, 'installation_id');
});

afterEach(() => {
  hooks.afterMkdir = () => {};
  hooks.linkSync = undefined;
  fs.rmSync(home, { recursive: true, force: true });
});

function usedId(): string {
  const capture = vi.fn();
  const clientFactory = () => ({ capture }) as unknown as PostHogLike;
  new Telemetry({ env: {}, homeDir: home, clientFactory }).recordEvent('evt');
  return capture.mock.calls[0][0].distinctId;
}

const noHardLinks = () => {
  throw new Error('EPERM: operation not permitted, link');
};

it.each([
  ['', undefined],
  [' without hard links', noHardLinks],
])('uses the id that another program stored meanwhile%s', (_name, linkSync) => {
  hooks.linkSync = linkSync;
  // The other program is between our look for the file and our write
  hooks.afterMkdir = () => fs.writeFileSync(idFile, OTHER_ID);
  expect(usedId()).toBe(OTHER_ID);
  expect(fs.readFileSync(idFile, 'utf-8')).toBe(OTHER_ID);
  expect(fs.readdirSync(idDir)).toEqual(['installation_id']);
});

it.each([
  ['', undefined],
  [' without hard links', noHardLinks],
])('stores a new id, also over an empty file%s', (_name, linkSync) => {
  hooks.linkSync = linkSync;
  hooks.afterMkdir = () => fs.writeFileSync(idFile, '');
  const id = usedId();
  expect(fs.readFileSync(idFile, 'utf-8')).toBe(id);
  expect(usedId()).toBe(id);
  expect(fs.readdirSync(idDir)).toEqual(['installation_id']);
});

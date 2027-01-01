// Run the real playground server and send it raw request targets: a bad URL
// must get an error response, not stop the process.
import { type ChildProcess, spawn } from 'node:child_process';
import { once } from 'node:events';
import { request } from 'node:http';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { afterAll, beforeAll, expect, it } from 'vitest';

const script = fileURLToPath(new URL('../playground/serve.mjs', import.meta.url));
let server: ChildProcess;
let port: number;

beforeAll(async () => {
  const child = spawn(process.execPath, [script], {
    env: { ...process.env, HOST: '127.0.0.1', PORT: '0' },
    stdio: ['ignore', 'pipe', 'ignore'],
  });
  server = child;
  const [line] = (await once(createInterface(child.stdout), 'line')) as [string];
  port = Number(/:(\d+)\/playground\/$/.exec(line)?.[1]);
});

afterAll(() => {
  server.kill();
});

// `path` is sent as is; fetch() would normalize it first.
const get = (path: string) =>
  new Promise<{ status?: number; body: string }>((resolve, reject) => {
    request({ host: '127.0.0.1', port, path, agent: false }, (res) => {
      let body = '';
      res.setEncoding('utf8');
      res.on('data', (chunk) => (body += chunk));
      res.on('end', () => resolve({ status: res.statusCode, body }));
      res.on('error', reject);
    })
      .on('error', reject)
      .end();
  });

it('serves the playground', async () => {
  const { status, body } = await get('/');
  expect(status).toBe(200);
  expect(body).toContain('<html');
  expect((await get('/missing.js')).status).toBe(404);
});

it.each(['/%E0%A4%A', '/%', '/%ff', '//', 'http://['])(
  'answers 400 to the malformed URL %s and keeps running',
  async (path) => {
    expect((await get(path)).status).toBe(400);
    expect((await get('/')).status).toBe(200);
  }
);

it.each([
  ['/../core/package.json', 404],
  ['/%2e%2e/core/package.json', 404],
  ['/..%2fcore%2fpackage.json', 403],
  ['/%2e%2e%2fcore/package.json', 403],
  ['/playground/..%2f..%2fcore/package.json', 403],
  ['/..%2fcursor-motion-other/file', 403],
  ['/node_modules/vite/package.json', 403],
  ['/package.json%00', 404],
])('does not serve %s', async (path, status) => {
  expect((await get(path)).status).toBe(status);
});

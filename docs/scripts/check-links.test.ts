import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import * as path from 'node:path';
import test from 'node:test';
import { readFileFromPath } from 'next-validate-link';
import { hygieneFailures } from './check-hygiene';
import { buildScannedUrls, checkExternalUrl, checkLinks, pathToUrl } from './check-links';

const fixtures = path.join(__dirname, 'fixtures/link-checks');
const docs = path.resolve(__dirname, '..');

async function readFixture(name: string) {
  return readFileFromPath(path.join(fixtures, `${name}.mdx`), () => `/${name}`);
}

test('inventories Fumadocs heading IDs and literal MDX anchors', async () => {
  const file = await readFixture('headings');
  const scanned = await buildScannedUrls([file]);
  assert.deepEqual(scanned.urls.get('/headings')?.hashes, [
    'lume-set',
    'native-wayland-background-keyboard-input-is-focus-bound',
    'run-lume-set-with-care',
    'repeat',
    'repeat-1',
    'repeat-1-1',
    'stable-id',
    'custom-heading',
    'explicit-section',
    'inline-anchor',
  ]);
});

test('valid fragments and existing URL exceptions continue passing', async () => {
  const files = await Promise.all(['headings', 'empty', 'valid'].map(readFixture));
  const scanned = await buildScannedUrls(files);
  assert.deepEqual(scanned.urls.get('/empty')?.hashes, []);
  assert.deepEqual(await checkLinks(files, scanned), []);
});

test('rejects obsolete, missing, and non-rendered fragments with source locations', async () => {
  const files = await Promise.all(['headings', 'empty', 'invalid'].map(readFixture));
  const results = await checkLinks(files, await buildScannedUrls(files));
  assert.equal(results.length, 1);
  assert.equal(results[0].file, path.join(fixtures, 'invalid.mdx'));
  assert.deepEqual(
    results[0].errors.map(({ url, line, column, reason }) => [url, line, column, reason]),
    [
      ['/headings#set', 1, 1, 'invalid-fragment'],
      ['/headings#native-wayland-apps-cant-receive-synthetic-keystrokes', 2, 1, 'invalid-fragment'],
      ['/headings#repeat-2', 3, 1, 'invalid-fragment'],
      ['/headings#custom-heading-stable-id', 4, 1, 'invalid-fragment'],
      ['/headings#fixture-title-is-not-an-anchor', 5, 1, 'invalid-fragment'],
      ['/headings#fenced-heading', 6, 1, 'invalid-fragment'],
      ['/headings#fenced-anchor', 7, 1, 'invalid-fragment'],
      ['/empty#missing', 8, 1, 'invalid-fragment'],
      ['/invalid#missing', 9, 1, 'invalid-fragment'],
      ['/missing-page#section', 10, 1, 'not-found'],
    ]
  );
});

test('maps docs paths consistently for absolute paths and nested index pages', () => {
  assert.equal(pathToUrl('content/docs/index.mdx'), '/');
  assert.equal(pathToUrl('content/docs/lume/reference/cli.mdx'), '/lume/reference/cli');
  assert.equal(
    pathToUrl(path.join(docs, 'content/docs/reference/lume/index.mdx')),
    '/reference/lume'
  );
});

test('preserves root-page fragments rather than replacing them with an unchecked root', async () => {
  const file = { ...(await readFixture('headings')), url: '/' };
  const scanned = await buildScannedUrls([file]);
  assert.ok(scanned.urls.get('/')?.hashes?.includes('lume-set'));
  const source = {
    path: path.join(fixtures, 'root-links.mdx'),
    url: '/root-links',
    content: '[Good](/#lume-set)\n[Bad](/#missing)',
  };
  const results = await checkLinks([source], scanned);
  assert.deepEqual(
    results[0].errors.map(({ url, reason }) => [url, reason]),
    [['/#missing', 'invalid-fragment']]
  );
});

test('checks component links, link definitions and static files, not only inline links', async () => {
  const headings = await readFixture('headings');
  const scanned = await buildScannedUrls([headings]);
  const source = {
    path: path.join(fixtures, 'components.mdx'),
    url: '/components',
    content: [
      '<Card title="Good" href="/headings#lume-set" />',
      '<Card title="Gone" href="/missing-card" />',
      '',
      'See [the old page][old] and <a href="/headings#gone">this</a>.',
      '',
      '[old]: /missing-definition',
      '',
      '![Good](/img/cua-logo-accent.svg)',
      '',
      '![Gone](/img/missing.svg)',
      '',
      '<VideoDemo src="/videos/missing.mp4" poster="https://example.com/poster.jpg" />',
    ].join('\n'),
  };
  const results = await checkLinks([source], scanned);
  assert.deepEqual(results[0]?.errors.map(({ url, reason }) => [url, reason]).sort(), [
    ['/headings#gone', 'invalid-fragment'],
    ['/img/missing.svg', 'not-found'],
    ['/missing-card', 'not-found'],
    ['/missing-definition', 'not-found'],
    ['/videos/missing.mp4', 'not-found'],
  ]);
});

test('an external host that never answers fails instead of hanging the check', async () => {
  const server = createServer(() => {});
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  try {
    const { port } = server.address() as AddressInfo;
    const result = await checkExternalUrl(new URL(`http://127.0.0.1:${port}/`), 100);
    assert.equal(result.success, false);
  } finally {
    server.closeAllConnections();
    server.close();
  }
});

test('a shorter or labelled fence inside a code block does not hide a body H1', () => {
  const page = ['````md', '```bash', 'echo hi', '````', '# Duplicate title'].join('\n');
  assert.deepEqual(hygieneFailures('page.mdx', page), [
    'page.mdx:5: body-level H1 duplicates the renderer-owned frontmatter title: # Duplicate title',
  ]);
  assert.deepEqual(hygieneFailures('page.mdx', '```bash\n# a comment\n```\nText'), []);
});

// The Cua SDK tree: entry pages link to real routes, and every removed slug
// redirects to the page that replaced it.
import assert from 'node:assert/strict';
import { access, readFile } from 'node:fs/promises';
import path from 'node:path';
import test from 'node:test';

const docs = path.resolve(__dirname, '..');
const content = path.join(docs, 'content/docs');

async function routeExists(url: string): Promise<boolean> {
  const relative = url.replace(/^\//, '').replace(/#.*$/, '');
  for (const candidate of [`${relative}.mdx`, path.join(relative, 'index.mdx')]) {
    try {
      await access(path.join(content, candidate));
      return true;
    } catch {}
  }
  return false;
}

test('entry pages link only to existing routes', async () => {
  for (const page of [
    'cua-sdk/index.mdx',
    'cua-sdk/quickstart.mdx',
    'cua-sdk/guides/local-runtimes.mdx',
    'cua-sdk/guides/cua-cloud-ended.mdx',
  ]) {
    const body = await readFile(path.join(content, page), 'utf8');
    const urls = [...body.matchAll(/\[[^\]]+\]\((\/[^)]+)\)/g)].map((match) => match[1]);
    assert.ok(urls.length > 0, `${page} should provide next steps`);
    for (const url of urls) {
      assert.equal(await routeExists(url), true, `${page} points to missing ${url}`);
    }
  }
});

test('removed Sandbox and Fleet pages redirect to the page that replaced them', async () => {
  const { redirects } = JSON.parse(await readFile(path.join(content, 'redirects.json'), 'utf8'));
  const expected: Record<string, string> = {
    'cua-sdk/guides/choose-an-image': 'cua-sdk/guides/images',
    'cua-sdk/guides/mcp': 'cua-sdk/guides/services',
    'cua-sdk/guides/control-the-desktop-with-cua-driver': 'cua-sdk/guides/desktop',
    'cua-sdk/guides/set-up-fleet-credentials': 'cua-sdk/guides/cua-cloud-ended',
    'cua-sdk/guides/cloud': 'cua-sdk/guides/cua-cloud-ended',
    'cua-sdk/guides/examples/minecraft': 'cua-sdk/guides/agent-frameworks',
    'cua-sdk/concepts/architecture': 'cua-sdk/concepts/how-sandboxes-work',
    'fleets': 'cua-sdk/guides/cua-cloud-ended',
    'fleets/concepts/pools-claims-and-guest-services': 'cua-sdk/guides/cua-cloud-ended',
    'fleets/guides/claim-a-sandbox': 'cua-sdk/guides/cua-cloud-ended',
    'fleets/guides/images': 'cua-sdk/guides/images',
    'fleets/guides/sidecars': 'cua-sdk/guides/services',
    'fleets/guides/claim-secrets': 'cua-sdk/guides/services',
  };
  for (const [from, to] of Object.entries(expected)) {
    assert.equal(redirects[from], to, from);
    assert.equal(await routeExists(`/${to}`), true, to);
  }
});

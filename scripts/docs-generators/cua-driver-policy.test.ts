import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { extractDocumentation, resolveDriverBinary, type DumpDocsOutput } from './cua-driver';

test('the docs list every tool, whatever the host policy limits', (t) => {
  const directory = mkdtempSync(join(tmpdir(), 'cua-docs-policy-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const policy = join(directory, 'policy.yaml');
  const content = 'desktop: false\ndisabled_tools: [list_windows]\n';
  writeFileSync(policy, content);
  const binary = resolveDriverBinary();
  const environment = {
    ...process.env,
    CUA_DRIVER_POLICY_FILE: policy,
    CUA_DRIVER_MANAGED_POLICY_FILE: policy,
  };
  const limited: DumpDocsOutput = JSON.parse(
    execFileSync(binary, ['dump-docs', '--type', 'all'], { encoding: 'utf8', env: environment })
  );
  const complete = extractDocumentation(binary, environment);
  assert.deepEqual(
    complete.mcp.tools.map((tool) => tool.name),
    ['apps', 'computer', 'browser']
  );
  assert.deepEqual(limited.mcp, complete.mcp);
  assert.equal(readFileSync(policy, 'utf8'), content);
  assert.equal(environment.CUA_DRIVER_POLICY_FILE, policy);
  assert.equal(environment.CUA_DRIVER_MANAGED_POLICY_FILE, policy);
});

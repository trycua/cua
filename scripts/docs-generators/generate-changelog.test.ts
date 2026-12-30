import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { test } from 'node:test';

const SCRIPT = path.join(__dirname, 'generate-changelog.ts');
// Legal in a git tag, and special to a shell.
const TAG = 'lume-v1.0.0-"$HOME"';

/** Run `--check --sdk=lume` with a fake gh; `list` and `view` are its shell bodies. */
function check(list: string, view: string) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'changelog-test-'));
  try {
    const log = path.join(dir, 'views');
    fs.writeFileSync(log, '');
    fs.writeFileSync(
      path.join(dir, 'gh'),
      `#!/bin/sh\nif [ "$2" = list ]; then ${list}; exit; fi\nfor last; do :; done\nprintf '%s\\n' "$last" >>'${log}'\n${view}\n`,
      { mode: 0o755 }
    );
    const run = spawnSync(
      process.execPath,
      [...process.execArgv.filter((a) => a !== '--test'), SCRIPT, '--check', '--sdk=lume'],
      {
        encoding: 'utf-8',
        env: {
          ...process.env,
          PATH: `${dir}${path.delimiter}${process.env.PATH}`,
          NODE_TEST_CONTEXT: '',
        },
      }
    );
    return { ...run, views: fs.readFileSync(log, 'utf-8').split('\n').filter(Boolean) };
  } finally {
    fs.rmSync(dir, { recursive: true });
  }
}

const release = {
  tagName: TAG,
  name: 'x',
  publishedAt: '2026-01-01T00:00:00Z',
  isDraft: false,
  isPrerelease: false,
};
const listOne = `printf '%s' '${JSON.stringify([release])}'`;

test('a failed release list fails the check', () => {
  const run = check('exit 1', 'exit 1');
  assert.notEqual(run.status, 0, run.stdout);
});

test('a failed release body fails instead of reading as an empty release', () => {
  const run = check(listOne, 'exit 1');
  assert.notEqual(run.status, 0);
  assert.doesNotMatch(run.stderr, /changelog (is out of sync|does not exist)/);
});

test('a tag name reaches gh as data', () => {
  assert.deepEqual(check(listOne, `echo '{"body":"* fix"}'`).views, [TAG]);
});

test('releases past the first 500 are kept', () => {
  // Like gh, print at most --limit releases: 600 other ones, then the oldest, lume's.
  const list = `node -e '
    const n = Number(process.argv[process.argv.indexOf("--limit") + 1]);
    const at = { name: "x", publishedAt: "2026-01-01T00:00:00Z", isDraft: false, isPrerelease: false };
    const all = Array.from({ length: 600 }, (_, i) => ({ ...at, tagName: "other-v0.0." + i }));
    all.push({ ...at, tagName: "lume-v0.0.1" });
    process.stdout.write(JSON.stringify(all.slice(0, n)));
  ' -- "$@"`;
  assert.deepEqual(check(list, `echo '{"body":"* fix"}'`).views, ['lume-v0.0.1']);
});

test('a release list cut off at the limit fails', () => {
  const list = `node -e '
    const n = Number(process.argv[process.argv.indexOf("--limit") + 1]);
    process.stdout.write(JSON.stringify(Array(n).fill({ tagName: "other-v1.0.0" })));
  ' -- "$@"`;
  const run = check(list, 'exit 1');
  assert.notEqual(run.status, 0, run.stdout);
  assert.match(run.stderr, /older ones may be missing/);
});

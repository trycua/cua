// Run the pinned engine over a real main -> release-head -> squash history.
require('../release_please_additional_paths.cjs');
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { Manifest } = require('release-please/build/src/manifest');
const { setLogger } = require('release-please/build/src/util/logger');

const root = path.resolve(__dirname, '../../..');
const config = JSON.parse(fs.readFileSync(path.join(root, 'release-please-config.json')));
const driver = 'libs/cua-driver';
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'driver-preview-'));
const git = (...args) => execFileSync('git', args, { cwd: tmp, encoding: 'utf8' }).trim();
const noop = () => {};
setLogger({ info: noop, debug: noop, trace: noop, warn: noop, error: noop });

function commit(file, text, message) {
  fs.writeFileSync(path.join(tmp, driver, 'rust', file), text);
  git('add', '.');
  git('commit', '-qm', message);
  return git('rev-parse', 'HEAD');
}

async function preview(previous, pin, releaseAs) {
  const tag = `cua-driver-rs-v${previous}`;
  const from = git('merge-base', tag, 'origin/main');
  process.env.RELEASE_PLEASE_FROM = from;
  process.env.RELEASE_PLEASE_TO = pin;
  const github = {
    repository: { owner: 'trycua', repo: 'cua', defaultBranch: 'main' },
    async getFileJson(file) {
      return file === 'release-please-config.json' ? config : { [driver]: previous };
    },
    async *releaseIterator() { yield { tagName: tag, sha: git('rev-parse', tag) }; },
    async *mergeCommitIterator(branch) {
      assert.equal(branch, 'main');
      for (const sha of git('rev-list', branch).split('\n')) {
        yield {
          sha,
          message: git('show', '-s', '--format=%B', sha),
          files: git('show', '--format=', '--name-only', sha).split('\n'),
        };
      }
    },
  };
  const manifest = await Manifest.fromManifest(github, 'main', undefined, undefined, {}, driver, releaseAs);
  assert.equal(manifest.lastReleaseSha, from);
  assert.equal(manifest.alwaysUpdate, true);
  const prs = await manifest.buildPullRequests();
  assert.equal(prs.length, 1);
  const [pr] = prs;
  assert.equal(pr.headRefName, 'release-please--branches--main--components--cua-driver-rs');
  const notes = execFileSync('python3', ['-c',
    'import json, sys, tag_driver_release as t; print(t.release_notes(json.load(sys.stdin), sys.argv[1]), end="")',
    pr.version.toString()], {
    cwd: path.join(root, '.github/scripts'), encoding: 'utf8',
    input: JSON.stringify({ title: pr.title.toString(), body: pr.body.toString() }),
  });
  assert.equal(notes, pr.body.notes());
  const changelog = pr.updates.find(update => update.path === driver + '/rust/CHANGELOG.md');
  const content = changelog.updater.updateContent('# Changelog\n');
  assert.ok(content.includes(pr.body.notes()));
  return { content, version: pr.version.toString() };
}

async function main() {
  git('init', '-q', '-b', 'main');
  git('config', 'user.name', 'CI');
  git('config', 'user.email', 'ci@example.com');
  git('config', 'commit.gpgsign', 'false');
  fs.mkdirSync(path.join(tmp, driver, 'rust'), { recursive: true });
  commit('VERSION', '1.0.0', 'chore(main): release cua-driver-rs 1.0.0');
  git('tag', 'cua-driver-rs-v1.0.0');
  const first = commit('driver.rs', 'one', 'fix(cua-driver): first shipped fix (#1)');
  git('switch', '-qc', 'release');
  commit('VERSION', '1.0.1', 'chore(main): release cua-driver-rs 1.0.1');
  git('tag', 'cua-driver-rs-v1.0.1');
  git('switch', '-q', 'main');
  commit('driver.rs', 'two', 'fix(cua-driver): between pin and squash (#2)');
  git('merge', '--squash', '-q', 'release');
  git('commit', '-qm', 'chore(main): release cua-driver-rs 1.0.1 (#3)');
  const next = commit('driver.rs', 'three', 'fix(cua-driver): next certified fix (#4)');
  commit('driver.rs', 'four', 'feat(cua-driver): unshipped feature (#5)');
  git('update-ref', 'refs/remotes/origin/main', 'main');

  const firstPr = await preview('1.0.0', first);
  assert.equal(firstPr.version, '1.0.1');
  assert.match(firstPr.content, /first shipped fix/);
  assert.doesNotMatch(firstPr.content, /between pin|next certified|unshipped/);
  const nextPr = await preview('1.0.1', next);
  assert.equal(process.env.RELEASE_PLEASE_FROM, first);
  assert.equal(nextPr.version, '1.0.2');
  assert.match(nextPr.content, /between pin and squash/);
  assert.match(nextPr.content, /next certified fix/);
  assert.doesNotMatch(nextPr.content, /first shipped|unshipped/);
  assert.equal((await preview('1.0.1', next, '2.0.0')).version, '2.0.0');
  await assert.rejects(preview('1.0.1', 'f'.repeat(40)), /RELEASE_PLEASE_TO.*not found/);

  delete process.env.RELEASE_PLEASE_TO;
  delete process.env.RELEASE_PLEASE_FROM;
  process.env.RELEASE_PLEASE_EXCLUDE_PATH = driver;
  const versions = JSON.parse(fs.readFileSync(path.join(root, '.release-please-manifest.json')));
  const baseline = 'c'.repeat(40);
  const automatic = await Manifest.fromManifest({
    repository: { owner: 'trycua', repo: 'cua', defaultBranch: 'main' },
    async getFileJson(file) { return JSON.parse(fs.readFileSync(path.join(root, file))); },
    async *releaseIterator() {
      for (const [pkg, version] of Object.entries(versions)) {
        yield { tagName: `${config.packages[pkg].component}-v${version}`, sha: baseline };
      }
    },
    async *mergeCommitIterator() {
      yield { sha: 'a'.repeat(40), message: 'fix(cua-driver): deferred', files: [driver + '/rust/driver.rs'] };
      yield { sha: 'b'.repeat(40), message: 'fix(lume): ready', files: ['libs/lume/Sources/main.swift'] };
      yield { sha: baseline, message: 'chore(main): release', files: [] };
    },
  }, 'main');
  assert.equal(automatic.repositoryConfig[driver], undefined);
  assert.ok(automatic.repositoryConfig[driver + '/rust/crates/cua-perception']);
  assert.equal(Object.keys(automatic.repositoryConfig).length, Object.keys(config.packages).length - 1);
  assert.deepEqual((await automatic.buildPullRequests()).map(pr => pr.headRefName),
    ['release-please--branches--main--components--lume']);

  // RELEASE_PLEASE_INCLUDE_PATHS scopes automatic runs to the selected paths
  // while keeping RELEASE_PLEASE_EXCLUDE_PATH enforced.
  process.env.RELEASE_PLEASE_INCLUDE_PATHS = 'libs/cua-bench, libs/cua-spacesd';
  const scopedGithub = {
    repository: { owner: 'trycua', repo: 'cua', defaultBranch: 'main' },
    async getFileJson(file) { return JSON.parse(fs.readFileSync(path.join(root, file))); },
    async *releaseIterator() {
      for (const [pkg, version] of Object.entries(versions)) {
        yield { tagName: `${config.packages[pkg].component}-v${version}`, sha: baseline };
      }
    },
    async *mergeCommitIterator() {
      yield { sha: 'd'.repeat(40), message: 'fix(bench): updated', files: ['libs/cua-bench/a.py'] };
      yield { sha: 'e'.repeat(40), message: 'fix(sdk): ignored', files: ['libs/cua/src/lib.rs'] };
      yield { sha: baseline, message: 'chore(main): release', files: [] };
    },
  };
  const scoped = await Manifest.fromManifest(scopedGithub, 'main');
  assert.deepEqual(Object.keys(scoped.repositoryConfig).sort(), ['libs/cua-bench', 'libs/cua-spacesd']);
  assert.deepEqual((await scoped.buildPullRequests()).map(pr => pr.headRefName),
    ['release-please--branches--main--components--bench']);

  // Exclude wins even if listed inside RELEASE_PLEASE_INCLUDE_PATHS.
  process.env.RELEASE_PLEASE_INCLUDE_PATHS = `${driver},libs/cua-bench`;
  const exclWins = await Manifest.fromManifest(scopedGithub, 'main');
  assert.deepEqual(Object.keys(exclWins.repositoryConfig), ['libs/cua-bench']);

  // Empty include list short-circuits without querying releases or commits.
  process.env.RELEASE_PLEASE_INCLUDE_PATHS = '';
  let releaseCalls = 0;
  const emptyScoped = await Manifest.fromManifest({
    ...scopedGithub,
    async *releaseIterator() { releaseCalls += 1; },
    async *mergeCommitIterator() { throw new Error('must not iterate commits'); },
  }, 'main');
  assert.deepEqual(await emptyScoped.buildPullRequests(), []);
  assert.equal(releaseCalls, 0);

  // Unknown include path fails closed.
  process.env.RELEASE_PLEASE_INCLUDE_PATHS = 'libs/does-not-exist';
  await assert.rejects(Manifest.fromManifest(scopedGithub, 'main'), /Unknown release path: libs\/does-not-exist/);
  delete process.env.RELEASE_PLEASE_INCLUDE_PATHS;
  console.log('Driver releases use exactly the certified range and leave later commits for the next release');
}

main().catch(error => { console.error(error); process.exitCode = 1; })
  .finally(() => fs.rmSync(tmp, { recursive: true, force: true }));

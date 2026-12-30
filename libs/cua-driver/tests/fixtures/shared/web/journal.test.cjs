const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { test } = require('node:test');
const { runInNewContext } = require('node:vm');

test('pixel-addressed controls stay within the first three grid rows', () => {
  const html = readFileSync(join(__dirname, 'index.html'), 'utf8');
  assert.match(html, /grid-template-columns:\s*repeat\(3,/);

  const gridStart = html.indexOf('<main class="harness-grid">');
  assert.notEqual(gridStart, -1, 'shared fixture grid exists');
  for (const id of [
    'txt-input',
    'keyboard-input',
    'drag-source',
    'drop-target',
    'scroll-tall',
    'click-target',
    'btn-open-child-window',
  ]) {
    const control = html.indexOf(`id="${id}"`, gridStart);
    assert.notEqual(control, -1, `${id} exists in the shared fixture grid`);
    const fieldsetCount = (html.slice(gridStart, control).match(/<fieldset>/g) || []).length;
    assert.ok(fieldsetCount <= 9, `${id} moved below the third grid row`);
  }
});

test('journal samples live scroll geometry without an event or DOM mutation', () => {
  const html = readFileSync(join(__dirname, 'index.html'), 'utf8');
  const source = html.match(/\(function startFixtureJournal\(\) \{[\s\S]*?\n  \}\)\(\);/);
  assert.ok(source, 'shared fixture journal exists');
  const scroll = { dataset: { cuaId: 'scroll-tall' }, textContent: 'contents', scrollTop: 208, clientHeight: 128 };
  const mirror = { dataset: { cuaId: 'lbl-scroll-offset' }, textContent: 'scroll_offset=104', scrollTop: 0, clientHeight: 16 };
  const field = { dataset: { cuaId: 'input' }, textContent: '', value: '42', checked: false, scrollTop: 0, clientHeight: 20 };
  const readonly = value => new Proxy(value, {
    get(target, key) {
      const result = target[key];
      return result && typeof result === 'object' ? readonly(result) : result;
    },
    set() { assert.fail('journal must not mutate DOM state'); },
    deleteProperty() { assert.fail('journal must not delete DOM state'); },
    defineProperty() { assert.fail('journal must not define DOM state'); },
  });
  const publications = [];
  const timers = [];
  let periodic;
  runInNewContext(source[0], {
    document: {
      body: {},
      querySelectorAll(selector) {
        assert.equal(selector, '[data-cua-id]');
        return [scroll, mirror, field].map(readonly);
      },
      addEventListener() {},
    },
    window: {
      cuaE2E: {
        journalUrl: 'http://fixture.invalid',
        publishFixtureState(state) { publications.push(JSON.parse(JSON.stringify(state))); },
      },
      addEventListener(name, callback) { assert.equal(name, 'load'); callback(); },
    },
    MutationObserver: class { observe() {} },
    setTimeout(callback, delay) { assert.equal(delay, 0); timers.push(callback); },
    setInterval(callback, delay) { assert.equal(delay, 250); periodic = callback; },
  });
  timers.shift()();
  assert.deepEqual(publications[0]['scroll-tall'], { text: 'contents', scrollTop: 208, clientHeight: 128 });
  assert.deepEqual(publications[0]['lbl-scroll-offset'], { text: 'scroll_offset=104' });
  assert.deepEqual(publications[0].input, { text: '', value: '42', checked: false });
  scroll.scrollTop = 320;
  periodic();
  timers.shift()();
  assert.equal(publications[1]['scroll-tall'].scrollTop, 320);
  assert.deepEqual(publications[1]['lbl-scroll-offset'], { text: 'scroll_offset=104' });
});

test('a collapsed scroller publishes the layout the renderer reports', () => {
  const html = readFileSync(join(__dirname, 'index.html'), 'utf8');
  const source = html.match(/\(function startFixtureJournal\(\) \{[\s\S]*?\n  \}\)\(\);/);
  const scroll = { dataset: { cuaId: 'scroll-tall' }, textContent: 'contents', scrollTop: 0, clientHeight: 0 };
  const publications = [];
  const timers = [];
  runInNewContext(source[0], {
    document: {
      body: {},
      readyState: 'complete',
      documentElement: { getBoundingClientRect: () => ({ x: 0, y: 0, width: 0, height: 0 }) },
      querySelectorAll: () => [scroll],
      addEventListener() {},
    },
    window: {
      innerWidth: 0,
      innerHeight: 0,
      devicePixelRatio: 1,
      cuaE2E: {
        journalUrl: 'http://fixture.invalid',
        publishFixtureState(state) { publications.push(JSON.parse(JSON.stringify(state))); },
      },
      addEventListener(name, callback) { callback(); },
    },
    getComputedStyle: () => ({
      display: 'block', visibility: 'visible', position: 'static',
      width: '260px', height: '120px', overflowY: 'auto',
    }),
    MutationObserver: class { observe() {} },
    setTimeout(callback) { timers.push(callback); },
    setInterval() {},
  });
  timers.shift()();
  assert.deepEqual(publications[0]['scroll-tall'].layout, {
    innerWidth: 0,
    innerHeight: 0,
    devicePixelRatio: 1,
    readyState: 'complete',
    rootRect: { x: 0, y: 0, width: 0, height: 0 },
    scrollStyle: {
      display: 'block', visibility: 'visible', position: 'static',
      width: '260px', height: '120px', overflowY: 'auto',
    },
  });
});

test('only a new journal generation replaces the document and focus must match the cold app', async () => {
  const html = readFileSync(join(__dirname, 'index.html'), 'utf8');
  const source = html.match(/\(function startFixtureJournal\(\) \{[\s\S]*?\n  \}\)\(\);/);
  let requested = 1;
  const state = [];
  const timers = {};
  const navigations = [];
  const autofocus = {};
  const document = {
    body: {}, activeElement: {}, hasFocus: () => true,
    querySelector: selector => selector === '[autofocus]' ? autofocus : undefined,
    querySelectorAll: () => [], addEventListener() {},
  };
  runInNewContext(source[0], {
    document, URL,
    window: {
      location: { href: 'file:///fixture/index.html?cuaDocument=1', replace: url => navigations.push(url) },
      getSelection: () => ({ isCollapsed: true }),
      cuaE2E: {
        journalUrl: 'http://127.0.0.1:9188/state?reuse',
        publishFixtureState: row => state.push(row.__cua_document),
      },
      addEventListener(name, callback) { callback(); },
    },
    fetch: async url => {
      assert.equal(url.href, 'http://127.0.0.1:9188/generation');
      return { ok: true, text: async () => String(requested) };
    },
    MutationObserver: class { observe() {} },
    setTimeout(callback) { callback(); },
    setInterval(callback, delay) { timers[delay] = callback; },
  });
  assert.equal(state[0].focused, false);
  document.activeElement = autofocus;
  timers[250]();
  assert.equal(state[1].focused, true);
  assert.equal(state[1].generation, 1);
  await timers[150]();
  requested = 3;
  await timers[150]();
  assert.deepEqual(navigations, []);
  requested = 2;
  await timers[150]();
  await timers[150]();
  assert.deepEqual(navigations, ['file:///fixture/index.html?cuaDocument=2']);
});

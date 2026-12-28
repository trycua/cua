#!/usr/bin/env node
/**
 * Non-interactive bubblewrap project initialiser.
 *
 * Usage:
 *   BUBBLEWRAP_NODE_MODULES=<dir> \
 *   node _bw_init.js <manifest_url> <output_dir> <package_id> \
 *                    [keystore_path [keystore_alias [fetch_url]]]
 *
 * BUBBLEWRAP_NODE_MODULES: The node_modules directory of the pinned bubblewrap.
 * manifest_url: The TWA origin URL (used in twa-manifest.json host field).
 * fetch_url:    Optional URL to fetch the Web App Manifest from (defaults to
 *               manifest_url).  Use this when manifest_url is an
 *               emulator-internal address like http://10.0.2.2:3000 that is
 *               not reachable from the host — pass the host-accessible URL
 *               (e.g. http://127.0.0.1:3000) as fetch_url while keeping
 *               manifest_url as the in-emulator origin for assetlinks.json.
 *
 * The keystore password is not taken or written here: `bubblewrap build` reads
 * it from BUBBLEWRAP_KEYSTORE_PASSWORD and BUBBLEWRAP_KEY_PASSWORD.
 *
 * Bubblewrap renders manifest values into build.gradle, some of them without
 * escaping, and Gradle then runs on the host. Every value written here is
 * therefore checked against an allowlist first. Keep the rules in step with
 * _twa_manifest.py.
 */

const path = require('path');
const fs = require('fs');

const URL_CHARS = /^[A-Za-z0-9._~/?#&=%+:@,()!*-]+$/;
const HOST = /^[a-z0-9.-]+(:[0-9]{1,5})?$/;
const COLOR = /^#[0-9a-fA-F]{6}$/;
const PACKAGE_ID = /^[a-zA-Z][a-zA-Z0-9_]*(\.[a-zA-Z][a-zA-Z0-9_]*)+$/;
const VERSION_NAME = /^[A-Za-z0-9._-]+$/;
const PROTOCOL = /^[a-z][a-z0-9+]*$/;
const ACCEPT =
  /^(\.[A-Za-z0-9._-]+|[A-Za-z0-9*][A-Za-z0-9*.+_-]*\/[A-Za-z0-9*][A-Za-z0-9*.+_-]*)$/;
const TEXT = /^[^'"\\$`{}<>\p{Cc}\p{Zl}\p{Zp}]+$/u;
// Bubblewrap passes the alias to apksigner through a shell, without quotes.
const KEY_ALIAS = /^[A-Za-z0-9._@+:-]+$/;
// What the URL parser would percent-encode or drop before we see the result.
const RAW_URL_FORBIDDEN = /['"\\$`{};\p{Cc}\p{Zl}\p{Zp}]/u;

const LOCAL_HOSTS = ['localhost', '127.0.0.1', '10.0.2.2', '10.0.3.2'];
const IPV4 = /^(0|[1-9][0-9]{0,2})(\.(0|[1-9][0-9]{0,2})){3}$/;
const NUMERIC_LABEL = /^([0-9]+|0x[0-9a-f]*)$/;
// Unspecified, private, loopback, link-local and carrier-grade NAT addresses.
const PRIVATE_IPV4 =
  /^(0|10|127|169\.254|192\.168|172\.(1[6-9]|2[0-9]|3[01])|100\.(6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7]))\./;
const DISPLAY = [
  'standalone',
  'minimal-ui',
  'fullscreen',
  'fullscreen-sticky',
  'browser',
  'tabbed',
  'window-controls-overlay',
];
const ORIENTATION = [
  'default',
  'any',
  'natural',
  'landscape',
  'portrait',
  'portrait-primary',
  'portrait-secondary',
  'landscape-primary',
  'landscape-secondary',
];
const CLIENT_MODE = ['auto', 'focus-existing', 'navigate-existing', 'navigate-new'];

function fail(field, value, expected) {
  throw new Error(`Unsafe web manifest field ${field}: ${JSON.stringify(value)} is not ${expected}`);
}

const matches = (pattern, expected) => (field, value) => {
  if (typeof value !== 'string' || !pattern.test(value)) fail(field, value, expected);
};
const oneOf = (allowed) => (field, value) => {
  if (!allowed.includes(value)) fail(field, value, `one of ${allowed.join(', ')}`);
};
const ofType = (type) => (field, value) => {
  if (typeof value !== type) fail(field, value, `a ${type}`);
};
const listOf = (check) => (field, value) => {
  if (!Array.isArray(value)) fail(field, value, 'a list');
  value.forEach((item, i) => check(`${field}[${i}]`, item));
};
const objectOf = (rules) => (field, value) => {
  if (!value || typeof value !== 'object' || Array.isArray(value)) fail(field, value, 'an object');
  for (const [key, item] of Object.entries(value)) {
    if (!Object.hasOwn(rules, key)) fail(`${field}.${key}`, item, 'a known field');
    rules[key](`${field}.${key}`, item);
  }
};

function integer(field, value) {
  if (!Number.isInteger(value) || value < 0) fail(field, value, 'a non-negative integer');
}

function empty(field, value) {
  if (!['[]', '{}', '{"enabled":false}'].includes(JSON.stringify(value))) {
    fail(field, value, 'empty');
  }
}

function text(field, value) {
  if (typeof value !== 'string' || !value.trim() || !TEXT.test(value)) {
    fail(field, value, 'printable text without quotes, backslashes, $, `, {}, or <>');
  }
}

/** Origin of an https URL, or an http one of a local host; '' for others. */
function safeOrigin(value) {
  let url;
  try {
    url = new URL(value);
  } catch (_) {
    return '';
  }
  const local = url.protocol === 'http:' && LOCAL_HOSTS.includes(url.hostname);
  if (url.protocol !== 'https:' && !local) return '';
  if (url.username || url.password || !HOST.test(url.host)) return '';
  return url.origin;
}

/** Whether a hostname is this machine or an address on a private network. */
function isLocalHost(hostname) {
  const host = hostname.replace(/\.$/, '');
  if (host === 'localhost' || host.endsWith('.localhost')) return true;
  if (!NUMERIC_LABEL.test(host.split('.').pop())) return false;
  return !IPV4.test(host) || PRIVATE_IPV4.test(host);
}

/** Same origin as one of ours, or https on a public host. */
function isPublicOrTrusted(value, origins) {
  const origin = safeOrigin(value);
  if (!origin) return false;
  if (origins.includes(origin)) return true;
  const url = new URL(value);
  return url.protocol === 'https:' && !isLocalHost(url.hostname);
}

function remoteUrl(field, value) {
  if (typeof value !== 'string' || !URL_CHARS.test(value) || !safeOrigin(value)) {
    fail(field, value, 'an https URL without special characters');
  }
}

/** Throws unless every field of a twa-manifest.json object is known and safe. */
function validateTwaManifest(json, trustedUrls) {
  const origins = trustedUrls.map(safeOrigin).filter(Boolean);
  const appUrl = (field, value) => {
    const ok =
      typeof value === 'string' &&
      URL_CHARS.test(value) &&
      (/^\/(?!\/)/.test(value) || origins.includes(safeOrigin(value)));
    if (!ok) fail(field, value, 'an absolute path or same-origin https URL');
  };
  // Bubblewrap downloads the icons on this machine.
  const iconUrl = (field, value) => {
    remoteUrl(field, value);
    if (!isPublicOrTrusted(value, origins)) {
      fail(field, value, 'a same-origin URL or an https URL of a public host');
    }
  };
  const startPath = (field, value) => {
    appUrl(field, value);
    if (!value.startsWith('/')) fail(field, value, 'an absolute path');
  };
  const acceptOne = matches(ACCEPT, 'a MIME type or file extension');
  const accept = (field, value) =>
    (Array.isArray(value) ? listOf(acceptOne) : acceptOne)(field, value);
  const color = matches(COLOR, 'a #RRGGBB color');
  const versionName = matches(VERSION_NAME, 'a version name');
  const bool = ofType('boolean');

  objectOf({
    packageId: matches(PACKAGE_ID, 'an Android package ID such as com.example.app'),
    host: matches(HOST, 'a hostname'),
    name: text,
    launcherName: text,
    display: oneOf(DISPLAY),
    displayOverride: listOf(oneOf(DISPLAY)),
    orientation: oneOf(ORIENTATION),
    themeColor: color,
    themeColorDark: color,
    navigationColor: color,
    navigationColorDark: color,
    navigationDividerColor: color,
    navigationDividerColorDark: color,
    backgroundColor: color,
    startUrl: startPath,
    fullScopeUrl: appUrl,
    webManifestUrl: appUrl,
    manifestUrl: appUrl,
    iconUrl,
    maskableIconUrl: iconUrl,
    monochromeIconUrl: iconUrl,
    shortcuts: listOf(
      objectOf({
        name: text,
        shortName: text,
        url: appUrl,
        chosenIconUrl: iconUrl,
        chosenMaskableIconUrl: iconUrl,
        chosenMonochromeIconUrl: iconUrl,
      })
    ),
    shareTarget: objectOf({
      action: appUrl,
      method: oneOf(['GET', 'POST', 'get', 'post']),
      enctype: oneOf(['application/x-www-form-urlencoded', 'multipart/form-data']),
      params: objectOf({
        title: text,
        text,
        url: text,
        files: listOf(objectOf({ name: text, accept })),
      }),
    }),
    protocolHandlers: listOf(objectOf({ protocol: matches(PROTOCOL, 'a URL scheme'), url: appUrl })),
    fileHandlers: listOf(objectOf({ actionUrl: appUrl, mimeTypes: accept })),
    launchHandlerClientMode: oneOf(['', ...CLIENT_MODE]),
    appVersion: versionName,
    appVersionName: versionName,
    appVersionCode: integer,
    minSdkVersion: integer,
    splashScreenFadeOutDuration: integer,
    enableNotifications: bool,
    enableSiteSettingsShortcut: bool,
    isChromeOSOnly: bool,
    isMetaQuest: bool,
    generatorApp: matches(VERSION_NAME, 'an application name'),
    fallbackType: oneOf(['customtabs', 'webview']),
    // Set below from our own arguments, not by the website.
    signingKey: objectOf({
      path: text,
      alias: matches(KEY_ALIAS, 'a key alias of letters, digits and . _ @ + : -'),
      password: ofType('string'),
      keypassword: ofType('string'),
    }),
    // Never derived from a web manifest, and able to add code to the build.
    features: empty,
    alphaDependencies: empty,
    additionalTrustedOrigins: empty,
    fingerprints: empty,
    retainedBundles: empty,
  })('twa-manifest', json);
  for (const field of ['packageId', 'host', 'name', 'launcherName', 'startUrl']) {
    if (json[field] === undefined) fail(field, null, 'present');
  }
}

/** Rejects hostile URLs as the site wrote them, before URL parsing hides them. */
function validateRawUrls(webManifest) {
  const check = (field, value) => {
    if (value === undefined || value === null) return;
    if (typeof value !== 'string' || RAW_URL_FORBIDDEN.test(value)) {
      fail(field, value, 'a URL without special characters');
    }
  };
  check('start_url', webManifest.start_url);
  check('scope', webManifest.scope);
  (webManifest.shortcuts || []).forEach((s, i) => check(`shortcuts[${i}].url`, s && s.url));
}

/** Drops share_target members the web manifest spec does not define. */
function pick(source, keys) {
  const entries = keys.filter((key) => source[key] !== undefined).map((key) => [key, source[key]]);
  return Object.fromEntries(entries);
}

function normalizeShareTarget(target) {
  const result = pick(target, ['action', 'method', 'enctype', 'params']);
  if (result.params && typeof result.params === 'object') {
    result.params = pick(result.params, ['title', 'text', 'url', 'files']);
    if (Array.isArray(result.params.files)) {
      result.params.files = result.params.files.map((file) => pick(file, ['name', 'accept']));
    }
  }
  return result;
}

async function main(argv) {
  const [
    manifestUrl,
    outputDir,
    packageId,
    keystorePath,
    keystoreAlias,
    fetchUrl,
  ] = argv;
  const modules = process.env.BUBBLEWRAP_NODE_MODULES;
  if (!manifestUrl || !outputDir || !packageId || !modules) {
    throw new Error(
      'Usage: BUBBLEWRAP_NODE_MODULES=<dir> node _bw_init.js <manifest_url> <output_dir> <package_id> [keystore_path [alias [fetch_url]]]'
    );
  }
  const { TwaManifest, fetchUtils } = require(path.join(modules, '@bubblewrap', 'core'));

  // Forward slashes work on Windows too, and backslashes are refused.
  const KEYSTORE = (keystorePath || path.join(outputDir, 'android.keystore'))
    .split(path.sep)
    .join('/');
  const KEYSTORE_ALIAS = keystoreAlias || 'android';

  // If the manifest URL uses an emulator-internal host (10.0.2.2), replace it
  // with 127.0.0.1 for fetching from the host machine.
  const resolvedFetchUrl =
    fetchUrl || manifestUrl.replace('10.0.2.2', '127.0.0.1').replace('10.0.3.2', '127.0.0.1');
  remoteUrl('manifest_url', manifestUrl);
  remoteUrl('fetch_url', resolvedFetchUrl);
  const trustedUrls = [manifestUrl, resolvedFetchUrl];

  console.log(`Fetching web manifest from: ${resolvedFetchUrl}`);
  const response = await fetchUtils.fetch(resolvedFetchUrl);
  // A remote site must not redirect us to http or to a service on this machine.
  if (!isPublicOrTrusted(response.url, [safeOrigin(resolvedFetchUrl)])) {
    fail('manifest_url redirect', response.url, 'the same origin or an https URL of a public host');
  }
  const webManifest = JSON.parse((await response.text()).trim());
  validateRawUrls(webManifest);
  const twa = TwaManifest.fromWebManifestJson(new URL(resolvedFetchUrl), webManifest);

  // Override host with the in-emulator origin so assetlinks.json is verified
  // against the address Chrome will actually use inside the emulator.
  twa.packageId = packageId;
  twa.host = new URL(manifestUrl).host; // e.g. "cuaai--todo-gym-web.modal.run"
  // startUrl comes from Web App Manifest start_url (already parsed by fromWebManifestJson).
  // Do NOT override it with the manifest file path: that would open manifest.json.
  twa.manifestUrl = manifestUrl;
  twa.signingKey = { path: KEYSTORE, alias: KEYSTORE_ALIAS };
  // client_mode may be a list; like a browser, take the first mode we know.
  if (Array.isArray(twa.launchHandlerClientMode)) {
    twa.launchHandlerClientMode =
      twa.launchHandlerClientMode.find((mode) => CLIENT_MODE.includes(mode)) || '';
  }
  if (twa.shareTarget) twa.shareTarget = normalizeShareTarget(twa.shareTarget);

  // JSON round trip: validate exactly what will be written.
  const toPlainJson = () => JSON.parse(JSON.stringify(twa.toJson()));
  validateTwaManifest(toPlainJson(), trustedUrls);

  // If the maskable icon is a PNG that 404s but an SVG variant exists,
  // fall back to the SVG so bubblewrap update doesn't fail on missing icons.
  if (twa.maskableIconUrl && twa.maskableIconUrl.endsWith('.png')) {
    try {
      const { execFileSync } = require('child_process');
      const status = execFileSync(
        'curl', ['-s', '-o', '/dev/null', '-w', '%{http_code}', '--', twa.maskableIconUrl],
        { timeout: 10000 }
      )
        .toString()
        .trim();
      if (status === '404') {
        const svgUrl = twa.maskableIconUrl.replace(/\.png$/, '.svg');
        const svgStatus = execFileSync(
          'curl', ['-s', '-o', '/dev/null', '-w', '%{http_code}', '--', svgUrl],
          { timeout: 10000 }
        )
          .toString()
          .trim();
        if (svgStatus === '200') {
          console.log(`Maskable icon PNG 404d, falling back to SVG: ${svgUrl}`);
          twa.maskableIconUrl = svgUrl;
        }
      }
    } catch (_) {
      // best-effort: ignore curl failures
    }
  }

  const outFile = path.join(outputDir, 'twa-manifest.json');
  const json = toPlainJson();
  validateTwaManifest(json, trustedUrls);
  // `mode` only applies to a new file, so never write into an existing one.
  fs.rmSync(outFile, { force: true });
  fs.writeFileSync(outFile, JSON.stringify(json, null, 2), { mode: 0o600, flag: 'wx' });
  console.log(`twa-manifest.json written to ${outFile}`);
  console.log(`  host: ${json.host}  package: ${json.packageId}`);
}

if (require.main === module) {
  main(process.argv.slice(2)).catch((e) => {
    console.error('Error:', e.message || e);
    process.exit(1);
  });
}

module.exports = { validateTwaManifest, validateRawUrls };

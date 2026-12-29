#!/usr/bin/env node
/**
 * Runs the pinned pwa2apk (see pwa2apk.py) without exposing the keystore password.
 *
 * Usage: node _pwa2apk_build.js < options.json
 *
 * Options: source, workDir, manifestUrl, packageName, keystore, keystoreAlias,
 * keystorePassword, outputPath, gradleSha256.
 *
 * pwa2apk takes the password as an argument, passes it to keytool as an argument
 * (any local user can read those with `ps`), and leaves it in a world-readable
 * keystore.properties. Its repository is archived, so this is not fixed there.
 * Here pwa2apk only ever gets a placeholder. The password arrives on stdin and
 * is put in at the two places that need it: keytool's environment, and a
 * keystore.properties (0600) that exists while Gradle runs.
 *
 * It also makes the Gradle wrapper check the Gradle it downloads, and refuses
 * plain-http downloads from any origin but the manifest's own.
 */

'use strict';

const childProcess = require('child_process');
const fs = require('fs');
const http = require('http');
const path = require('path');

const PASSWORD_ENV = 'CUA_PWA2APK_KEYSTORE_PASSWORD';
const PLACEHOLDER = 'password-withheld-from-pwa2apk';
const PASSWORD_FLAGS = ['-storepass', '-keypass'];

/** keytool arguments that read the password from the environment. */
function withoutPassword(args) {
  return args.map((arg, i) => {
    if (PASSWORD_FLAGS.includes(arg)) return `${arg}:env`;
    return PASSWORD_FLAGS.includes(args[i - 1]) ? PASSWORD_ENV : arg;
  });
}

/** A value java.util.Properties reads back unchanged. */
function escapeProperty(value) {
  return value.replace(
    /[^A-Za-z0-9_./-]/g,
    (unit) => `\\u${unit.charCodeAt(0).toString(16).padStart(4, '0')}`
  );
}

function writeSigningConfig(file, options) {
  const lines = {
    storeFile: options.keystore,
    storePassword: options.keystorePassword,
    keyAlias: options.keystoreAlias,
    keyPassword: options.keystorePassword,
  };
  const text = Object.entries(lines)
    .map(([key, value]) => `${key}=${escapeProperty(value)}\n`)
    .join('');
  // `mode` only applies to a new file, so never write into an existing one.
  fs.rmSync(file, { force: true });
  fs.writeFileSync(file, text, { mode: 0o600, flag: 'wx' });
}

function pinGradle(buildDir, sha256) {
  const file = path.join(buildDir, 'gradle', 'wrapper', 'gradle-wrapper.properties');
  fs.appendFileSync(file, `\ndistributionSha256Sum=${sha256}\n`);
}

/** Replace the functions pwa2apk starts keytool and Gradle and downloads with. */
function guard(options, realHome) {
  const { execFileSync, execSync } = childProcess;
  const httpGet = http.get;
  const childEnv = (env) => {
    const result = { ...(env || process.env), HOME: realHome };
    if (realHome === undefined) delete result.HOME;
    return result;
  };

  childProcess.execFileSync = (file, args, opts = {}) =>
    execFileSync(file, withoutPassword(args), {
      ...opts,
      env: { ...childEnv(opts.env), [PASSWORD_ENV]: options.keystorePassword },
    });

  // The only shell command: ./gradlew, in the generated project.
  childProcess.execSync = (command, opts) => {
    const signingConfig = path.join(opts.cwd, 'keystore.properties');
    pinGradle(opts.cwd, options.gradleSha256);
    writeSigningConfig(signingConfig, options);
    try {
      return execSync(command, { ...opts, env: childEnv(opts.env) });
    } finally {
      fs.rmSync(signingConfig, { force: true });
    }
  };

  const manifestOrigin = new URL(options.manifestUrl).origin;
  http.get = (url, ...rest) => {
    if (new URL(url).origin !== manifestOrigin) {
      throw new Error(`refusing to download ${url} over plain http`);
    }
    return httpGet(url, ...rest);
  };
}

async function main() {
  const options = JSON.parse(fs.readFileSync(0, 'utf8'));
  process.umask(0o077);
  // pwa2apk builds in $HOME/.cua. Give it a private directory instead; keytool
  // and Gradle still get the real one.
  const realHome = process.env.HOME;
  process.env.HOME = options.workDir;
  guard(options, realHome);

  // Loaded last: it keeps references to the functions replaced above.
  const { buildApk } = require(path.join(options.source, 'src', 'index.js'));
  const { fingerprint } = await buildApk({
    manifestUrl: options.manifestUrl,
    packageName: options.packageName,
    keystore: options.keystore,
    keystoreAlias: options.keystoreAlias,
    keystorePassword: PLACEHOLDER,
    outputPath: options.outputPath,
  });
  if (fingerprint) console.log(`SHA-256:   ${fingerprint}`);
}

main().catch((error) => {
  console.error(`Error: ${error.message}`);
  process.exit(1);
});

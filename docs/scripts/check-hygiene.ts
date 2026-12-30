#!/usr/bin/env npx tsx

import * as fs from 'node:fs/promises';
import * as path from 'node:path';
import { pathToFileURL } from 'node:url';
import fg from 'fast-glob';

const DOCS_DIR = path.resolve(__dirname, '..');
const CONTENT_DIR = path.join(DOCS_DIR, 'content/docs');

const bannedPatterns: Array<[RegExp, string]> = [
  [/\bSTOLE FOCUS\b/, 'internal modality recorder verdict'],
  [/\bax-bg\b|\bpx-bg\b|\bpx-fg\b|\bax-fg\b/, 'internal modality recorder lane'],
  [/\bderec\.sh\b/, 'internal test harness script'],
  [/\baz exec\b/, 'internal CI/container access detail'],
  [/\bTEST_SUITE\.md\b|\bFINDINGS\.md\b/, 'repo-side contributor document reference'],
  [/\bNousResearch\b|#47065\b|#22865\b/, 'private partner or issue reference'],
  [/\bdocumented by a separate agent\b/i, 'authoring note'],
  [/\bDo not imply\b/i, 'authoring instruction'],
  [/\bdiorama\b/i, 'misnamed docs framework'],
];

// House style: no em dashes anywhere on a page, code blocks included
// (scripts/check-no-em-dash.sh applies the same rule to repo Markdown).
const EM_DASH = /\u2014/;

/** The rules one page breaks, as `file:line: reason` messages. */
export function hygieneFailures(file: string, content: string): string[] {
  const failures: string[] = [];
  // The marker that opened the current code block. Only a bare run of the same
  // character, at least as long, closes it; a shorter one is part of the code.
  let fence = '';

  for (const [lineIndex, line] of content.split(/\r?\n/).entries()) {
    const at = `${file}:${lineIndex + 1}`;
    if (EM_DASH.test(line)) {
      failures.push(
        `${at}: em dash (use a comma, colon, parentheses or a new sentence): ${line.trim()}`
      );
    }
    for (const [pattern, reason] of bannedPatterns) {
      if (pattern.test(line)) failures.push(`${at}: ${reason}: ${line.trim()}`);
    }

    const [, marker, info] = line.match(/^\s*(`{3,}|~{3,})(.*)$/) ?? [];
    if (!fence && marker) {
      fence = marker;
    } else if (fence) {
      if (marker?.startsWith(fence) && !info.trim()) fence = '';
    } else if (/^#\s+/.test(line)) {
      failures.push(
        `${at}: body-level H1 duplicates the renderer-owned frontmatter title: ${line.trim()}`
      );
    }
  }
  return failures;
}

async function main() {
  const files = await fg('**/*.mdx', { cwd: CONTENT_DIR });
  if (files.length === 0) throw new Error(`No docs pages found under ${CONTENT_DIR}`);
  const failures: string[] = [];
  for (const file of files) {
    failures.push(
      ...hygieneFailures(file, await fs.readFile(path.join(CONTENT_DIR, file), 'utf8'))
    );
  }

  if (failures.length > 0) {
    console.error('Public docs hygiene check failed:\n');
    console.error(failures.join('\n'));
    process.exit(1);
  }

  console.log('Public docs hygiene check passed.');
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  main().catch((error) => {
    console.error('Fatal error:', error);
    process.exit(1);
  });
}

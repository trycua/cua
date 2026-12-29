#!/usr/bin/env npx tsx

/**
 * Documentation Link Checker
 *
 * Uses next-validate-link (by the Fumadocs author) to validate all internal
 * links across MDX documentation files. Builds the valid URL map from the
 * content directory and validates links using remark-based MDX parsing.
 *
 * Usage:
 *   pnpm docs:check-links                # Check internal links
 *   pnpm docs:check-links:external       # Also check external links
 */

import {
  readFiles,
  validateFiles,
  printErrors,
  type FileObject,
  type ScanResult,
} from 'next-validate-link';
import { existsSync } from 'node:fs';
import * as path from 'path';
import { pathToFileURL } from 'node:url';
import fg from 'fast-glob';

const DOCS_DIR = path.resolve(__dirname, '..');
const CONTENT_DIR = path.join(DOCS_DIR, 'content/docs');
const BLOG_DIR = path.join(DOCS_DIR, '../blog');
const PUBLIC_DIR = path.join(DOCS_DIR, 'public');
const EXTERNAL_TIMEOUT_MS = 15_000;

const STATIC_EXTS = new Set([
  '.png',
  '.jpg',
  '.jpeg',
  '.gif',
  '.svg',
  '.ico',
  '.webp',
  '.avif',
  '.mp4',
  '.webm',
  '.pdf',
  '.csv',
  '.geojson',
  '.css',
  '.js',
  '.woff',
  '.woff2',
  '.ttf',
  '.eot',
]);
const URL_ATTRIBUTES = new Set(['href', 'src', 'poster']);

type Node = Parameters<
  NonNullable<NonNullable<NonNullable<Parameters<typeof validateFiles>[1]>['markdown']>['onNode']>
>[0];

/** Every URL a node renders: Markdown links and images, and component attributes. */
function nodeUrls(node: Node): string[] {
  if (node.type === 'link' || node.type === 'image' || node.type === 'definition') {
    return [node.url];
  }
  if (node.type === 'mdxJsxFlowElement' || node.type === 'mdxJsxTextElement') {
    return node.attributes.flatMap((attribute) =>
      attribute.type === 'mdxJsxAttribute' &&
      URL_ATTRIBUTES.has(attribute.name) &&
      typeof attribute.value === 'string'
        ? [attribute.value]
        : []
    );
  }
  return [];
}

/** Static files are not pages. One served from this site must exist in public/. */
function isStaticAsset(url: string): boolean {
  const pathname = url.split(/[#?]/)[0];
  if (!STATIC_EXTS.has(path.extname(pathname).toLowerCase())) return false;
  if (!pathname.startsWith('/') || pathname.startsWith('//')) return true;
  return existsSync(path.join(PUBLIC_DIR, pathname.replace(/^\/docs\//, '/')));
}

/** next-validate-link's own check has no time limit, so one dead host hangs the run. */
export async function checkExternalUrl(url: URL, timeoutMs = EXTERNAL_TIMEOUT_MS) {
  if (url.hostname === 'localhost') return { success: true };
  try {
    const response = await fetch(url, {
      method: 'HEAD',
      signal: AbortSignal.timeout(timeoutMs),
    });
    return response.ok
      ? { success: true }
      : { success: false, message: `${url} responded status ${response.status}` };
  } catch (error) {
    return { success: false, message: `${url}: ${error instanceof Error ? error.message : error}` };
  }
}

/**
 * Build the ScanResult (valid URL map) directly from content files.
 * This is more reliable than scanURLs for catch-all routes.
 */
export async function buildScannedUrls(files: FileObject[]): Promise<ScanResult> {
  // Fumadocs exposes this plugin through an import-only package export.
  const { remarkHeading } = await import('fumadocs-core/mdx-plugins/remark-heading');
  const urls: ScanResult['urls'] = new Map();

  for (const file of files) {
    if (!file.url) continue;
    const hashes: string[] = [];
    // Reuse the validator's MDX parser and the renderer's heading plugin so
    // inline markup, duplicate headings, and [#custom-id] use Fumadocs IDs.
    await validateFiles([file], {
      scanned: { urls: new Map(), fallbackUrls: [] },
      markdown: {
        remarkPlugins: [[remarkHeading, { generateToc: false }]],
        onNode(node) {
          if (node.type === 'heading') {
            const id = node.data?.hProperties?.id;
            if (typeof id === 'string') hashes.push(id);
          } else if (node.type === 'mdxJsxFlowElement' || node.type === 'mdxJsxTextElement') {
            for (const attribute of node.attributes) {
              if (
                attribute.type === 'mdxJsxAttribute' &&
                attribute.name === 'id' &&
                typeof attribute.value === 'string'
              ) {
                hashes.push(attribute.value);
              }
            }
          }
          // This pass only inventories anchors. Validate links after every
          // destination has been indexed, including pages without headings.
          return { hrefs: [] };
        },
      },
    });
    urls.set(file.url, { hashes });
  }

  // Blog posts share the cua.ai origin with the docs app, so root-relative
  // links from docs pages should be checked against the repository's posts.
  const blogFiles = fg.sync('**/*.md', { cwd: BLOG_DIR });
  for (const file of blogFiles) {
    const slug = file.replace(/\.md$/, '').replace(/\/index$/, '');
    urls.set(`/blog/${slug}`, {});
  }

  // Preserve root-page anchors when the content includes an index page.
  if (!urls.has('/')) urls.set('/', {});

  return { urls, fallbackUrls: [] };
}

export function pathToUrl(filePath: string): string {
  const slug = path
    .relative(CONTENT_DIR, path.resolve(DOCS_DIR, filePath))
    .split(path.sep)
    .join('/')
    .replace(/\.mdx$/, '')
    .replace(/(^|\/)index$/, '');
  return `/${slug}`;
}

export async function checkLinks(files: FileObject[], scanned: ScanResult, checkExternal = false) {
  const results = await Promise.all(
    files.map((file) =>
      validateFiles([file], {
        scanned,
        checkExternal: checkExternal && { validate: (url: URL) => checkExternalUrl(url) },
        // Fumadocs resolves relative MDX links at runtime, skip them here
        checkRelativePaths: false,
        checkRelativeUrls: false,
        pathToUrl,
        markdown: {
          onNode(node) {
            // next-validate-link skips bare fragments; resolve them to this page
            // so they go through the same fragment check as cross-page links.
            return {
              hrefs: nodeUrls(node).map((url) =>
                url.startsWith('#') && file.url ? `${file.url}${url}` : url
              ),
            };
          },
        },
        whitelist: isStaticAsset,
      })
    )
  );
  return results.flat();
}

async function main() {
  const checkExternal = process.argv.slice(2).includes('--external');
  const files = await readFiles(path.join(CONTENT_DIR, '**/*.mdx'), { pathToUrl });
  if (files.length === 0) throw new Error(`No docs pages found under ${CONTENT_DIR}`);
  const scanned = await buildScannedUrls(files);
  const results = await checkLinks(files, scanned, checkExternal);

  printErrors(results, true);
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  main().catch((err) => {
    console.error('Fatal error:', err);
    process.exit(1);
  });
}

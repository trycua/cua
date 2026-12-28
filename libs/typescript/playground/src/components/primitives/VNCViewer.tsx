import React, { useState, useSyncExternalStore } from 'react';
import { parseHttpUrl } from '../../utils/endpointUrl';

interface VNCViewerProps {
  src: string;
  width?: number;
  height?: number;
}

// noVNC needs scripts, its password form, and its own origin (module scripts and saved settings).
// Never add allow-top-navigation or allow-popups-to-escape-sandbox: the remote page is untrusted.
const SANDBOX = 'allow-scripts allow-same-origin allow-forms';

const CLIPBOARD_ALLOWED = 'clipboard-read; clipboard-write';
const CLIPBOARD_BLOCKED = "clipboard-read 'none'; clipboard-write 'none'";

type ResolvedScreen =
  | { status: 'pending' }
  | { status: 'blocked'; reason: string }
  | { status: 'allowed'; href: string };

const subscribeNoop = () => () => {};

function getClientOrigin(): string | undefined {
  if (typeof window === 'undefined') {
    return undefined;
  }
  return window.location?.origin ?? '';
}

function getServerOrigin(): undefined {
  return undefined;
}

/** Validate whether a screen URL can be embedded safely against the current playground origin. */
function resolveScreen(src: string, pageOrigin: string | undefined): ResolvedScreen {
  const url = parseHttpUrl(src);
  if (!url) {
    return {
      status: 'blocked',
      reason: 'This screen URL is not valid. Use an http:// or https:// URL.',
    };
  }
  // Fail closed during SSR until the client provides a real page origin.
  if (pageOrigin === undefined) {
    return { status: 'pending' };
  }
  // Without a concrete origin (missing or opaque "null"), we cannot rule out a same-origin embed.
  if (!pageOrigin || pageOrigin === 'null') {
    return {
      status: 'blocked',
      reason: 'This screen cannot be shown because the playground origin could not be verified.',
    };
  }
  // allow-same-origin on a page from our own origin would let it remove its sandbox and read the
  // playground's stored data.
  if (url.origin === pageOrigin) {
    return {
      status: 'blocked',
      reason:
        'This screen cannot be shown because it shares an address with the playground. Serve it from a different host or port.',
    };
  }
  return { status: 'allowed', href: url.href };
}

/**
 * Memoized, sandboxed VNC iframe. Re-renders only if src, width, or height change.
 *
 * The remote page has no clipboard access until the user turns it on for that URL.
 */
const VNCViewer = React.memo(({ src, width, height }: VNCViewerProps) => {
  const [clipboardSrc, setClipboardSrc] = useState<string | null>(null);
  const pageOrigin = useSyncExternalStore(subscribeNoop, getClientOrigin, getServerOrigin);

  // When explicit dimensions are provided, use their aspect ratio.
  // Otherwise, let the iframe fill its container naturally.
  const hasExplicitDimensions = width && height;
  const screen = resolveScreen(src, pageOrigin);
  const clipboardShared = screen.status === 'allowed' && clipboardSrc === screen.href;

  return (
    <div
      className={
        hasExplicitDimensions ? 'flex w-full flex-col' : 'flex h-full min-h-0 w-full flex-col'
      }
      style={
        hasExplicitDimensions
          ? {
              aspectRatio: (width / height).toString(),
              maxHeight: `${height}px`,
            }
          : undefined
      }
    >
      {screen.status === 'blocked' ? (
        <div
          role="alert"
          className="flex h-full items-center justify-center p-4 text-center text-neutral-500 text-sm"
        >
          {screen.reason}
        </div>
      ) : screen.status === 'pending' ? (
        <div
          role="status"
          className="flex h-full items-center justify-center p-4 text-center text-neutral-500 text-sm"
        >
          Loading screen...
        </div>
      ) : (
        <>
          <div className="flex shrink-0 justify-end bg-neutral-800 px-2 py-1">
            <button
              type="button"
              aria-pressed={clipboardShared}
              onClick={() => setClipboardSrc(clipboardShared ? null : screen.href)}
              title="Reconnects the screen"
              className="rounded px-2 py-0.5 text-neutral-300 text-xs hover:bg-neutral-700 hover:text-white"
            >
              {clipboardShared ? 'Stop sharing clipboard' : 'Share clipboard'}
            </button>
          </div>
          <iframe
            // Browsers apply `allow` only on load, so a clipboard change needs a new frame.
            key={`${clipboardShared}:${screen.href}`}
            src={screen.href}
            className="min-h-0 w-full flex-1"
            title="VNC Viewer"
            sandbox={SANDBOX}
            allow={clipboardShared ? CLIPBOARD_ALLOWED : CLIPBOARD_BLOCKED}
          />
        </>
      )}
    </div>
  );
});

VNCViewer.displayName = 'VNCViewer';

export { VNCViewer };
export type { VNCViewerProps };

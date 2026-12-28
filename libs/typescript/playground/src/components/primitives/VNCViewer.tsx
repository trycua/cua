import React, { useState } from 'react';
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

/** Why a screen URL cannot be embedded safely, or null when it can. */
function getBlockedReason(src: string): string | null {
  const url = parseHttpUrl(src);
  if (!url) {
    return 'This screen URL is not valid. Use an http:// or https:// URL.';
  }
  // allow-same-origin on a page from our own origin would let it remove its sandbox and read the
  // playground's stored data.
  if (typeof window !== 'undefined' && url.origin === window.location.origin) {
    return 'This screen cannot be shown because it shares an address with the playground. Serve it from a different host or port.';
  }
  return null;
}

/**
 * Memoized, sandboxed VNC iframe. Re-renders only if src, width, or height change.
 *
 * The remote page has no clipboard access until the user turns it on for that URL.
 */
const VNCViewer = React.memo(({ src, width, height }: VNCViewerProps) => {
  const [clipboardSrc, setClipboardSrc] = useState<string | null>(null);

  // When explicit dimensions are provided, use their aspect ratio.
  // Otherwise, let the iframe fill its container naturally.
  const hasExplicitDimensions = width && height;
  const blockedReason = getBlockedReason(src);
  const clipboardShared = clipboardSrc === src;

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
      {blockedReason ? (
        <div
          role="alert"
          className="flex h-full items-center justify-center p-4 text-center text-neutral-500 text-sm"
        >
          {blockedReason}
        </div>
      ) : (
        <>
          <div className="flex shrink-0 justify-end bg-neutral-800 px-2 py-1">
            <button
              type="button"
              aria-pressed={clipboardShared}
              onClick={() => setClipboardSrc(clipboardShared ? null : src)}
              title="Reconnects the screen"
              className="rounded px-2 py-0.5 text-neutral-300 text-xs hover:bg-neutral-700 hover:text-white"
            >
              {clipboardShared ? 'Stop sharing clipboard' : 'Share clipboard'}
            </button>
          </div>
          <iframe
            // Browsers apply `allow` only on load, so a clipboard change needs a new frame.
            key={`${clipboardShared}:${src}`}
            src={src}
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

import { MotionGlobalConfig } from 'motion/react';
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { renderToStaticMarkup } from 'react-dom/server';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import VNCIframe from '../src/components/primitives/VNCIframe';
import { VNCOverlayPanel } from '../src/components/primitives/VNCOverlayPanel';
import { VNCViewer } from '../src/components/primitives/VNCViewer';

const SRC = 'http://localhost:6901/vnc.html';

describe('VNCViewer', () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
    // Left out of the document so the frame does not load anything over the network.
    container = document.createElement('div');
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => root.unmount());
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  const render = (src: string) => act(async () => root.render(<VNCViewer src={src} />));
  const frame = () => container.querySelector('iframe');
  const button = () => container.querySelector('button')!;

  it('is the same component as VNCIframe', () => {
    expect(VNCIframe).toBe(VNCViewer);
  });

  it.each([
    'javascript:alert(1)',
    'data:text/html,hi',
    'blob:http://localhost/id',
    'file:///etc/passwd',
    'not a url',
  ])('shows an error instead of loading %s', async (src) => {
    await render(src);
    expect(frame()).toBeNull();
    expect(container.querySelector('[role="alert"]')?.textContent).toMatch(/not valid/);
  });

  it('does not embed a page from the playground origin', async () => {
    await render(`${window.location.origin}/vnc`);
    expect(frame()).toBeNull();
    expect(container.querySelector('[role="alert"]')?.textContent).toMatch(/shares an address/);
  });

  it.each(['null', '', undefined])(
    'fails closed when window.location.origin is %j',
    async (origin) => {
      vi.spyOn(window, 'location', 'get').mockReturnValue({ origin } as Location);
      await render(SRC);
      expect(frame()).toBeNull();
      expect(container.querySelector('[role="alert"]')?.textContent).toMatch(
        /origin could not be verified/
      );
    }
  );

  it('fails closed when window.location is missing', async () => {
    vi.spyOn(window, 'location', 'get').mockReturnValue(undefined as unknown as Location);
    await render(SRC);
    expect(frame()).toBeNull();
    expect(container.querySelector('[role="alert"]')?.textContent).toMatch(
      /origin could not be verified/
    );
  });

  it('sandboxes the frame without navigation or popup escapes', async () => {
    await render(SRC);
    expect(frame()?.getAttribute('src')).toBe(SRC);
    expect(frame()?.getAttribute('sandbox')).toBe('allow-scripts allow-same-origin allow-forms');
  });

  it('passes canonical url.href to the iframe and clipboard state', async () => {
    await render('  HTTP://LOCALHOST:6901/vnc.html  ');
    expect(frame()?.getAttribute('src')).toBe(SRC);

    await act(async () => button().click());
    expect(frame()?.getAttribute('allow')).toBe('clipboard-read; clipboard-write');

    await render(SRC);
    expect(frame()?.getAttribute('allow')).toBe('clipboard-read; clipboard-write');
  });

  it('shares the clipboard only after the user asks, and only for that URL', async () => {
    await render(SRC);
    const blocked = "clipboard-read 'none'; clipboard-write 'none'";
    expect(frame()?.getAttribute('allow')).toBe(blocked);

    const before = frame();
    await act(async () => button().click());
    expect(frame()?.getAttribute('allow')).toBe('clipboard-read; clipboard-write');
    expect(frame()).not.toBe(before);

    await render('http://localhost:6902/vnc.html');
    expect(frame()?.getAttribute('allow')).toBe(blocked);

    await render(SRC);
    await act(async () => button().click());
    expect(frame()?.getAttribute('allow')).toBe(blocked);
  });
});

describe('VNCOverlayPanel', () => {
  it.each(['pointerup', 'pointercancel'])(
    'keeps the pointer out of the screen until the resize ends with %s',
    async (end) => {
      vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
      MotionGlobalConfig.skipAnimations = true;
      const container = document.createElement('div');
      const root = createRoot(container);
      try {
        await act(async () =>
          root.render(<VNCOverlayPanel vncUrl={SRC} isOpen onToggle={() => {}} />)
        );
        const blocked = () => !!container.querySelector('iframe')!.closest('.pointer-events-none');
        expect(blocked()).toBe(false);
        await act(async () =>
          container
            .querySelector('.cursor-se-resize')!
            .dispatchEvent(new PointerEvent('pointerdown', { bubbles: true }))
        );
        expect(blocked()).toBe(true);
        await act(async () => document.dispatchEvent(new PointerEvent(end)));
        expect(blocked()).toBe(false);
      } finally {
        await act(async () => root.unmount());
        MotionGlobalConfig.skipAnimations = false;
        vi.unstubAllGlobals();
      }
    }
  );
});

describe('VNCViewer SSR', () => {
  it('renders a neutral placeholder without an iframe when window is undefined', () => {
    vi.stubGlobal('window', undefined);
    try {
      const html = renderToStaticMarkup(<VNCViewer src={SRC} />);
      expect(html).not.toContain('<iframe');
      expect(html).toContain('Loading screen...');

      const invalidHtml = renderToStaticMarkup(<VNCViewer src="javascript:alert(1)" />);
      expect(invalidHtml).not.toContain('<iframe');
      expect(invalidHtml).toContain('not valid');
    } finally {
      vi.unstubAllGlobals();
    }
  });
});

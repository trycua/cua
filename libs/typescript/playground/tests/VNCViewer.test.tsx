import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import VNCIframe from '../src/components/primitives/VNCIframe';
import { VNCViewer } from '../src/components/primitives/VNCViewer';

const SRC = 'http://localhost:6901/vnc.html';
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
});

const render = (src: string) => act(async () => root.render(<VNCViewer src={src} />));
const frame = () => container.querySelector('iframe');
const button = () => container.querySelector('button')!;

describe('VNCViewer', () => {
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

  it('sandboxes the frame without navigation or popup escapes', async () => {
    await render(SRC);
    expect(frame()?.getAttribute('src')).toBe(SRC);
    expect(frame()?.getAttribute('sandbox')).toBe('allow-scripts allow-same-origin allow-forms');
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

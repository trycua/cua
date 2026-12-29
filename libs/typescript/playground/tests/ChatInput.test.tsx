import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ChatInput } from '../src/components/primitives/ChatInput';
import type { VM } from '../src/types';

const makeVm = (vncUrl: string | null): VM => ({
  id: 'row-1',
  vmId: 'vm-1',
  name: 'Test VM',
  status: 'running',
  vncUrl,
});

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

async function renderInput(vncUrl: string | null, customVncUrl?: string) {
  const vm = makeVm(vncUrl);
  await act(async () => {
    root.render(
      <ChatInput
        currentInput=""
        onInputChange={() => {}}
        onSendMessage={() => {}}
        onStopResponse={() => {}}
        isGenerating={false}
        computers={[vm]}
        selectedComputer={vm}
        onComputerChange={() => {}}
        availableModels={[]}
        onModelChange={() => {}}
        customVncUrl={customVncUrl}
      />
    );
  });
}

const openVncButton = () =>
  container.querySelector<HTMLButtonElement>('button[aria-label="Open VNC in new tab"]');

describe('ChatInput Open VNC button', () => {
  it.each([
    'javascript:alert(1)',
    'data:text/html,<script>alert(1)</script>',
    'blob:https://example.com/id',
    'vbscript:msgbox(1)',
  ])('hides the button and does not call window.open for %s', async (badUrl) => {
    const openSpy = vi.spyOn(window, 'open').mockImplementation(() => null);
    await renderInput(badUrl);
    expect(openVncButton()).toBeNull();
    expect(openSpy).not.toHaveBeenCalled();

    // Unsafe customVncUrl override also hides the button instead of opening it.
    await renderInput('https://vnc.example.com/vnc.html', badUrl);
    expect(openVncButton()).toBeNull();
    expect(openSpy).not.toHaveBeenCalled();
  });

  it('opens the canonical parsed href with noopener,noreferrer', async () => {
    const openSpy = vi.spyOn(window, 'open').mockImplementation(() => null);
    await renderInput('  HTTPS://VNC.EXAMPLE.COM:6901  ');

    const btn = openVncButton();
    expect(btn).not.toBeNull();
    await act(async () => {
      btn!.click();
    });
    expect(openSpy).toHaveBeenCalledExactlyOnceWith(
      'https://vnc.example.com:6901/',
      '_blank',
      'noopener,noreferrer'
    );
  });
});

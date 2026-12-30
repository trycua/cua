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

describe('ChatInput sandbox selection in a chat with messages', () => {
  const custom = (id: string) => ({ id, name: 'Same name', url: `https://${id}.example.com` });
  const trigger = async (listed: string[], isMobile: boolean) => {
    await act(async () => {
      root.render(
        <ChatInput
          currentInput=""
          onInputChange={() => {}}
          onSendMessage={() => {}}
          onStopResponse={() => {}}
          isGenerating={false}
          computers={listed.map(custom)}
          selectedComputer={custom('used')}
          onComputerChange={() => {}}
          availableModels={[]}
          onModelChange={() => {}}
          hasMessages
          isMobile={isMobile}
        />
      );
    });
    return container.querySelector<HTMLButtonElement>('button[role="combobox"]')!;
  };

  it.each([false, true])('is locked while the sandbox exists (mobile: %s)', async (isMobile) => {
    expect((await trigger(['used', 'other'], isMobile)).disabled).toBe(true);
  });

  it.each([false, true])(
    'lets the user replace a sandbox that was removed (mobile: %s)',
    async (isMobile) => {
      const select = await trigger(['other'], isMobile);
      expect(select.disabled).toBe(false);
      expect(select.textContent).toBe('Sandbox');
    }
  );
});

describe('ChatInput Enter key', () => {
  const pressEnter = async (vm: VM, init: KeyboardEventInit = {}, isMobile = false) => {
    const onSendMessage = vi.fn();
    await act(async () => {
      root.render(
        <ChatInput
          currentInput="delete the file"
          onInputChange={() => {}}
          onSendMessage={onSendMessage}
          onStopResponse={() => {}}
          isGenerating={false}
          computers={[vm]}
          selectedComputer={vm}
          onComputerChange={() => {}}
          availableModels={[]}
          onModelChange={() => {}}
          isMobile={isMobile}
        />
      );
    });
    const event = new KeyboardEvent('keydown', {
      key: 'Enter',
      bubbles: true,
      cancelable: true,
      ...init,
    });
    // happy-dom does not take isComposing from the options
    Object.defineProperty(event, 'isComposing', { value: init.isComposing ?? false });
    await act(async () => {
      container.querySelector('textarea')!.dispatchEvent(event);
    });
    return onSendMessage;
  };

  it.each([false, true])('sends to a running sandbox (mobile: %s)', async (isMobile) => {
    expect(await pressEnter(makeVm(null), {}, isMobile)).toHaveBeenCalledTimes(1);
  });

  it.each([false, true])(
    'does not send to a stopped sandbox, like the button (mobile: %s)',
    async (isMobile) => {
      const stopped = { ...makeVm(null), status: 'stopped' };
      expect(await pressEnter(stopped, {}, isMobile)).not.toHaveBeenCalled();
    }
  );

  it('does not send while an input method is composing text', async () => {
    expect(await pressEnter(makeVm(null), { isComposing: true })).not.toHaveBeenCalled();
  });
});

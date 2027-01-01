// Keys that an input method (Japanese, Chinese, Korean) takes must not send a message or close a dialog.
import { MotionGlobalConfig } from 'motion/react';
import { act, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// lottie-web accesses canvas 2D context at module load time, which happy-dom does not implement.
vi.mock('lottie-react', () => ({ default: () => null }));

const agent = vi.hoisted(() => ({
  handleSendMessage: vi.fn(),
  handleStopResponse: vi.fn(),
  handleRetry: vi.fn(),
}));
vi.mock('../src/hooks/useAgentRequest', () => ({ useAgentRequest: () => agent }));

import type { PlaygroundAdapters } from '../src/adapters/types';
import { ChatPanel } from '../src/components/composed/ChatPanel';
import { AddSandboxModal } from '../src/components/modals/AddSandboxModal';
import { ChatInput } from '../src/components/primitives/ChatInput';
import { ChatProvider } from '../src/context/ChatProvider';
import { PlaygroundProvider } from '../src/context/PlaygroundProvider';
import type { Chat } from '../src/types';

const computer = { id: 'one', name: 'one', url: 'https://one.example.com' };
const chat: Chat = {
  id: 'chat',
  name: 'chat',
  model: { id: 'm', name: 'M' },
  computer,
  created: new Date(0),
  updated: new Date(0),
  messages: [],
};
const adapters = {
  persistence: { loadChats: async () => [] },
  computer: { listComputers: async () => [] },
  inference: { getConfig: async () => ({}), getAvailableModels: async () => [] },
} as unknown as PlaygroundAdapters;

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  MotionGlobalConfig.skipAnimations = true;
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  MotionGlobalConfig.skipAnimations = false;
  vi.unstubAllGlobals();
  vi.clearAllMocks();
});

const render = (node: ReactNode) => act(async () => root.render(node));

function press(target: Element, key: string, keyCode: number, isComposing = false) {
  const event = new KeyboardEvent('keydown', { key, keyCode, bubbles: true, cancelable: true });
  // happy-dom does not take isComposing from the options
  Object.defineProperty(event, 'isComposing', { value: isComposing });
  return act(async () => void target.dispatchEvent(event));
}

function type(input: HTMLInputElement, value: string) {
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
  return act(async () => void input.dispatchEvent(new Event('input', { bubbles: true })));
}

describe.each([
  ['during the composition', true],
  ['after the composition ended, as in WebKit', false],
])('a key the input method took, reported %s', (_when, isComposing) => {
  it.each([false, true])('does not send from ChatInput (mobile: %s)', async (isMobile) => {
    const onSendMessage = vi.fn();
    await render(
      <ChatInput
        currentInput="日本語"
        onInputChange={() => {}}
        onSendMessage={onSendMessage}
        onStopResponse={() => {}}
        isGenerating={false}
        computers={[computer]}
        selectedComputer={computer}
        onComputerChange={() => {}}
        availableModels={[]}
        onModelChange={() => {}}
        isMobile={isMobile}
      />
    );
    const box = container.querySelector('textarea')!;
    await press(box, 'Enter', 229, isComposing);
    expect(onSendMessage).not.toHaveBeenCalled();
    await press(box, 'Enter', 13);
    expect(onSendMessage).toHaveBeenCalledOnce();
  });

  it('does not send from ChatPanel', async () => {
    await render(
      <PlaygroundProvider adapters={adapters}>
        <ChatProvider chat={chat}>
          <ChatPanel />
        </ChatProvider>
      </PlaygroundProvider>
    );
    const box = container.querySelector<HTMLInputElement>('form input')!;
    await type(box, '日本語');
    await press(box, 'Enter', 229, isComposing);
    expect(agent.handleSendMessage).not.toHaveBeenCalled();
    await press(box, 'Enter', 13);
    expect(agent.handleSendMessage).toHaveBeenCalledOnce();
  });

  it('does not close the sandbox form and lose what was typed', async () => {
    const onClose = vi.fn();
    await render(
      <PlaygroundProvider adapters={adapters}>
        <AddSandboxModal isOpen onClose={onClose} />
      </PlaygroundProvider>
    );
    const custom = [...document.querySelectorAll('button')].find((b) =>
      b.textContent?.includes('Custom URL')
    )!;
    await act(async () => custom.click());
    const name = () => document.querySelector<HTMLInputElement>('#custom-name');
    await type(name()!, '開発用');
    await press(name()!, 'Escape', 229, isComposing);
    expect(onClose).not.toHaveBeenCalled();
    expect(name()?.value).toBe('開発用');
    await press(name()!, 'Escape', 27);
    expect(onClose).toHaveBeenCalledOnce();
  });
});

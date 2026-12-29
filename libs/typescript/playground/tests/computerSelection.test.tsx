import { MotionGlobalConfig } from 'motion/react';
import { act, type ComponentProps } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ComputerInfo, PlaygroundAdapters } from '../src/adapters/types';
import { ChatContent } from '../src/components/composed/ChatContent';
import { EmptyStateWithInput } from '../src/components/composed/EmptyState';
import type { ChatInput } from '../src/components/primitives/ChatInput';
import { ChatProvider } from '../src/context/ChatProvider';
import { PlaygroundProvider } from '../src/context/PlaygroundProvider';
import { usePlayground } from '../src/hooks/usePlayground';
import { getComputerId, type Chat } from '../src/types';

let input: ComponentProps<typeof ChatInput>;
vi.mock('../src/components/primitives/ChatInput', () => ({
  ChatInput: (props: ComponentProps<typeof ChatInput>) => {
    input = props;
    return null;
  },
}));

// lottie-web accesses canvas 2D context at module load time, which happy-dom does not implement.
vi.mock('lottie-react', () => ({ default: () => null }));

// The id of one VM is the vmId of another.
const vm = (id: string, vmId: string) =>
  ({
    id,
    vmId,
    name: `vm-${vmId}`,
    agentUrl: `https://vm-${vmId}.example.com`,
    vncUrl: '',
    status: 'running',
  }) as ComputerInfo;
const computers = [vm('2', '1'), vm('3', '2')];
const chat: Chat = {
  id: 'A',
  name: 'A',
  computer: { id: '2', name: 'vm-1', url: 'https://vm-1.example.com' },
  created: new Date(0),
  updated: new Date(0),
  messages: [],
};

let currentComputerId: string | null;
function Current() {
  currentComputerId = usePlayground().state.currentComputerId;
  return null;
}

// happy-dom rejects the animations that unmounting cancels
MotionGlobalConfig.skipAnimations = true;

let container: HTMLDivElement;
let root: Root;
beforeEach(() => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  container = document.createElement('div');
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  vi.unstubAllGlobals();
});

describe('choosing a computer', () => {
  it.each([
    [
      'a chat',
      <ChatProvider key="chat" chat={chat}>
        <ChatContent />
      </ChatProvider>,
    ],
    [
      'the empty state',
      <EmptyStateWithInput
        key="empty"
        onCreateAndSend={async () => {}}
        isMobile={false}
        draftChat={chat}
      />,
    ],
  ])('in %s selects the computer that was picked', async (_name, view) => {
    const adapters = {
      persistence: { loadChats: async () => [], saveChat: async (c: Chat) => c },
      computer: { listComputers: async () => computers },
      inference: { getAvailableModels: async () => [] },
    } as unknown as PlaygroundAdapters;
    await act(async () =>
      root.render(
        <PlaygroundProvider adapters={adapters}>
          <Current />
          {view}
        </PlaygroundProvider>
      )
    );

    const selected = () => input.selectedComputer && getComputerId(input.selectedComputer);
    expect(selected()).toBe('1');
    const picked = input.computers.find((c) => c.name === 'vm-2');
    await act(async () => input.onComputerChange(picked ? getComputerId(picked) : ''));

    expect(currentComputerId).toBe('3');
    expect(selected()).toBe('2');
  });
});

describe('a chat without messages', () => {
  it('says why nothing was sent', async () => {
    const adapters = {
      persistence: { loadChats: async () => [], saveChat: async (c: Chat) => c },
      computer: { listComputers: async () => computers },
      inference: { getAvailableModels: async () => [] },
    } as unknown as PlaygroundAdapters;
    await act(async () =>
      root.render(
        <PlaygroundProvider adapters={adapters}>
          <ChatProvider chat={chat}>
            <ChatContent />
          </ChatProvider>
        </PlaygroundProvider>
      )
    );
    expect(container.querySelector('[role="alert"]')).toBeNull();
    await act(async () => input.onInputChange('go'));
    await act(async () => input.onSendMessage());
    expect(container.querySelector('[role="alert"]')?.textContent).toContain(
      'Please select a model before sending a message.'
    );
  });
});

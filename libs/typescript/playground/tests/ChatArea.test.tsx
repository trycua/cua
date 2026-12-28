import { MotionGlobalConfig } from 'motion/react';
import { act, type Dispatch } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// lottie-web accesses canvas 2D context at module load time, which happy-dom does not implement.
vi.mock('lottie-react', () => ({ default: () => null }));

import type { PlaygroundAdapters } from '../src/adapters/types';
import { ChatArea } from '../src/components/composed/ChatArea';
import { ChatProvider } from '../src/context/ChatProvider';
import { PlaygroundProvider } from '../src/context/PlaygroundProvider';
import { useChatDispatch } from '../src/hooks/usePlayground';
import type { Chat, ChatAction } from '../src/types';
import { AgentRequestRejectedError, createAgentResponse } from '../src/utils/agentClient';

let dispatchChat: Dispatch<ChatAction>;

function DispatchProbe() {
  dispatchChat = useChatDispatch();
  return null;
}

const initialChat: Chat = {
  id: 'chat-1',
  name: 'Chat 1',
  created: new Date(0),
  updated: new Date(0),
  messages: [{ type: 'message', role: 'user', content: 'hello' }],
};

const adapters = {
  persistence: {
    loadChats: async () => [initialChat],
    saveChat: async (c: Chat) => c,
    saveMessages: async () => {},
  },
  computer: { listComputers: async () => [] },
  inference: {
    getConfig: async () => ({}),
    getAvailableModels: async () => [],
  },
} as unknown as PlaygroundAdapters;

let container: HTMLDivElement;
let root: Root;

beforeEach(async () => {
  MotionGlobalConfig.skipAnimations = true;
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
  await act(async () => {
    root.render(
      <PlaygroundProvider adapters={adapters} initialChats={[initialChat]}>
        <ChatProvider chat={initialChat}>
          <DispatchProbe />
          <ChatArea onRetry={() => {}} onStopResponse={() => {}} onTimeout={() => {}} />
        </ChatProvider>
      </PlaygroundProvider>
    );
  });
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  MotionGlobalConfig.skipAnimations = false;
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('ChatArea retry banner', () => {
  it('shows 1-based retry attempts with server busy copy from 1/3 through 3/3', async () => {
    for (const attempt of [1, 2, 3]) {
      await act(async () => {
        dispatchChat({ type: 'SET_RETRY_STATE', payload: { attempt, maxRetries: 3 } });
      });
      expect(container.textContent).toContain(`Server busy. Retrying... (attempt ${attempt}/3)`);
      expect(container.textContent).not.toContain('Connection failed');
      expect(container.textContent).not.toContain('4/3');
    }
  });

  it('tracks createAgentResponse onRetry from attempt 1/3 to 3/3 and never 4/3', async () => {
    vi.useFakeTimers();
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response('{}', { status: 503 }))
    );

    const seen: string[] = [];
    const pending = createAgentResponse(
      'https://agent.example.com',
      { model: 'cua/m', input: [] },
      {
        idempotencyKey: 'k-1',
        signal: new AbortController().signal,
        onRetry: (attempt, maxRetries) => {
          dispatchChat({ type: 'SET_RETRY_STATE', payload: { attempt, maxRetries } });
        },
      }
    ).catch((err: unknown) => err);

    for (const delayMs of [0, 1000, 2000]) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(delayMs);
      });
      const match = container.textContent?.match(
        /Server busy\. Retrying\.\.\. \(attempt \d+\/\d+\)/
      );
      if (match) seen.push(match[0]);
      expect(container.textContent).not.toContain('4/3');
    }

    await act(async () => {
      await vi.advanceTimersByTimeAsync(4000);
    });
    const error = await pending;
    expect(error).toBeInstanceOf(AgentRequestRejectedError);
    expect(seen).toEqual([
      'Server busy. Retrying... (attempt 1/3)',
      'Server busy. Retrying... (attempt 2/3)',
      'Server busy. Retrying... (attempt 3/3)',
    ]);
  });
});

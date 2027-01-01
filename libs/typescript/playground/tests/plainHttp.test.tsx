import { MotionGlobalConfig } from 'motion/react';
import { act, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// lottie-web accesses canvas 2D context at module load time, which happy-dom does not implement.
vi.mock('lottie-react', () => ({ default: () => null }));

import { createLocalAdapter } from '../src/adapters/local';
import { ChatContent } from '../src/components/composed/ChatContent';
import { ChatList } from '../src/components/composed/ChatList';
import { ChatSidebar } from '../src/components/composed/ChatSidebar';
import { PlaygroundContent } from '../src/components/composed/PlaygroundContent';
import { Playground } from '../src/components/Playground';
import { PlaygroundProvider } from '../src/context/PlaygroundProvider';

const UUID_V4 = /^[\da-f]{8}-[\da-f]{4}-4[\da-f]{3}-[89ab][\da-f]{3}-[\da-f]{12}$/;

const reply = {
  type: 'message',
  role: 'assistant',
  content: [{ type: 'output_text', text: 'done' }],
};
const local = () =>
  createLocalAdapter({
    agentUrl: 'https://agent.example.com',
    providerApiKeys: { openai: 'o-key' },
  });

const fetchMock = vi.fn<typeof fetch>();
let root: Root;
let container: HTMLDivElement;
const render = (node: ReactNode) => act(async () => root.render(node));

beforeEach(() => {
  MotionGlobalConfig.skipAnimations = true;
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  // All a browser gives a page on http://192.168.1.20, which is not a secure context
  const { crypto } = globalThis;
  vi.stubGlobal('crypto', { getRandomValues: crypto.getRandomValues.bind(crypto) });
  fetchMock.mockReset();
  fetchMock.mockImplementation(async () => new Response(JSON.stringify({ output: [reply] })));
  vi.stubGlobal('fetch', fetchMock);
  vi.spyOn(console, 'error').mockImplementation(() => {});
  Element.prototype.scrollIntoView ??= () => {};
  localStorage.clear();
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  MotionGlobalConfig.skipAnimations = false;
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('a playground served over plain HTTP', () => {
  it.each([
    ['Playground', () => <Playground adapters={local()} showVNCViewer={false} />],
    [
      'PlaygroundContent',
      () => (
        <PlaygroundProvider adapters={local()}>
          <PlaygroundContent
            renderChatContent={({ shouldAutoSendFirstMessage, onAutoSendComplete }) => (
              <ChatContent
                shouldAutoSendFirstMessage={shouldAutoSendFirstMessage}
                onAutoSendComplete={onAutoSendComplete}
              />
            )}
          />
        </PlaygroundProvider>
      ),
    ],
  ])('sends the first message to the agent (%s)', async (_name, app) => {
    await render(app());
    const textarea = container.querySelector('textarea')!;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(
        textarea,
        'open the calculator'
      );
      textarea.dispatchEvent(new Event('input', { bubbles: true }));
    });
    await act(async () => {
      textarea.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    });

    // The animations load their own files
    const steps = fetchMock.mock.calls.filter(([url]) => String(url).endsWith('/responses'));
    expect(steps).toHaveLength(1);
    const headers = steps[0][1]?.headers as Record<string, string>;
    expect(headers['Idempotency-Key']).toMatch(UUID_V4);
    const [saved] = await local().persistence.loadChats();
    expect(saved.id).toMatch(UUID_V4);
    expect(saved.messages).toEqual([
      { type: 'message', role: 'user', content: 'open the calculator' },
      reply,
    ]);
  });

  it.each([
    ['ChatList', ChatList],
    ['ChatSidebar', ChatSidebar],
  ])('creates a chat from %s', async (_name, List) => {
    await render(
      <PlaygroundProvider adapters={local()}>
        <List />
      </PlaygroundProvider>
    );
    const newChat = [...container.querySelectorAll('button')].find(
      (b) => b.textContent?.trim() === 'New Chat'
    )!;
    await act(async () => newChat.click());
    const chats = await local().persistence.loadChats();
    expect(chats.map(({ id }) => id)).toEqual([expect.stringMatching(UUID_V4)]);
  });

  it('adds sandboxes with different ids', async () => {
    const { computer } = createLocalAdapter();
    const add = (name: string) =>
      computer.addCustomComputer!({
        name,
        agentUrl: `https://${name}.example.com`,
        vncUrl: '',
        status: 'running',
      });
    const ids = [(await add('one')).id, (await add('two')).id];
    expect(ids).toEqual([expect.stringMatching(UUID_V4), expect.stringMatching(UUID_V4)]);
    expect(ids[0]).not.toBe(ids[1]);
    expect((await computer.listComputers()).map(({ id }) => id)).toEqual(ids);
  });
});

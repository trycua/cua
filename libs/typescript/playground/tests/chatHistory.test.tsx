import { MotionGlobalConfig } from 'motion/react';
import { act, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// lottie-web accesses canvas 2D context at module load time, which happy-dom does not implement.
vi.mock('lottie-react', () => ({ default: () => null }));

import { createLocalAdapter } from '../src/adapters/local';
import type { ComputerInfo, PlaygroundAdapters } from '../src/adapters/types';
import { ChatContent } from '../src/components/composed/ChatContent';
import { ChatList } from '../src/components/composed/ChatList';
import { ComputerList } from '../src/components/composed/ComputerList';
import { ChatSidebar } from '../src/components/composed/ChatSidebar';
import { PlaygroundContent } from '../src/components/composed/PlaygroundContent';
import { Playground } from '../src/components/Playground';
import { DeferredChatsLoader } from '../src/components/primitives/DeferredChatsLoader';
import { ChatProvider } from '../src/context/ChatProvider';
import { PlaygroundProvider } from '../src/context/PlaygroundProvider';
import { useAgentRequest } from '../src/hooks/useAgentRequest';
import { useChat, useChatDispatch, usePlayground } from '../src/hooks/usePlayground';
import type { AgentMessage, Chat } from '../src/types';

const user = (content: string): AgentMessage => ({ type: 'message', role: 'user', content });
const reply = {
  type: 'message',
  role: 'assistant',
  content: [{ type: 'output_text', text: 'ok' }],
} as unknown as AgentMessage;
const history = [user('one'), reply];

const computer = (id: string, extra: Partial<ComputerInfo> = {}): ComputerInfo => ({
  id,
  name: id,
  agentUrl: `https://${id}.example.com`,
  vncUrl: '',
  status: 'running',
  ...extra,
});
const chat = (id: string, extra: Partial<Chat> = {}): Chat => ({
  id,
  name: id,
  model: { id: 'm', name: 'M' },
  computer: { id: 'one', name: 'one', url: 'https://one.example.com' },
  created: new Date(0),
  updated: new Date(0),
  messages: [],
  ...extra,
});

function useProbe() {
  return { agent: useAgentRequest(), chat: useChat(), chatDispatch: useChatDispatch() };
}
let probe: ReturnType<typeof useProbe>;
let playground: ReturnType<typeof usePlayground>;
function Probe() {
  probe = useProbe();
  return null;
}
// Unkeyed like Playground: the provider instance is reused when the active chat changes.
function ActiveChat() {
  playground = usePlayground();
  const { state } = playground;
  const active = state.chats.find((c) => c.id === state.activeChatId);
  return active ? (
    <ChatProvider chat={active}>
      <Probe />
    </ChatProvider>
  ) : null;
}

function PlaygroundProbe() {
  playground = usePlayground();
  return null;
}

type Overrides = { [K in keyof PlaygroundAdapters]?: Partial<PlaygroundAdapters[K]> };
const makeAdapters = (chats: Chat[], overrides: Overrides = {}) =>
  ({
    persistence: {
      loadChats: async () => chats,
      saveChat: async (c: Chat) => c,
      saveMessages: async () => {},
      deleteChat: async () => {},
      ...overrides.persistence,
    },
    computer: {
      listComputers: async () => [computer('one'), computer('two')],
      ...overrides.computer,
    },
    inference: {
      getConfig: async () => ({}),
      getAvailableModels: async () => [
        {
          name: 'P',
          models: [
            { id: 'm', name: 'M' },
            { id: 'n', name: 'N' },
          ],
        },
      ],
    },
  }) as unknown as PlaygroundAdapters;

const fetchMock = vi.fn<typeof fetch>();
let root: Root;
let container: HTMLDivElement;

const render = (node: ReactNode) => act(async () => root.render(node));
const open = (id: string) =>
  act(async () => playground.dispatch({ type: 'SET_ACTIVE_CHAT_ID', payload: id }));
const click = (el: Element) =>
  act(async () => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }));
  });
const button = (text: string) =>
  [...document.querySelectorAll('button')].filter((b) => b.textContent?.trim() === text).at(-1)!;
async function send(text: string) {
  await act(async () => probe.chatDispatch({ type: 'SET_INPUT', payload: text }));
  await act(async () => {
    void probe.agent.handleSendMessage();
  });
}
async function typeAndSubmit(text: string) {
  const textarea = container.querySelector('textarea')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!.call(
      textarea,
      text
    );
    textarea.dispatchEvent(new Event('input', { bubbles: true }));
  });
  await act(async () => {
    textarea.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
  });
}

beforeEach(() => {
  MotionGlobalConfig.skipAnimations = true;
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  vi.stubGlobal('fetch', fetchMock.mockReset());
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

describe('switching the sandbox or model of a chat', () => {
  it('is still in effect after a reload', async () => {
    const id = '3f0c1c1e-6c1f-4a55-9d0f-0d6f5a3e8a11';
    const local = createLocalAdapter();
    await local.persistence.saveChat(chat(id, { messages: history }));
    await render(
      <PlaygroundProvider adapters={local}>
        <ActiveChat />
      </PlaygroundProvider>
    );
    await open(id);
    await act(async () => {
      probe.chatDispatch({ type: 'SET_MODEL', payload: { id: 'n', name: 'N' } });
      probe.chatDispatch({
        type: 'SET_COMPUTER',
        payload: { id: 'two', name: 'two', url: 'https://two.example.com' },
      });
    });
    const [saved] = await createLocalAdapter().persistence.loadChats();
    expect(saved.computer?.id).toBe('two');
    expect(saved.model?.id).toBe('n');
    expect(saved.messages).toEqual(history);
  });

  it('does not touch a chat that was only opened', async () => {
    const saveChat = vi.fn(async (c: Chat) => c);
    const chats = [
      chat('1', { messages: history }),
      chat('2', { messages: history, model: { id: 'n', name: 'N' } }),
    ];
    await render(
      <PlaygroundProvider adapters={makeAdapters(chats, { persistence: { saveChat } })}>
        <ActiveChat />
      </PlaygroundProvider>
    );
    await open('1');
    await open('2');
    expect(probe.chat.model?.id).toBe('n');
    expect(saveChat).not.toHaveBeenCalled();
    expect(playground.state.chats.map((c) => c.updated.getTime())).toEqual([0, 0]);
  });

  it('does not save a chat without the history that has not arrived yet', async () => {
    let finishLoad!: (c: Chat) => void;
    const saveChat = vi.fn(async (c: Chat) => c);
    const loadChat = () => new Promise<Chat>((resolve) => (finishLoad = resolve));
    // Without a computer the provider fills in the selected one by itself
    const adapters = makeAdapters([chat('1', { computer: undefined })], {
      persistence: { saveChat, loadChat },
    });
    await render(
      <PlaygroundProvider adapters={adapters}>
        <ActiveChat />
        <ChatList />
      </PlaygroundProvider>
    );
    await click(button('1'));
    expect(probe.chat.computer?.id).toBe('one');
    expect(saveChat).not.toHaveBeenCalled();

    await act(async () => finishLoad(chat('1', { messages: history })));
    expect(saveChat).toHaveBeenCalledTimes(1);
    expect(saveChat.mock.calls[0][0]).toMatchObject({ computer: { id: 'one' }, messages: history });
  });
});

describe('New Chat', () => {
  it.each([
    ['ChatList', ChatList],
    ['ChatSidebar', ChatSidebar],
  ])('works in %s while the open chat could not be loaded', async (_name, List) => {
    const loadChat = async () => Promise.reject(new Error('offline'));
    await render(
      <PlaygroundProvider adapters={makeAdapters([chat('1')], { persistence: { loadChat } })}>
        <ActiveChat />
        <List />
      </PlaygroundProvider>
    );
    await open('1');
    await click(button('New Chat'));
    expect(playground.state.chats).toHaveLength(2);
    // That one is blank, so there is no need for another
    await click(button('New Chat'));
    expect(playground.state.chats).toHaveLength(2);
  });
});

describe('a chat opened because another one was deleted', () => {
  it('loads its history before anything can be sent in it', async () => {
    let finishLoad!: (c: Chat) => void;
    const saveMessages = vi.fn(async () => {});
    const loadChat = vi.fn(() => new Promise<Chat>((resolve) => (finishLoad = resolve)));
    const adapters = makeAdapters([chat('A', { messages: history }), chat('B')], {
      persistence: { saveMessages, loadChat },
    });
    await render(
      <PlaygroundProvider adapters={adapters}>
        <ActiveChat />
      </PlaygroundProvider>
    );
    await open('A');
    await act(async () => playground.dispatch({ type: 'DELETE_CHAT', payload: 'A' }));
    expect(playground.state.activeChatId).toBe('B');
    fetchMock.mockImplementation(async () => new Response(JSON.stringify({ output: [reply] })));
    await send('new');
    expect(saveMessages).not.toHaveBeenCalled();
    expect(fetchMock).not.toHaveBeenCalled();

    expect(loadChat).toHaveBeenCalledTimes(1);
    await act(async () => finishLoad(chat('B', { messages: history })));
    await act(async () => {
      void probe.agent.handleSendMessage();
    });
    expect(saveMessages).toHaveBeenLastCalledWith('B', [...history, user('new'), reply]);
  });

  it('says so when its history cannot be loaded', async () => {
    const loadChat = async () => {
      throw new Error('offline');
    };
    await render(
      <PlaygroundProvider adapters={makeAdapters([chat('A')], { persistence: { loadChat } })}>
        <ActiveChat />
      </PlaygroundProvider>
    );
    await open('A');
    expect(probe.chat.chatError?.message).toBe('Failed to load chat: offline');
  });
});

describe('chats that arrive late', () => {
  it('do not remove a chat created in the meantime', async () => {
    let finish!: (chats: Chat[]) => void;
    const chatsPromise = new Promise<Chat[]>((resolve) => (finish = resolve));
    await render(
      <PlaygroundProvider adapters={makeAdapters([])}>
        <ActiveChat />
        <DeferredChatsLoader chatsPromise={chatsPromise} />
      </PlaygroundProvider>
    );
    await act(async () => {
      playground.dispatch({ type: 'ADD_CHAT', payload: chat('new', { messages: history }) });
      playground.dispatch({ type: 'ADD_CHAT', payload: chat('gone') });
    });
    await act(async () => playground.dispatch({ type: 'DELETE_CHAT', payload: 'gone' }));
    await act(async () => finish([chat('old'), chat('new'), chat('gone')]));
    expect(playground.state.chats.map((c) => [c.id, c.messages.length])).toEqual([
      ['old', 0],
      ['new', 2],
    ]);
  });

  it.each([
    ['without messages', (c: Chat): Chat => ({ ...c, messages: [] })],
    ['with messages', (c: Chat): Chat => ({ ...c, messages: [...c.messages] })],
  ])(
    'do not hide the first message of a chat that is still being saved (listed %s)',
    async (_name, list) => {
      let finish!: (chats: Chat[]) => void;
      const chatsPromise = new Promise<Chat[]>((resolve) => (finish = resolve));
      let stored!: Chat;
      let finishSave!: () => void;
      const saveMessages = vi.fn(async () => {});
      const adapters = makeAdapters([], {
        persistence: {
          // The server has stored the new chat, but its answer is still on the way
          saveChat: vi
            .fn(async (c: Chat) => c)
            .mockImplementationOnce((c) => {
              stored = c;
              return new Promise((resolve) => (finishSave = () => resolve(c)));
            }),
          loadChat: async () => stored,
          saveMessages,
        },
      });
      fetchMock.mockImplementation(async () => new Response(JSON.stringify({ output: [reply] })));
      await render(
        <PlaygroundProvider adapters={adapters} initialChats={[]}>
          <DeferredChatsLoader chatsPromise={chatsPromise} />
          <PlaygroundContent
            renderChatContent={({ shouldAutoSendFirstMessage, onAutoSendComplete }) => (
              <>
                <Probe />
                <ChatContent
                  shouldAutoSendFirstMessage={shouldAutoSendFirstMessage}
                  onAutoSendComplete={onAutoSendComplete}
                />
              </>
            )}
          />
          <PlaygroundProbe />
        </PlaygroundProvider>
      );
      await typeAndSubmit('open the calculator');
      await act(async () => finish([chat('old'), list(stored)]));
      await act(async () => finishSave());

      expect(playground.state.chats.map((c) => c.id)).toEqual(['old', stored.id]);
      const requests = fetchMock.mock.calls.filter(([url]) => String(url).endsWith('/responses'));
      expect(requests).toHaveLength(1);
      expect(JSON.parse(String(requests[0][1]?.body)).input).toEqual([user('open the calculator')]);
      expect(saveMessages).toHaveBeenLastCalledWith(stored.id, [
        user('open the calculator'),
        reply,
      ]);

      await send('and close it');
      expect(saveMessages).toHaveBeenLastCalledWith(stored.id, [
        user('open the calculator'),
        reply,
        user('and close it'),
        reply,
      ]);
    }
  );

  it('are kept when they arrive before the computers', async () => {
    let finish!: (computers: ComputerInfo[]) => void;
    const listComputers = () => new Promise<ComputerInfo[]>((resolve) => (finish = resolve));
    await render(
      <PlaygroundProvider
        adapters={makeAdapters([], { computer: { listComputers } })}
        initialChats={[]}
      >
        <ActiveChat />
        <DeferredChatsLoader chatsPromise={Promise.resolve([chat('old')])} />
      </PlaygroundProvider>
    );
    await act(async () => finish([]));
    expect(playground.state.initialized).toBe(true);
    expect(playground.state.chats.map((c) => c.id)).toEqual(['old']);
  });

  it('replace the chats of the previous user, and an error, when the adapters change', async () => {
    const app = (adapters: PlaygroundAdapters) => (
      <PlaygroundProvider adapters={adapters}>
        <ActiveChat />
      </PlaygroundProvider>
    );
    await render(app(makeAdapters([chat('first')])));
    const loadChats = async () => Promise.reject(new Error('Session expired'));
    await render(app(makeAdapters([], { persistence: { loadChats } })));
    expect(playground.state.error).toBe('Session expired');
    await render(app(makeAdapters([chat('second')])));
    expect(playground.state.chats.map((c) => c.id)).toEqual(['second']);
    expect(playground.state.error).toBeNull();
  });

  it('do not reset the playground when the host renders again with an equal list', async () => {
    const adapters = makeAdapters([]);
    const app = (initialChats: Chat[]) => (
      <PlaygroundProvider adapters={adapters} initialChats={initialChats}>
        <ActiveChat />
      </PlaygroundProvider>
    );
    await render(app([]));
    await act(async () =>
      playground.dispatch({ type: 'ADD_CHAT', payload: chat('new', { messages: history }) })
    );
    await render(app([]));
    expect(playground.state.chats.map((c) => c.id)).toEqual(['new']);
    await render(app([chat('later')]));
    expect(playground.state.chats.map((c) => c.id)).toEqual(['later', 'new']);
  });
});

describe('creating a chat', () => {
  it('saves one chat for one click on New Chat', async () => {
    const saveChat = vi.fn(async (c: Chat) => c);
    await render(
      <Playground
        adapters={makeAdapters([], { persistence: { saveChat } })}
        showVNCViewer={false}
      />
    );
    await click(button('New Chat'));
    expect(saveChat).toHaveBeenCalledTimes(1);
    expect(saveChat.mock.calls[0][0].computer?.id).toBe('one');
  });

  const failing = () =>
    makeAdapters([], {
      persistence: {
        saveChat: async () => {
          throw new Error('Browser storage is full.');
        },
      },
    });
  it.each([
    ['Playground', () => <Playground adapters={failing()} showVNCViewer={false} />],
    [
      'PlaygroundContent',
      () => (
        <PlaygroundProvider adapters={failing()}>
          <PlaygroundContent renderChatContent={() => null} />
        </PlaygroundProvider>
      ),
    ],
  ])('keeps the typed message when the chat cannot be saved (%s)', async (_name, app) => {
    await render(app());
    await typeAndSubmit('a long prompt');
    expect(container.textContent).toContain('Browser storage is full.');
    expect(container.querySelector('textarea')!.value).toBe('a long prompt');
  });
});

describe('deleting a computer', () => {
  const remove = async (overrides: Overrides['computer']) => {
    const onDeleteComputer = vi.fn();
    const computers = [computer('one', { isCustom: true })];
    await render(
      <PlaygroundProvider
        adapters={makeAdapters([], {
          computer: { listComputers: async () => computers, ...overrides },
        })}
      >
        <ActiveChat />
        <ComputerList onDeleteComputer={onDeleteComputer} />
      </PlaygroundProvider>
    );
    await click(container.querySelector('li button')!);
    await click(button('Delete'));
    await click(button('Delete'));
    return onDeleteComputer;
  };

  it('is not reported as done when it failed', async () => {
    const onDeleteComputer = await remove({
      removeCustomComputer: async () => {
        throw new Error('no access');
      },
    });
    expect(onDeleteComputer).not.toHaveBeenCalled();
    expect(playground.state.persistenceError).toBe('no access');
    expect(container.textContent).not.toContain('Are you sure');
  });

  it('reports a list that cannot be read again', async () => {
    let calls = 0;
    const onDeleteComputer = await remove({
      removeCustomComputer: async () => {},
      listComputers: async () => {
        if (calls++) throw new Error('unreadable');
        return [computer('one', { isCustom: true })];
      },
    });
    expect(onDeleteComputer).toHaveBeenCalledTimes(1);
    expect(playground.state.persistenceError).toBe('unreadable');
    expect(container.textContent).not.toContain('Are you sure');
  });
});

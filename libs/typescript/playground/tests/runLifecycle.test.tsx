import { MotionGlobalConfig } from 'motion/react';
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// lottie-web accesses canvas 2D context at module load time, which happy-dom does not implement.
vi.mock('lottie-react', () => ({ default: () => null }));

import { createLocalAdapter } from '../src/adapters/local';
import type { PlaygroundAdapters } from '../src/adapters/types';
import { ChatList } from '../src/components/composed/ChatList';
import { ChatSidebar } from '../src/components/composed/ChatSidebar';
import { Playground } from '../src/components/Playground';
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
};
const step = { type: 'reasoning', summary: [] };
const ok = (...output: unknown[]) => new Response(JSON.stringify({ output }));

const chat = (id: string, messages: AgentMessage[] = []): Chat => ({
  id,
  name: id,
  model: { id: 'm', name: 'M' },
  computer: { id: 'one', name: 'one', url: 'https://one.example.com' },
  created: new Date(0),
  updated: new Date(0),
  messages,
});

function useProbe() {
  return {
    agent: useAgentRequest(),
    chat: useChat(),
    chatDispatch: useChatDispatch(),
    playground: usePlayground(),
  };
}
let probe: ReturnType<typeof useProbe>;
let playground: ReturnType<typeof usePlayground>;
function Probe() {
  probe = useProbe();
  return null;
}
// Keyed like PlaygroundContent: opening another chat unmounts the previous one.
function KeyedChat() {
  playground = usePlayground();
  const { state } = playground;
  const active = state.chats.find((c) => c.id === state.activeChatId);
  return active ? (
    <ChatProvider key={active.id} chat={active}>
      <Probe />
    </ChatProvider>
  ) : null;
}

type Persistence = PlaygroundAdapters['persistence'];
const makeAdapters = (chats: Chat[], persistence: Partial<Persistence> = {}) =>
  ({
    persistence: {
      loadChats: async () => chats,
      saveChat: async (c: Chat) => c,
      saveMessages: async () => {},
      deleteChat: async () => {},
      ...persistence,
    },
    computer: {
      listComputers: async () => [
        {
          id: 'one',
          name: 'one',
          agentUrl: 'https://one.example.com',
          vncUrl: '',
          status: 'running',
        },
      ],
    },
    inference: {
      getConfig: async () => ({}),
      getAvailableModels: async () => [{ name: 'P', models: [{ id: 'm', name: 'M' }] }],
    },
  }) as unknown as PlaygroundAdapters;

const fetchMock = vi.fn<typeof fetch>();
/** Like a real server that never answers: fails only when the request is aborted. */
const hang: typeof fetch = (_url, init) =>
  new Promise((_resolve, reject) =>
    init!.signal!.addEventListener('abort', () => reject(init!.signal!.reason))
  );
const signalOf = (call: number) => fetchMock.mock.calls[call][1]!.signal!;
const agentCalls = () => fetchMock.mock.calls.filter(([url]) => String(url).endsWith('/responses'));

let root: Root;
let container: HTMLDivElement;
let mounted = false;

async function mount(adapters: PlaygroundAdapters, extra?: React.ReactNode) {
  await act(async () =>
    root.render(
      <PlaygroundProvider adapters={adapters}>
        <KeyedChat />
        {extra}
      </PlaygroundProvider>
    )
  );
}
const open = (id: string) =>
  act(async () => playground.dispatch({ type: 'SET_ACTIVE_CHAT_ID', payload: id }));
async function send(text: string) {
  await act(async () => probe.chatDispatch({ type: 'SET_INPUT', payload: text }));
  await act(async () => {
    void probe.agent.handleSendMessage();
  });
}
const button = (text: string) =>
  [...document.querySelectorAll('button')].filter((b) => b.textContent?.trim() === text).at(-1)!;
const click = (el: Element) =>
  act(async () => {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true }));
  });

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
  mounted = true;
});

afterEach(async () => {
  if (mounted) await act(async () => root.unmount());
  container.remove();
  MotionGlobalConfig.skipAnimations = false;
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('a run whose chat component was unmounted', () => {
  it('can still be stopped after returning to the chat', async () => {
    await mount(makeAdapters([chat('A'), chat('B')]));
    await open('A');
    fetchMock.mockImplementation(hang);
    await send('go');
    await open('B');
    await open('A');
    expect(playground.state.generatingChatIds.has('A')).toBe(true);

    await act(async () => probe.agent.handleStopResponse());
    expect(signalOf(0).aborted).toBe(true);
    expect(playground.state.generatingChatIds.size).toBe(0);
  });

  it('does not let a second run start on the same screen', async () => {
    await mount(makeAdapters([chat('A'), chat('B')]));
    await open('A');
    fetchMock.mockImplementation(hang);
    await send('go');
    await open('B');
    await open('A');
    await send('again');
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('shows its error when the user comes back', async () => {
    await mount(makeAdapters([chat('A'), chat('B')]));
    await open('A');
    let fail!: (error: unknown) => void;
    fetchMock.mockReturnValue(new Promise((_resolve, reject) => (fail = reject)));
    await send('go');
    await open('B');
    await act(async () => fail(new TypeError('Failed to fetch')));
    expect(probe.chat.chatError).toBeNull();
    await open('A');
    expect(probe.chat.chatError?.message).toMatch(/Failed to fetch/);
  });

  it('stops when the playground is closed', async () => {
    await mount(makeAdapters([chat('A')]));
    await open('A');
    let answer!: (response: Response) => void;
    fetchMock.mockReturnValueOnce(new Promise((resolve) => (answer = resolve)));
    fetchMock.mockImplementation(async () => ok(reply));
    await send('go');
    await act(async () => root.unmount());
    mounted = false;
    expect(signalOf(0).aborted).toBe(true);
    await act(async () => answer(ok(step)));
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });
});

describe('step timeout', () => {
  it('applies when nothing on screen counts down', async () => {
    await mount(makeAdapters([chat('A'), chat('B')]));
    await open('A');
    fetchMock.mockImplementation(hang);
    vi.useFakeTimers();
    await send('go');
    await open('B');
    await act(async () => vi.advanceTimersByTimeAsync(59_000));
    expect(signalOf(0).aborted).toBe(false);
    await act(async () => vi.advanceTimersByTimeAsync(1_000));
    expect(signalOf(0).aborted).toBe(true);
    expect(playground.state.generatingChatIds.size).toBe(0);
    await open('A');
    expect(probe.chat.chatError?.message).toMatch(/^Request timed out/);
  });
});

describe('deleting a chat', () => {
  it('stops its agent', async () => {
    await mount(makeAdapters([chat('A'), chat('B')]));
    await open('A');
    fetchMock.mockImplementation(hang);
    await send('go');
    await act(async () => playground.dispatch({ type: 'DELETE_CHAT', payload: 'A' }));
    expect(signalOf(0).aborted).toBe(true);
  });

  it.each([
    ['ChatList', ChatList],
    ['ChatSidebar', ChatSidebar],
  ])('waits for a save in progress, so the chat stays deleted (%s)', async (_name, List) => {
    const stored = new Set(['A']);
    let finishSave!: () => void;
    const adapters = makeAdapters([chat('A')], {
      saveMessages: (id) =>
        new Promise((resolve) => {
          finishSave = () => {
            stored.add(id);
            resolve();
          };
        }),
      deleteChat: async (id) => {
        stored.delete(id);
      },
    });
    await mount(adapters, <List />);
    await open('A');
    fetchMock.mockImplementation(hang);
    await send('go');

    const menu = [...container.querySelectorAll('button')].find(
      (b) => b.getAttribute('aria-haspopup') === 'menu'
    )!;
    await act(async () => {
      menu.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    });
    await click(
      [...document.querySelectorAll('[role="menuitem"]')].find((i) => i.textContent === 'Delete')!
    );
    await click(button('Delete'));
    await act(async () => finishSave());
    expect([...stored]).toEqual([]);
    expect(signalOf(0).aborted).toBe(true);
    expect(playground.state.chats).toEqual([]);
  });
});

describe('saving', () => {
  it('keeps the order when an earlier save is slower', async () => {
    let stored: AgentMessage[] = [];
    const releases: (() => void)[] = [];
    const saveMessages: Persistence['saveMessages'] = (_id, messages) =>
      new Promise((resolve) => {
        releases.push(() => {
          stored = messages;
          resolve();
        });
      });
    await mount(makeAdapters([chat('A')], { saveMessages }));
    await open('A');
    fetchMock.mockResolvedValue(ok(reply));
    await send('go');
    // Finish the newest request first, then whatever is left
    for (let i = 0; i < 4; i++) await act(async () => releases.pop()?.());
    expect(stored).toHaveLength(2);
  });

  it('keeps the title together with the first message in local storage', async () => {
    const local = createLocalAdapter({ agentUrl: 'http://localhost:8080' });
    await local.persistence.saveChat({ ...chat('A'), computer: undefined });
    const saveBoth = [
      local.persistence.saveChat({ ...chat('A'), name: 'My title' }),
      local.persistence.saveMessages('A', [user('go')]),
    ];
    await Promise.all(saveBoth);
    const [saved] = await local.persistence.loadChats();
    expect(saved.name).toBe('My title');
    expect(saved.messages).toHaveLength(1);
  });
});

describe('loading saved messages', () => {
  const history = [user('one'), reply as AgentMessage, user('two')];
  const chatButton = () =>
    [...container.querySelectorAll('button')].find((b) => b.textContent === 'A')!;

  it.each([
    ['ChatList', ChatList],
    ['ChatSidebar', ChatSidebar],
  ])('does not replace history that has not arrived yet (%s)', async (_name, List) => {
    const saveMessages = vi.fn(async () => {});
    let finishLoad!: (c: Chat) => void;
    const loadChat = () => new Promise<Chat>((resolve) => (finishLoad = resolve));
    await mount(makeAdapters([chat('A')], { saveMessages, loadChat }), <List />);
    await click(chatButton());
    fetchMock.mockImplementation(async () => ok(reply));
    await send('three');
    expect(saveMessages).not.toHaveBeenCalled();
    expect(fetchMock).not.toHaveBeenCalled();
    expect(probe.chat.chatError?.message).toMatch(/have not loaded/);

    await act(async () => finishLoad(chat('A', history)));
    expect(probe.chat.messages).toHaveLength(3);
    await act(async () => {
      void probe.agent.handleSendMessage();
    });
    expect(saveMessages).toHaveBeenLastCalledWith('A', [...history, user('three'), reply]);
  });

  it('does not overwrite newer messages with a late answer', async () => {
    let finishLoad!: (c: Chat) => void;
    const loadChat = () => new Promise<Chat>((resolve) => (finishLoad = resolve));
    await mount(makeAdapters([chat('A', history)], { loadChat }), <ChatSidebar />);
    await click(chatButton());
    fetchMock.mockImplementation(async () => ok(reply));
    await send('three');
    await act(async () => finishLoad(chat('A', history)));
    expect(playground.state.chats[0].messages).toHaveLength(5);
  });

  it('does not bring back older messages after a save failed', async () => {
    const saveMessages = () => Promise.reject(new Error('offline'));
    const loadChat = async () => chat('A', history);
    await mount(makeAdapters([chat('A', history)], { loadChat, saveMessages }), <ChatSidebar />);
    await open('A');
    fetchMock.mockImplementation(async () => ok(reply));
    await send('three');
    await click(chatButton());
    expect(playground.state.chats[0].messages).toHaveLength(5);
  });
});

describe('logging', () => {
  it('keeps the address and credentials of the sandbox out of the console', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const url = 'https://one.example.com/?password=secret';
    await mount(
      makeAdapters(
        [{ ...chat('A'), model: undefined, computer: { id: 'one', name: 'one', url } }],
        {}
      )
    );
    await open('A');
    await act(async () => probe.chatDispatch({ type: 'SET_MODEL', payload: undefined as never }));
    await send('go');
    expect(warn).toHaveBeenCalled();
    expect(JSON.stringify(warn.mock.calls)).not.toContain('secret');
  });
});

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

describe('replacing the adapters', () => {
  it('ignores a slow answer from the previous ones', async () => {
    let finishOld!: (chats: Chat[]) => void;
    const old = makeAdapters([], {
      loadChats: () => new Promise((resolve) => (finishOld = resolve)),
    });
    await mount(old);
    await mount(makeAdapters([chat('new user')]));
    await act(async () => finishOld([chat('previous user')]));
    expect(playground.state.chats.map((c) => c.id)).toEqual(['new user']);
  });

  // Different adapters can belong to another user, who must not get the previous user's data
  const previousChats = [chat('previous user', [user('private')])];

  it('hides the previous chats while the new ones load', async () => {
    await mount(makeAdapters(previousChats));
    await open('previous user');
    await mount(makeAdapters([], { loadChats: () => new Promise(() => {}) }));
    expect(playground.state.chats).toEqual([]);
    expect(playground.state.activeChatId).toBeNull();
    expect(playground.state.isLoading).toBe(true);
  });

  it('hides the previous chats when the new ones cannot be loaded', async () => {
    await mount(makeAdapters(previousChats));
    const loadChats = () => Promise.reject(new Error('Session expired'));
    await mount(makeAdapters([], { loadChats }));
    expect(playground.state.error).toBe('Session expired');
    expect(playground.state.chats).toEqual([]);
  });

  it('stops the agents that use the previous credentials', async () => {
    await mount(makeAdapters(previousChats));
    await open('previous user');
    fetchMock.mockImplementation(hang);
    await send('go');
    await mount(makeAdapters([chat('new user')]));
    expect(signalOf(0).aborted).toBe(true);
    expect(playground.state.generatingChatIds.size).toBe(0);
  });

  it('does not send a message typed before the change with the new credentials', async () => {
    let finishSave!: () => void;
    const saveChat = (c: Chat) => new Promise<Chat>((resolve) => (finishSave = () => resolve(c)));
    const app = (adapters: PlaygroundAdapters) =>
      act(async () => root.render(<Playground adapters={adapters} showVNCViewer={false} />));
    fetchMock.mockImplementation(async () => ok(reply));
    await app(makeAdapters([], { saveChat }));
    await typeAndSubmit('private');
    await app(makeAdapters([]));
    await act(async () => finishSave());
    expect(agentCalls()).toHaveLength(0);
    expect(container.textContent).not.toContain('private');
  });
});

describe('Playground', () => {
  it('can stop an agent after another one was stopped', async () => {
    const stopButton = () => container.querySelector('button[title="Stop the Agent"]');
    const chats = ['A', 'B'].map((id) => chat(id, [user('go')]));
    await act(async () =>
      root.render(<Playground adapters={makeAdapters(chats)} showVNCViewer={false} />)
    );
    const named = (text: string) =>
      [...container.querySelectorAll('button')].find((b) => b.textContent === text)!;
    const submit = async (text: string) => {
      const input = container.querySelector<HTMLInputElement>('form input')!;
      await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(
          input,
          text
        );
        input.dispatchEvent(new Event('input', { bubbles: true }));
      });
      await click(container.querySelector('form button')!);
    };
    fetchMock.mockImplementation(hang);
    await click(named('A'));
    await submit('one');
    await click(named('B'));
    await submit('two');
    await click(stopButton()!);
    expect(agentCalls()[1][1]!.signal!.aborted).toBe(true);

    await click(named('A'));
    expect(stopButton()).not.toBeNull();
    await click(stopButton()!);
    expect(agentCalls()[0][1]!.signal!.aborted).toBe(true);
  });

  it('sends the message typed on the start page', async () => {
    fetchMock.mockImplementation(async () => ok(reply));
    await act(async () =>
      root.render(<Playground adapters={makeAdapters([])} showVNCViewer={false} />)
    );
    await typeAndSubmit('open the calculator');
    expect(agentCalls()).toHaveLength(1);
    expect(JSON.parse(agentCalls()[0][1]!.body as string).input).toEqual([
      user('open the calculator'),
    ]);
  });

  it('sends that message, not the chat opened while it was being saved', async () => {
    const past = [user('delete the old backups'), reply as AgentMessage];
    let finishSave!: () => void;
    const adapters = makeAdapters([chat('A', past)], {
      saveChat: (c) => new Promise((resolve) => (finishSave = () => resolve(c))),
    });
    fetchMock.mockImplementation(async () => ok(reply));
    await act(async () => root.render(<Playground adapters={adapters} showVNCViewer={false} />));
    await typeAndSubmit('open the calculator');
    await click(button('A'));
    await act(async () => finishSave());

    const sent = agentCalls().map(([, init]) => JSON.parse(String(init!.body)).input);
    expect(sent).toEqual([[user('open the calculator')]]);
  });
});

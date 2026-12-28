import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ComputerInfo, PlaygroundAdapters } from '../src/adapters/types';
import { ChatProvider } from '../src/context/ChatProvider';
import { PlaygroundProvider } from '../src/context/PlaygroundProvider';
import { useAgentRequest } from '../src/hooks/useAgentRequest';
import { useChat, useChatDispatch, usePlayground } from '../src/hooks/usePlayground';
import type { AgentMessage, Chat } from '../src/types';

const computer = (id: string, agentUrl = `https://${id}.example.com`): ComputerInfo => ({
  id,
  name: id,
  agentUrl,
  vncUrl: '',
  status: 'running',
});

const chat = (id: string, computerId: string): Chat => ({
  id,
  name: id,
  model: { id: 'm', name: 'M' },
  computer: { id: computerId, name: computerId, url: `https://${computerId}.example.com` },
  created: new Date(0),
  updated: new Date(0),
  messages: [],
});

const reply = (text: string) =>
  ({
    type: 'message',
    role: 'assistant',
    content: [{ type: 'output_text', text }],
  }) as unknown as AgentMessage;
const step = { type: 'reasoning', summary: [] } as unknown as AgentMessage;
const ok = (...output: AgentMessage[]) => new Response(JSON.stringify({ output }), { status: 200 });

function useProbe() {
  return {
    agent: useAgentRequest(),
    chat: useChat(),
    chatDispatch: useChatDispatch(),
    playground: usePlayground(),
  };
}
let probe: ReturnType<typeof useProbe>;
function Probe() {
  probe = useProbe();
  return null;
}
// Unkeyed on purpose: the provider instance is reused when the active chat changes.
function ActiveChat() {
  const { state } = usePlayground();
  const active = state.chats.find((c) => c.id === state.activeChatId) ?? state.chats[0];
  return active ? (
    <ChatProvider chat={active}>
      <Probe />
    </ChatProvider>
  ) : null;
}

const fetchMock = vi.fn<typeof fetch>();
const getConfig = vi.fn(async (c: ComputerInfo) => ({
  apiKey: `key-for-${c.id}`,
  env: { ANTHROPIC_API_KEY: `provider-key-for-${c.id}` },
}));
let root: Root;

async function mount(computers: ComputerInfo[], { activate = true } = {}) {
  const chats = [chat('A', 'one'), chat('B', 'two')];
  const adapters = {
    persistence: {
      loadChats: async () => chats,
      saveChat: async (c: Chat) => c,
      saveMessages: async () => {},
    },
    computer: { listComputers: async () => computers },
    inference: { getConfig, getAvailableModels: async () => [] },
  } as unknown as PlaygroundAdapters;
  root = createRoot(document.createElement('div'));
  await act(async () =>
    root.render(
      <PlaygroundProvider adapters={adapters}>
        <ActiveChat />
      </PlaygroundProvider>
    )
  );
  if (activate) await openChat('A');
}

const openChat = (id: string) =>
  act(async () => probe.playground.dispatch({ type: 'SET_ACTIVE_CHAT_ID', payload: id }));

async function send(text: string) {
  await act(async () => probe.chatDispatch({ type: 'SET_INPUT', payload: text }));
  await act(async () => {
    void probe.agent.handleSendMessage();
  });
}

const sent = () =>
  fetchMock.mock.calls.map(([url, init]) => {
    const headers = init?.headers as Record<string, string>;
    return {
      url,
      apiKey: headers['X-API-Key'],
      idempotencyKey: headers['Idempotency-Key'],
      env: JSON.parse(init?.body as string).env,
    };
  });

beforeEach(() => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  vi.stubGlobal('fetch', fetchMock);
  vi.spyOn(console, 'error').mockImplementation(() => {});
  fetchMock.mockReset();
  getConfig.mockClear();
});

afterEach(async () => {
  await act(async () => root.unmount());
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('destination and credentials', () => {
  it('uses the chat computer, not the selected one', async () => {
    // No chat is active, so the first computer in the list stays selected.
    await mount([computer('two'), computer('one')], { activate: false });
    expect(probe.playground.state.currentComputerId).toBe('two');
    expect(probe.chat.computer?.id).toBe('one');
    fetchMock.mockResolvedValue(ok(reply('done')));
    await send('go');
    expect(sent()[0]).toMatchObject({
      url: 'https://one.example.com/responses',
      apiKey: 'key-for-one',
      env: { ANTHROPIC_API_KEY: 'provider-key-for-one' },
    });
  });

  it('keeps a run on its own computer and chat after switching chats', async () => {
    await mount([computer('one'), computer('two')]);
    let finishFirst!: (r: Response) => void;
    fetchMock
      .mockReturnValueOnce(new Promise((resolve) => (finishFirst = resolve)))
      .mockResolvedValueOnce(ok(reply('done')));
    await send('go');
    await openChat('B');
    expect(probe.chat.id).toBe('B');
    await act(async () => finishFirst(ok(step)));

    expect(sent().map(({ url, apiKey }) => [url, apiKey])).toEqual([
      ['https://one.example.com/responses', 'key-for-one'],
      ['https://one.example.com/responses', 'key-for-one'],
    ]);
    expect(probe.chat.messages).toEqual([]);
    const saved = probe.playground.state.chats.find((c) => c.id === 'A');
    expect(saved?.messages).toHaveLength(3);
    expect(probe.playground.state.generatingChatIds.size).toBe(0);
  });

  it('asks for no credentials and sends nothing to an insecure remote computer', async () => {
    await mount([computer('one', 'http://one.example.com')]);
    await send('go');
    expect(getConfig).not.toHaveBeenCalled();
    expect(fetchMock).not.toHaveBeenCalled();
    expect(probe.chat.chatError?.message).toMatch(/must use https/);
    expect(probe.chat.chatError?.message).not.toMatch(/may already/);
  });
});

describe('repeating a step', () => {
  it('leaves an unknown outcome to the user and keeps its idempotency key', async () => {
    await mount([computer('one')]);
    fetchMock.mockRejectedValueOnce(new TypeError('Failed to fetch'));
    await send('go');
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(probe.chat.chatError?.message).toMatch(/may already have carried out this step/);

    fetchMock.mockResolvedValueOnce(ok(step)).mockResolvedValueOnce(ok(reply('done')));
    await act(async () => probe.agent.handleRetry());
    const keys = sent().map((s) => s.idempotencyKey);
    expect(keys[1]).toBe(keys[0]);
    expect(keys[2]).not.toBe(keys[0]);
    expect(probe.chat.chatError).toBeNull();
  });

  it('does not repeat a timed-out step', async () => {
    await mount([computer('one')]);
    fetchMock.mockImplementation(
      (_url, init) =>
        new Promise((_resolve, reject) =>
          init!.signal!.addEventListener('abort', () => reject(init!.signal!.reason))
        )
    );
    await send('go');
    await act(async () => probe.agent.handleTimeout());
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(probe.chat.chatError?.message).toMatch(/^Request timed out\. The agent may already/);
    expect(probe.playground.state.generatingChatIds.size).toBe(0);
  });

  it('uses a new key after the server rejected the step', async () => {
    await mount([computer('one')]);
    fetchMock.mockResolvedValueOnce(new Response('{}', { status: 400 }));
    await send('go');
    expect(probe.chat.chatError?.message).toBe('Request failed: 400');

    fetchMock.mockResolvedValueOnce(ok(reply('done')));
    await act(async () => probe.agent.handleRetry());
    const keys = sent().map((s) => s.idempotencyKey);
    expect(keys[1]).not.toBe(keys[0]);
  });

  it('ignores a second send while the chat is running', async () => {
    await mount([computer('one')]);
    fetchMock.mockReturnValue(new Promise(() => {}));
    await send('go');
    await send('again');
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(probe.chat.currentInput).toBe('again');
  });
});

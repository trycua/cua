import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createLocalAdapter } from '../src/adapters/local';
import type { ComputerInfo, PlaygroundAdapters } from '../src/adapters/types';
import { ChatProvider } from '../src/context/ChatProvider';
import { PlaygroundProvider } from '../src/context/PlaygroundProvider';
import { DEFAULT_MAX_AGENT_STEPS, useAgentRequest } from '../src/hooks/useAgentRequest';
import { useChat, useChatDispatch, usePlayground } from '../src/hooks/usePlayground';
import type { AgentMessage, Chat, Computer, Model } from '../src/types';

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
const getConfig = vi.fn(async (c: ComputerInfo, _model: Model) => ({
  apiKey: `key-for-${c.id}`,
  env: { ANTHROPIC_API_KEY: `provider-key-for-${c.id}` },
}));
const saveMessages = vi.fn(async (_chatId: string, _messages: AgentMessage[]) => {});
let root: Root;

async function mount(
  computers: ComputerInfo[],
  {
    activate = true,
    chats,
    maxAgentSteps,
    inference = { getConfig, getAvailableModels: async () => [] },
  }: {
    activate?: boolean;
    chats?: Chat[];
    maxAgentSteps?: number;
    inference?: PlaygroundAdapters['inference'];
  } = {}
) {
  const initialChats = chats ?? [chat('A', 'one'), chat('B', 'two')];
  const adapters = {
    persistence: {
      loadChats: async () => initialChats,
      saveChat: async (c: Chat) => c,
      saveMessages,
    },
    computer: { listComputers: async () => [...computers] },
    inference,
  } as unknown as PlaygroundAdapters;
  root = createRoot(document.createElement('div'));
  await act(async () =>
    root.render(
      <PlaygroundProvider adapters={adapters} maxAgentSteps={maxAgentSteps}>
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
  saveMessages.mockReset().mockResolvedValue(undefined);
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

  it('resolves cloud VMs keyed by vmId instead of falling back to an empty agentUrl', async () => {
    const vm: Computer = {
      id: 'db-row-1',
      vmId: 'vm-42',
      name: 'Cloud VM',
      status: 'running',
      vncUrl: 'https://vnc.example.com',
    };
    const vmChat: Chat = { ...chat('A', 'db-row-1'), computer: vm };
    await mount([computer('vm-42', 'https://vm-42.example.com')], { chats: [vmChat] });
    fetchMock.mockResolvedValueOnce(ok(reply('done')));

    await send('go');
    expect(sent()[0]).toMatchObject({
      url: 'https://vm-42.example.com/responses',
      apiKey: 'key-for-vm-42',
    });
  });

  it('matches cloud VMs carrying vmId on ComputerInfo and avoids colliding with custom computers', async () => {
    const vm: Computer = {
      id: 'db-row-1',
      vmId: 'vm-42',
      name: 'Cloud VM',
      status: 'running',
      vncUrl: 'https://vnc.example.com',
    };
    const vmChat: Chat = { ...chat('A', 'db-row-1'), computer: vm };
    const cloudInfo = {
      ...computer('db-row-99', 'https://vm-42.example.com'),
      vmId: 'vm-42',
    } as ComputerInfo;
    const collidingCustom: ComputerInfo = {
      ...computer('db-row-1', 'https://wrong.example.com'),
      isCustom: true,
    };
    await mount([collidingCustom, cloudInfo], { chats: [vmChat] });
    fetchMock.mockResolvedValueOnce(ok(reply('done')));

    await send('go');
    expect(sent()[0]).toMatchObject({
      url: 'https://vm-42.example.com/responses',
      apiKey: 'key-for-db-row-99',
    });
  });

  it('does not match a custom computer when a cloud VM lookup misses by vmId', async () => {
    const vm: Computer = {
      id: 'db-row-1',
      vmId: 'vm-42',
      name: 'Cloud VM',
      status: 'running',
      vncUrl: 'https://vnc.example.com',
    };
    const vmChat: Chat = { ...chat('A', 'db-row-1'), computer: vm };
    const collidingCustom: ComputerInfo = {
      ...computer('db-row-1', 'https://wrong.example.com'),
      isCustom: true,
    };
    await mount([collidingCustom], { chats: [vmChat] });

    await send('go');
    expect(fetchMock).not.toHaveBeenCalled();
    expect(probe.chat.chatError?.message).toMatch(/has been removed/);
  });

  it('is not misled by a computer whose other id is the same', async () => {
    // Both kinds of id are often small numbers, so one record's id can be another's vmId.
    const listed = (id: string, vmId: string) =>
      ({ ...computer(id, `https://vm-${vmId}.example.com`), vmId }) as ComputerInfo;
    const vm: Computer = { id: '3', vmId: '2', name: 'VM', status: 'running', vncUrl: null };
    await mount([listed('2', '1'), listed('3', '2'), listed('4', '3')], {
      chats: [{ ...chat('A', '3'), computer: vm }, chat('B', '3')],
    });
    // A new response each time: a body can be read only once
    fetchMock.mockImplementation(async () => ok(reply('done')));
    await send('go');
    await openChat('B');
    await send('go');
    expect(sent().map(({ url, apiKey }) => [url, apiKey])).toEqual([
      ['https://vm-2.example.com/responses', 'key-for-3'],
      ['https://vm-2.example.com/responses', 'key-for-3'],
    ]);
  });

  it('sends only the key for the selected model', async () => {
    const { inference } = createLocalAdapter({
      providerApiKeys: { anthropic: 'anthropic-key', openai: 'openai-key' },
    });
    const gptChat: Chat = { ...chat('A', 'one'), model: { id: 'gpt-4o', name: 'GPT-4o' } };
    await mount([computer('one')], { chats: [gptChat], inference });
    fetchMock.mockResolvedValueOnce(ok(reply('done')));
    await send('go');
    expect(sent()[0].env).toEqual({
      OPENAI_API_KEY: 'openai-key',
      CUA_BASE_URL: 'https://one.example.com',
    });
    expect(JSON.stringify(fetchMock.mock.calls)).not.toContain('anthropic-key');
  });

  it('sends nothing to a removed sandbox, whatever URL the chat saved', async () => {
    await mount([computer('two')]);
    await send('go');
    expect(getConfig).not.toHaveBeenCalled();
    expect(fetchMock).not.toHaveBeenCalled();
    expect(probe.chat.chatError?.message).toMatch(/sandbox "one" has been removed/);
    expect(probe.playground.state.generatingChatIds.size).toBe(0);
  });

  it('stops sending when the sandbox is removed during a run', async () => {
    const computers = [computer('one')];
    await mount(computers);
    // Removed behind the playground's back, for example in another tab
    fetchMock.mockImplementation(async () => {
      computers.length = 0;
      return ok(step);
    });
    await send('go');
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(getConfig).toHaveBeenCalledTimes(1);
    expect(probe.chat.chatError?.message).toMatch(/has been removed/);
  });
});

describe('step limit', () => {
  it('stops at the configured limit and lets the user continue', async () => {
    await mount([computer('one')], { maxAgentSteps: 3 });
    fetchMock.mockImplementation(async () => ok(step));
    await send('go');
    expect(fetchMock).toHaveBeenCalledTimes(3);
    expect(probe.chat.chatError?.message).toMatch(/limit of 3 steps/);
    expect(probe.chat.messages).toHaveLength(4);
    expect(probe.playground.state.generatingChatIds.size).toBe(0);

    await act(async () => probe.agent.handleRetry());
    expect(fetchMock).toHaveBeenCalledTimes(6);
  });

  it('does not report the limit when the last allowed step finishes the task', async () => {
    await mount([computer('one')], { maxAgentSteps: 2 });
    fetchMock.mockResolvedValueOnce(ok(step)).mockResolvedValueOnce(ok(reply('done')));
    await send('go');
    expect(probe.chat.chatError).toBeNull();
  });

  it.each([undefined, 0, -1, Number.NaN, Number.POSITIVE_INFINITY])(
    'uses the default limit for %s',
    async (maxAgentSteps) => {
      await mount([computer('one')], { maxAgentSteps });
      fetchMock.mockImplementation(async () => ok(step));
      await send('go');
      expect(fetchMock).toHaveBeenCalledTimes(DEFAULT_MAX_AGENT_STEPS);
    }
  );
});

describe('saving', () => {
  it('reports a failed save and clears it after the next successful one', async () => {
    await mount([computer('one')]);
    saveMessages.mockRejectedValue(new Error('Browser storage is full.'));
    fetchMock.mockImplementation(async () => ok(reply('done')));
    await send('go');
    expect(probe.playground.state.persistenceError).toBe('Browser storage is full.');
    expect(probe.chat.messages).toHaveLength(2);

    saveMessages.mockResolvedValue(undefined);
    await send('again');
    expect(probe.playground.state.persistenceError).toBeNull();
  });
});

describe('a step that cannot continue', () => {
  it('stops after a failure without a reason instead of sending the step again', async () => {
    await mount([computer('one')], { maxAgentSteps: 5 });
    fetchMock.mockImplementation(
      async () => new Response(JSON.stringify({ status: 'failed', error: '', output: [] }))
    );
    await send('go');
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(probe.chat.chatError?.message).toBe('The agent failed without giving a reason.');
    expect(probe.playground.state.generatingChatIds.size).toBe(0);
  });

  it('stops after an empty reply instead of sending the same messages again', async () => {
    await mount([computer('one')], { maxAgentSteps: 5 });
    fetchMock.mockImplementation(async () => ok());
    await send('go');
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(probe.chat.chatError?.message).toBe('The agent sent no reply.');
    expect(probe.playground.state.generatingChatIds.size).toBe(0);
  });

  it.each([
    [{ error: 'Out of credits' }, 'Out of credits'],
    [{ status: 'completed' }, 'The agent sent no reply.'],
  ])('shows why there is no output in %j', async (body, message) => {
    await mount([computer('one')]);
    fetchMock.mockResolvedValue(new Response(JSON.stringify(body)));
    await send('go');
    expect(probe.chat.chatError?.message).toBe(message);
  });

  it('reports a timeout when an adapter never answers', async () => {
    await mount([computer('one')]);
    vi.useFakeTimers();
    try {
      getConfig.mockReturnValueOnce(new Promise(() => {}));
      await send('go');
      await act(async () => vi.advanceTimersByTimeAsync(60_000));
      expect(probe.chat.chatError?.message).toBe('Request timed out.');
      expect(fetchMock).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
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

  it('keeps its key while the server says that the same step is still running', async () => {
    await mount([computer('one')]);
    fetchMock.mockRejectedValueOnce(new TypeError('Failed to fetch'));
    await send('go');
    fetchMock.mockResolvedValueOnce(new Response('{}', { status: 409 }));
    await act(async () => probe.agent.handleRetry());
    expect(probe.chat.chatError?.message).toMatch(/may already have carried out this step/);

    fetchMock.mockResolvedValueOnce(ok(reply('done')));
    await act(async () => probe.agent.handleRetry());
    const keys = sent().map((s) => s.idempotencyKey);
    expect(keys).toEqual([keys[0], keys[0], keys[0]]);
    expect(probe.chat.chatError).toBeNull();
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

  it.each([401, 429, 503])(
    'keeps the key of a step that may have run when its repeat is refused with %i',
    async (status) => {
      await mount([computer('one')]);
      fetchMock.mockRejectedValueOnce(new TypeError('Failed to fetch'));
      await send('go');

      // Longer than a step may wait, so a busy server is not asked again automatically
      const refusal = { status, headers: { 'Retry-After': '120' } };
      fetchMock.mockResolvedValueOnce(new Response('{}', refusal));
      await act(async () => probe.agent.handleRetry());
      expect(probe.chat.chatError?.message).toBe(
        `Request failed: ${status}. The agent may already have carried out this step. Check the screen before you try again.`
      );

      fetchMock.mockResolvedValueOnce(ok(reply('done')));
      await act(async () => probe.agent.handleRetry());
      const keys = sent().map((s) => s.idempotencyKey);
      expect(keys).toEqual([keys[0], keys[0], keys[0]]);
      expect(probe.chat.chatError).toBeNull();
    }
  );

  it('ignores a second send while the chat is running', async () => {
    await mount([computer('one')]);
    fetchMock.mockReturnValue(new Promise(() => {}));
    await send('go');
    await send('again');
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(probe.chat.currentInput).toBe('again');
  });

  it('clears the unresolved step on manual stop and preserves a newer run when the stopped fetch settles late', async () => {
    await mount([computer('one')]);
    let rejectFirst!: (err: unknown) => void;
    let rejectSecond!: (err: unknown) => void;
    fetchMock
      .mockReturnValueOnce(new Promise((_resolve, reject) => (rejectFirst = reject)))
      .mockReturnValueOnce(new Promise((_resolve, reject) => (rejectSecond = reject)))
      .mockResolvedValueOnce(ok(reply('done')));

    await send('first');
    await act(async () => probe.agent.handleStopResponse());

    // Start a second run before the stopped fetch settles.
    await send('second');
    const [firstSent, secondSent] = sent();
    expect(secondSent.idempotencyKey).not.toBe(firstSent.idempotencyKey);

    // Late rejection from the first (manually stopped) run must not wipe the second run's step.
    await act(async () => rejectFirst(new DOMException('aborted', 'AbortError')));
    expect(probe.chat.chatError).toBeNull();

    // When the second run fails with an unknown outcome, its step stays unresolved and keeps its key.
    await act(async () => rejectSecond(new TypeError('Failed to fetch')));
    expect(probe.chat.chatError?.message).toMatch(/may already have carried out this step/);

    await act(async () => probe.agent.handleRetry());
    expect(sent()[2].idempotencyKey).toBe(secondSent.idempotencyKey);
  });

  it('assigns a fresh idempotency key when retrying immediately after a manual stop', async () => {
    await mount([computer('one')]);
    let rejectFirst!: (err: unknown) => void;
    fetchMock
      .mockReturnValueOnce(new Promise((_resolve, reject) => (rejectFirst = reject)))
      .mockResolvedValueOnce(ok(reply('done')));

    await send('first');
    await act(async () => probe.agent.handleStopResponse());
    await act(async () => probe.agent.handleRetry());
    await act(async () => rejectFirst(new DOMException('aborted', 'AbortError')));

    const keys = sent().map((s) => s.idempotencyKey);
    expect(keys).toHaveLength(2);
    expect(keys[1]).not.toBe(keys[0]);
    expect(probe.chat.chatError).toBeNull();
  });

  it('skips showing a stale timeout error once a newer run is active', async () => {
    await mount([computer('one')]);
    let rejectFirst!: (err: unknown) => void;
    let resolveSecond!: (res: Response) => void;
    fetchMock
      .mockReturnValueOnce(new Promise((_resolve, reject) => (rejectFirst = reject)))
      .mockReturnValueOnce(new Promise((resolve) => (resolveSecond = resolve)));

    await send('first');
    await act(async () => probe.agent.handleTimeout());

    // Start a newer run before the timed-out fetch settles.
    await act(async () => {
      void probe.agent.handleRetry();
    });

    await act(async () => rejectFirst(new DOMException('aborted', 'AbortError')));
    expect(probe.chat.chatError).toBeNull();

    await act(async () => resolveSecond(ok(reply('done'))));
    expect(probe.chat.chatError).toBeNull();
  });
});

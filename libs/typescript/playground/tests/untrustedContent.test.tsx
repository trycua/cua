import { MotionGlobalConfig } from 'motion/react';
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// lottie-web accesses canvas 2D context at module load time, which happy-dom does not implement.
vi.mock('lottie-react', () => ({ default: () => null }));

import { createLocalAdapter } from '../src/adapters/local';
import { ChatMessage } from '../src/components/primitives/ChatMessage';
import { ToolCallsGroup } from '../src/components/primitives/ToolCallsGroup';
import type { AgentMessage, Chat } from '../src/types';
import { createAgentResponse } from '../src/utils/agentClient';
import { processMessagesForRendering } from '../src/utils/messageProcessing';
import { inferRuns } from '../src/utils/trajectory';

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  MotionGlobalConfig.skipAnimations = true;
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  vi.spyOn(console, 'error').mockImplementation(() => {});
  localStorage.clear();
  container = document.createElement('div');
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  MotionGlobalConfig.skipAnimations = false;
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

async function render(messages: unknown[]) {
  const items = processMessagesForRendering(messages as AgentMessage[]);
  await act(async () =>
    root.render(
      items.map((item, i) => (
        <div key={i}>
          <ChatMessage {...item} />
          {item.toolCalls && <ToolCallsGroup toolCalls={item.toolCalls} />}
        </div>
      ))
    )
  );
  // Open every collapsed section
  for (const button of container.querySelectorAll('button')) {
    await act(async () => button.click());
  }
}
const assistant = (content: unknown) => ({ type: 'message', role: 'assistant', content });

describe('agent markdown', () => {
  it('loads no image by itself and shows it as a link', async () => {
    await render([
      assistant([{ type: 'output_text', text: '![chart](https://x.example.com/?q=secret)' }]),
    ]);
    expect(container.querySelector('img')).toBeNull();
    const link = container.querySelector('a')!;
    expect(link.textContent).toBe('chart');
    expect(link.getAttribute('href')).toBe('https://x.example.com/?q=secret');
  });

  it('opens links in a new tab without access to the playground', async () => {
    await render([assistant('[site](https://x.example.com) [bad](javascript:alert(1))')]);
    const [site, bad] = container.querySelectorAll('a');
    expect(site.target).toBe('_blank');
    expect(site.rel).toBe('noopener noreferrer');
    expect(bad.getAttribute('href')).toBe('');
  });
});

describe('malformed messages', () => {
  it('do not keep the other runs of a chat from being replayed', () => {
    const runs = inferRuns([
      null,
      { type: 'message', role: 'user' },
      { type: 'message', role: 'user', content: [null, { type: 'input_text', text: 'go' }] },
      'text',
      { type: 'computer_call', call_id: '1', action: { type: 'wait' } },
    ] as unknown as AgentMessage[]);
    expect(runs.map((run) => run.userPrompt)).toEqual(['[Image input]', 'go']);
    expect(runs[1].messages).toHaveLength(2);
  });

  it.each<[string, unknown[]]>([
    ['nothing', [null, 'text']],
    ['no content', [assistant(null)]],
    ['content parts that are not objects', [assistant([null, { text: { a: 1 } }])]],
    ['a user message without content', [{ type: 'message', role: 'user' }]],
    ['a computer call without an action', [{ type: 'computer_call', call_id: '1' }]],
    [
      'an action with nested values',
      [{ type: 'computer_call', call_id: '1', action: { type: 'keypress', keys: 'ctrl' } }],
    ],
    [
      'a click on an object',
      [{ type: 'computer_call', call_id: '1', action: { type: 'click', button: {}, x: {}, y: 1 } }],
    ],
    ['reasoning without a summary', [{ type: 'reasoning' }]],
    [
      'tool arguments that are not JSON',
      [{ type: 'function_call', call_id: '1', name: 'run', arguments: '{"a": ' }],
    ],
    [
      'object arguments and output',
      [
        { type: 'function_call', call_id: '1', name: 'run', arguments: { a: 1 } },
        { type: 'function_call_output', call_id: '1', output: { b: 2 } },
      ],
    ],
  ])('renders %s without crashing', async (_name, messages) => {
    await render([{ type: 'message', role: 'user', content: 'still here' }, ...messages]);
    expect(container.textContent).toContain('still here');
  });

  it('shows a user message without a type, and the actions that follow it', () => {
    const [user, actions] = processMessagesForRendering([
      { role: 'user', content: 'go' },
      { type: 'computer_call', call_id: '1', status: 'completed', action: { type: 'wait' } },
    ]);
    expect(user).toEqual({
      type: 'single',
      message: { type: 'message', role: 'user', content: 'go' },
    });
    expect(actions.message).toMatchObject({ role: 'assistant' });
    expect(actions.toolCalls).toHaveLength(1);
  });

  it('keeps the same object for a message that has not changed', () => {
    const messages = [{ type: 'reasoning', summary: [] }, assistant('a')] as AgentMessage[];
    const first = processMessagesForRendering(messages);
    const second = processMessagesForRendering([...messages]);
    expect(second[0].toolCalls![0].message).toBe(first[0].toolCalls![0].message);
    expect(second[1].message).toBe(first[1].message);
  });
});

describe('tool calls', () => {
  const action = (type: string) => ({
    message: { type: 'computer_call', call_id: type, action: { type } },
    screenshot: {
      type: 'computer_call_output',
      call_id: type,
      output: { type: 'input_image', image_url: `data:image/png;base64,${type}` },
    },
  });
  const reasoning = { message: { type: 'reasoning', summary: [] } };
  const fnCall = {
    message: { type: 'function_call', call_id: 'fn', name: 'run', arguments: '{}' },
  };

  it.each<[string, unknown[], string]>([
    ['the only call', [action('wait')], 'wait'],
    ['the first of several calls', [action('wait'), action('move')], 'wait'],
    ['the first call after reasoning', [reasoning, reasoning, action('move')], 'move'],
    ['the first call with a screenshot after a function call', [fnCall, action('move')], 'move'],
    [
      'the first selectable call even if reasoning carries a screenshot',
      [{ ...reasoning, screenshot: action('bad').screenshot }, action('move')],
      'move',
    ],
  ])('shows the screenshot of %s when opened', async (_name, toolCalls, shown) => {
    await act(async () => root.render(<ToolCallsGroup toolCalls={toolCalls as never} />));
    await act(async () => container.querySelector('button')!.click());
    expect(container.querySelector('img')?.getAttribute('src')).toBe(
      `data:image/png;base64,${shown}`
    );
  });

  it('show the screenshot of the only call before it is selected', async () => {
    const call = { type: 'computer_call', call_id: '1', action: { type: 'wait' } };
    const output = {
      type: 'computer_call_output',
      call_id: '1',
      output: { type: 'input_image', image_url: 'data:image/png;base64,AA==' },
    };
    const [{ toolCalls }] = processMessagesForRendering([
      call,
      output,
    ] as unknown as AgentMessage[]);
    await act(async () => root.render(<ToolCallsGroup toolCalls={toolCalls!} />));
    await act(async () => container.querySelector('button')!.click());
    expect(container.querySelector('img')?.getAttribute('src')).toBe(output.output.image_url);
  });

  it('selects the first non-reasoning call when no call has a screenshot', async () => {
    await act(async () => root.render(<ToolCallsGroup toolCalls={[reasoning, fnCall] as never} />));
    await act(async () => container.querySelector('button')!.click());
    const [, reasoningButton, fnButton] = container.querySelectorAll('button');
    expect(reasoningButton.className).not.toContain('bg-blue-100');
    expect(fnButton.className).toContain('bg-blue-100');
  });
});

describe('agent reply', () => {
  const run = (response: Response) => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => response)
    );
    return createAgentResponse(
      'https://agent.example.com',
      { model: 'm', input: [] },
      { idempotencyKey: 'k', signal: new AbortController().signal }
    );
  };

  it.each(['null', '"text"', '{"output":"text"}', '{"output":[null]}'])(
    'rejects %s',
    async (body) => {
      await expect(run(new Response(body))).rejects.toThrow(/invalid reply/);
    }
  );

  it('turns an error object into text that can be shown', async () => {
    const { error } = await run(new Response('{"status":"failed","error":{"code":7}}'));
    expect(error).toBe('{"code":7}');
  });

  it('stops reading a reply that never ends', async () => {
    const chunk = new Uint8Array(16 * 1024 * 1024);
    let pulls = 0;
    const cancel = vi.fn();
    const body = new ReadableStream({
      pull(controller) {
        pulls += 1;
        // Ends eventually so that the test also finishes without the limit
        if (pulls > 12) controller.close();
        else controller.enqueue(chunk);
      },
      cancel,
    });
    await expect(run(new Response(body))).rejects.toThrow(/too large/);
    expect(cancel).toHaveBeenCalled();
  });
});

describe('saved chats', () => {
  it('keeps messages that are nothing but a timestamp as text', async () => {
    const { persistence } = createLocalAdapter();
    const time = '2026-01-02T03:04:05Z';
    const chat: Chat = {
      id: 'A',
      name: time,
      created: new Date(1),
      updated: new Date(2),
      messages: [
        { type: 'message', role: 'user', content: time },
        { type: 'function_call_output', call_id: '1', output: time },
      ],
    };
    await persistence.saveChat(chat);
    expect(await persistence.loadChats()).toEqual([chat]);
  });
});

describe('tool results', () => {
  const call = (id: string) => ({ type: 'computer_call', call_id: id, action: { type: 'wait' } });
  const shot = (id: string, image: string) => ({
    type: 'computer_call_output',
    call_id: id,
    output: { type: 'input_image', image_url: `data:image/png;base64,${image}` },
  });
  const run = (id: string) => ({
    type: 'function_call',
    call_id: id,
    name: 'run',
    arguments: '{}',
  });
  const result = (id: string, output: string) => ({
    type: 'function_call_output',
    call_id: id,
    output,
  });
  const results = (messages: unknown[]) =>
    processMessagesForRendering(messages as AgentMessage[])[0].toolCalls!.map((toolCall) => [
      toolCall.message.type,
      toolCall.screenshot?.output.image_url.split(',')[1] ??
        (toolCall.output as { output?: string } | undefined)?.output,
    ]);

  it('belong to their call when the model makes several at once', () => {
    expect(
      results([call('a'), run('b'), call('c'), result('b', 'B'), shot('c', 'C'), shot('a', 'A')])
    ).toEqual([
      ['computer_call', 'A'],
      ['function_call', 'B'],
      ['computer_call', 'C'],
    ]);
  });

  it('belong to the latest call when an id is used again', () => {
    expect(results([run('0'), result('0', 'one'), run('0'), run('0'), result('0', 'two')])).toEqual(
      [
        ['function_call', 'one'],
        ['function_call', undefined],
        ['function_call', 'two'],
      ]
    );
  });

  it('without a call are still listed', () => {
    expect(results([run('a'), result('x', 'X')])).toEqual([
      ['function_call', undefined],
      ['function_call_output', undefined],
    ]);
  });
});

describe('an opened tool call', () => {
  const call = (id: string) => ({
    type: 'function_call',
    call_id: id,
    name: id,
    arguments: `{"argument": "${id}"}`,
  });
  // As the chat shows them: each new message of the agent renders the list again
  const show = (messages: unknown[]) => {
    const items = processMessagesForRendering(messages as AgentMessage[]);
    return act(async () => root.render(items.map((item, i) => <ChatMessage key={i} {...item} />)));
  };
  const open = (text: string) =>
    act(async () =>
      [...container.querySelectorAll('button')].find((b) => b.textContent!.includes(text))!.click()
    );

  it('stays open while the agent goes on', async () => {
    const messages = [assistant('working'), call('first')];
    await show(messages);
    await open('Used first');
    expect(container.textContent).toContain('"argument": "first"');
    await show([...messages, call('second')]);
    expect(container.textContent).toContain('Used second');
    expect(container.textContent).toContain('"argument": "first"');
  });

  it('may be gone at the next render', async () => {
    const messages = [assistant('working'), call('first')];
    await show([...messages, call('second')]);
    await open('Used second');
    await show(messages);
    expect(container.textContent).toContain('Used first');
    expect(container.textContent).not.toContain('second');
  });
});

describe('copying a message', () => {
  const copyIcon = () => container.querySelector('button[title="Copy message"] svg')!.outerHTML;
  const show = () =>
    act(async () =>
      root.render(
        <ChatMessage
          message={{ type: 'message', role: 'user', content: 'hi' }}
          isLastConsecutiveUserMessage
        />
      )
    );
  const copy = () =>
    act(async () =>
      container.querySelector<HTMLButtonElement>('button[title="Copy message"]')!.click()
    );

  it.each([
    ['refuses', { writeText: vi.fn(async () => Promise.reject(new Error('denied'))) }],
    ['has no clipboard', undefined],
  ])('does not claim success when the browser %s', async (_name, clipboard) => {
    vi.spyOn(navigator, 'clipboard', 'get').mockReturnValue(clipboard as unknown as Clipboard);
    const onError = vi.fn((event: Event) => event.preventDefault());
    window.addEventListener('error', onError);
    vi.spyOn(console, 'error').mockImplementation(() => {});
    await show();
    const before = copyIcon();
    await copy();
    window.removeEventListener('error', onError);
    expect(onError).not.toHaveBeenCalled();
    expect(copyIcon()).toBe(before);
  });

  it('shows that it worked', async () => {
    const writeText = vi.fn(async () => {});
    vi.spyOn(navigator, 'clipboard', 'get').mockReturnValue({ writeText } as unknown as Clipboard);
    await show();
    const before = copyIcon();
    await copy();
    expect(writeText).toHaveBeenCalledExactlyOnceWith('hi');
    expect(copyIcon()).not.toBe(before);
  });
});

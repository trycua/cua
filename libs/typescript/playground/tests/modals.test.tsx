import { act, type ReactNode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { PlaygroundAdapters } from '../src/adapters/types';
import { AddSandboxModal } from '../src/components/modals/AddSandboxModal';
import ExportTrajectoryModal from '../src/components/modals/ExportTrajectoryModal';
import ReplayTrajectoryModal from '../src/components/modals/ReplayTrajectoryModal';
import TrajectoryViewer from '../src/components/TrajectoryViewer';
import { PlaygroundProvider } from '../src/context/PlaygroundProvider';
import type { AgentMessage } from '../src/types';

type Pending = { url: string; init?: RequestInit; answer: (response: Response) => void };
let pending: Pending[];
let container: HTMLDivElement;
let root: Root;

const render = (node: ReactNode) => act(async () => root.render(node));
const json = (value: unknown) => new Response(JSON.stringify(value));
const settle = () => act(async () => new Promise((resolve) => setTimeout(resolve, 20)));
async function answer(request: Pending, response: Response) {
  await act(async () => request.answer(response));
  await settle();
}
const button = (text: string) =>
  [...document.querySelectorAll('button')].find((b) => b.textContent?.includes(text))!;
const click = (text: string) => act(async () => button(text).click());

beforeEach(() => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  vi.spyOn(console, 'error').mockImplementation(() => {});
  pending = [];
  // Ignores aborts, like a response that is already on its way
  vi.stubGlobal(
    'fetch',
    vi.fn(
      (url: string, init?: RequestInit) =>
        new Promise<Response>((resolve) => pending.push({ url, init, answer: resolve }))
    )
  );
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('ExportTrajectoryModal', () => {
  const run = (index: number, userPromptPreview: string) => ({
    index,
    userPromptPreview,
    screenshotCount: 1,
    actionCount: 1,
  });

  it('never shows the runs of the chat it was opened for before', async () => {
    const onClose = () => {};
    await render(<ExportTrajectoryModal isOpen onClose={onClose} sessionId={1} />);
    await render(<ExportTrajectoryModal isOpen onClose={onClose} sessionId={2} />);
    const [first, second] = pending;
    await answer(second, json({ success: true, chatTitle: 'Second', runs: [run(0, 'two')] }));
    await answer(first, json({ success: true, chatTitle: 'First', runs: [run(0, 'one')] }));
    expect(document.body.textContent).toContain('Second');
    expect(document.body.textContent).not.toContain('First');
  });

  it('gives up on a server that never answers', async () => {
    vi.useFakeTimers();
    vi.stubGlobal(
      'fetch',
      vi.fn(
        (_url: string, init?: RequestInit) =>
          new Promise((_resolve, reject) =>
            init?.signal?.addEventListener('abort', () => reject(init.signal!.reason))
          )
      )
    );
    await render(<ExportTrajectoryModal isOpen onClose={() => {}} sessionId={1} />);
    await act(async () => vi.advanceTimersByTimeAsync(60_000));
    expect(document.body.textContent).toContain('The server stopped responding.');
  });
});

describe('exporting more than ten runs', () => {
  it('keeps them in order', async () => {
    const runs = Array.from({ length: 12 }, (_, index) => ({ index, userPromptPreview: 'p' }));
    await render(<ExportTrajectoryModal isOpen onClose={() => {}} sessionId={1} />);
    await answer(pending[0], json({ success: true, chatTitle: 'Chat', runs }));
    await click('Export ZIP');
    expect(JSON.parse(pending[1].init!.body as string).runIndices).toEqual(
      runs.map((run) => run.index)
    );
  });
});

describe('the file name of an export', () => {
  it.each([
    [`attachment; filename="chat.zip"`, 'chat.zip'],
    [`attachment; filename="chat.zip"; filename*=UTF-8''chat.zip`, 'chat.zip'],
    [`attachment; filename=chat.zip; size=3`, 'chat.zip'],
    [`attachment; filename*=UTF-8''chat.zip`, 'trajectory_export.zip'],
    [undefined, 'trajectory_export.zip'],
  ])('of %s', async (header, name) => {
    const names: string[] = [];
    vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(function (
      this: HTMLAnchorElement
    ) {
      names.push(this.download);
    });
    await render(<ExportTrajectoryModal isOpen onClose={() => {}} sessionId={1} />);
    const runs = [{ index: 0, userPromptPreview: 'p' }];
    await answer(pending[0], json({ success: true, chatTitle: 'Chat', runs }));
    await click('Export ZIP');
    const headers = header ? { 'Content-Disposition': header } : undefined;
    await answer(pending[1], new Response('zip', { headers }));
    expect(names).toEqual([name]);
  });
});

describe('ReplayTrajectoryModal', () => {
  const messages = [
    { type: 'message', role: 'user', content: 'go' },
    { type: 'computer_call_output', call_id: '1', output: { image_url: '' } },
  ] as unknown as AgentMessage[];
  const replay = (text: string) =>
    json({
      trajectoryFolder: 'run',
      turns: [
        {
          turnName: 'turn_001',
          screenshotSignedUrl: null,
          agentResponseJson: JSON.stringify({ response: { content: text } }),
        },
      ],
    });

  it('shows the chat it was reopened for when the previous answer arrives last', async () => {
    const modal = (isOpen: boolean, sessionId: number) => (
      <ReplayTrajectoryModal
        isOpen={isOpen}
        onClose={() => {}}
        sessionId={sessionId}
        messages={messages}
      />
    );
    await render(modal(true, 1));
    await render(modal(false, 1));
    await render(modal(true, 2));
    const first = pending.find((p) => p.url === '/api/chat/1/export')!;
    const second = pending.find((p) => p.url === '/api/chat/2/export')!;
    await answer(second, replay('second chat'));
    await answer(first, replay('first chat'));
    expect(container.textContent).toContain('second chat');
    expect(container.textContent).not.toContain('first chat');
  });

  it('says that the runs could not be loaded instead of that there are none', async () => {
    await render(<ReplayTrajectoryModal isOpen onClose={() => {}} sessionId={1} />);
    await answer(pending[0], new Response('', { status: 500 }));
    expect(container.textContent).toContain('Failed to fetch run information');
    expect(container.textContent).not.toContain('No trajectory runs found');
  });

  it('says that the replay could not be prepared instead of staying empty', async () => {
    await render(
      <ReplayTrajectoryModal isOpen onClose={() => {}} sessionId={1} messages={messages} />
    );
    await answer(pending[0], new Response('', { status: 500 }));
    expect(container.textContent).toContain('Failed to generate trajectory');
  });
});

describe('AddSandboxModal', () => {
  const adapters = {
    persistence: { loadChats: async () => [] },
    computer: { listComputers: async () => [] },
    inference: { getAvailableModels: async () => [] },
  } as unknown as PlaygroundAdapters;
  const type = (value: string, field = 'custom-agent-url') =>
    act(async () => {
      const input = document.querySelector<HTMLInputElement>(`#${field}`)!;
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, value);
      input.dispatchEvent(new Event('input', { bubbles: true }));
    });

  it('does not fail when the browser has no clipboard for the command', async () => {
    const onError = vi.fn((event: Event) => event.preventDefault());
    window.addEventListener('error', onError);
    vi.spyOn(navigator, 'clipboard', 'get').mockReturnValue(undefined as unknown as Clipboard);
    await render(
      <PlaygroundProvider adapters={adapters}>
        <AddSandboxModal isOpen onClose={() => {}} />
      </PlaygroundProvider>
    );
    await click('Local (Docker)');
    await click('Linux (XFCE)');
    const copy = document.querySelector<HTMLButtonElement>('button[title="Copy command"]')!;
    const before = copy.innerHTML;
    await act(async () => copy.click());
    window.removeEventListener('error', onError);
    expect(onError).not.toHaveBeenCalled();
    expect(copy.innerHTML).toBe(before);
  });

  it('does not report another address as connected', async () => {
    await render(
      <PlaygroundProvider adapters={adapters}>
        <AddSandboxModal isOpen onClose={() => {}} />
      </PlaygroundProvider>
    );
    await click('Custom URL');
    await type('https://one.example.com');
    await click('Test Connection');
    await type('https://two.example.com');
    await answer(pending[0], new Response('ok'));
    expect(button('Connected')).toBeUndefined();

    await click('Test Connection');
    await answer(pending[1], new Response('ok'));
    expect(button('Connected')).toBeDefined();
    await type('https://three.example.com');
    expect(button('Connected')).toBeUndefined();
  });

  const add = async (computer: Partial<PlaygroundAdapters['computer']>, onClose: () => void) => {
    await render(
      <PlaygroundProvider
        adapters={{ ...adapters, computer: { ...adapters.computer, ...computer } }}
      >
        <AddSandboxModal isOpen onClose={onClose} />
      </PlaygroundProvider>
    );
    await click('Custom URL');
    await type('one', 'custom-name');
    await type('https://one.example.com');
    await act(async () =>
      [...document.querySelectorAll('button')].find((b) => b.textContent === 'Add')!.click()
    );
  };

  it('closes once the sandbox is saved, even if the list cannot be refreshed', async () => {
    const onClose = vi.fn();
    const listComputers = vi.fn().mockResolvedValueOnce([]).mockRejectedValue(new Error('offline'));
    await add(
      { addCustomComputer: vi.fn().mockResolvedValue({ id: '1' }), listComputers },
      onClose
    );
    expect(onClose).toHaveBeenCalledOnce();
  });

  it('keeps what was typed after it was reopened while a sandbox was being saved', async () => {
    const onClose = vi.fn();
    let save!: (computer: unknown) => void;
    const addCustomComputer = () => new Promise<never>((resolve) => (save = resolve as never));
    await add({ addCustomComputer }, onClose);
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
    });
    await click('Custom URL');
    await type('two', 'custom-name');
    await act(async () => save({ id: '1' }));
    expect(document.querySelector<HTMLInputElement>('#custom-name')?.value).toBe('two');
    expect(onClose).toHaveBeenCalledOnce();
  });
});

describe('TrajectoryViewer', () => {
  function file(path: string, content: string) {
    const result = new File([content], path.split('/').pop()!);
    Object.defineProperty(result, 'webkitRelativePath', { value: path });
    return result;
  }
  const trajectory = (text: string) => [
    file('run/turn_001/screenshot.png', text),
    file(
      'run/turn_001/turn_001_agent_response.json',
      JSON.stringify({ response: { content: text } })
    ),
  ];

  it('frees its screenshots when the trajectory changes and when it closes', async () => {
    const live = new Set<string>();
    let next = 0;
    vi.spyOn(URL, 'createObjectURL').mockImplementation(() => {
      const url = `blob:test/${next++}`;
      live.add(url);
      return url;
    });
    vi.spyOn(URL, 'revokeObjectURL').mockImplementation((url) => void live.delete(url));

    await render(<TrajectoryViewer files={trajectory('one')} />);
    expect([...live]).toEqual(['blob:test/0']);
    await render(<TrajectoryViewer files={trajectory('two')} />);
    expect([...live]).toEqual(['blob:test/1']);
    await render(null);
    expect(live.size).toBe(0);
  });

  it('stays at the turn the user picks while the next one is being animated', async () => {
    const turn = (name: string) => [
      file(`run/${name}/screenshot.png`, name),
      file(
        `run/${name}/${name}_agent_response.json`,
        JSON.stringify({
          response: { output: [{ type: 'computer_call', action: { type: 'move', x: 5, y: 5 } }] },
        })
      ),
    ];
    const files = ['turn_001', 'turn_002', 'turn_003', 'turn_004'].flatMap(turn);
    await render(<TrajectoryViewer files={files} />);
    await settle();
    const shown = () =>
      container.querySelector('img[alt^="Screenshot from"]')!.getAttribute('alt')!.split(' ')[2];
    const wait = (ms: number) => act(async () => vi.advanceTimersByTimeAsync(ms));
    // The turns were read in real time. Reopening the player starts the playback on fake timers.
    vi.useFakeTimers();
    await render(<TrajectoryViewer files={files} isActive={false} />);
    await render(<TrajectoryViewer files={files} />);
    await wait(1100); // The move to turn 2 starts after 1000 ms and takes 500
    expect(shown()).toBe('turn_001');
    await click('Turn 004');
    await wait(900);
    expect(shown()).toBe('turn_004');
  });

  describe('the cursor', () => {
    const turn = (name: string, action?: unknown) => [
      file(`run/${name}/screenshot.png`, name),
      file(
        `run/${name}/${name}_agent_response.json`,
        JSON.stringify({
          response: { output: action ? [{ type: 'computer_call', action }] : [] },
        })
      ),
    ];
    // Screenshots are taken to be 1920x1080 until one has loaded
    const at = () => {
      const { left, top } = container.querySelector('img[alt="Cursor"]')!.parentElement!.style;
      return [left, top].map((part) => Number.parseFloat(part));
    };
    const show = async (files: File[]) => {
      await render(<TrajectoryViewer files={files} isActive={false} />);
      await settle();
    };

    it('starts where the first turn acts', async () => {
      await show(turn('turn_001', { type: 'click', x: 480, y: 810 }));
      expect(at()).toEqual([25, 75]);
    });

    it('reaches the left and top edges of the screen', async () => {
      await show(turn('turn_001', { type: 'move', x: 0, y: 0 }));
      expect(at()).toEqual([0, 0]);
    });

    it('is in the middle while no turn gives a position', async () => {
      await show([
        ...turn('turn_001', { type: 'type', text: 'x' }),
        ...turn('turn_002', { type: 'move', x: null, y: null }),
      ]);
      expect(at()).toEqual([50, 50]);
      await click('Turn 002');
      expect(at()).toEqual([50, 50]);
    });

    it('follows the turn the user picks', async () => {
      await show([
        ...turn('turn_001', { type: 'click', x: 480, y: 810 }),
        ...turn('turn_002', {
          type: 'drag',
          path: [
            [960, 540],
            [1440, 270],
          ],
        }),
        ...turn('turn_003'),
      ]);
      await click('Turn 002');
      expect(at()).toEqual([50, 50]);
      await click('Turn 003');
      expect(at()).toEqual([75, 25]);
      await click('Turn 001');
      expect(at()).toEqual([25, 75]);
    });
  });

  it('is not replaced by a previous trajectory that was still being read', async () => {
    const slow = trajectory('one');
    let finish!: (text: string) => void;
    slow[1].text = () => new Promise((resolve) => (finish = resolve));
    await render(<TrajectoryViewer files={slow} />);
    await render(<TrajectoryViewer files={trajectory('two')} />);
    await settle();
    await act(async () => finish(JSON.stringify({ response: { content: 'one' } })));
    expect(container.textContent).toContain('two');
  });

  describe('while its agent responses are still being read', () => {
    const names = ['turn_001', 'turn_002', 'turn_003'];
    /** Shows a trajectory with a click per turn, and gives back what finishes reading each turn. */
    const open = async (isActive = false) => {
      const finish: (() => void)[] = [];
      const files = names.flatMap((name, i) => {
        const response = file(`run/${name}/${name}_agent_response.json`, '');
        const action = { type: 'click', x: 480 * (i + 1), y: 270 * (i + 1) };
        const output = [
          { type: 'message', content: `Thought ${i + 1}` },
          { type: 'computer_call', action },
        ];
        response.text = () =>
          new Promise((resolve) =>
            finish.push(() => resolve(JSON.stringify({ response: { output } })))
          );
        return [file(`run/${name}/screenshot.png`, name), response];
      });
      await render(<TrajectoryViewer files={files} isActive={isActive} />);
      return finish;
    };
    const shown = () =>
      container.querySelector('img[alt^="Screenshot from"]')!.getAttribute('alt')!.split(' ')[2];
    const cursor = () => {
      const { left, top } = container.querySelector('img[alt="Cursor"]')!.parentElement!.style;
      return [left, top].map((part) => Number.parseFloat(part));
    };

    it('stays at the turn the user picks', async () => {
      const finish = await open();
      await click('Turn 003');
      for (const done of finish) {
        await act(async () => done());
        expect(shown()).toBe('turn_003');
      }
      expect(cursor()).toEqual([75, 75]);
      for (const i of [1, 2, 3]) expect(container.textContent).toContain(`Thought ${i}`);
    });

    it('stays at the turn the playback has reached', async () => {
      vi.useFakeTimers();
      const finish = await open(true);
      await act(async () => vi.advanceTimersByTimeAsync(100)); // Starts the playback
      await act(async () => vi.advanceTimersByTimeAsync(1100));
      expect(shown()).toBe('turn_002');
      await act(async () => finish.forEach((done) => done()));
      expect(shown()).toBe('turn_002');
      expect(cursor()).toEqual([50, 50]);
    });

    it('ends at the first turn when the user picks none, whatever is read first', async () => {
      const finish = await open();
      for (const done of finish.reverse()) await act(async () => done());
      expect(shown()).toBe('turn_001');
      expect(cursor()).toEqual([25, 25]);
      for (const i of [1, 2, 3]) expect(container.textContent).toContain(`Thought ${i}`);
    });
  });

  it('does not crash on a turn folder without a number', async () => {
    await render(
      <TrajectoryViewer
        files={[...trajectory('one'), file('run/turn_final/screenshot.png', 'x')]}
      />
    );
    await settle();
    expect(container.textContent).toContain('one');
  });

  it('shows actions and models of the wrong shape instead of crashing', async () => {
    const output = [
      { type: 'computer_call', action: { type: 'hotkey' } },
      { type: 'computer_call', action: { type: 'hotkey', keys: 'ctrl' } },
      { type: 'computer_call', action: { type: 'type', text: { a: 1 } } },
    ];
    const response = JSON.stringify({ model: { name: 'x' }, response: { output } });
    await render(
      <TrajectoryViewer files={[file('run/turn_001/turn_001_agent_response.json', response)]} />
    );
    await settle();
    expect(container.textContent).toContain('Press ctrl');
    expect(container.textContent).toContain('Type "{"a":1}"');
  });

  it.each<[string, Record<string, unknown>]>([
    ['Press ctrl + c', { type: 'keypress', keys: ['ctrl', 'c'] }],
    ['Press ctrl + c', { type: 'hotkey', keys: ['ctrl', 'c'] }],
    ['Click (1, 2)', { type: 'click', x: 1, y: 2, button: 'left' }],
    ['Right click (1, 2)', { type: 'click', x: 1, y: 2, button: 'right' }],
    ['Double Click (1, 2)', { type: 'double_click', x: 1, y: 2 }],
    ['Move to (0, 0)', { type: 'move', x: 0, y: 0 }],
    ['Scroll down 3', { type: 'scroll', scroll_direction: 'down', scroll_amount: 3 }],
    ['Scroll (0, 300) at (1, 2)', { type: 'scroll', scroll_x: 0, scroll_y: 300, x: 1, y: 2 }],
    ['Drag to (3, 4)', { type: 'drag', start_x: 1, start_y: 2, end_x: 3, end_y: 4 }],
    ['Run ls -la /tmp', { type: 'shell', command: 'ls -la /tmp' }],
    ['Open /tmp/a.txt', { type: 'open', path: '/tmp/a.txt' }],
    ['Launch firefox', { type: 'launch', app: 'firefox' }],
    ['screenshot', { type: 'screenshot' }],
    ['constructor {"ms":5}', { type: 'constructor', ms: 5 }],
  ])('says what an action did: %s', async (description, action) => {
    const response = JSON.stringify({ response: { output: [{ type: 'computer_call', action }] } });
    await render(
      <TrajectoryViewer files={[file('run/turn_001/turn_001_agent_response.json', response)]} />
    );
    await settle();
    const labels = [...button('Turn 001').querySelectorAll('svg + span')];
    expect(labels.map((label) => label.textContent)).toEqual([description]);
  });

  it('shows the tools a turn called', async () => {
    const output = [
      { type: 'function_call', call_id: '1', name: 'bash', arguments: '{"command":"ls"}' },
    ];
    const response = JSON.stringify({ response: { output } });
    await render(
      <TrajectoryViewer files={[file('run/turn_001/turn_001_agent_response.json', response)]} />
    );
    await settle();
    expect(container.textContent).toContain('Call bash {"command":"ls"}');
    expect(container.textContent).not.toContain('No response');
  });

  it.each<[string, unknown]>([
    [
      'pairs',
      [
        [1, 2],
        [5, 6],
        [30, 40],
      ],
    ],
    [
      'objects',
      [
        { x: 1, y: 2 },
        { x: 30, y: 40 },
      ],
    ],
  ])('shows where a drag along a path of %s ends', async (_name, path) => {
    const output = [{ type: 'computer_call', action: { type: 'drag', path } }];
    const response = JSON.stringify({ response: { output } });
    await render(
      <TrajectoryViewer files={[file('run/turn_001/turn_001_agent_response.json', response)]} />
    );
    await settle();
    expect(container.textContent).toContain('Drag to (30, 40)');
  });

  it('does not let a turn name change the prototype of every object', async () => {
    await render(
      <TrajectoryViewer
        mp4Url="https://x.example.com/v.mp4"
        jsonUrl="https://x.example.com/v.json"
      />
    );
    const agent_responses = [{ turn_name: '__proto__', content: '{}' }];
    await answer(pending[0], new Response('video'));
    await answer(pending[1], json({ agent_responses }));
    const polluted = 'agentResponse' in {};
    delete (Object.prototype as { agentResponse?: unknown }).agentResponse;
    expect(polluted).toBe(false);
  });

  it('shows a trajectory after one that could not be loaded', async () => {
    await render(<TrajectoryViewer zipUrl="https://x.example.com/t.zip" />);
    await answer(pending[0], new Response('', { status: 404 }));
    expect(container.textContent).toContain('Could not load this trajectory');
    await render(<TrajectoryViewer files={trajectory('two')} />);
    await settle();
    expect(container.textContent).toContain('two');
    expect(container.textContent).not.toContain('Could not load this trajectory');
  });

  it('says why files or a recording cannot be shown', async () => {
    await render(<TrajectoryViewer files={[file('run/notes.txt', 'x')]} />);
    expect(container.textContent).toContain('Could not find a valid trajectory folder');
    await render(
      <TrajectoryViewer
        mp4Url="https://x.example.com/v.mp4"
        jsonUrl="https://x.example.com/v.json"
      />
    );
    await answer(pending[0], new Response('video'));
    await answer(pending[1], new Response('', { status: 404 }));
    expect(container.textContent).toContain('Failed to fetch MP4 or JSON file');
  });

  it('keeps loading frames after the video failed at one of them', async () => {
    const seeks: number[] = [];
    let video!: HTMLVideoElement;
    const createElement = document.createElement.bind(document);
    vi.spyOn(document, 'createElement').mockImplementation((tag: string) => {
      const element = createElement(tag);
      if (tag === 'video') {
        video = element as HTMLVideoElement;
        Object.defineProperty(video, 'currentTime', { set: (time) => seeks.push(time) });
      }
      return element;
    });
    const emit = (type: string) => act(async () => void video.dispatchEvent(new Event(type)));

    await render(
      <TrajectoryViewer
        mp4Url="https://x.example.com/v.mp4"
        jsonUrl="https://x.example.com/v.json"
      />
    );
    const screenshots = [0, 1, 2].map((i) => ({ turn_name: `turn_00${i + 1}`, frame_index: i }));
    await answer(pending[0], new Response('video'));
    await answer(pending[1], json({ screenshots }));
    await emit('loadedmetadata');
    await emit('seeked');
    // Showing the first turn loads its frame and then the ones after it
    await emit('error');
    await click('Turn 003');
    expect(seeks).toContain(2);
  });

  it('stops downloading an archive when it closes', async () => {
    await render(<TrajectoryViewer zipUrl="https://x.example.com/t.zip" />);
    await render(null);
    expect(pending[0].init?.signal?.aborted).toBe(true);
  });

  it('refuses a video that is too large', async () => {
    const cancel = vi.fn();
    await render(
      <TrajectoryViewer
        mp4Url="https://x.example.com/v.mp4"
        jsonUrl="https://x.example.com/v.json"
      />
    );
    await answer(
      pending[0],
      new Response(new ReadableStream({ cancel }, { highWaterMark: 0 }), {
        headers: { 'content-length': String(10 ** 10) },
      })
    );
    expect(cancel).toHaveBeenCalled();
  });
});

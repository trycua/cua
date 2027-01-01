import { BlobWriter, TextReader, ZipWriter } from '@zip.js/zip.js';
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import TrajectoryViewer from '../src/components/TrajectoryViewer';
import { extractTrajectoryZip } from '../src/utils/trajectoryZip';

const response = (command: string) =>
  JSON.stringify({
    response: { output: [{ type: 'computer_call', action: { type: 'shell', command } }] },
  });

async function makeZip(files: Record<string, string>): Promise<Blob> {
  const writer = new ZipWriter(new BlobWriter('application/zip'));
  for (const [name, content] of Object.entries(files)) {
    await writer.add(name, new TextReader(content));
  }
  return writer.close();
}

function file(path: string, content: string): File {
  const result = new File([content], path.split('/').pop()!);
  Object.defineProperty(result, 'webkitRelativePath', { value: path });
  return result;
}

let container: HTMLElement;
let root: Root;
const fetchMock = vi.fn<typeof fetch>();

beforeEach(() => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  vi.stubGlobal('fetch', fetchMock.mockReset());
  vi.spyOn(console, 'error').mockImplementation(() => {});
  container = document.createElement('div');
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

async function showZip(files: Record<string, string>) {
  const zip = await makeZip(files);
  fetchMock.mockResolvedValue(new Response(await zip.arrayBuffer()));
  await act(async () => root.render(<TrajectoryViewer zipUrl="https://x.example.com/t.zip" />));
}

async function expectText(...texts: string[]) {
  await vi.waitFor(async () => {
    await act(async () => {});
    for (const text of texts) expect(container.textContent).toContain(text);
  });
}

describe('an archive with its turn folders at the top, as `cua trajectory view` writes it', () => {
  it('shows every turn', async () => {
    await showZip({
      'turn_001/screenshot.png': 'x',
      'turn_001/turn_001_agent_response.json': response('echo one'),
      'turn_002/turn_002_agent_response.json': response('echo two'),
    });
    await expectText('Turn 001', 'Run echo one', 'Turn 002', 'Run echo two');
    expect(container.querySelector('[role="alert"]')).toBeNull();
  });

  it('is accepted when it has screenshots only', async () => {
    const files = await extractTrajectoryZip(await makeZip({ 'turn_001/screenshot.png': 'x' }));
    expect(files.map((f) => f.webkitRelativePath)).toEqual(['turn_001/screenshot.png']);
  });
});

describe('the folder around the turns', () => {
  it('can itself be named like a turn', async () => {
    const files = [
      file('turn_run/turn_001/turn_001_agent_response.json', response('echo one')),
      file('turn_run/turn_002/turn_002_agent_response.json', response('echo two')),
    ];
    await act(async () => root.render(<TrajectoryViewer files={files} />));
    await expectText('Turn 001', 'Run echo one', 'Turn 002', 'Run echo two');
  });

  it('is not taken for a trajectory when it only holds a file named like a turn', async () => {
    await showZip({ 'run/turn_notes.txt': 'x' });
    await expectText('Could not find a valid trajectory folder');
    expect(container.querySelector('[role="alert"]')).not.toBeNull();
  });
});

import { BlobWriter, TextReader, ZipWriter } from '@zip.js/zip.js';
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import TrajectoryViewer from '../src/components/TrajectoryViewer';
import {
  extractTrajectoryZip,
  loadTrajectoryZip,
  TRAJECTORY_ZIP_LIMITS,
  TrajectoryZipLimitError,
} from '../src/utils/trajectoryZip';

const JSON_PATH = 'run/turn_001/turn_001_agent_response.json';
const PNG_PATH = 'run/turn_001/screenshot.png';

async function makeZip(files: Record<string, string>): Promise<Blob> {
  const writer = new ZipWriter(new BlobWriter('application/zip'));
  for (const [name, content] of Object.entries(files)) {
    await writer.add(name, new TextReader(content));
  }
  return writer.close();
}

/** Rewrite the uncompressed size the archive declares for its only entry. */
async function declareSize(zip: Blob, size: number): Promise<Blob> {
  const bytes = new Uint8Array(await zip.arrayBuffer());
  const view = new DataView(bytes.buffer);
  for (let i = 0; i + 4 <= bytes.length; i++) {
    const signature = view.getUint32(i, true);
    if (signature === 0x04034b50) view.setUint32(i + 22, size, true);
    if (signature === 0x02014b50) view.setUint32(i + 24, size, true);
  }
  return new Blob([bytes]);
}

const fetchMock = vi.fn<typeof fetch>();
beforeEach(() => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  vi.stubGlobal('fetch', fetchMock.mockReset());
  vi.spyOn(console, 'error').mockImplementation(() => {});
});
afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

const limits = (overrides: Partial<typeof TRAJECTORY_ZIP_LIMITS>) => ({
  ...TRAJECTORY_ZIP_LIMITS,
  ...overrides,
});

describe('extractTrajectoryZip', () => {
  it('extracts files with their paths and types', async () => {
    const files = await extractTrajectoryZip(await makeZip({ [JSON_PATH]: '{}', [PNG_PATH]: 'x' }));
    expect(files.map((f) => [f.webkitRelativePath, f.name, f.type])).toEqual([
      [JSON_PATH, 'turn_001_agent_response.json', 'application/json'],
      [PNG_PATH, 'screenshot.png', 'image/png'],
    ]);
    expect(await files[0].text()).toBe('{}');
  });

  it('accepts an archive exactly at the limits', async () => {
    const zip = await makeZip({ [JSON_PATH]: '12345', [PNG_PATH]: '12345' });
    const exact = { maxCompressedBytes: zip.size, maxEntries: 2, maxUncompressedBytes: 10 };
    expect(await extractTrajectoryZip(zip, exact)).toHaveLength(2);
  });

  it('rejects too many entries', async () => {
    const zip = await makeZip({ [JSON_PATH]: '{}', [PNG_PATH]: 'x' });
    await expect(extractTrajectoryZip(zip, limits({ maxEntries: 1 }))).rejects.toThrow(
      /too many entries. The limit is 1/
    );
  });

  it('rejects a highly compressed archive by its declared total', async () => {
    const zip = await makeZip({ [JSON_PATH]: '0'.repeat(600), [PNG_PATH]: '0'.repeat(600) });
    await expect(extractTrajectoryZip(zip, limits({ maxUncompressedBytes: 1000 }))).rejects.toThrow(
      TrajectoryZipLimitError
    );
  });

  it('returns nothing from an archive that expands past its declared size', async () => {
    const zip = await declareSize(await makeZip({ [JSON_PATH]: '0'.repeat(2_000_000) }), 10);
    await expect(extractTrajectoryZip(zip)).rejects.toThrow(/No files could be read/);
  });

  it('counts the real output even if the zip library trusts the declared size', async () => {
    let written = 0;
    const entry = {
      filename: JSON_PATH,
      directory: false,
      uncompressedSize: 1,
      async getData(sink: WritableStream<Uint8Array>) {
        const writer = sink.getWriter();
        for (; written < 1000; written++) await writer.write(new Uint8Array(10));
      },
    };
    const close = vi.fn();
    vi.doMock('@zip.js/zip.js', () => ({
      BlobReader: class {},
      ZipReader: class {
        async *getEntriesGenerator() {
          yield entry;
        }
        close = close;
      },
    }));
    try {
      await expect(
        extractTrajectoryZip(new Blob(['x']), limits({ maxUncompressedBytes: 100 }))
      ).rejects.toThrow(/expands to too much data/);
    } finally {
      vi.doUnmock('@zip.js/zip.js');
    }
    expect(written).toBeLessThan(15);
    expect(close).toHaveBeenCalled();
  });

  it('rejects archives without a trajectory', async () => {
    await expect(extractTrajectoryZip(await makeZip({}))).rejects.toThrow(/empty/);
    await expect(extractTrajectoryZip(await makeZip({ 'a.txt': 'x' }))).rejects.toThrow(
      /valid trajectory folder/
    );
  });
});

describe('loadTrajectoryZip', () => {
  it('rejects on Content-Length without reading the body', async () => {
    const cancel = vi.fn();
    const body = new ReadableStream({ cancel }, { highWaterMark: 0 });
    fetchMock.mockResolvedValue(new Response(body, { headers: { 'content-length': '11' } }));
    await expect(
      loadTrajectoryZip('https://x.example.com/t.zip', limits({ maxCompressedBytes: 10 }))
    ).rejects.toThrow(/archive is too large/);
    expect(cancel).toHaveBeenCalled();
  });

  it('stops an endless download that declares no length', async () => {
    let pulls = 0;
    const cancel = vi.fn();
    const body = new ReadableStream({
      pull(controller) {
        pulls += 1;
        controller.enqueue(new Uint8Array(4));
      },
      cancel,
    });
    fetchMock.mockResolvedValue(new Response(body));
    await expect(
      loadTrajectoryZip('https://x.example.com/t.zip', limits({ maxCompressedBytes: 10 }))
    ).rejects.toThrow(/archive is too large/);
    expect(cancel).toHaveBeenCalled();
    expect(pulls).toBeLessThan(10);
  });
});

describe('TrajectoryViewer', () => {
  async function render() {
    const container = document.createElement('div');
    const root = createRoot(container);
    await act(async () => root.render(<TrajectoryViewer zipUrl="https://x.example.com/t.zip" />));
    return { container, unmount: () => act(async () => root.unmount()) };
  }

  it('shows why an oversized archive was refused', async () => {
    fetchMock.mockResolvedValue(
      new Response('x', {
        headers: { 'content-length': String(TRAJECTORY_ZIP_LIMITS.maxCompressedBytes + 1) },
      })
    );
    const { container, unmount } = await render();
    await act(async () => {
      await vi.waitFor(() => expect(console.error).toHaveBeenCalled());
    });
    expect(container.querySelector('[role="alert"]')?.textContent).toMatch(
      /Could not load this trajectory.*too large. The limit is 100 MiB/
    );
    await unmount();
  });

  it('shows a normal archive', async () => {
    const zip = await makeZip({ [PNG_PATH]: 'x' });
    fetchMock.mockResolvedValue(new Response(await zip.arrayBuffer()));
    const { container, unmount } = await render();
    await vi.waitFor(async () => {
      await act(async () => {});
      expect(container.querySelector('#trajectory-container')).not.toBeNull();
    });
    expect(container.querySelector('[role="alert"]')).toBeNull();
    await unmount();
  });
});

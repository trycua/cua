import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createLocalAdapter } from '../src/adapters/local';
import type { ComputerInfo } from '../src/adapters/types';
import type { Chat } from '../src/types';
import {
  loadItemFromLocalStorage,
  loadItemsFromLocalStorage,
  saveItemsToLocalStorage,
  saveItemToLocalStorage,
  StorageReadError,
  StorageWriteError,
} from '../src/utils/localStorage';

const CHATS = 'playground-chats';
const COMPUTERS = 'playground-custom-computers';
const SETTINGS = 'playground-settings';

const chat = (id: string): Chat => ({
  id,
  name: id,
  created: new Date(0),
  updated: new Date(0),
  messages: [],
});

beforeEach(() => localStorage.clear());
afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe('provider keys', () => {
  const computer: ComputerInfo = {
    id: 'one',
    name: 'one',
    agentUrl: 'https://one.example.com',
    vncUrl: '',
    status: 'running',
  };
  const envFor = async (
    id: string,
    providerApiKeys: { anthropic?: string; openai?: string } = {
      anthropic: 'a-key',
      openai: 'o-key',
    }
  ) => {
    const { inference } = createLocalAdapter({ providerApiKeys });
    return (await inference.getConfig(computer, { id, name: id })).env;
  };

  it.each([
    'claude-sonnet-4-20250514',
    'cua/claude-3-5-sonnet-20241022',
    'anthropic/claude-opus-4',
    'cua/anthropic/claude-opus-4',
  ])('sends only the Anthropic key for %s', async (id) => {
    expect(await envFor(id)).toEqual({ ANTHROPIC_API_KEY: 'a-key' });
  });

  it.each(['gpt-4o', 'cua/gpt-4o-mini', 'openai/gpt-4o', 'o3-mini', 'computer-use-preview'])(
    'sends only the OpenAI key for %s',
    async (id) => {
      expect(await envFor(id)).toEqual({ OPENAI_API_KEY: 'o-key' });
    }
  );

  it.each([
    'azure/gpt-4o',
    'openrouter/anthropic/claude-opus-4',
    'gemini-2.5-pro',
    'ollama/o3',
    '',
  ])('sends no key for "%s"', async (id) => {
    expect(await envFor(id)).toEqual({});
  });

  it('does not substitute another key when the needed one is missing', async () => {
    expect(await envFor('claude-opus-4', { openai: 'o-key' })).toEqual({});
  });

  it('sends the matching key for every model it offers', async () => {
    const { inference } = createLocalAdapter({
      providerApiKeys: { anthropic: 'a-key', openai: 'o-key' },
    });
    const providers = await inference.getAvailableModels();
    expect(providers.map((p) => p.name)).toEqual(['Anthropic', 'OpenAI']);
    for (const { name, models } of providers) {
      for (const { id } of models) {
        expect(await envFor(id)).toEqual(
          name === 'OpenAI' ? { OPENAI_API_KEY: 'o-key' } : { ANTHROPIC_API_KEY: 'a-key' }
        );
      }
    }
  });
});

describe('default computer', () => {
  it.each(['http://localhost:8080', 'http://localhost:8080/'])(
    'has its screen under %s',
    async (agentUrl) => {
      const computer = await createLocalAdapter({ agentUrl }).computer.getDefaultComputer();
      expect(computer?.vncUrl).toBe('http://localhost:8080/vnc');
    }
  );
});

describe('damaged storage', () => {
  it.each(['[{"id":"old"', '{"id":"old"}', 'null'])(
    'reports and never overwrites chats stored as %s',
    async (raw) => {
      localStorage.setItem(CHATS, raw);
      const { persistence } = createLocalAdapter();
      await expect(persistence.loadChats()).rejects.toThrow(StorageReadError);
      await expect(persistence.saveChat(chat('new'))).rejects.toThrow(StorageReadError);
      await expect(persistence.saveMessages('old', [])).rejects.toThrow(StorageReadError);
      await expect(persistence.deleteChat('old')).rejects.toThrow(StorageReadError);
      expect(() => saveItemsToLocalStorage([], { storageKey: CHATS })).toThrow(StorageReadError);
      expect(localStorage.getItem(CHATS)).toBe(raw);
    }
  );

  it('keeps damaged computers and settings too', async () => {
    localStorage.setItem(COMPUTERS, '[{');
    localStorage.setItem(SETTINGS, '{"a":');
    const { computer, persistence } = createLocalAdapter();
    await expect(computer.listComputers()).rejects.toThrow(StorageReadError);
    await expect(
      computer.addCustomComputer!({
        name: 'x',
        agentUrl: 'https://x.example.com',
        vncUrl: '',
        status: 'running',
      })
    ).rejects.toThrow(StorageReadError);
    await expect(persistence.saveSettings('b', 1)).rejects.toThrow(StorageReadError);
    expect(() => saveItemToLocalStorage({}, { storageKey: SETTINGS })).toThrow(StorageReadError);
    expect(localStorage.getItem(COMPUTERS)).toBe('[{');
    expect(localStorage.getItem(SETTINGS)).toBe('{"a":');
  });

  it('treats a failing read as an error, not as empty', () => {
    vi.stubGlobal('localStorage', {
      getItem: () => {
        throw new Error('disk error');
      },
    });
    expect(() => loadItemsFromLocalStorage({ storageKey: CHATS })).toThrow(StorageReadError);
  });
});

describe('missing or unavailable storage', () => {
  it('starts empty when nothing is stored', async () => {
    const { persistence } = createLocalAdapter();
    expect(await persistence.loadChats()).toEqual([]);
    expect(await persistence.loadSettings('a')).toBeNull();
    await persistence.saveChat(chat('one'));
    expect(await persistence.loadChats()).toEqual([chat('one')]);
  });

  it('works without persistence where the browser blocks storage', () => {
    vi.stubGlobal('localStorage', undefined);
    expect(loadItemsFromLocalStorage({ storageKey: CHATS })).toEqual([]);
    expect(loadItemFromLocalStorage({ storageKey: SETTINGS })).toBeNull();
    expect(() => saveItemsToLocalStorage([1], { storageKey: CHATS })).not.toThrow();
  });
});

describe('full storage', () => {
  it('reports the failed save and keeps the stored chats', async () => {
    const { persistence } = createLocalAdapter();
    await persistence.saveChat(chat('one'));
    const before = localStorage.getItem(CHATS);

    const real = localStorage;
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => real.getItem(key),
      setItem: () => {
        throw new DOMException('full', 'QuotaExceededError');
      },
    });
    const failure = await persistence.saveChat(chat('two')).catch((error: unknown) => error);
    expect(failure).toBeInstanceOf(StorageWriteError);
    expect((failure as Error).message).toMatch(/storage is full/);
    vi.unstubAllGlobals();

    expect(localStorage.getItem(CHATS)).toBe(before);
    expect(await persistence.loadChats()).toEqual([chat('one')]);
  });
});

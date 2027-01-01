// Local adapter implementation
// Uses localStorage for persistence, user-provided computer URLs, and user-provided API keys

import type {
  PlaygroundAdapters,
  PersistenceAdapter,
  ComputerAdapter,
  InferenceAdapter,
  LocalAdapterConfig,
  ComputerInfo,
  InferenceConfig,
} from './types';
import type { AgentMessage, Chat, Model, ModelProvider } from '../types';
import {
  loadItemsFromLocalStorage,
  saveItemsToLocalStorage,
  loadItemFromLocalStorage,
  saveItemToLocalStorage,
} from '../utils/localStorage';
import { parseHttpUrl, requireSecureAgentUrl } from '../utils/endpointUrl';
import { randomUuid } from '../utils/uuid';

// =============================================================================
// Storage Keys
// =============================================================================

const STORAGE_KEYS = {
  CHATS: 'playground-chats',
  CUSTOM_COMPUTERS: 'playground-custom-computers',
  SETTINGS: 'playground-settings',
} as const;

// =============================================================================
// Local Persistence Adapter
// =============================================================================

// Each change reads and writes storage without awaiting in between, so changes made at the same time
// cannot overwrite each other with an older copy.
class LocalPersistenceAdapter implements PersistenceAdapter {
  private readChats(): Chat[] {
    return loadItemsFromLocalStorage<Chat>({ storageKey: STORAGE_KEYS.CHATS });
  }

  async loadChats(): Promise<Chat[]> {
    return this.readChats();
  }

  async saveChat(chat: Chat): Promise<Chat> {
    const chats = this.readChats();
    const index = chats.findIndex((c) => c.id === chat.id);
    if (index >= 0) {
      chats[index] = chat;
    } else {
      chats.push(chat);
    }
    saveItemsToLocalStorage(chats, { storageKey: STORAGE_KEYS.CHATS });
    return chat;
  }

  async deleteChat(chatId: string): Promise<void> {
    const chats = this.readChats();
    saveItemsToLocalStorage(
      chats.filter((c) => c.id !== chatId),
      { storageKey: STORAGE_KEYS.CHATS }
    );
  }

  async saveMessages(chatId: string, messages: AgentMessage[]): Promise<void> {
    const chats = this.readChats();
    const chat = chats.find((c) => c.id === chatId);
    if (chat) {
      chat.messages = messages;
      saveItemsToLocalStorage(chats, { storageKey: STORAGE_KEYS.CHATS });
    }
  }

  async loadSettings<T>(key: string): Promise<T | null> {
    const settings = loadItemFromLocalStorage<Record<string, unknown>>({
      storageKey: STORAGE_KEYS.SETTINGS,
    });
    if (!settings) return null;
    return (settings[key] as T) ?? null;
  }

  async saveSettings<T>(key: string, value: T): Promise<void> {
    const settings =
      loadItemFromLocalStorage<Record<string, unknown>>({
        storageKey: STORAGE_KEYS.SETTINGS,
      }) || {};
    settings[key] = value;
    saveItemToLocalStorage(settings, { storageKey: STORAGE_KEYS.SETTINGS });
  }
}

// =============================================================================
// Local Computer Adapter
// =============================================================================

class LocalComputerAdapter implements ComputerAdapter {
  constructor(private config: LocalAdapterConfig) {}

  async listComputers(): Promise<ComputerInfo[]> {
    const customComputers = loadItemsFromLocalStorage<ComputerInfo>({
      storageKey: STORAGE_KEYS.CUSTOM_COMPUTERS,
    });

    // If a default computer URL is configured, add it
    if (this.config.agentUrl) {
      const defaultComputer: ComputerInfo = {
        id: 'default',
        name: 'Local Computer',
        vncUrl: `${this.config.agentUrl.replace(/\/+$/, '')}/vnc`,
        agentUrl: this.config.agentUrl,
        status: 'running',
      };
      return [defaultComputer, ...customComputers];
    }

    return customComputers;
  }

  async getDefaultComputer(): Promise<ComputerInfo | null> {
    const computers = await this.listComputers();
    return computers[0] ?? null;
  }

  async addCustomComputer(computer: Omit<ComputerInfo, 'id'>): Promise<ComputerInfo> {
    const agentUrl = requireSecureAgentUrl(computer.agentUrl);
    if (computer.vncUrl && !parseHttpUrl(computer.vncUrl)) {
      throw new Error('Invalid VNC URL. Use an http:// or https:// URL.');
    }
    const newComputer: ComputerInfo = {
      ...computer,
      agentUrl,
      id: randomUuid(),
      isCustom: true,
    };
    const computers = loadItemsFromLocalStorage<ComputerInfo>({
      storageKey: STORAGE_KEYS.CUSTOM_COMPUTERS,
    });
    computers.push(newComputer);
    saveItemsToLocalStorage(computers, {
      storageKey: STORAGE_KEYS.CUSTOM_COMPUTERS,
    });
    return newComputer;
  }

  async removeCustomComputer(computerId: string): Promise<void> {
    const computers = loadItemsFromLocalStorage<ComputerInfo>({
      storageKey: STORAGE_KEYS.CUSTOM_COMPUTERS,
    });
    saveItemsToLocalStorage(
      computers.filter((c) => c.id !== computerId),
      { storageKey: STORAGE_KEYS.CUSTOM_COMPUTERS }
    );
  }

  async checkHealth(computerId: string): Promise<boolean> {
    const computers = await this.listComputers();
    const computer = computers.find((c) => c.id === computerId);
    if (!computer) return false;

    try {
      const response = await fetch(`${requireSecureAgentUrl(computer.agentUrl)}/health`, {
        method: 'GET',
        signal: AbortSignal.timeout(5000),
        redirect: 'error',
      });
      return response.ok;
    } catch {
      return false;
    }
  }
}

// =============================================================================
// Local Inference Adapter
// =============================================================================

type ProviderId = keyof NonNullable<LocalAdapterConfig['providerApiKeys']>;

interface LocalProvider {
  id: ProviderId;
  name: string;
  envVar: string;
  /** Matches the provider's own model ids, including ones no longer offered below. */
  modelPattern: RegExp;
  models: Model[];
}

const PROVIDERS: LocalProvider[] = [
  {
    id: 'anthropic',
    name: 'Anthropic',
    envVar: 'ANTHROPIC_API_KEY',
    modelPattern: /^claude-/,
    models: [
      { id: 'claude-sonnet-4-20250514', name: 'Claude Sonnet 4' },
      { id: 'claude-3-5-sonnet-20241022', name: 'Claude 3.5 Sonnet' },
    ],
  },
  {
    id: 'openai',
    name: 'OpenAI',
    envVar: 'OPENAI_API_KEY',
    modelPattern: /^(gpt-|chatgpt-|computer-use-|o\d)/,
    models: [
      { id: 'gpt-4o', name: 'GPT-4o' },
      { id: 'gpt-4o-mini', name: 'GPT-4o Mini' },
    ],
  },
];

/**
 * The provider whose key a model needs. Accepts ids such as `gpt-4o`, `openai/gpt-4o` and
 * `cua/openai/gpt-4o`. Returns undefined for anything else, including the same models served by a
 * third party (`azure/gpt-4o`), which must not receive these keys.
 */
function findProvider(modelId: string): LocalProvider | undefined {
  const id = modelId.replace(/^cua\//, '');
  return PROVIDERS.find(
    (provider) => id.startsWith(`${provider.id}/`) || provider.modelPattern.test(id)
  );
}

class LocalInferenceAdapter implements InferenceAdapter {
  constructor(private config: LocalAdapterConfig) {}

  async getConfig(computer: ComputerInfo, model: Model): Promise<InferenceConfig> {
    // Check the destination before handing out any key.
    const baseUrl = requireSecureAgentUrl(computer.agentUrl);
    const env: Record<string, string> = {};

    // Only the selected model's provider key: the computer has no use for the others.
    const provider = findProvider(model.id);
    const apiKey = provider && this.config.providerApiKeys?.[provider.id];
    if (apiKey) {
      env[provider.envVar] = apiKey;
    }

    return {
      baseUrl,
      env,
    };
  }

  async getAvailableModels(): Promise<ModelProvider[]> {
    return PROVIDERS.filter(({ id }) => this.config.providerApiKeys?.[id]).map(
      ({ name, models }) => ({ name, models })
    );
  }
}

// =============================================================================
// Factory Function
// =============================================================================

/**
 * Create a local adapter bundle for the playground.
 *
 * @param config - Configuration for the local adapter
 * @returns PlaygroundAdapters bundle for local usage
 *
 * @example
 * ```typescript
 * const adapters = createLocalAdapter({
 *   agentUrl: 'http://localhost:8080',
 *   providerApiKeys: {
 *     anthropic: process.env.ANTHROPIC_API_KEY,
 *   },
 * });
 *
 * <Playground adapters={adapters} />
 * ```
 */
export function createLocalAdapter(config: LocalAdapterConfig = {}): PlaygroundAdapters {
  return {
    persistence: new LocalPersistenceAdapter(),
    computer: new LocalComputerAdapter(config),
    inference: new LocalInferenceAdapter(config),
  };
}

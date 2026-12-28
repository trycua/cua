// Generic localStorage utility that works with any object type
export interface StorageConfig<T> {
  storageKey: string;
  serialize?: (item: T) => unknown;
  deserialize?: (item: unknown) => T;
}

// Type guard to check if a value is a record (plain object)
const isRecord = (value: unknown): value is Record<string, unknown> => {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
};

// Type guard to check if a string looks like an ISO date
const isISODateString = (value: string): boolean => {
  return /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}/.test(value);
};

// Default serializer for objects with Date properties
const defaultSerializer = (obj: unknown): unknown => {
  if (!obj || typeof obj !== 'object') return obj;

  if (Array.isArray(obj)) {
    return obj.map(defaultSerializer);
  }

  if (isRecord(obj)) {
    const serialized: Record<string, unknown> = {};
    for (const [key, value] of Object.entries(obj)) {
      if (value instanceof Date) {
        serialized[key] = value.toISOString();
      } else if (value && typeof value === 'object') {
        serialized[key] = defaultSerializer(value);
      } else {
        serialized[key] = value;
      }
    }
    return serialized;
  }

  return obj;
};

// Default deserializer for objects with Date properties
const defaultDeserializer = (obj: unknown): unknown => {
  if (!obj || typeof obj !== 'object') return obj;

  if (Array.isArray(obj)) {
    return obj.map(defaultDeserializer);
  }

  if (isRecord(obj)) {
    const deserialized: Record<string, unknown> = {};

    for (const [key, value] of Object.entries(obj)) {
      if (typeof value === 'string' && isISODateString(value)) {
        // Try to parse as Date if it looks like an ISO string
        const date = new Date(value);
        deserialized[key] = Number.isNaN(date.getTime()) ? value : date;
      } else if (value && typeof value === 'object') {
        deserialized[key] = defaultDeserializer(value);
      } else {
        deserialized[key] = value;
      }
    }

    return deserialized;
  }

  return obj;
};

/** Stored data exists but cannot be read. It is left as it is and never overwritten. */
export class StorageReadError extends Error {
  override name = 'StorageReadError';

  constructor(
    readonly storageKey: string,
    options?: ErrorOptions
  ) {
    super(
      `Saved data in this browser ("${storageKey}") is damaged and could not be read. ` +
        'It was left unchanged. Back up or remove that entry in your browser storage, then reload.',
      options
    );
  }
}

/** New data could not be stored. The previously stored data is still in place. */
export class StorageWriteError extends Error {
  override name = 'StorageWriteError';

  constructor(
    readonly storageKey: string,
    options?: ErrorOptions
  ) {
    super(
      isQuotaExceeded(options?.cause)
        ? 'Browser storage is full. Delete old chats to free up space.'
        : `Could not save to browser storage ("${storageKey}").`,
      options
    );
  }
}

function isQuotaExceeded(error: unknown): boolean {
  const name = (error as { name?: unknown } | null | undefined)?.name;
  return name === 'QuotaExceededError' || name === 'NS_ERROR_DOM_QUOTA_REACHED';
}

// Null when there is no storage at all: on the server, or where the browser blocks access to it.
function getStorage(): Storage | null {
  if (typeof window === 'undefined') return null;
  try {
    return localStorage ?? null;
  } catch {
    return null;
  }
}

// Returns undefined only if nothing is stored. Throws StorageReadError if something is stored that
// cannot be read, so callers never mistake damaged data for no data.
function readStoredValue(storage: Storage, storageKey: string): unknown {
  try {
    const stored = storage.getItem(storageKey);
    return stored ? JSON.parse(stored) : undefined;
  } catch (error) {
    throw new StorageReadError(storageKey, { cause: error });
  }
}

function readStoredArray(storage: Storage, storageKey: string): unknown[] {
  const value = readStoredValue(storage, storageKey);
  if (value === undefined) return [];
  if (!Array.isArray(value)) {
    throw new StorageReadError(storageKey, {
      cause: new TypeError(`Expected an array but got ${typeof value}`),
    });
  }
  return value;
}

function writeStoredValue(storage: Storage, storageKey: string, value: unknown): void {
  try {
    // A failed setItem leaves the old value in place
    storage.setItem(storageKey, JSON.stringify(value));
  } catch (error) {
    throw new StorageWriteError(storageKey, { cause: error });
  }
}

/**
 * Save an array of items to localStorage.
 * @throws StorageReadError if the key holds unreadable data, which is not overwritten
 * @throws StorageWriteError if the browser refuses the write, for example because storage is full
 */
export const saveItemsToLocalStorage = <T>(items: T[], config: StorageConfig<T>): void => {
  const storage = getStorage();
  if (!storage) return;
  readStoredArray(storage, config.storageKey);
  const serializer = config.serialize || defaultSerializer;
  writeStoredValue(
    storage,
    config.storageKey,
    items.map((item) => serializer(item))
  );
};

/**
 * Load an array of items from localStorage. Returns an empty array only if nothing is stored.
 * @throws StorageReadError if the stored data is unreadable
 */
export const loadItemsFromLocalStorage = <T>(config: StorageConfig<T>): T[] => {
  const storage = getStorage();
  if (!storage) return [];
  const deserializer = config.deserialize || defaultDeserializer;
  return readStoredArray(storage, config.storageKey).map((item) => deserializer(item) as T);
};

/**
 * Save a single item to localStorage.
 * @throws StorageReadError if the key holds unreadable data, which is not overwritten
 * @throws StorageWriteError if the browser refuses the write, for example because storage is full
 */
export const saveItemToLocalStorage = <T>(item: T, config: StorageConfig<T>): void => {
  const storage = getStorage();
  if (!storage) return;
  readStoredValue(storage, config.storageKey);
  const serializer = config.serialize || defaultSerializer;
  writeStoredValue(storage, config.storageKey, serializer(item));
};

/**
 * Load a single item from localStorage. Returns null if nothing is stored.
 * @throws StorageReadError if the stored data is unreadable
 */
export const loadItemFromLocalStorage = <T>(config: StorageConfig<T>): T | null => {
  const storage = getStorage();
  if (!storage) return null;
  const value = readStoredValue(storage, config.storageKey);
  if (value === undefined) return null;
  const deserializer = config.deserialize || defaultDeserializer;
  return deserializer(value) as T;
};

// Clear items from localStorage
export const clearItemsFromLocalStorage = (storageKeys: string[]): void => {
  try {
    if (typeof window === 'undefined') return;
    storageKeys.forEach((key) => {
      localStorage.removeItem(key);
    });
  } catch (error) {
    console.error('Failed to clear items from localStorage:', error);
  }
};

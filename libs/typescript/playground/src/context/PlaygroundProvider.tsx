// Provider for playground state management
// Adapted from cloud/src/website/app/providers/PlaygroundProvider.tsx

import {
  useCallback,
  useReducer,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react';
import { AgentRuns } from './agentRuns';
import {
  PlaygroundContext,
  type PlaygroundState,
  type PlaygroundAction,
} from './PlaygroundContext';
import type { PlaygroundAdapters } from '../adapters/types';
import type { Chat } from '../types';

// =============================================================================
// Initial State
// =============================================================================

const initialState: PlaygroundState = {
  chats: [],
  activeChatId: null,
  computers: [],
  currentComputerId: null,
  availableModels: [],
  selectedModel: null,
  isLoading: true,
  error: null,
  persistenceError: null,
  generatingChatIds: new Set(),
  requestStartTimes: new Map(),
  lastRequestDurations: new Map(),
  initialized: false,
  showSettings: false,
  isSidebarCollapsed: false,
};

// =============================================================================
// Reducer
// =============================================================================

function playgroundReducer(state: PlaygroundState, action: PlaygroundAction): PlaygroundState {
  switch (action.type) {
    case 'SET_CHATS':
      return { ...state, chats: action.payload };

    case 'MERGE_CHATS': {
      const current = new Map(state.chats.map((chat) => [chat.id, chat]));
      const merged = action.payload.map((listed) => {
        const known = current.get(listed.id);
        if (!known) return listed;
        current.delete(listed.id);
        return known.messages?.length ? known : { ...known, messages: listed.messages };
      });
      return { ...state, chats: [...merged, ...current.values()] };
    }

    case 'ADD_CHAT': {
      // A list that arrived while the chat was being saved can already contain it
      const added = action.payload;
      const known = state.chats.find((chat) => chat.id === added.id);
      if (!known) return { ...state, chats: [...state.chats, added] };
      if (known.messages?.length) return state;
      return { ...state, chats: state.chats.map((chat) => (chat === known ? added : chat)) };
    }

    case 'UPDATE_CHAT': {
      const updatedChats = state.chats.map((chat) =>
        chat.id === action.payload.id ? { ...chat, ...action.payload.updates } : chat
      );
      return { ...state, chats: updatedChats };
    }

    case 'DELETE_CHAT': {
      const filteredChats = state.chats.filter((c) => c.id !== action.payload);
      const newActiveChatId =
        state.activeChatId === action.payload
          ? filteredChats.length > 0
            ? [...filteredChats].sort((a, b) => b.updated.getTime() - a.updated.getTime())[0].id
            : null
          : state.activeChatId;
      return {
        ...state,
        chats: filteredChats,
        activeChatId: newActiveChatId,
      };
    }

    case 'SET_ACTIVE_CHAT_ID':
      return { ...state, activeChatId: action.payload };

    case 'SET_CHAT_MESSAGES': {
      const updatedChats = state.chats.map((chat) =>
        chat.id === action.payload.id ? { ...chat, messages: action.payload.messages } : chat
      );
      return { ...state, chats: updatedChats };
    }

    case 'LOAD_CHAT_MESSAGES': {
      const { id, replaces, messages } = action.payload;
      const updatedChats = state.chats.map((chat) =>
        chat.id === id && (chat.messages === replaces || !chat.messages?.length)
          ? { ...chat, messages }
          : chat
      );
      return { ...state, chats: updatedChats };
    }

    case 'SET_COMPUTERS':
      return { ...state, computers: action.payload };

    case 'SET_CURRENT_COMPUTER':
      return { ...state, currentComputerId: action.payload };

    case 'SET_MODELS':
      return { ...state, availableModels: action.payload };

    case 'SET_SELECTED_MODEL':
      return { ...state, selectedModel: action.payload };

    case 'SET_LOADING':
      return { ...state, isLoading: action.payload };

    case 'SET_ERROR':
      return { ...state, error: action.payload };

    case 'SET_PERSISTENCE_ERROR':
      // Reported after every save, so skip the re-render when nothing changed
      return state.persistenceError === action.payload
        ? state
        : { ...state, persistenceError: action.payload };

    case 'SET_CHAT_GENERATING': {
      const newGeneratingChatIds = new Set(state.generatingChatIds);
      const newRequestStartTimes = new Map(state.requestStartTimes);
      const newLastRequestDurations = new Map(state.lastRequestDurations);

      if (action.payload.generating) {
        newGeneratingChatIds.add(action.payload.chatId);
        newRequestStartTimes.set(action.payload.chatId, Date.now());
      } else {
        newGeneratingChatIds.delete(action.payload.chatId);
        const startTime = newRequestStartTimes.get(action.payload.chatId);
        if (startTime) {
          const durationSeconds = (Date.now() - startTime) / 1000;
          newLastRequestDurations.set(action.payload.chatId, durationSeconds);
        }
        newRequestStartTimes.delete(action.payload.chatId);
      }

      return {
        ...state,
        generatingChatIds: newGeneratingChatIds,
        requestStartTimes: newRequestStartTimes,
        lastRequestDurations: newLastRequestDurations,
      };
    }

    case 'RESET_REQUEST_START_TIME': {
      const newRequestStartTimes = new Map(state.requestStartTimes);
      newRequestStartTimes.set(action.payload.chatId, Date.now());
      return {
        ...state,
        requestStartTimes: newRequestStartTimes,
      };
    }

    case 'SET_INITIALIZED':
      return { ...state, initialized: action.payload };

    case 'SET_SHOW_SETTINGS':
      return { ...state, showSettings: action.payload };

    case 'TOGGLE_SIDEBAR':
      return { ...state, isSidebarCollapsed: !state.isSidebarCollapsed };

    default:
      return state;
  }
}

// =============================================================================
// Provider Props
// =============================================================================

interface PlaygroundProviderProps {
  /**
   * Where chats, computers and credentials come from. Keep the same object between renders:
   * a different one can belong to another user, so it stops all agents and starts over.
   */
  adapters: PlaygroundAdapters;
  children: ReactNode;
  /** Optional initial chats (for SSR or pre-loading) */
  initialChats?: Chat[];
  /** Most agent steps one message or retry may run (a positive integer, default 100) */
  maxAgentSteps?: number;
}

// =============================================================================
// Provider Component
// =============================================================================

const adapterKeys = new WeakMap<PlaygroundAdapters, number>();
let nextAdapterKey = 0;

function adapterKey(adapters: PlaygroundAdapters): number {
  let key = adapterKeys.get(adapters);
  if (key === undefined) {
    key = nextAdapterKey++;
    adapterKeys.set(adapters, key);
  }
  return key;
}

/** The key gives other adapters their own state, so nothing of the previous user carries over. */
export function PlaygroundProvider(props: PlaygroundProviderProps) {
  return <AdaptersPlaygroundProvider key={adapterKey(props.adapters)} {...props} />;
}

function AdaptersPlaygroundProvider({
  adapters,
  children,
  initialChats,
  maxAgentSteps,
}: PlaygroundProviderProps) {
  const [state, dispatchAction] = useReducer(playgroundReducer, {
    ...initialState,
    chats: initialChats || [],
  });

  const [agentRuns] = useState(() => new AgentRuns());

  const [deletedChatIds] = useState(() => new Set<string>());
  const listsChatsWithoutMessages = !!adapters.persistence.loadChat;

  const dispatch = useCallback(
    (action: PlaygroundAction) => {
      switch (action.type) {
        case 'SET_CHATS':
        case 'MERGE_CHATS': {
          // A list requested before a chat was deleted can still contain it
          const chats =
            action.type === 'MERGE_CHATS'
              ? action.payload.filter((chat) => !deletedChatIds.has(chat.id))
              : action.payload;
          if (listsChatsWithoutMessages) {
            for (const chat of chats) {
              if (!chat.messages?.length) agentRuns.unloadedChats.add(chat.id);
            }
          }
          dispatchAction({ ...action, payload: chats });
          return;
        }
        case 'DELETE_CHAT':
          // A deleted chat has no Stop button, so its agent must not keep using the computer
          agentRuns.abort(action.payload, 'manual');
          agentRuns.unloadedChats.delete(action.payload);
          deletedChatIds.add(action.payload);
          break;
        case 'ADD_CHAT':
        case 'SET_CHAT_MESSAGES':
        case 'LOAD_CHAT_MESSAGES':
          agentRuns.unloadedChats.delete(action.payload.id);
          break;
      }
      dispatchAction(action);
    },
    [agentRuns, deletedChatIds, listsChatsWithoutMessages]
  );

  // The same goes for every run once the playground is closed
  useEffect(() => () => agentRuns.abortAll(), [agentRuns]);

  // Hosts often pass a new array on every render, which must not start the playground over
  const initialChatsRef = useRef(initialChats);
  useEffect(() => {
    if (initialChatsRef.current === initialChats) return;
    initialChatsRef.current = initialChats;
    if (initialChats) dispatch({ type: 'MERGE_CHATS', payload: initialChats });
  }, [initialChats, dispatch]);

  // Initialize from adapters
  useEffect(() => {
    let cancelled = false;

    async function initialize() {
      try {
        const [chats, computers, models] = await Promise.all([
          initialChatsRef.current ?? adapters.persistence.loadChats(),
          adapters.computer.listComputers(),
          adapters.inference.getAvailableModels(),
        ]);
        if (cancelled) return;

        // Keep the chats that arrived from elsewhere while this was loading
        dispatch({ type: 'MERGE_CHATS', payload: initialChatsRef.current ?? chats });
        dispatch({ type: 'SET_COMPUTERS', payload: computers });
        dispatch({ type: 'SET_MODELS', payload: models });

        // Set defaults - prefer first running computer, then fall back to first available
        if (computers.length > 0) {
          const runningComputer = computers.find((c) => c.status === 'running');
          const defaultComputer = runningComputer ?? computers[0];
          dispatch({ type: 'SET_CURRENT_COMPUTER', payload: defaultComputer.id });
        }
        if (models.length > 0 && models[0].models.length > 0) {
          dispatch({ type: 'SET_SELECTED_MODEL', payload: models[0].models[0].id });
        }

        dispatch({ type: 'SET_LOADING', payload: false });
        dispatch({ type: 'SET_INITIALIZED', payload: true });
      } catch (error) {
        if (cancelled) return;
        dispatch({
          type: 'SET_ERROR',
          payload: error instanceof Error ? error.message : 'Failed to initialize',
        });
        dispatch({ type: 'SET_LOADING', payload: false });
      }
    }

    initialize();
    return () => {
      cancelled = true;
    };
  }, [adapters, dispatch]);

  // Sync currentComputerId when active chat changes
  // This ensures the VNC iframe shows the correct VM for each chat
  useEffect(() => {
    if (state.activeChatId && state.initialized) {
      const activeChat = state.chats.find((chat) => chat.id === state.activeChatId);

      // If the active chat has an associated computer that differs from the current one, sync it
      if (activeChat?.computer?.id && activeChat.computer.id !== state.currentComputerId) {
        dispatch({
          type: 'SET_CURRENT_COMPUTER',
          payload: activeChat.computer.id,
        });
      }
    }
  }, [state.activeChatId, state.chats, state.currentComputerId, state.initialized, dispatch]);

  // Memoize context value to prevent unnecessary re-renders
  const contextValue = useMemo(
    () => ({
      adapters,
      state,
      dispatch,
      agentRuns,
      maxAgentSteps,
    }),
    [adapters, state, dispatch, agentRuns, maxAgentSteps]
  );

  return <PlaygroundContext.Provider value={contextValue}>{children}</PlaygroundContext.Provider>;
}

// Per-chat context provider
// Adapted from cloud/src/website/app/contexts/ChatContext.tsx

import { useReducer, useEffect, useRef, useCallback, type ReactNode } from 'react';
import {
  ChatStateContext,
  ChatDispatchContext,
  type ChatState,
  type ChatAction,
} from './PlaygroundContext';
import { useLoadChatMessages } from '../hooks/useLoadChatMessages';
import { usePlayground } from '../hooks/usePlayground';
import { getErrorMessage } from '../utils/errors';
import { processMessagesForRendering } from '../utils/messageProcessing';
import type { Chat } from '../types';

// =============================================================================
// Create Initial State
// =============================================================================

function createInitialState(chat: Chat): ChatState {
  return {
    id: chat.id,
    name: chat.name,
    messages: chat.messages || [],
    model: chat.model,
    computer: chat.computer,
    currentInput: '',
    waitingForResponse: false,
    chatError: null,
    processedMessages: processMessagesForRendering(chat.messages || []),
    retryState: null,
  };
}

// =============================================================================
// Reducer
// =============================================================================

function chatReducer(state: ChatState, action: ChatAction): ChatState {
  switch (action.type) {
    case 'SET_INPUT':
      return { ...state, currentInput: action.payload };

    case 'SET_MODEL':
      return { ...state, model: action.payload };

    case 'SET_COMPUTER':
      return { ...state, computer: action.payload };

    case 'ADD_MESSAGE': {
      const newMessages = [...state.messages, action.payload];
      return {
        ...state,
        messages: newMessages,
        processedMessages: processMessagesForRendering(newMessages),
      };
    }

    case 'SET_MESSAGES': {
      return {
        ...state,
        messages: action.payload,
        processedMessages: processMessagesForRendering(action.payload),
      };
    }

    case 'APPEND_MESSAGES': {
      const newMessages = [...state.messages, ...action.payload];
      return {
        ...state,
        messages: newMessages,
        processedMessages: processMessagesForRendering(newMessages),
      };
    }

    case 'SET_WAITING':
      return { ...state, waitingForResponse: action.payload };

    case 'SET_ERROR':
      return { ...state, chatError: action.payload };

    case 'SET_RETRY_STATE':
      return { ...state, retryState: action.payload };

    case 'UPDATE_NAME':
      return { ...state, name: action.payload };

    case 'CLEAR_INPUT':
      return { ...state, currentInput: '' };

    case 'RESET_CHAT':
      return createInitialState(action.payload);

    default:
      return state;
  }
}

// =============================================================================
// Provider Props
// =============================================================================

interface ChatProviderProps {
  chat: Chat;
  children: ReactNode;
  isGenerating?: boolean;
}

// =============================================================================
// Provider Component
// =============================================================================

export function ChatProvider({ chat, children, isGenerating = false }: ChatProviderProps) {
  const [state, dispatch] = useReducer(chatReducer, chat, (c) => ({
    ...createInitialState(c),
    waitingForResponse: isGenerating,
  }));

  const {
    adapters,
    state: playgroundState,
    dispatch: playgroundDispatch,
    agentRuns,
  } = usePlayground();

  // Persist chat metadata to storage
  const persistChat = useCallback(
    async (chatToSave: Chat) => {
      try {
        await agentRuns.enqueueSave(chatToSave.id, () => adapters.persistence.saveChat(chatToSave));
        playgroundDispatch({ type: 'SET_PERSISTENCE_ERROR', payload: null });
      } catch (error) {
        console.error('Failed to persist chat metadata:', error);
        playgroundDispatch({ type: 'SET_PERSISTENCE_ERROR', payload: getErrorMessage(error) });
      }
    },
    [adapters.persistence, agentRuns, playgroundDispatch]
  );

  // Reset state when chat changes (different chat selected)
  useEffect(() => {
    if (chat.id !== state.id) {
      dispatch({ type: 'RESET_CHAT', payload: chat });
    }
  }, [chat.id, state.id, chat]);

  // Load the saved messages of a chat that was listed without them, however it came to be opened
  const currentChatIdRef = useRef(state.id);
  currentChatIdRef.current = state.id;
  const { load: loadMessages } = useLoadChatMessages(
    useCallback((message: string, chatId: string) => {
      if (currentChatIdRef.current !== chatId) return;
      dispatch({ type: 'SET_ERROR', payload: { message, timestamp: new Date() } });
    }, [])
  );
  useEffect(() => {
    if (agentRuns.isUnloaded(chat)) void loadMessages(chat);
  }, [chat, agentRuns, loadMessages]);

  // Sync model and computer from chat prop when they become available
  useEffect(() => {
    if (chat.model && !state.model) {
      dispatch({ type: 'SET_MODEL', payload: chat.model });
    }
  }, [chat.model, state.model]);

  useEffect(() => {
    if (chat.computer && !state.computer) {
      dispatch({ type: 'SET_COMPUTER', payload: chat.computer });
    }
  }, [chat.computer, state.computer]);

  // If chat doesn't have a computer, sync from the currently selected computer in playground state
  useEffect(() => {
    if (!state.computer && playgroundState.currentComputerId) {
      const computerInfo = playgroundState.computers.find(
        (c) => c.id === playgroundState.currentComputerId
      );
      if (computerInfo) {
        const computer: Chat['computer'] = {
          id: computerInfo.id,
          name: computerInfo.name,
          url: computerInfo.agentUrl,
        };
        dispatch({ type: 'SET_COMPUTER', payload: computer });
      }
    }
  }, [state.computer, playgroundState.currentComputerId, playgroundState.computers]);

  // Sync messages from global state when they change
  useEffect(() => {
    if (chat.id === state.id && chat.messages && chat.messages.length > state.messages.length) {
      dispatch({ type: 'SET_MESSAGES', payload: chat.messages });
    }
  }, [chat.id, chat.messages, state.id, state.messages.length]);

  // What the global store has for this chat, to sync only what the user changed since
  const syncedRef = useRef({
    id: state.id,
    name: state.name,
    model: state.model,
    computer: state.computer,
  });
  const unsavedRef = useRef(false);

  // Sync chat metadata back to global store and persist when values actually change
  useEffect(() => {
    // Another chat was opened, and the state is about to be reset to it
    if (chat.id !== state.id) return;
    if (syncedRef.current.id !== chat.id) {
      syncedRef.current = {
        id: chat.id,
        name: chat.name,
        model: chat.model,
        computer: chat.computer,
      };
      unsavedRef.current = false;
    }

    const { name, model, computer } = state;
    const synced = syncedRef.current;
    if (synced.model !== model || synced.computer !== computer || synced.name !== name) {
      syncedRef.current = { id: state.id, name, model, computer };
      unsavedRef.current = true;

      // Update global store
      playgroundDispatch({
        type: 'UPDATE_CHAT',
        payload: { id: state.id, updates: { name, model, computer, updated: new Date() } },
      });
    }
    if (!unsavedRef.current) return;

    // The draft on the start page is not in the store, and is saved with its first message.
    // A chat whose messages are still loading is saved once they are here: see `isUnloaded`.
    const globalChat = playgroundState.chats.find((c) => c.id === state.id);
    if (!globalChat || agentRuns.isUnloaded(globalChat)) return;
    unsavedRef.current = false;
    persistChat({ ...globalChat, name, model, computer, updated: new Date() });
  }, [chat, state, agentRuns, playgroundDispatch, playgroundState.chats, persistChat]);

  return (
    <ChatStateContext.Provider value={state}>
      <ChatDispatchContext.Provider value={dispatch}>{children}</ChatDispatchContext.Provider>
    </ChatStateContext.Provider>
  );
}

import { useCallback, useState } from 'react';
import type { Chat } from '../types';
import { getErrorMessage } from '../utils/errors';
import { usePlayground } from './usePlayground';

/**
 * Loads a chat's saved messages with adapters that list chats without them.
 *
 * `load` resolves to true once the messages are in memory. Until then nothing can be sent in a chat
 * that looks empty, because saving the new message would replace the history that has not arrived.
 */
export function useLoadChatMessages(onError?: (message: string, chatId: string) => void) {
  const { adapters, dispatch, agentRuns } = usePlayground();
  const [loadingChatId, setLoadingChatId] = useState<string | null>(null);

  const load = useCallback(
    async (chat: Chat): Promise<boolean> => {
      const { persistence } = adapters;
      // A chat that has had a run can be newer in memory than in storage: a save can be slow or fail
      if (!persistence.loadChat || agentRuns.hasRun(chat.id)) return false;

      if (!chat.messages?.length) agentRuns.unloadedChats.add(chat.id);
      setLoadingChatId(chat.id);

      const loadFromStorage = async () => {
        const fullChat = await persistence.loadChat?.(chat.id);
        if (fullChat) {
          dispatch({
            type: 'LOAD_CHAT_MESSAGES',
            payload: { id: chat.id, replaces: chat.messages, messages: fullChat.messages || [] },
          });
        }
        agentRuns.unloadedChats.delete(chat.id);
        return !!fullChat;
      };
      let loading = agentRuns.loads.get(chat.id);
      if (!loading) {
        loading = loadFromStorage().finally(() => agentRuns.loads.delete(chat.id));
        agentRuns.loads.set(chat.id, loading);
      }
      try {
        return await loading;
      } catch (error) {
        console.error('Failed to load chat messages:', error);
        onError?.(`Failed to load chat: ${getErrorMessage(error)}`, chat.id);
        return false;
      } finally {
        // Another chat may have started loading since
        setLoadingChatId((current) => (current === chat.id ? null : current));
      }
    },
    [adapters, agentRuns, dispatch, onError]
  );

  return { loadingChatId, load };
}

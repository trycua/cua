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
export function useLoadChatMessages(onError?: (message: string) => void) {
  const { adapters, dispatch, agentRuns } = usePlayground();
  const [loadingChatId, setLoadingChatId] = useState<string | null>(null);

  const load = useCallback(
    async (chat: Chat): Promise<boolean> => {
      // A chat with a run in progress is newer in memory than in storage
      if (!adapters.persistence.loadChat || agentRuns.get(chat.id)) return false;

      if (!chat.messages?.length) agentRuns.unloadedChats.add(chat.id);
      setLoadingChatId(chat.id);
      try {
        const fullChat = await adapters.persistence.loadChat(chat.id);
        if (fullChat) {
          dispatch({
            type: 'LOAD_CHAT_MESSAGES',
            payload: { id: chat.id, replaces: chat.messages, messages: fullChat.messages || [] },
          });
        }
        agentRuns.unloadedChats.delete(chat.id);
        return !!fullChat;
      } catch (error) {
        console.error('Failed to load chat messages:', error);
        onError?.(`Failed to load chat: ${getErrorMessage(error)}`);
        return false;
      } finally {
        // Another chat may have started loading since
        setLoadingChatId((current) => (current === chat.id ? null : current));
      }
    },
    [adapters.persistence, agentRuns, dispatch, onError]
  );

  return { loadingChatId, load };
}

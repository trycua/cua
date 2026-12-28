// Hook for making agent requests
// Adapted from cloud/src/website/app/hooks/playground/useAgentRequest.ts

import { useRef, useCallback } from 'react';
import { usePlayground, useChat, useChatDispatch } from './usePlayground';
import { classifyTrajectoryError, usePlaygroundTelemetry } from '../telemetry';
import type { ComputerInfo } from '../adapters/types';
import type { AgentMessage, ChatAction, Computer, Model, UserMessage } from '../types';
import { getComputerId, getComputerName, isVM } from '../types';
import {
  AgentRequestRejectedError,
  createAgentResponse,
  type AgentResponse,
} from '../utils/agentClient';
import { requireSecureAgentUrl } from '../utils/endpointUrl';
import { getErrorMessage } from '../utils/errors';

type Messages = (UserMessage | AgentMessage)[];

/**
 * One run of the agent loop. The chat, model and computer are fixed when it starts, so switching
 * chats or computers while it runs cannot redirect it or change which credentials it uses.
 */
interface AgentRun {
  id: number;
  chatId: string;
  model: Model;
  /** Looked up in the current computer list before every step. */
  computer: Computer;
  maxSteps: number;
  abortController: AbortController;
  startTime: number;
  iterationCount: number;
  stopReason: 'manual' | 'timeout' | null;
}

/** A step that was sent but whose outcome never came back. */
interface UnresolvedStep {
  idempotencyKey: string;
  messages: Messages;
  modelId: string;
  computerId: string;
}

const OUTCOME_UNKNOWN_NOTE =
  'The agent may already have carried out this step. Check the screen before you try again.';

function matchesComputerId(info: ComputerInfo, id: string): boolean {
  if (info.id === id) return true;
  const vmId = 'vmId' in info ? (info as { vmId?: string | number }).vmId : undefined;
  return vmId !== undefined && vmId !== null && vmId.toString() === id;
}

/**
 * The listed record a chat's requests use for both their destination and their credentials, or
 * undefined if the computer is no longer listed.
 * Matches via getComputerId (vmId for cloud VMs, matching useSelectedComputer) first, falling back
 * to computer.id for non-custom records keyed by database id.
 * The URL saved in the chat is never used: the user may have removed that computer since.
 * TODO(cua-sdk): drive the sandbox through @trycua/cua.
 */
function findChatComputer(computer: Computer, computers: ComputerInfo[]): ComputerInfo | undefined {
  const computerId = getComputerId(computer);
  return (
    (computerId ? computers.find((c) => matchesComputerId(c, computerId)) : undefined) ??
    (computerId !== computer.id && computer.id
      ? computers.find((c) => !c.isCustom && c.id === computer.id)
      : undefined)
  );
}

/** Most agent steps one message or retry may run, unless `maxAgentSteps` says otherwise. */
export const DEFAULT_MAX_AGENT_STEPS = 100;

// Anything but a positive integer (0, NaN, Infinity) would switch the limit off or block every run
function resolveMaxSteps(maxSteps: number | undefined): number {
  return maxSteps !== undefined && Number.isSafeInteger(maxSteps) && maxSteps > 0
    ? maxSteps
    : DEFAULT_MAX_AGENT_STEPS;
}

/**
 * Hook for making agent requests.
 * Handles the agent loop, abort handling, and retry logic.
 *
 * @returns Object with sendMessage, stopResponse, and retry handlers
 */
export function useAgentRequest() {
  const { adapters, state, dispatch: playgroundDispatch, maxAgentSteps } = usePlayground();
  const chatState = useChat();
  const chatDispatch = useChatDispatch();
  const {
    trackMessageSent,
    trackTrajectoryCompleted,
    trackTrajectoryFailed,
    trackTrajectoryStopped,
  } = usePlaygroundTelemetry();

  // Active runs and unresolved steps by chat id: a ChatProvider can be reused for another chat
  // while an earlier chat's run is still going.
  const runsRef = useRef(new Map<string, AgentRun>());
  const latestRunIdRef = useRef(new Map<string, number>());
  const nextRunIdRef = useRef(0);
  const unresolvedStepsRef = useRef(new Map<string, UnresolvedStep>());

  // Keep a ref to the latest chat state to avoid stale closure issues
  // Update synchronously during render (not in useEffect) to ensure it's always current
  const chatStateRef = useRef(chatState);
  chatStateRef.current = chatState;

  // Update the local chat state, unless it now belongs to a different chat
  const dispatchToChat = useCallback(
    (chatId: string, action: ChatAction) => {
      if (chatStateRef.current.id === chatId) {
        chatDispatch(action);
      }
    },
    [chatDispatch]
  );

  // Helper to set generating state globally
  const setGlobalGenerating = useCallback(
    (chatId: string, generating: boolean) => {
      playgroundDispatch({
        type: 'SET_CHAT_GENERATING',
        payload: { chatId, generating },
      });
    },
    [playgroundDispatch]
  );

  // Helper to update messages in BOTH local and global state
  const setMessages = useCallback(
    (chatId: string, messages: Messages) => {
      dispatchToChat(chatId, { type: 'SET_MESSAGES', payload: messages as AgentMessage[] });
      playgroundDispatch({
        type: 'SET_CHAT_MESSAGES',
        payload: { id: chatId, messages: messages as AgentMessage[] },
      });
    },
    [dispatchToChat, playgroundDispatch]
  );

  // Report whether the latest save worked, so the user knows when a chat would not survive a reload
  const reportSave = useCallback(
    (error?: unknown) => {
      playgroundDispatch({
        type: 'SET_PERSISTENCE_ERROR',
        payload: error === undefined ? null : getErrorMessage(error),
      });
    },
    [playgroundDispatch]
  );

  // Persist messages via adapter
  const persistMessages = useCallback(
    async (chatId: string, messages: Messages) => {
      try {
        await adapters.persistence.saveMessages(chatId, messages as AgentMessage[]);
        reportSave();
      } catch (error) {
        console.error('Failed to persist messages:', error);
        reportSave(error);
      }
    },
    [adapters.persistence, reportSave]
  );

  // Persist title via adapter
  const persistTitle = useCallback(
    async (chatId: string, title: string) => {
      try {
        const chat = state.chats.find((c) => c.id === chatId);
        if (chat) {
          await adapters.persistence.saveChat({ ...chat, name: title });
          reportSave();
        }
      } catch (error) {
        console.error('Failed to persist title:', error);
        reportSave(error);
      }
    },
    [adapters.persistence, state.chats, reportSave]
  );

  const showError = useCallback(
    (chatId: string, message: string) => {
      dispatchToChat(chatId, { type: 'SET_ERROR', payload: { message, timestamp: new Date() } });
    },
    [dispatchToChat]
  );

  // Clear a run's progress state. Does nothing if the run has already ended.
  const endRun = useCallback(
    (run: AgentRun) => {
      if (runsRef.current.get(run.chatId) !== run) return;
      runsRef.current.delete(run.chatId);
      setGlobalGenerating(run.chatId, false);
      dispatchToChat(run.chatId, { type: 'SET_WAITING', payload: false });
      dispatchToChat(run.chatId, { type: 'SET_RETRY_STATE', payload: null });
    },
    [dispatchToChat, setGlobalGenerating]
  );

  // Send one agent step and return its reply
  const sendStep = useCallback(
    async (run: AgentRun, messages: Messages): Promise<AgentResponse> => {
      const { chatId, model } = run;
      const { signal } = run.abortController;

      // Ask the adapter each time: the computer may have been removed since the chat was saved, in
      // another tab, or while this run was going.
      const computer = findChatComputer(run.computer, await adapters.computer.listComputers());
      signal.throwIfAborted();
      if (!computer) {
        throw new Error(
          `The sandbox "${getComputerName(run.computer)}" has been removed, so the request was not sent. Select another sandbox to continue.`
        );
      }
      if (!computer.agentUrl) {
        throw new Error(
          'This computer has no agent endpoint. Configure an agent URL (a server exposing POST /responses).'
        );
      }
      const agentUrl = requireSecureAgentUrl(computer.agentUrl);

      const inferenceConfig = await adapters.inference.getConfig(computer, model);
      signal.throwIfAborted();

      // The inference API URL goes in env, not as the agent server URL
      const env: Record<string, string> = { ...inferenceConfig.env };
      if (inferenceConfig.baseUrl) {
        env.CUA_BASE_URL = inferenceConfig.baseUrl;
      }
      if (inferenceConfig.apiKey) {
        env.CUA_API_KEY = inferenceConfig.apiKey;
      }

      // Repeating an unresolved step keeps its key, so a server that supports idempotency keys can
      // recognize it. Any other step gets a new one.
      const unresolved = unresolvedStepsRef.current.get(chatId);
      const step: UnresolvedStep =
        unresolved?.messages === messages &&
        unresolved.modelId === model.id &&
        unresolved.computerId === computer.id
          ? unresolved
          : {
              idempotencyKey: crypto.randomUUID(),
              messages,
              modelId: model.id,
              computerId: computer.id,
            };
      unresolvedStepsRef.current.set(chatId, step);

      try {
        const response = await createAgentResponse(
          agentUrl,
          {
            // Handle backward compatibility: add "cua/" prefix if not already present
            model: model.id.startsWith('cua/') ? model.id : `cua/${model.id}`,
            input: messages,
            agent_kwargs: {
              use_prompt_caching: false,
              only_n_most_recent_images: 3,
            },
            env,
          },
          {
            idempotencyKey: step.idempotencyKey,
            apiKey: inferenceConfig.apiKey,
            signal,
            onRetry: (attempt, maxRetries) => {
              if (runsRef.current.get(chatId) !== run) return;
              dispatchToChat(chatId, {
                type: 'SET_RETRY_STATE',
                payload: { attempt, maxRetries },
              });
            },
          }
        );
        signal.throwIfAborted();
        if (
          runsRef.current.get(chatId) === run &&
          unresolvedStepsRef.current.get(chatId) === step
        ) {
          unresolvedStepsRef.current.delete(chatId);
        }
        return response;
      } catch (error) {
        if (
          error instanceof AgentRequestRejectedError &&
          runsRef.current.get(chatId) === run &&
          unresolvedStepsRef.current.get(chatId) === step
        ) {
          unresolvedStepsRef.current.delete(chatId);
        }
        throw error;
      }
    },
    [adapters.computer, adapters.inference, dispatchToChat]
  );

  // Run the agent loop until the agent replies with a message, fails, is stopped, or runs out of steps
  const runAgent = useCallback(
    async (run: AgentRun, initialMessages: Messages) => {
      const { chatId, model } = run;
      let messages = initialMessages;

      try {
        for (;;) {
          // Reset request start time for each iteration
          playgroundDispatch({ type: 'RESET_REQUEST_START_TIME', payload: { chatId } });
          dispatchToChat(chatId, { type: 'SET_RETRY_STATE', payload: null });

          const res = await sendStep(run, messages);
          run.iterationCount += 1;

          if (res?.status === 'failed' && res.error) {
            trackTrajectoryFailed({ model, errorType: 'agent_error' });
            endRun(run);
            if (!runsRef.current.has(chatId) && latestRunIdRef.current.get(chatId) === run.id) {
              showError(chatId, res.error);
            }
            return;
          }

          if (!res?.output) {
            endRun(run);
            return;
          }

          messages = [...messages, ...res.output];
          setMessages(chatId, messages);
          persistMessages(chatId, messages);

          if (res.output.at(-1)?.type === 'message') {
            trackTrajectoryCompleted({
              model,
              iterationCount: run.iterationCount,
              durationMs: Date.now() - run.startTime,
            });
            endRun(run);
            return;
          }

          if (run.iterationCount >= run.maxSteps) {
            trackTrajectoryFailed({ model, errorType: 'step_limit' });
            endRun(run);
            if (!runsRef.current.has(chatId) && latestRunIdRef.current.get(chatId) === run.id) {
              showError(
                chatId,
                `Stopped at the limit of ${run.maxSteps} steps before the agent finished. Try again to let it continue.`
              );
            }
            return;
          }
        }
      } catch (error) {
        endRun(run);
        const isSuperseded =
          runsRef.current.has(chatId) || latestRunIdRef.current.get(chatId) !== run.id;

        if (run.stopReason === 'manual') {
          if (!isSuperseded && unresolvedStepsRef.current.get(chatId)?.messages === messages) {
            unresolvedStepsRef.current.delete(chatId);
          }
          trackTrajectoryStopped({ model });
          return;
        }

        console.error('Agent request error:', error);
        const timedOut = run.stopReason === 'timeout';
        let message = getErrorMessage(error);
        if (timedOut) {
          message = 'Request timed out.';
        }
        if (unresolvedStepsRef.current.get(chatId)?.messages === messages) {
          message = `${message.replace(/\.$/, '')}. ${OUTCOME_UNKNOWN_NOTE}`;
        }

        // Telemetry gets a fixed classification only, never the message.
        trackTrajectoryFailed({ model, errorType: classifyTrajectoryError(error, timedOut) });
        if (!isSuperseded) {
          showError(chatId, message);
        }
      }
    },
    [
      playgroundDispatch,
      dispatchToChat,
      sendStep,
      endRun,
      showError,
      setMessages,
      persistMessages,
      trackTrajectoryCompleted,
      trackTrajectoryFailed,
      trackTrajectoryStopped,
    ]
  );

  // Start a run for the current chat. Returns null, with an error shown, if it is not ready.
  const startRun = useCallback((): AgentRun | null => {
    const { id: chatId, model, computer } = chatStateRef.current;

    if (!model || !computer) {
      const missing = model ? 'sandbox' : 'model';
      console.warn(`[useAgentRequest] No ${missing} selected. Chat state:`, {
        chatId,
        model,
        computer,
      });
      showError(chatId, `Please select a ${missing} before sending a message.`);
      return null;
    }

    const run: AgentRun = {
      id: ++nextRunIdRef.current,
      chatId,
      model,
      computer,
      maxSteps: resolveMaxSteps(maxAgentSteps),
      abortController: new AbortController(),
      startTime: Date.now(),
      iterationCount: 0,
      stopReason: null,
    };
    runsRef.current.set(chatId, run);
    latestRunIdRef.current.set(chatId, run.id);
    dispatchToChat(chatId, { type: 'SET_ERROR', payload: null });
    setGlobalGenerating(chatId, true);
    dispatchToChat(chatId, { type: 'SET_WAITING', payload: true });
    return run;
  }, [maxAgentSteps, dispatchToChat, setGlobalGenerating, showError]);

  const handleSendMessage = useCallback(async () => {
    const { currentInput, computer, messages, id: chatId } = chatStateRef.current;

    // One run per chat: a second one would act on the same screen at the same time
    if (!currentInput.trim() || runsRef.current.has(chatId)) return;

    const run = startRun();
    if (!run) return;

    const userMessage: UserMessage = {
      content: currentInput,
      role: 'user',
      type: 'message',
    };

    const updatedMessages = [...(messages || []), userMessage];
    const isFirstMessage = (messages?.length || 0) === 0;

    // Update chat name if first message
    if (isFirstMessage) {
      const base = currentInput.trim().replace(/\s+/g, ' ');
      const maxLen = 60;
      const newName = base.length > maxLen ? `${base.slice(0, maxLen)}…` : base || 'New Chat';
      chatDispatch({ type: 'UPDATE_NAME', payload: newName });
      persistTitle(chatId, newName);
    }

    // Add user message and clear input
    setMessages(chatId, updatedMessages);
    chatDispatch({ type: 'CLEAR_INPUT' });
    persistMessages(chatId, updatedMessages);

    // Track message sent for telemetry
    trackMessageSent({
      model: run.model,
      isFirstMessage,
      sandboxType: computer && isVM(computer) ? 'vm' : 'custom',
    });

    await runAgent(run, updatedMessages);
  }, [
    chatDispatch,
    setMessages,
    persistMessages,
    persistTitle,
    startRun,
    runAgent,
    trackMessageSent,
  ]);

  const stopRun = useCallback(
    (reason: 'manual' | 'timeout') => {
      const run = runsRef.current.get(chatStateRef.current.id);
      if (!run) return;
      run.stopReason = reason;
      if (reason === 'manual') {
        unresolvedStepsRef.current.delete(run.chatId);
      }
      run.abortController.abort();
      endRun(run);
    },
    [endRun]
  );

  const handleStopResponse = useCallback(() => stopRun('manual'), [stopRun]);
  const handleTimeout = useCallback(() => stopRun('timeout'), [stopRun]);

  const handleRetry = useCallback(async () => {
    const { messages, id: chatId } = chatStateRef.current;

    if (!messages || messages.length === 0 || runsRef.current.has(chatId)) return;

    const run = startRun();
    if (!run) return;
    await runAgent(run, messages);
  }, [startRun, runAgent]);

  return {
    handleSendMessage,
    handleStopResponse,
    handleTimeout,
    handleRetry,
  };
}

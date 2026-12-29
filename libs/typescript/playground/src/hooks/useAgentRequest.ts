// Hook for making agent requests
// Adapted from cloud/src/website/app/hooks/playground/useAgentRequest.ts

import { useRef, useCallback, useEffect } from 'react';
import { usePlayground, useChat, useChatDispatch } from './usePlayground';
import { classifyTrajectoryError, usePlaygroundTelemetry } from '../telemetry';
import type { ComputerInfo } from '../adapters/types';
import type { AgentRun, UnresolvedStep } from '../context/agentRuns';
import type { AgentMessage, ChatAction, Computer, UserMessage } from '../types';
import { getComputerId, getComputerName, isVM } from '../types';
import {
  AgentRequestRejectedError,
  createAgentResponse,
  type AgentResponse,
} from '../utils/agentClient';
import { requireSecureAgentUrl } from '../utils/endpointUrl';
import { getErrorMessage } from '../utils/errors';

type Messages = (UserMessage | AgentMessage)[];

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

/** Longest one agent step may take, including retries while the server is busy. */
export const REQUEST_TIMEOUT_SECONDS = 60;

// Anything but a positive integer (0, NaN, Infinity) would switch the limit off or block every run
function resolveMaxSteps(maxSteps: number | undefined): number {
  return maxSteps !== undefined && Number.isSafeInteger(maxSteps) && maxSteps > 0
    ? maxSteps
    : DEFAULT_MAX_AGENT_STEPS;
}

/** Wait for an adapter, which cannot be cancelled, but no longer than until the run is aborted. */
function untilAborted<T>(result: Promise<T>, signal: AbortSignal): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => reject(signal.reason);
    if (signal.aborted) onAbort();
    signal.addEventListener('abort', onAbort, { once: true });
    Promise.resolve(result)
      .then(resolve, reject)
      .finally(() => signal.removeEventListener('abort', onAbort));
  });
}

/**
 * Hook for making agent requests.
 * Handles the agent loop, abort handling, and retry logic.
 *
 * @returns Object with sendMessage, stopResponse, and retry handlers
 */
export function useAgentRequest() {
  const {
    adapters,
    state,
    dispatch: playgroundDispatch,
    agentRuns,
    maxAgentSteps,
  } = usePlayground();
  const chatState = useChat();
  const chatDispatch = useChatDispatch();
  const {
    trackMessageSent,
    trackTrajectoryCompleted,
    trackTrajectoryFailed,
    trackTrajectoryStopped,
  } = usePlaygroundTelemetry();

  // Keep a ref to the latest chat state to avoid stale closure issues
  // Update synchronously during render (not in useEffect) to ensure it's always current
  const chatStateRef = useRef(chatState);
  chatStateRef.current = chatState;

  // Runs started by an earlier instance of this hook report to whichever one shows the chat now
  useEffect(
    () => agentRuns.attachView(chatState.id, chatDispatch),
    [agentRuns, chatState.id, chatDispatch]
  );

  const dispatchToChat = useCallback(
    (chatId: string, action: ChatAction) => agentRuns.dispatchToChat(chatId, action),
    [agentRuns]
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
        await agentRuns.enqueueSave(chatId, () =>
          adapters.persistence.saveMessages(chatId, messages as AgentMessage[])
        );
        reportSave();
      } catch (error) {
        console.error('Failed to persist messages:', error);
        reportSave(error);
      }
    },
    [adapters.persistence, agentRuns, reportSave]
  );

  // Persist title via adapter
  const persistTitle = useCallback(
    async (chatId: string, title: string) => {
      try {
        const chat = state.chats.find((c) => c.id === chatId);
        if (chat) {
          await agentRuns.enqueueSave(chatId, () =>
            adapters.persistence.saveChat({ ...chat, name: title })
          );
          reportSave();
        }
      } catch (error) {
        console.error('Failed to persist title:', error);
        reportSave(error);
      }
    },
    [adapters.persistence, agentRuns, state.chats, reportSave]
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
      if (!agentRuns.end(run)) return;
      setGlobalGenerating(run.chatId, false);
      dispatchToChat(run.chatId, { type: 'SET_WAITING', payload: false });
      dispatchToChat(run.chatId, { type: 'SET_RETRY_STATE', payload: null });
    },
    [agentRuns, dispatchToChat, setGlobalGenerating]
  );

  const stopRun = useCallback(
    (chatId: string, reason: 'manual' | 'timeout') => {
      const run = agentRuns.abort(chatId, reason);
      if (run) endRun(run);
    },
    [agentRuns, endRun]
  );

  // Send one agent step and return its reply
  const sendStep = useCallback(
    async (run: AgentRun, messages: Messages): Promise<AgentResponse> => {
      const { chatId, model } = run;
      const { signal } = run.abortController;

      // Ask the adapter each time: the computer may have been removed since the chat was saved, in
      // another tab, or while this run was going.
      const computers = await untilAborted(adapters.computer.listComputers(), signal);
      const computer = findChatComputer(run.computer, computers);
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

      const inferenceConfig = await untilAborted(
        adapters.inference.getConfig(computer, model),
        signal
      );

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
      const unresolved = agentRuns.unresolvedSteps.get(chatId);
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
      agentRuns.unresolvedSteps.set(chatId, step);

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
              if (agentRuns.get(chatId) !== run) return;
              dispatchToChat(chatId, {
                type: 'SET_RETRY_STATE',
                payload: { attempt, maxRetries },
              });
            },
          }
        );
        signal.throwIfAborted();
        if (agentRuns.get(chatId) === run && agentRuns.unresolvedSteps.get(chatId) === step) {
          agentRuns.unresolvedSteps.delete(chatId);
        }
        return response;
      } catch (error) {
        if (
          error instanceof AgentRequestRejectedError &&
          agentRuns.get(chatId) === run &&
          agentRuns.unresolvedSteps.get(chatId) === step
        ) {
          agentRuns.unresolvedSteps.delete(chatId);
        }
        throw error;
      }
    },
    [adapters.computer, adapters.inference, agentRuns, dispatchToChat]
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

          // Enforced here and not by the countdown on screen, which stops when another chat is open
          const timer = setTimeout(() => {
            if (agentRuns.get(chatId) === run) stopRun(chatId, 'timeout');
          }, REQUEST_TIMEOUT_SECONDS * 1000);
          let res: AgentResponse;
          try {
            res = await sendStep(run, messages);
          } finally {
            clearTimeout(timer);
          }
          run.iterationCount += 1;

          // A failure can come without a reason: servers send the text of the exception, which can
          // be empty. Going on would send the failed step again, up to the step limit.
          const failed = res.status === 'failed';
          if (failed || !res.output) {
            trackTrajectoryFailed({ model, errorType: 'agent_error' });
            endRun(run);
            if (!agentRuns.isSuperseded(run)) {
              showError(
                chatId,
                res.error ||
                  (failed
                    ? 'The agent failed without giving a reason.'
                    : 'The agent sent no reply.')
              );
            }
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
            if (!agentRuns.isSuperseded(run)) {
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
        const isSuperseded = agentRuns.isSuperseded(run);

        if (run.stopReason === 'manual') {
          if (!isSuperseded && agentRuns.unresolvedSteps.get(chatId)?.messages === messages) {
            agentRuns.unresolvedSteps.delete(chatId);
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
        if (agentRuns.unresolvedSteps.get(chatId)?.messages === messages) {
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
      agentRuns,
      endRun,
      stopRun,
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
    const { id: chatId, model, computer, messages } = chatStateRef.current;

    if (!model || !computer) {
      const missing = model ? 'sandbox' : 'model';
      console.warn(`[useAgentRequest] No ${missing} selected.`);
      showError(chatId, `Please select a ${missing} before sending a message.`);
      return null;
    }

    if (agentRuns.isUnloaded({ id: chatId, messages })) {
      showError(
        chatId,
        'The saved messages in this chat have not loaded, so nothing was sent. Open the chat again to load them.'
      );
      return null;
    }

    const run = agentRuns.start({
      chatId,
      model,
      computer,
      maxSteps: resolveMaxSteps(maxAgentSteps),
      abortController: new AbortController(),
      startTime: Date.now(),
      iterationCount: 0,
      stopReason: null,
    });
    dispatchToChat(chatId, { type: 'SET_ERROR', payload: null });
    setGlobalGenerating(chatId, true);
    dispatchToChat(chatId, { type: 'SET_WAITING', payload: true });
    return run;
  }, [agentRuns, maxAgentSteps, dispatchToChat, setGlobalGenerating, showError]);

  const handleSendMessage = useCallback(async () => {
    const { currentInput, computer, messages, id: chatId } = chatStateRef.current;

    // One run per chat: a second one would act on the same screen at the same time
    if (!currentInput.trim() || agentRuns.get(chatId)) return;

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
    agentRuns,
    chatDispatch,
    setMessages,
    persistMessages,
    persistTitle,
    startRun,
    runAgent,
    trackMessageSent,
  ]);

  const handleStopResponse = useCallback(
    () => stopRun(chatStateRef.current.id, 'manual'),
    [stopRun]
  );
  const handleTimeout = useCallback(() => stopRun(chatStateRef.current.id, 'timeout'), [stopRun]);

  const handleRetry = useCallback(async () => {
    const { messages, id: chatId } = chatStateRef.current;

    if (!messages || messages.length === 0 || agentRuns.get(chatId)) return;

    const run = startRun();
    if (!run) return;
    await runAgent(run, messages);
  }, [agentRuns, startRun, runAgent]);

  return {
    handleSendMessage,
    handleStopResponse,
    handleTimeout,
    handleRetry,
  };
}

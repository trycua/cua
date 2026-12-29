// Agent runs, saves and unsaved state that must outlive the chat component that started them.

import type { Dispatch } from 'react';
import type { AgentMessage, ChatAction, Computer, Model, UserMessage } from '../types';

/**
 * One run of the agent loop. The chat, model and computer are fixed when it starts, so switching
 * chats or computers while it runs cannot redirect it or change which credentials it uses.
 */
export interface AgentRun {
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
export interface UnresolvedStep {
  idempotencyKey: string;
  messages: (UserMessage | AgentMessage)[];
  modelId: string;
  computerId: string;
}

/**
 * Tracks the agent runs of one playground by chat id.
 *
 * A run continues when the user opens another chat, which can unmount the component that started
 * it. Whatever shows the chat next finds the run here, so it can still be stopped.
 */
export class AgentRuns {
  readonly unresolvedSteps = new Map<string, UnresolvedStep>();
  /** Chats that were listed without messages and not loaded since. See {@link isUnloaded}. */
  readonly unloadedChats = new Set<string>();
  /** Loads of saved messages in progress, shared by everything that asks for the same chat. */
  readonly loads = new Map<string, Promise<boolean>>();

  private readonly active = new Map<string, AgentRun>();
  private readonly latestRunIds = new Map<string, number>();
  private readonly views = new Map<string, Dispatch<ChatAction>>();
  private readonly unseenErrors = new Map<string, ChatAction>();
  private readonly saves = new Map<string, Promise<void>>();
  private nextRunId = 0;

  /** Whether a chat's saved messages are not in memory. Saving it now would erase its history. */
  isUnloaded(chat: { id: string; messages?: AgentMessage[] }): boolean {
    return !chat.messages?.length && this.unloadedChats.has(chat.id);
  }

  get(chatId: string): AgentRun | undefined {
    return this.active.get(chatId);
  }

  start(run: Omit<AgentRun, 'id'>): AgentRun {
    const started = { ...run, id: ++this.nextRunId };
    this.active.set(run.chatId, started);
    this.latestRunIds.set(run.chatId, started.id);
    return started;
  }

  /** Forget a run. Returns false if it had already ended. */
  end(run: AgentRun): boolean {
    return this.active.get(run.chatId) === run && this.active.delete(run.chatId);
  }

  /** Whether a run has started in this chat, now or earlier. */
  hasRun(chatId: string): boolean {
    return this.latestRunIds.has(chatId);
  }

  /** Whether another run has started in the same chat since this one. */
  isSuperseded(run: AgentRun): boolean {
    return this.active.has(run.chatId) || this.latestRunIds.get(run.chatId) !== run.id;
  }

  /** Abort the chat's run, if any, so the agent takes no further steps. */
  abort(chatId: string, reason: 'manual' | 'timeout'): AgentRun | undefined {
    const run = this.active.get(chatId);
    if (!run) return undefined;
    run.stopReason = reason;
    if (reason === 'manual') this.unresolvedSteps.delete(chatId);
    run.abortController.abort();
    return run;
  }

  abortAll(): void {
    for (const chatId of [...this.active.keys()]) this.abort(chatId, 'manual');
  }

  /** Connect the component showing a chat. It gets any error that happened while none did. */
  attachView(chatId: string, dispatch: Dispatch<ChatAction>): () => void {
    this.views.set(chatId, dispatch);
    const error = this.unseenErrors.get(chatId);
    if (error) {
      this.unseenErrors.delete(chatId);
      dispatch(error);
    }
    return () => {
      if (this.views.get(chatId) === dispatch) this.views.delete(chatId);
    };
  }

  /** Update the component showing a chat, if there is one. */
  dispatchToChat(chatId: string, action: ChatAction): void {
    const view = this.views.get(chatId);
    if (view) view(action);
    else if (action.type === 'SET_ERROR') this.unseenErrors.set(chatId, action);
  }

  /**
   * Run a chat's saves one at a time, in the order they were requested. Saves replace the stored
   * chat, so one that overtakes a later one would restore old messages.
   */
  enqueueSave<T>(chatId: string, save: () => Promise<T>): Promise<T> {
    const result = (this.saves.get(chatId) ?? Promise.resolve()).then(save);
    const settled = result.then(
      () => {},
      () => {}
    );
    this.saves.set(chatId, settled);
    void settled.then(() => {
      if (this.saves.get(chatId) === settled) this.saves.delete(chatId);
    });
    return result;
  }
}

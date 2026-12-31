import type { AgentMessage, ComputerCallOutputMessage } from '../types';

type Fields = Record<string, unknown>;

export const isObject = (value: unknown): value is Fields =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

// Rendering an object as text would throw, so show it as JSON
export const toText = (value: unknown): string =>
  typeof value === 'string' ? value : value == null ? '' : (JSON.stringify(value) ?? '');

export const toTextParts = (value: unknown): Fields[] =>
  (Array.isArray(value) ? value : [])
    .filter(isObject)
    .map((part) => (part.text === undefined ? part : { ...part, text: toText(part.text) }));

/** Give an action from an agent the shape the components render. */
export function toAction(value: unknown): Fields {
  if (!isObject(value)) return { type: 'unknown' };
  const action: Fields = {};
  for (const [key, field] of Object.entries(value)) {
    if (key === 'keys') action.keys = Array.isArray(field) ? field.map(toText) : [toText(field)];
    else if (key === 'path' && value.type === 'drag') {
      action.path = Array.isArray(field) ? field : [];
    } else action[key] = isObject(field) || Array.isArray(field) ? toText(field) : field;
  }
  return { ...action, type: toText(value.type) || 'unknown' };
}

/**
 * Give a message the shape the components render. Messages come from the agent server and from
 * storage, and one malformed message must not take down the whole page.
 */
function normalizeMessage(message: Fields): AgentMessage {
  switch (message.type) {
    case 'message':
      if (typeof message.content === 'string') break;
      return { ...message, content: toTextParts(message.content) } as unknown as AgentMessage;
    case 'reasoning':
      return { ...message, summary: toTextParts(message.summary) } as unknown as AgentMessage;
    case 'computer_call':
      return { ...message, action: toAction(message.action) } as unknown as AgentMessage;
    case 'computer_call_output': {
      const output = isObject(message.output) ? message.output : {};
      const image_url = typeof output.image_url === 'string' ? output.image_url : '';
      return { ...message, output: { ...output, image_url } } as unknown as AgentMessage;
    }
    case 'function_call':
      return {
        ...message,
        name: toText(message.name),
        arguments: toText(message.arguments),
      } as unknown as AgentMessage;
    case 'function_call_output':
      return { ...message, output: toText(message.output) } as unknown as AgentMessage;
  }
  // The type of a user message is optional
  if (message.type === undefined && typeof message.role === 'string') {
    return normalizeMessage({ ...message, type: 'message' });
  }
  return message as unknown as AgentMessage;
}

// ChatMessage skips rendering when its message is the same object, so keep one copy per message
const normalizedMessages = new WeakMap<Fields, AgentMessage>();

function normalizeMessages(messages: AgentMessage[]): AgentMessage[] {
  return (messages as unknown[]).filter(isObject).map((message) => {
    let normalized = normalizedMessages.get(message);
    if (!normalized) {
      normalized = normalizeMessage(message);
      normalizedMessages.set(message, normalized);
    }
    return normalized;
  });
}

// Process messages to group tool calls and add screenshots
export const processMessagesForRendering = (rawMessages: AgentMessage[]) => {
  const messages = normalizeMessages(rawMessages);
  const processedMessages: Array<{
    type: 'single';
    message: AgentMessage;
    screenshot?: ComputerCallOutputMessage;
    toolCalls?: {
      message: AgentMessage;
      screenshot?: ComputerCallOutputMessage;
      output?: AgentMessage;
    }[];
  }> = [];

  const createPlaceholderAssistantMessage = (): AgentMessage => ({
    content: [],
    role: 'assistant',
    type: 'message',
  });

  const isToolCallMessage = (message: AgentMessage) => {
    return (
      message.type === 'computer_call' ||
      message.type === 'function_call' ||
      message.type === 'reasoning'
    );
  };

  const isToolCallOutputMessage = (message: AgentMessage) => {
    return message.type === 'computer_call_output' || message.type === 'function_call_output';
  };

  for (let i = 0; i < messages.length; i++) {
    const message = messages[i];

    if (isToolCallMessage(message)) {
      // Collect consecutive tool calls
      const toolCalls: {
        message: AgentMessage;
        screenshot?: ComputerCallOutputMessage;
        output?: AgentMessage;
      }[] = [];
      // Calls without a result so far. A model can make several calls at once, and then their
      // results follow the last of them.
      const pendingCalls = new Map<string, (typeof toolCalls)[number]>();

      let j = i;
      for (
        ;
        j < messages.length &&
        (isToolCallMessage(messages[j]) || isToolCallOutputMessage(messages[j]));
        j++
      ) {
        const currentMessage = messages[j];
        const { type } = currentMessage;

        if (type === 'computer_call_output' || type === 'function_call_output') {
          const key = `${type}:${currentMessage.call_id}`;
          const call = pendingCalls.get(key);
          if (call) {
            pendingCalls.delete(key);
            if (type === 'computer_call_output') call.screenshot = currentMessage;
            else call.output = currentMessage;
            continue;
          }
        }

        const toolCall = { message: currentMessage };
        toolCalls.push(toolCall);
        if (type === 'computer_call' || type === 'function_call') {
          pendingCalls.set(`${type}_output:${currentMessage.call_id}`, toolCall);
        }
      }

      // If we have tool calls, attach them to the previous assistant message
      if (toolCalls.length > 0) {
        const lastMessage = processedMessages[processedMessages.length - 1];

        // Attach to previous message if it exists and is NOT a user message; otherwise, insert a placeholder
        const isPreviousUser =
          !!lastMessage &&
          lastMessage.type === 'single' &&
          lastMessage.message.type === 'message' &&
          (lastMessage.message as any).role === 'user';

        if (lastMessage && lastMessage.type === 'single' && !isPreviousUser) {
          lastMessage.toolCalls = toolCalls;
        } else {
          processedMessages.push({
            type: 'single',
            message: createPlaceholderAssistantMessage(),
            toolCalls,
          });
        }
      }

      i = j - 1; // Update main loop index
    } else {
      // Non-tool call message
      processedMessages.push({
        type: 'single',
        message,
      });
    }
  }

  return processedMessages;
};

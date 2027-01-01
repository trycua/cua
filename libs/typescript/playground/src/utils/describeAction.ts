import { toText } from './messageProcessing';

/**
 * Say what an action from a trajectory did. Agents and `cua do` record different actions and fields,
 * and any of them can be missing, so an action without a wording of its own lists what it has.
 */
export function describeAction({ type, ...details }: { type: string }): string {
  const fields: Record<string, unknown> = details;
  const text = (key: string) => toText(fields[key]);
  const point = (x: string, y: string) =>
    fields[x] == null || fields[y] == null ? '' : `(${text(x)}, ${text(y)})`;
  const words = (...parts: string[]) => parts.filter(Boolean).join(' ');

  switch (type) {
    case 'click': {
      const button = text('button');
      const label =
        button && button !== 'left'
          ? `${button[0].toUpperCase()}${button.slice(1)} click`
          : 'Click';
      return words(label, point('x', 'y'));
    }
    case 'double_click':
      return words('Double Click', point('x', 'y'));
    case 'move':
      return words('Move to', point('x', 'y'));
    case 'drag': {
      const end = point('end_x', 'end_y');
      if (end) return `Drag to ${end}`;
      const path = fields.path;
      if (Array.isArray(path) && path.length >= 2) {
        const first = path[0] as unknown[];
        const last = path[path.length - 1] as unknown[];
        if (
          Array.isArray(first) &&
          Array.isArray(last) &&
          first.length >= 2 &&
          last.length >= 2 &&
          first[0] != null &&
          first[1] != null &&
          last[0] != null &&
          last[1] != null
        ) {
          return `Drag from (${toText(first[0])}, ${toText(first[1])}) to (${toText(last[0])}, ${toText(last[1])})`;
        }
      }
      return 'Drag';
    }
    case 'scroll': {
      if (fields.scroll_direction != null) {
        return words('Scroll', text('scroll_direction'), text('scroll_amount'));
      }
      const at = point('x', 'y');
      return words('Scroll', point('scroll_x', 'scroll_y'), at && `at ${at}`);
    }
    case 'type':
      return `Type "${text('text')}"`;
    case 'keypress':
    case 'hotkey':
      return words('Press', Array.isArray(fields.keys) ? fields.keys.map(toText).join(' + ') : '');
    case 'shell':
      return words('Run', text('command'));
    case 'open':
      return words('Open', text('path'));
    case 'launch':
      return words('Launch', text('app'));
    case 'function_call':
      return words('Call', text('name'), text('arguments'));
    default:
      return words(type, Object.keys(details).length > 0 ? toText(details) : '');
  }
}

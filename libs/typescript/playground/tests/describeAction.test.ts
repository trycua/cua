import { describe, expect, it } from 'vitest';
import { describeAction } from '../src/utils/describeAction';

describe('describeAction', () => {
  it('describes a click with its button and position', () => {
    expect(describeAction({ type: 'click', button: 'left', x: 100, y: 200 })).toBe(
      'Click (100, 200)'
    );
    expect(describeAction({ type: 'click', button: 'right', x: 50, y: 60 })).toBe(
      'Right click (50, 60)'
    );
  });

  it('describes a double click', () => {
    expect(describeAction({ type: 'double_click', x: 10, y: 20 })).toBe('Double Click (10, 20)');
  });

  it('describes a move', () => {
    expect(describeAction({ type: 'move', x: 300, y: 400 })).toBe('Move to (300, 400)');
  });

  it('describes a drag with end_x/end_y', () => {
    expect(describeAction({ type: 'drag', end_x: 300, end_y: 400 })).toBe('Drag to (300, 400)');
  });

  it('describes a drag from path endpoints', () => {
    expect(
      describeAction({
        type: 'drag',
        path: [
          [100, 200],
          [150, 250],
          [300, 400],
        ],
      })
    ).toBe('Drag from (100, 200) to (300, 400)');
  });

  it('describes a drag with a two-point path', () => {
    expect(
      describeAction({
        type: 'drag',
        path: [
          [10, 20],
          [30, 40],
        ],
      })
    ).toBe('Drag from (10, 20) to (30, 40)');
  });

  it('falls back to bare Drag when path has fewer than two points', () => {
    expect(describeAction({ type: 'drag', path: [[10, 20]] })).toBe('Drag');
    expect(describeAction({ type: 'drag', path: [] })).toBe('Drag');
    expect(describeAction({ type: 'drag' })).toBe('Drag');
  });

  it('falls back to bare Drag when path endpoints are malformed', () => {
    expect(describeAction({ type: 'drag', path: [[], []] })).toBe('Drag');
    expect(describeAction({ type: 'drag', path: [[1], [2]] })).toBe('Drag');
  });

  it('describes a scroll with direction', () => {
    expect(describeAction({ type: 'scroll', scroll_direction: 'down', scroll_amount: 3 })).toBe(
      'Scroll down 3'
    );
  });

  it('describes a scroll with coordinates', () => {
    expect(describeAction({ type: 'scroll', scroll_x: 0, scroll_y: -120, x: 400, y: 300 })).toBe(
      'Scroll (0, -120) at (400, 300)'
    );
  });

  it('describes type, keypress, hotkey and shell', () => {
    expect(describeAction({ type: 'type', text: 'hello' })).toBe('Type "hello"');
    expect(describeAction({ type: 'keypress', keys: ['Control', 'c'] })).toBe('Press Control + c');
    expect(describeAction({ type: 'hotkey', keys: ['Alt', 'Tab'] })).toBe('Press Alt + Tab');
    expect(describeAction({ type: 'shell', command: 'ls -la' })).toBe('Run ls -la');
  });

  it('describes open, launch and function_call', () => {
    expect(describeAction({ type: 'open', path: '/tmp/file.txt' })).toBe('Open /tmp/file.txt');
    expect(describeAction({ type: 'launch', app: 'Firefox' })).toBe('Launch Firefox');
    expect(describeAction({ type: 'function_call', name: 'save', arguments: '{}' })).toBe(
      'Call save {}'
    );
  });

  it('shows the type for unknown actions', () => {
    expect(describeAction({ type: 'wait' })).toBe('wait');
    expect(describeAction({ type: 'custom', foo: 'bar' })).toBe('custom {"foo":"bar"}');
  });
});

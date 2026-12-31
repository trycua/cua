import { expect, it } from 'vitest';
import { parseToml, type TomlValue } from '../src/telemetry/clients/toml';

const plain = (value: TomlValue): unknown => {
  if (value instanceof Map) return Object.fromEntries([...value].map(([k, v]) => [k, plain(v)]));
  return Array.isArray(value) ? value.map(plain) : value;
};

it('reads every kind of value', () => {
  const text = String.raw`
a.b = 1_000 # comment
"quoted key" = "tab\t \u00e9 # no comment"
literal = 'C:\dir'
long = """
one \
   two "quoted""""
long_literal = '''
it's'''
numbers = [0xff, 0o17, 0b11, -3, 1.5, 1e3, inf]
dates = [1979-05-27, 1979-05-27T07:32:00Z, 1979-05-27 07:32:00.5-07:00, 07:32:00]
nested = [
  [true, false], # comment
  { x = 1, y.z = 2 },
]

[[items]]
name = "first"
[items.sub]
n = 1
[[items]]
name = "second"
`;
  expect(plain(parseToml(text.replaceAll('\n', '\r\n')))).toEqual({
    a: { b: 1000 },
    'quoted key': 'tab\t é # no comment',
    literal: 'C:\\dir',
    long: 'one two "quoted"',
    long_literal: "it's",
    numbers: [255, 15, 3, -3, null, null, null],
    dates: [null, null, null, null],
    nested: [[true, false], { x: 1, y: { z: 2 } }],
    items: [{ name: 'first', sub: { n: 1 } }, { name: 'second' }],
  });
});

it('keeps names that every object inherits', () => {
  const root = parseToml('[__proto__]\npolluted = true\n');
  expect(plain(root.get('__proto__') as TomlValue)).toEqual({ polluted: true });
  expect(({} as Record<string, unknown>).polluted).toBeUndefined();
});

it.each([
  'a',
  'a =',
  'a = 1 b = 2',
  'a = on',
  'a = 007',
  'a = "x',
  'a = "\\q"',
  'a = "\\UFFFFFFFF"',
  'a = """x',
  'a = [1 2]',
  'a = { b = 1',
  'a = 1\na = 2',
  'a = 1\na.b = 2',
  'a = 1\n[a]',
  'a = 1\n[[a]]',
  'a = { b = 1 }\n[a]',
  'a = { b = 1 }\na.c = 2',
  'a = { b = 1 }\n[a.c]',
  'a = { b = 1 }\n[[a.c]]',
  '[a]\n[a]',
  '[a',
  '[[a]',
])('rejects %j', (text) => {
  expect(() => parseToml(text)).toThrow();
});

it('inline tables with dotted keys remain sealed', () => {
  expect(() => parseToml('a = { b.c = 1 }\na.b.d = 2')).toThrow();
  const root = parseToml('a = { b.c = 1 }\nx = 2');
  expect(plain(root)).toEqual({ a: { b: { c: 1 } }, x: 2 });
});

/**
 * A small TOML reader for the shared Cua config file.
 *
 * It throws on anything that is not TOML, so that the caller can tell a file it understood from one
 * it did not.
 */

export type TomlTable = Map<string, TomlValue>;
/** null stands for a float, a date or a time, whose value nobody here needs. */
export type TomlValue = string | number | boolean | null | TomlValue[] | TomlTable;

const SPACE = /[ \t]*/y;
/** Everything that may stand between two lines or two array items. */
const BLANK = /(?:[ \t\r\n]+|#[^\n]*)*/y;
const LINE_END = /[ \t]*(?:#[^\n]*)?(?:\r?\n|$)/y;

const BARE_KEY = /[A-Za-z0-9_-]+/y;
const BASIC = /"((?:[^"\\\n]|\\.)*)"/y;
const LITERAL = /'([^'\n]*)'/y;
// Up to two quotes may stand right before the closing three
const LONG_BASIC = /"""(?:\r?\n)?((?:[^"\\]|\\[\s\S]|"(?!""))*)"""("{0,2})/y;
const LONG_LITERAL = /'''(?:\r?\n)?([\s\S]*?)'''('{0,2})/y;

const BOOLEAN = /true|false/y;
const DATE_OR_TIME =
  /(?:\d{4}-\d\d-\d\d(?:[Tt ](?=\d\d:)|(?!\d)))?(?:\d\d:\d\d(?::\d\d(?:\.\d+)?)?(?:[Zz]|[+-]\d\d:\d\d)?)?/y;
const FLOAT =
  /[+-]?(?:inf|nan|(?:0|[1-9](?:_?\d)*)(?:\.\d(?:_?\d)*(?:[eE][+-]?\d(?:_?\d)*)?|[eE][+-]?\d(?:_?\d)*))/y;
const INTEGER =
  /0x[\da-fA-F](?:_?[\da-fA-F])*|0o[0-7](?:_?[0-7])*|0b[01](?:_?[01])*|[+-]?(?:0|[1-9](?:_?\d)*)/y;

const ESCAPE = /\\(?:u([\da-fA-F]{4})|U([\da-fA-F]{8})|[ \t]*\r?\n[ \t\r\n]*|([\s\S]))/g;
const ESCAPED: Record<string, string> = {
  b: '\b',
  t: '\t',
  n: '\n',
  f: '\f',
  r: '\r',
  e: '\x1b',
  '"': '"',
  '\\': '\\',
};

function unescape(text: string): string {
  return text.replace(ESCAPE, (_all, short?: string, long?: string, char?: string) => {
    const code = short ?? long;
    if (code !== undefined) return String.fromCodePoint(Number.parseInt(code, 16));
    if (char === undefined) return ''; // a backslash at the end of a line joins it to the next text
    if (!Object.hasOwn(ESCAPED, char)) throw new SyntaxError(`Invalid TOML escape \\${char}`);
    return ESCAPED[char];
  });
}

/** Parse a TOML document. Throws when it is malformed or defines something twice. */
export function parseToml(text: string): TomlTable {
  const root: TomlTable = new Map();
  /** Tables that are complete, which a later header may not open again. */
  const defined = new Set<TomlTable>();
  /** Inline tables: no new keys or sub-tables may be added after their closing brace. */
  const sealed = new Set<TomlTable>();
  let position = 0;

  const take = (pattern: RegExp): RegExpExecArray | null => {
    pattern.lastIndex = position;
    const match = pattern.exec(text);
    if (match) position = pattern.lastIndex;
    return match;
  };
  const takeText = (token: string): boolean => {
    if (!text.startsWith(token, position)) return false;
    position += token.length;
    return true;
  };
  const fail = (): never => {
    throw new SyntaxError(`Invalid TOML at offset ${position}`);
  };

  const parseKey = (): string[] => {
    const parts: string[] = [];
    do {
      take(SPACE);
      const basic = take(BASIC);
      const part = basic ? unescape(basic[1]) : (take(LITERAL)?.[1] ?? take(BARE_KEY)?.[0]);
      parts.push(part ?? fail());
      take(SPACE);
    } while (takeText('.'));
    return parts;
  };

  /** The table at `path`, created as needed. In an array of tables that is the last one. */
  const openTable = (from: TomlTable, path: string[]): TomlTable => {
    let table = from;
    for (const key of path) {
      if (sealed.has(table)) return fail();
      if (!table.has(key)) table.set(key, new Map());
      const value = table.get(key);
      const next = Array.isArray(value) ? value.at(-1) : value;
      if (!(next instanceof Map)) return fail();
      table = next;
    }
    return table;
  };

  const parsePair = (table: TomlTable): void => {
    const path = parseKey();
    if (!takeText('=')) fail();
    take(SPACE);
    const value = parseValue();
    const name = path.pop() as string;
    const target = openTable(table, path);
    if (sealed.has(target)) fail();
    if (target.has(name)) fail();
    target.set(name, value);
  };

  /** Comma separated items up to `end`. */
  const parseItems = (end: string, parseItem: () => void): void => {
    take(BLANK);
    while (!takeText(end)) {
      parseItem();
      take(BLANK);
      if (!takeText(',')) {
        if (!takeText(end)) fail();
        return;
      }
      take(BLANK);
    }
  };

  const parseValue = (): TomlValue => {
    if (takeText('[')) {
      const items: TomlValue[] = [];
      parseItems(']', () => items.push(parseValue()));
      return items;
    }
    if (takeText('{')) {
      const table: TomlTable = new Map();
      parseItems('}', () => parsePair(table));
      defined.add(table);
      sealed.add(table);
      return table;
    }
    const longBasic = take(LONG_BASIC);
    if (longBasic) return unescape(longBasic[1]) + longBasic[2];
    const longLiteral = take(LONG_LITERAL);
    if (longLiteral) return longLiteral[1] + longLiteral[2];
    const basic = take(BASIC);
    if (basic) return unescape(basic[1]);
    const literal = take(LITERAL);
    if (literal) return literal[1];
    const boolean = take(BOOLEAN);
    if (boolean) return boolean[0] === 'true';
    if (take(DATE_OR_TIME)?.[0] || take(FLOAT)) return null;
    const integer = take(INTEGER);
    return integer ? Number(integer[0].replaceAll('_', '')) : fail();
  };

  const parseHeader = (): TomlTable => {
    const isArrayItem = takeText('[');
    const path = parseKey();
    if (!takeText(isArrayItem ? ']]' : ']')) fail();
    let table: TomlTable;
    if (isArrayItem) {
      const name = path.pop() as string;
      const parent = openTable(root, path);
      if (sealed.has(parent)) fail();
      if (!parent.has(name)) parent.set(name, []);
      const items = parent.get(name);
      if (!Array.isArray(items)) return fail();
      table = new Map();
      items.push(table);
    } else {
      table = openTable(root, path);
    }
    if (defined.has(table)) fail();
    defined.add(table);
    return table;
  };

  let table = root;
  for (take(BLANK); position < text.length; take(BLANK)) {
    if (takeText('[')) table = parseHeader();
    else parsePair(table);
    if (!take(LINE_END)) fail();
  }
  return root;
}

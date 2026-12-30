// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The small Markdown an agent's message uses: paragraphs, fenced code,
 * `inline code`, **bold**, links (https only) and @mentions. It is written to
 * be safe while text streams in: an unclosed fence or marker is drawn as it
 * is so far, never as an error and never reflowing earlier text.
 */

import { Linking, View } from "react-native";

import { startsMention } from "../../data/thread/mentions";
import { useTheme } from "../../theme/theme";
import { Text } from "../../ui/Text";

export type Inline =
  | { t: "text"; v: string }
  | { t: "bold"; v: string }
  | { t: "code"; v: string }
  | { t: "link"; v: string; href: string }
  | { t: "mention"; v: string };
export type Block = { t: "p"; inline: Inline[] } | { t: "code"; v: string };

export function parseBlocks(src: string): Block[] {
  const out: Block[] = [];
  const lines = src.split("\n");
  let i = 0;
  let para: string[] = [];
  const flush = () => {
    if (para.length) out.push({ t: "p", inline: parseInline(para.join("\n")) });
    para = [];
  };
  while (i < lines.length) {
    const line = lines[i]!;
    if (/^\s*```/.test(line)) {
      flush();
      const body: string[] = [];
      i++;
      while (i < lines.length && !/^\s*```/.test(lines[i]!)) body.push(lines[i++]!);
      i++; // the closing fence, absent while streaming
      out.push({ t: "code", v: body.join("\n") });
      continue;
    }
    if (line.trim() === "") flush();
    else para.push(line);
    i++;
  }
  flush();
  return out;
}

// A label holds no "[" and a link is matched here only up to its address: from each "[" the search would otherwise run on
// to the end of the message, and one long message of them would freeze the thread for everyone in the Space.
const INLINE = /(\*\*[^*\n]+\*\*)|(`[^`\n]+`)|\[([^[\]\n]+)\]\((https:\/\/)|(@[A-Za-z0-9][A-Za-z0-9._-]*)/gi;

export function parseInline(s: string): Inline[] {
  const out: Inline[] = [];
  let last = 0;
  const text = (to: number) => {
    if (to > last) out.push({ t: "text", v: s.slice(last, to) });
  };
  const tokens = new RegExp(INLINE);
  const stops = /[)\s]/g;
  // Where the address being read ends. It holds for every link that starts before it, so no part is searched twice.
  let stop = -1;
  for (let m = tokens.exec(s); m; m = tokens.exec(s)) {
    let end = tokens.lastIndex;
    if (m[3] !== undefined) {
      if (stop < end) {
        stops.lastIndex = end;
        stop = stops.exec(s)?.index ?? s.length;
      }
      if (stop === end || s[stop] !== ")") {
        // Not a link: what its label holds is still read.
        tokens.lastIndex = m.index + 1;
        continue;
      }
      text(m.index);
      out.push({ t: "link", v: m[3], href: s.slice(end - m[4]!.length, stop) });
      end = stop + 1;
      tokens.lastIndex = end;
    } else if (m[5] !== undefined) {
      // An "@" inside a word is an address, not a mention: it stays text.
      if (!startsMention(s, m.index)) continue;
      text(m.index);
      const name = m[5].replace(/[.-]+$/, "");
      out.push({ t: "mention", v: name });
      end = m.index + name.length;
      tokens.lastIndex = end;
    } else {
      text(m.index);
      const tok = m[0];
      if (m[1]) out.push({ t: "bold", v: tok.slice(2, -2) });
      else out.push({ t: "code", v: tok.slice(1, -1) });
    }
    last = end;
  }
  text(s.length);
  return out;
}

export function Markdown({ text, color }: { text: string; color: string }) {
  const { c, mono, scheme } = useTheme();
  const blocks = parseBlocks(text);
  const brand = scheme === "dark" ? c.brand : c.brandStrong;
  return (
    <View style={{ gap: 6 }}>
      {blocks.map((b, i) =>
        b.t === "code" ? (
          <View key={i} style={{ backgroundColor: c.background, borderRadius: 8, padding: 8 }} accessibilityLabel={`Code: ${b.v}`}>
            <Text variant="mono" style={{ color: c.foreground, fontFamily: mono }}>
              {b.v}
            </Text>
          </View>
        ) : (
          <Text key={i} variant="body" style={{ color }}>
            {b.inline.map((n, j) => {
              switch (n.t) {
                case "bold":
                  return (
                    <Text key={j} variant="body" weight="700" style={{ color }}>
                      {n.v}
                    </Text>
                  );
                case "code":
                  return <Text key={j} variant="body" style={{ color, fontFamily: mono, backgroundColor: c.background }}>{` ${n.v} `}</Text>;
                case "mention":
                  return (
                    <Text key={j} variant="body" weight="600" style={{ color: brand }}>
                      {n.v}
                    </Text>
                  );
                case "link":
                  return (
                    <Text
                      key={j}
                      variant="body"
                      style={{ color: brand, textDecorationLine: "underline" }}
                      onPress={() => void Linking.openURL(n.href)}
                      accessibilityRole="link"
                    >
                      {n.v}
                    </Text>
                  );
                default:
                  return n.v;
              }
            })}
          </Text>
        ),
      )}
    </View>
  );
}

// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { useState } from "react";

/**
 * A task's reply box. What was typed stays in the box until `send` says it
 * was sent, so a send that fails loses nothing and the same text can go
 * again. One send at a time. `send` tells the person itself when it fails.
 */
export function useReply(send: (text: string) => Promise<boolean>) {
  const [reply, setReply] = useState("");
  const [sending, setSending] = useState(false);
  const submit = async () => {
    if (!reply.trim() || sending) return;
    setSending(true);
    const sent = await send(reply.trim());
    setSending(false);
    // What was typed meanwhile is the next message: only what was sent leaves the box.
    if (sent) setReply((now) => (now.startsWith(reply) ? now.slice(reply.length).trimStart() : now));
  };
  return { reply, setReply, sending, submit };
}

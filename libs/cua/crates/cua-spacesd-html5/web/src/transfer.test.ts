// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// @vitest-environment node

import { describe, expect, it, vi } from "vitest";

import type { Api } from "./api";
import { uploadBlob } from "./transfer";

const CHUNK = 64 * 1024;

/** A server that answers each chunk with `receivedBytes(offset, length)`. */
function server(receivedBytes: (offset: number, length: number) => number) {
  const files = {
    beginUpload: vi.fn(async () => ({ uploadId: "u1", receivedBytes: 0n, maxChunkBytes: CHUNK })),
    uploadChunk: vi.fn(async ({ offset, data }: { offset: bigint; data: Uint8Array }) => {
      if (files.uploadChunk.mock.calls.length > 20) throw new Error("still sending");
      return { receivedBytes: BigInt(receivedBytes(Number(offset), data.byteLength)) };
    }),
    commitUpload: vi.fn(async () => ({ entry: undefined })),
    abortUpload: vi.fn(async () => ({})),
  };
  return { files, api: { files } as unknown as Api };
}

describe("uploadBlob", () => {
  const blob = new Blob([new Uint8Array(3 * CHUNK)]);

  it("sends every chunk once and commits", async () => {
    const { files, api } = server((offset, length) => offset + length);
    await uploadBlob(api, "/tmp/a", blob);
    expect(files.uploadChunk.mock.calls.map(([chunk]) => Number(chunk.offset))).toEqual([0, CHUNK, 2 * CHUNK]);
    expect(files.commitUpload).toHaveBeenCalledOnce();
    expect(files.abortUpload).not.toHaveBeenCalled();
  });

  it.each([
    ["stays where it was", (offset: number) => offset],
    ["goes back", () => 0],
    ["passes the end", () => blob.size + 1],
  ])("gives up when the server's count %s", async (_name, receivedBytes) => {
    const { files, api } = server(receivedBytes);
    await expect(uploadBlob(api, "/tmp/a", blob)).rejects.toThrow("is stuck");
    expect(files.uploadChunk).toHaveBeenCalledOnce();
    expect(files.abortUpload).toHaveBeenCalledOnce();
    expect(files.commitUpload).not.toHaveBeenCalled();
  });
});

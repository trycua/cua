// Bounded download and extraction of trajectory zip archives.
// A small archive can expand to gigabytes, so every dimension is capped before it is buffered.

export interface TrajectoryZipLimits {
  /** Largest archive to download, in bytes. */
  maxCompressedBytes: number;
  /** Most entries (files and folders) the archive may list. */
  maxEntries: number;
  /** Most bytes all entries together may expand to. */
  maxUncompressedBytes: number;
}

const MIB = 1024 * 1024;

export const TRAJECTORY_ZIP_LIMITS: Readonly<TrajectoryZipLimits> = {
  maxCompressedBytes: 100 * MIB,
  maxEntries: 10_000,
  maxUncompressedBytes: 500 * MIB,
};

/** The archive exceeds one of the {@link TrajectoryZipLimits}. */
export class TrajectoryZipLimitError extends Error {
  override name = 'TrajectoryZipLimitError';
}

const formatBytes = (bytes: number) =>
  bytes >= MIB ? `${Math.floor(bytes / MIB)} MiB` : `${bytes} bytes`;

const compressedLimitError = (limits: TrajectoryZipLimits) =>
  new TrajectoryZipLimitError(
    `Trajectory archive is too large. The limit is ${formatBytes(limits.maxCompressedBytes)}.`
  );

const uncompressedLimitError = (limits: TrajectoryZipLimits) =>
  new TrajectoryZipLimitError(
    `Trajectory archive expands to too much data. The limit is ${formatBytes(limits.maxUncompressedBytes)}.`
  );

function mimeType(filename: string): string {
  if (filename.endsWith('.json')) return 'application/json';
  if (filename.endsWith('.png')) return 'image/png';
  if (filename.endsWith('.jpg')) return 'image/jpeg';
  return 'application/octet-stream';
}

/** Download an archive, stopping as soon as it passes the size limit. */
async function downloadZip(url: string, limits: TrajectoryZipLimits): Promise<Blob> {
  const response = await fetch(url);
  if (!response.ok) {
    await response.body?.cancel();
    throw new Error(`Failed to fetch zip: ${response.status} ${response.statusText}`);
  }
  if (Number(response.headers.get('content-length')) > limits.maxCompressedBytes) {
    await response.body?.cancel();
    throw compressedLimitError(limits);
  }
  if (!response.body) return new Blob([]);

  // Content-Length can be absent or wrong, so count what actually arrives.
  const reader = response.body.getReader();
  const chunks: Uint8Array<ArrayBuffer>[] = [];
  let received = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) return new Blob(chunks);
    received += value.byteLength;
    if (received > limits.maxCompressedBytes) {
      await reader.cancel();
      throw compressedLimitError(limits);
    }
    chunks.push(value);
  }
}

/** Extract an archive into files whose `webkitRelativePath` is their path inside it. */
export async function extractTrajectoryZip(
  zip: Blob,
  limits: TrajectoryZipLimits = TRAJECTORY_ZIP_LIMITS
): Promise<File[]> {
  if (zip.size > limits.maxCompressedBytes) throw compressedLimitError(limits);

  // Import zip.js dynamically to avoid issues with SSR
  const { BlobReader, ZipReader } = await import('@zip.js/zip.js');
  const zipReader = new ZipReader(new BlobReader(zip));

  try {
    const entries = [];
    let declaredBytes = 0;
    for await (const entry of zipReader.getEntriesGenerator()) {
      if (entries.length >= limits.maxEntries) {
        throw new TrajectoryZipLimitError(
          `Trajectory archive has too many entries. The limit is ${limits.maxEntries}.`
        );
      }
      declaredBytes += entry.uncompressedSize;
      if (declaredBytes > limits.maxUncompressedBytes) throw uncompressedLimitError(limits);
      entries.push(entry);
    }

    if (entries.length === 0) throw new Error('Zip file is empty');
    if (!entries.some(({ filename }) => filename.split('/')[1]?.startsWith('turn_'))) {
      throw new Error('Could not find a valid trajectory folder with turn_XXX subfolders');
    }

    const files: File[] = [];
    // The declared sizes come from the archive and can lie, so count the real output too.
    let extractedBytes = 0;
    for (const entry of entries) {
      if (entry.directory) continue;

      const chunks: Uint8Array<ArrayBuffer>[] = [];
      const sink = new WritableStream<Uint8Array<ArrayBuffer>>({
        write(chunk) {
          extractedBytes += chunk.byteLength;
          if (extractedBytes > limits.maxUncompressedBytes) throw uncompressedLimitError(limits);
          chunks.push(chunk);
        },
      });
      try {
        await entry.getData(sink);
      } catch (error) {
        if (extractedBytes > limits.maxUncompressedBytes) throw uncompressedLimitError(limits);
        // One damaged file should not hide the rest of the trajectory.
        console.error(`[Trajectory Viewer] Error extracting ${entry.filename}:`, error);
        continue;
      }

      const file = new File(chunks, entry.filename.split('/').pop() || '', {
        type: mimeType(entry.filename),
      });
      // Mimic a file input with webkitdirectory
      Object.defineProperty(file, 'webkitRelativePath', {
        value: entry.filename,
        writable: false,
      });
      files.push(file);
    }
    if (files.length === 0) throw new Error('No files could be read from the zip');
    return files;
  } finally {
    await zipReader.close();
  }
}

/** Download and extract a trajectory archive within the given limits. */
export async function loadTrajectoryZip(
  url: string,
  limits: TrajectoryZipLimits = TRAJECTORY_ZIP_LIMITS
): Promise<File[]> {
  return extractTrajectoryZip(await downloadZip(url, limits), limits);
}

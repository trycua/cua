import { Download, ImageIcon, Loader2, MousePointerClick } from 'lucide-react';
import { useCallback, useEffect, useRef, useState } from 'react';
import { Modal } from '../ui/Modal';
import { Button } from '../ui/button';
import { usePlaygroundTelemetry } from '../../telemetry';
import { fetchBounded } from '../../utils/boundedFetch';

const MIB = 1024 * 1024;
// The server builds the archive before it answers
const EXPORT_IDLE_TIMEOUT_MS = 120_000;

/** The `filename` of a Content-Disposition header: quoted or not, and other parameters may follow. */
function attachmentName(header: string | null): string | undefined {
  const match = header?.match(/;\s*filename=(?:"([^"]*)"|([^\s;"]+))/i);
  return match?.[1] ?? match?.[2];
}

interface RunSummary {
  index: number;
  userPromptPreview: string;
  userPrompt: string;
  screenshotCount: number;
  actionCount: number;
  isEmpty: boolean;
  messageCount: number;
}

interface ExportTrajectoryModalProps {
  isOpen: boolean;
  onClose: () => void;
  sessionId: number;
}

/** The key gives every chat and every opening its own state, so nothing carries over between them. */
export default function ExportTrajectoryModal(props: ExportTrajectoryModalProps) {
  return props.isOpen ? <ExportTrajectory key={props.sessionId} {...props} /> : null;
}

function ExportTrajectory({ isOpen, onClose, sessionId }: ExportTrajectoryModalProps) {
  const [runs, setRuns] = useState<RunSummary[]>([]);
  const [chatTitle, setChatTitle] = useState<string>('');
  const [selectedIndices, setSelectedIndices] = useState<Set<number>>(new Set());
  const [loading, setLoading] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const { trackTrajectoryExported } = usePlaygroundTelemetry();

  // Aborted when the modal closes or shows another chat
  const abortRef = useRef<AbortController | null>(null);

  // Fetch run information when modal opens
  useEffect(() => {
    const controller = new AbortController();
    abortRef.current = controller;
    const { signal } = controller;

    const fetchRuns = async () => {
      setLoading(true);
      setError(null);

      try {
        const { response, body } = await fetchBounded(`/api/chat/${sessionId}/export`, {
          maxBytes: 10 * MIB,
          signal,
        });
        const data = JSON.parse(await body.text());
        if (signal.aborted) return;

        if (!response.ok || !data.success) {
          throw new Error(data.error || 'Failed to fetch trajectory runs');
        }

        setRuns(data.runs);
        setChatTitle(data.chatTitle);
        // Select all by default
        setSelectedIndices(new Set(data.runs.map((r: RunSummary) => r.index)));
      } catch (err) {
        if (signal.aborted) return;
        setError(err instanceof Error ? err.message : 'Failed to load runs');
      } finally {
        if (!signal.aborted) setLoading(false);
      }
    };

    if (sessionId) fetchRuns();
    return () => controller.abort();
  }, [sessionId]);

  const toggleRun = useCallback((index: number) => {
    setSelectedIndices((prev) => {
      const next = new Set(prev);
      if (next.has(index)) {
        next.delete(index);
      } else {
        next.add(index);
      }
      return next;
    });
  }, []);

  const selectAll = useCallback(() => {
    setSelectedIndices(new Set(runs.map((r) => r.index)));
  }, [runs]);

  const deselectAll = useCallback(() => {
    setSelectedIndices(new Set());
  }, []);

  const handleExport = async () => {
    const signal = abortRef.current?.signal;
    if (selectedIndices.size === 0 || !signal) return;

    setExporting(true);
    setError(null);

    try {
      const { response, body } = await fetchBounded(`/api/chat/${sessionId}/export`, {
        maxBytes: 500 * MIB,
        idleTimeoutMs: EXPORT_IDLE_TIMEOUT_MS,
        signal,
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          runIndices: Array.from(selectedIndices).sort((a, b) => a - b),
        }),
      });

      if (!response.ok) {
        let message = 'Export failed';
        try {
          message = JSON.parse(await body.text()).error || message;
        } catch {
          // Not JSON, e.g. an error page from a proxy
        }
        throw new Error(message);
      }

      // Download the ZIP file
      if (signal.aborted) return;
      const url = URL.createObjectURL(body);
      const a = document.createElement('a');
      a.href = url;
      a.download =
        attachmentName(response.headers.get('Content-Disposition')) || 'trajectory_export.zip';
      document.body.appendChild(a);
      a.click();
      document.body.removeChild(a);
      URL.revokeObjectURL(url);

      trackTrajectoryExported({ runCount: selectedIndices.size });
      onClose();
    } catch (err) {
      if (signal.aborted) return;
      setError(err instanceof Error ? err.message : 'Export failed');
    } finally {
      if (!signal.aborted) setExporting(false);
    }
  };

  return (
    <Modal isOpen={isOpen} onClose={onClose} contentClassName="max-w-lg">
      <div className="flex flex-col">
        {/* Header */}
        <div className="mb-4">
          <h2 className="font-bold text-neutral-900 text-xl dark:text-white">Export Trajectory</h2>
          {chatTitle && (
            <p className="mt-1 text-neutral-600 text-sm dark:text-neutral-400">{chatTitle}</p>
          )}
        </div>

        {/* Content */}
        {loading ? (
          <div className="flex items-center justify-center py-8">
            <Loader2 className="h-6 w-6 animate-spin text-neutral-500" />
            <span className="ml-2 text-neutral-500">Loading runs...</span>
          </div>
        ) : error ? (
          <div className="rounded-md bg-red-50 p-4 text-red-600 text-sm dark:bg-red-900/20 dark:text-red-400">
            {error}
          </div>
        ) : runs.length === 0 ? (
          <div className="py-8 text-center text-neutral-500">
            No runs found in this chat session.
          </div>
        ) : (
          <>
            <p className="mb-3 text-neutral-600 text-sm dark:text-neutral-400">
              Select runs to export:
            </p>

            {/* Run list */}
            <div className="max-h-64 space-y-2 overflow-y-auto rounded-md border border-neutral-200 p-2 dark:border-neutral-700">
              {runs.map((run) => (
                <label
                  key={run.index}
                  className="flex cursor-pointer items-start gap-3 rounded-md p-2 transition-colors hover:bg-neutral-50 dark:hover:bg-neutral-700/50"
                >
                  <input
                    type="checkbox"
                    checked={selectedIndices.has(run.index)}
                    onChange={() => toggleRun(run.index)}
                    className="mt-1 h-4 w-4 rounded border-neutral-300 text-blue-600 focus:ring-blue-500 dark:border-neutral-600"
                  />
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center gap-2">
                      <span className="font-medium text-neutral-900 text-sm dark:text-white">
                        Run {run.index + 1}
                      </span>
                      {run.isEmpty && (
                        <span className="rounded bg-neutral-100 px-1.5 py-0.5 text-neutral-500 text-xs dark:bg-neutral-700 dark:text-neutral-400">
                          Empty
                        </span>
                      )}
                    </div>
                    <p className="mt-0.5 truncate text-neutral-600 text-sm dark:text-neutral-400">
                      {run.userPromptPreview || '[No prompt]'}
                    </p>
                    <div className="mt-1 flex items-center gap-3 text-neutral-500 text-xs dark:text-neutral-500">
                      <span className="flex items-center gap-1">
                        <MousePointerClick className="h-3 w-3" />
                        {run.actionCount} actions
                      </span>
                      <span className="flex items-center gap-1">
                        <ImageIcon className="h-3 w-3" />
                        {run.screenshotCount} screenshots
                      </span>
                    </div>
                  </div>
                </label>
              ))}
            </div>

            {/* Selection controls */}
            <div className="mt-3 flex gap-2">
              <button
                type="button"
                onClick={selectAll}
                className="text-blue-600 text-sm hover:underline dark:text-blue-400"
              >
                Select All
              </button>
              <span className="text-neutral-300 dark:text-neutral-600">|</span>
              <button
                type="button"
                onClick={deselectAll}
                className="text-blue-600 text-sm hover:underline dark:text-blue-400"
              >
                Deselect All
              </button>
              <span className="ml-auto text-neutral-500 text-sm">
                {selectedIndices.size} of {runs.length} selected
              </span>
            </div>
          </>
        )}

        {/* Footer */}
        <div className="mt-6 flex justify-end gap-3">
          <Button variant="outline" onClick={onClose} disabled={exporting}>
            Cancel
          </Button>
          <Button
            onClick={handleExport}
            disabled={loading || exporting || selectedIndices.size === 0}
          >
            {exporting ? (
              <>
                <Loader2 className="h-4 w-4 animate-spin" />
                Exporting...
              </>
            ) : (
              <>
                <Download className="h-4 w-4" />
                Export ZIP
              </>
            )}
          </Button>
        </div>
      </div>
    </Modal>
  );
}

// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { MonitorIcon } from "lucide-react";
import { useMemo, useState, type ReactNode } from "react";

import { useSession, useThisMachine, type SpaceFact, type SpaceThread } from "@/bridge";
import { useDesktopSwitch } from "@/components/desktop-switch";
import { SpaceCall } from "@/components/space-thread/space-call";
import { Button } from "@/components/ui/button";
import { thisComputerText } from "@/lib/host-labels";
import { cn } from "@/lib/utils";

/** The row's thread on a daemon that has none: empty, read-only in effect. */
const EMPTY: SpaceThread = {
  status: "ready",
  items: [],
  entries: [],
  members: [],
  shares: [],
  live: [],
  me: "me",
  role: null,
  error: null,
  hasMoreBefore: false,
  loadEarlier: async () => {},
  post: async () => null,
  answer: async () => {},
  setRights: async () => {},
  removeAgent: null,
};

/** Said when a message is written while the desktop is not shared, and kept in the box. */
export const NOT_SHARING_CHAT = "Share this desktop to chat here.";
/** Said when a message is written while the host service is stopped, and kept in the box. */
export const SERVICE_STOPPED_CHAT = "Restart the host service to chat here.";

/**
 * The stage of This Mac's desktop page. It is never a stream (the screen in front of you would only
 * mirror itself): while the desktop is not shared it says so, with one button that turns sharing on;
 * while the host service is stopped it says so and offers Restart service instead of flipping the
 * desktop switch off; while it is shared, it says that instead. `nudge` lights it when someone
 * writes without sharing.
 */
export function DesktopStage({ shared, serviceStopped = false, nudge }: { shared: boolean; serviceStopped?: boolean; nudge?: boolean }) {
  const { toggle, busy, flip } = useDesktopSwitch();
  const { data: session } = useSession();
  const host = useThisMachine(session?.identity ?? null);
  const here = thisComputerText();
  const mode = serviceStopped ? "stopped" : shared ? "shared" : "off";
  return (
    <div
      data-this-mac-desktop={mode}
      data-nudge={nudge ? "" : undefined}
      className={cn("flex h-full min-h-48 flex-col items-center justify-center gap-3 rounded-lg bg-tile px-6 text-center", nudge && "ring-2 ring-brand")}
    >
      <MonitorIcon className="size-6 text-muted-foreground/50" aria-hidden />
      <div>
        <h2 className="text-[15px] font-semibold">
          {serviceStopped ? "Host service stopped" : shared ? "You're sharing your desktop as a Space" : "You aren't sharing your desktop as a Space"}
        </h2>
        <p className="mt-1 text-[13px] text-muted-foreground">
          {serviceStopped
            ? `The Cua service isn't running, so your other computers can't reach ${here}.`
            : shared
              ? "Shared. Open it from another computer to see it."
              : `Turn this on to see and control the screen of ${here} from your other machines.`}
        </p>
      </div>
      {serviceStopped ? (
        <>
          <Button variant="default" disabled={host.busy} onClick={() => void host.run("resume-sharing").catch(() => {})} data-desktop-restart-button="">
            Restart service
          </Button>
          {host.error ? <p className="text-xs text-destructive">{host.error.message}</p> : null}
        </>
      ) : toggle ? (
        <Button variant={shared ? "outline" : "default"} disabled={!toggle.editable || !toggle.enabled || busy} onClick={flip} data-desktop-share-button="">
          {shared ? "Stop sharing" : "Share this desktop"}
        </Button>
      ) : null}
    </div>
  );
}

/**
 * This Mac's desktop row opened: a Space's page as any other (the header, the thread with its composer,
 * the rail), with the prompt where the stream would be. The thread is the daemon's own thread of this
 * machine's desktop row (`live`): writing while the desktop is not shared lights the prompt and keeps the
 * draft; once it is shared, messages are posted to the thread as in any Space.
 */
export function ThisMacCall({
  spaceName,
  shared,
  serviceStopped = false,
  header,
  facts,
  more,
  identity,
  live,
}: {
  spaceName: string;
  shared: boolean;
  serviceStopped?: boolean;
  header: ReactNode;
  facts: readonly SpaceFact[];
  more: ReactNode;
  identity: string | null;
  /** The row's thread from the daemon; `unsupported` from a daemon that has none yet. */
  live: SpaceThread;
}) {
  const [nudge, setNudge] = useState(0);
  const noThread = live.status === "unsupported";
  const thread = useMemo<SpaceThread>(
    () => ({
      ...(noThread ? EMPTY : live),
      // Not shared or service stopped: the prompt lights up and the draft stays in the box.
      post: async (text, view) => {
        if (!shared) {
          setNudge((n) => n + 1);
          throw new Error(serviceStopped ? SERVICE_STOPPED_CHAT : NOT_SHARING_CHAT);
        }
        if (noThread) throw new Error(`Chat isn't available on ${thisComputerText()}'s own desktop yet.`);
        return live.post(text, view);
      },
    }),
    [shared, serviceStopped, live, noThread],
  );
  return (
    <SpaceCall
      spaceId="this-mac"
      spaceName={spaceName}
      identity={identity}
      header={header}
      stage={<DesktopStage shared={shared} serviceStopped={serviceStopped} nudge={nudge > 0 && !shared} key={nudge} />}
      thread={thread}
      // The composer posts straight to this thread (no summon behind it).
      creating
      facts={facts}
      more={more}
      windows={[]}
      desktop={null}
      onStream={() => {}}
    />
  );
}

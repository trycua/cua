// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { Radio } from "@base-ui/react/radio";
import { RadioGroup } from "@base-ui/react/radio-group";
import { LoaderCircleIcon, SearchIcon } from "lucide-react";
import { useEffect, useState, type ReactNode } from "react";

import { useFeatureRecorded, useTeleport, type PickerState, type TeleportMove, type TeleportSession, type TeleportStore } from "@/bridge";
import { Button } from "@/components/ui/button";
import { GroupedSection, SectionHeading } from "@/components/ui/grouped";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogPopup, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { t, useT } from "@/i18n";
import { leavesLine } from "@/lib/host-labels";
import { messageText } from "@/lib/messages";
import { Segmented } from "@/components/ui/segmented";

import { markExplained, needsExplainer, TeleportExplainer } from "./explainer";
import { TeleportGrid } from "./grid";
import { TeleportReview } from "./review";
import { TeleportSetupSheet } from "./setup-sheet";

export function moveLabel(move: TeleportMove, translate: typeof t = t): string {
  return {
    app_only: translate("teleport.move.app_only"),
    app_with_files: translate("teleport.move.app_with_files"),
    app_with_state: translate("teleport.move.app_with_state"),
  }[move];
}

/** What each move is called (the SwiftUI app's `AppTeleportMove.label`, the core's `Move::label`). */
export const MOVE_LABEL: Record<TeleportMove, string> = {
  get app_only() {
    return moveLabel("app_only");
  },
  get app_with_files() {
    return moveLabel("app_with_files");
  },
  get app_with_state() {
    return moveLabel("app_with_state");
  },
};

/**
 * "Teleport an app": pick, choose what moves, review every install, item
 * and secret, then run. The steps, the grid and the review gate are the
 * app core's (`useTeleport`); this only draws them, as the SwiftUI app's
 * `TeleportPickerSheet` does. A window dragged to the notch stays native.
 */
export default function TeleportDialog() {
  const t = useT();
  const { session, images, teleport } = useTeleport();
  useFeatureRecorded("teleport_app_picker", Boolean(session));
  const [explaining, setExplaining] = useState(false);
  const step = session?.state.step;
  useEffect(() => {
    if (step !== "consent") setExplaining(false);
  }, [step]);
  if (!session || !teleport) return null;
  /** Teleport on the review: the first time on a Mac, the explainer comes before the run (and the prompts it brings). */
  const confirm = () => {
    if (!explaining && needsExplainer()) return setExplaining(true);
    markExplained();
    void teleport.confirm();
  };
  return (
    <Dialog open onOpenChange={(open) => !open && teleport.close()}>
      <DialogPopup
        data-teleport
        data-step={session.state.step}
        className={`top-[6vh] flex w-[min(700px,calc(100vw-2rem))] flex-col ${session.setup?.open ? "h-[min(740px,88vh)]" : "h-[min(600px,84vh)]"}`}
      >
        <DialogTitle className="shrink-0 px-5 pt-4 pb-3 text-[15px] font-semibold" data-teleport-title>
          {title(session, t)}
        </DialogTitle>
        <div className="min-h-0 flex-1 overflow-y-auto">
          {explaining ? <TeleportExplainer /> : <Body session={session} teleport={teleport} images={images} />}
        </div>
        <Footer session={session} teleport={teleport} explaining={explaining} onBack={() => setExplaining(false)} onConfirm={confirm} />
      </DialogPopup>
    </Dialog>
  );
}

function title(s: TeleportSession, t: ReturnType<typeof useT>): string {
  if (s.setup?.open)
    return t("teleport.dialog.setup_title", { name: s.setup.readiness?.app_display ?? s.state.entry?.name ?? t("teleport.dialog.setup_fallback") });
  if (s.frame.review) return s.frame.review.title;
  if (s.state.entry) return s.state.entry.name;
  return t("teleport.dialog.title", { spaceName: s.spaceName });
}

function Body({ session: s, teleport, images }: { session: TeleportSession; teleport: TeleportStore; images: ReadonlyMap<string, string | null> }) {
  const t = useT();
  switch (s.state.step) {
    case "loading":
      return <Busy>{t("teleport.dialog.loading_apps")}</Busy>;
    case "planning":
      return <Busy>{t("teleport.dialog.planning")}</Busy>;
    case "pick":
      return (
        <div className="flex flex-col gap-3 px-5 pb-4">
          <Segmented
            aria-label={t("teleport.dialog.show_label")}
            className="self-start"
            value={s.tab}
            options={s.tabs.map((tab) => ({ value: tab.tab, label: <span data-teleport-tab={tab.tab}>{tab.label}</span> }))}
            onValueChange={(tab) => teleport.setTab(tab)}
          />
          <div className="relative">
            <SearchIcon className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
            <Input
              aria-label={t("teleport.dialog.search")}
              placeholder={t("teleport.dialog.search")}
              className="pl-8"
              value={s.query}
              onChange={(e) => teleport.setQuery(e.target.value)}
            />
          </div>
          {s.tab === "space" && s.remoteError ? <p className="text-xs text-muted-foreground">{s.remoteError}</p> : null}
          <TeleportGrid session={s} teleport={teleport} images={images} />
        </div>
      );
    case "options":
      return <Options state={s.state} session={s} teleport={teleport} />;
    case "consent":
      if (s.setup?.open || s.setup?.checking) return <TeleportSetupSheet setup={s.setup} teleport={teleport} />;
      return s.frame.review ? <TeleportReview review={s.frame.review} readingSites={s.readingSites} vault={s.vault} teleport={teleport} /> : null;
    case "running":
      return <Running session={s} />;
    case "done":
      return (
        <p className="px-5 py-4 text-[13px]" data-teleport-done>
          {t("teleport.dialog.done")}
        </p>
      );
    case "error":
      return (
        <p className="px-5 py-4 text-[13px] text-muted-foreground" data-teleport-error>
          {s.state.installPrompt?.message ?? s.state.error}
        </p>
      );
  }
}

function Busy({ children }: { children: ReactNode }) {
  return (
    <div className="flex h-full items-center justify-center gap-2 text-[13px] text-muted-foreground" data-teleport-busy>
      <LoaderCircleIcon className="size-4 animate-spin" /> {children}
    </div>
  );
}

/** What moves, and the signed-in state move's opt-ins (each unchecked until chosen). */
function Options({ state, session, teleport }: { state: PickerState; session: TeleportSession; teleport: TeleportStore }) {
  const t = useT();
  const moves = state.entry?.moves ?? [];
  return (
    <div className="space-y-4 px-5 pb-4">
      <section>
        <SectionHeading className="mt-0">{t("teleport.options.move")}</SectionHeading>
        <GroupedSection>
          <RadioGroup
            value={state.move ?? "app_only"}
            onValueChange={(v) => teleport.send({ type: "move", move: v as TeleportMove })}
            aria-label={t("teleport.options.move")}
          >
            {moves.map((m) => (
              <label key={m} className="flex cursor-default items-center gap-3 px-4 py-2.5 text-[13px]" data-move={m}>
                <Radio.Root
                  value={m}
                  className="flex size-4 shrink-0 items-center justify-center rounded-full border border-input bg-card shadow-xs outline-none focus-visible:ring-2 focus-visible:ring-ring/60 data-checked:border-brand data-checked:bg-brand dark:bg-input/30" // design-ok: radio control ring, not a content box
                >
                  <Radio.Indicator className="size-1.5 rounded-full bg-white" />
                </Radio.Root>
                {moveLabel(m, t)}
              </label>
            ))}
          </RadioGroup>
        </GroupedSection>
      </section>
      {session.frame.sensitive.length ? (
        <GroupedSection>
          {session.frame.sensitive.map((o) => (
            <label key={o.group} className="flex cursor-default items-start gap-3 px-4 py-2.5" data-sensitive={o.group} data-checked={o.checked || undefined}>
              <Checkbox className="mt-0.5" checked={o.checked} onCheckedChange={(value) => teleport.send({ type: "sensitive", group: o.group, value })} />
              <span className="min-w-0">
                <span className="block text-[13px]" data-sensitive-label>
                  {messageText(o.label)}
                </span>
                <span className="block text-xs text-muted-foreground" data-sensitive-detail>
                  {messageText(o.detail)}
                </span>
              </span>
            </label>
          ))}
        </GroupedSection>
      ) : null}
      {state.files.length ? (
        <GroupedSection>
          {state.files.map((f) => (
            <div key={f} className="flex items-center justify-between gap-3 px-4 py-2 text-[13px]">
              <span className="min-w-0 truncate font-mono text-xs">{f}</span>
              <Button size="sm" variant="ghost" onClick={() => teleport.send({ type: "remove-file", path: f })}>
                {t("teleport.options.remove_file")}
              </Button>
            </div>
          ))}
        </GroupedSection>
      ) : null}
    </div>
  );
}

/** The run: the bar, and under it the step it is on in words (the core's
 * `flow.status`, with bytes while they move), so the Keychain prompts that
 * come with reading a browser's cookies are expected. */
function Running({ session: s }: { session: TeleportSession }) {
  const permille = Math.round(s.frame.progress * 1000);
  return (
    <div className="px-5 py-4">
      <div
        className="h-1.5 overflow-hidden rounded-full bg-foreground/10"
        role="progressbar"
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={permille / 10}
        data-teleport-progress={permille}
      >
        <div className="h-full rounded-full bg-brand transition-[width] duration-300" style={{ width: `${permille / 10}%` }} />
      </div>
      <p className="mt-2 min-h-[2.5em] text-[13px] text-muted-foreground" data-teleport-status>
        {s.frame.status ?? "\u00a0"}
      </p>
    </div>
  );
}

function Footer({
  session: s,
  teleport,
  explaining,
  onBack,
  onConfirm,
}: {
  session: TeleportSession;
  teleport: TeleportStore;
  explaining: boolean;
  onBack: () => void;
  onConfirm: () => void;
}) {
  const t = useT();
  const step = s.state.step;
  const setup = step === "consent" && (s.setup?.open || s.setup?.checking) ? s.setup : null;
  const leaves = step === "consent" && !explaining && !setup ? leavesLine(s.frame.review?.leavesText ?? "", undefined, t) : null;
  return (
    <div /* design-ok: full-width dialog footer */ className="flex shrink-0 items-center gap-2 border-t bg-muted/60 px-5 py-3">
      {leaves ? (
        <span className="text-xs text-muted-foreground" data-review-leaves>
          {leaves}
        </span>
      ) : null}
      <span className="flex-1" />
      {step !== "done" ? (
        <Button variant="secondary" onClick={() => teleport.close()}>
          {t("teleport.dialog.cancel")}
        </Button>
      ) : null}
      {step === "pick" ? (
        <Button data-teleport-primary disabled={!s.primary.enabled} onClick={() => void teleport.activate()}>
          {s.primary.label}
        </Button>
      ) : step === "options" ? (
        <>
          <Button variant="secondary" onClick={() => teleport.send({ type: "back" })}>
            {t("teleport.dialog.back")}
          </Button>
          <Button data-teleport-plan disabled={!s.frame.canPlan} onClick={() => void teleport.plan()}>
            {t("teleport.dialog.review")}
          </Button>
        </>
      ) : setup ? (
        <>
          <Button variant="secondary" onClick={() => teleport.send({ type: "back" })}>
            {t("teleport.dialog.back")}
          </Button>
          {setup.blocked ? (
            <Button data-setup-recheck disabled={setup.checking} onClick={() => void teleport.recheckSetup()}>
              {t("teleport.dialog.check_again")}
            </Button>
          ) : (
            <Button data-setup-continue disabled={setup.checking || !setup.readiness} onClick={() => void teleport.finishSetup()}>
              {t("teleport.dialog.continue")}
            </Button>
          )}
        </>
      ) : step === "consent" ? (
        <>
          <Button variant="secondary" onClick={() => (explaining ? onBack() : teleport.send({ type: "back" }))}>
            {t("teleport.dialog.back")}
          </Button>
          <Button data-teleport-confirm disabled={!s.frame.review?.canConfirm} onClick={onConfirm}>
            {explaining ? t("teleport.dialog.continue") : t("teleport.dialog.teleport")}
          </Button>
        </>
      ) : step === "error" ? (
        <Button variant="secondary" onClick={() => teleport.send({ type: "back" })}>
          {t("teleport.dialog.back")}
        </Button>
      ) : step === "done" ? (
        <Button onClick={() => teleport.close()}>{t("teleport.dialog.done")}</Button>
      ) : null}
    </div>
  );
}

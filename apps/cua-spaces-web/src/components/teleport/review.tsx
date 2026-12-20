// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { Radio } from "@base-ui/react/radio";
import { RadioGroup } from "@base-ui/react/radio-group";
import { GlobeIcon, KeyRoundIcon, LoaderCircleIcon, SearchIcon } from "lucide-react";
import type { ReactNode } from "react";

import type { ReviewView, TeleportSession, TeleportStore } from "@/bridge";
import { Checkbox } from "@/components/ui/checkbox";
import { GroupedSection, SectionHeading } from "@/components/ui/grouped";
import { useT } from "@/i18n";
import { cn } from "@/lib/utils";
import { SavedItems } from "./saved-items";

/**
 * The consent review, as the SwiftUI app's `TeleportReview`: a browser's
 * sites with counts (the minimal default is the sites that keep a sign-in,
 * never an identity provider), the other items with what each sends, the
 * installs and caveats, and the checkboxes the core gates Teleport on. What
 * the review shows and what is sent are the core's; the SDK's approval
 * check enforces them.
 */
export function TeleportReview({
  review: r,
  readingSites,
  vault,
  teleport,
}: {
  review: ReviewView;
  readingSites: boolean;
  vault: TeleportSession["vault"];
  teleport: TeleportStore;
}) {
  const t = useT();
  const installs = r.items.filter((i) => i.kind === "install");
  const fromVault = r.source === "vault";
  return (
    <div className="space-y-4 px-5 pb-4">
      {r.offersVault ? <Source review={r} teleport={teleport} /> : null}

      {fromVault ? (
        <Group title={t("teleport.review.saved_in_keyvault")}>
          {vault ? <SavedItems view={vault.view} query={vault.query} teleport={teleport} /> : <Reading />}
        </Group>
      ) : null}

      {!fromVault && r.offersDomains ? (
        <Group title={t("teleport.review.sites")} aside={r.domains.length || r.domainQuery ? r.domainSummary : null}>
          <Sites review={r} reading={readingSites || r.needsDomains} teleport={teleport} />
        </Group>
      ) : null}

      {!fromVault && r.toggles.length ? (
        <Group title={t("teleport.review.also_sent")}>
          <>
            {r.toggles.map((item) => (
              <div key={item.key} data-review-item={item.key} data-kind={item.sensitive ? "secret" : "state"} data-sent={item.selected || undefined}>
                <label className="flex cursor-default items-start gap-3 px-4 py-2.5">
                  <Checkbox
                    className="mt-0.5"
                    aria-label={t("teleport.review.send_item", { item: item.label })}
                    checked={item.selected}
                    onCheckedChange={() => teleport.send({ type: "toggle-item", key: item.key })}
                  />
                  <span className="min-w-0 flex-1">
                    <span className="block text-[13px]" data-review-label>
                      {item.label}
                    </span>
                    {item.detail ? <span className="block truncate text-xs text-muted-foreground">{item.detail}</span> : null}
                  </span>
                  <span className="shrink-0 text-xs text-muted-foreground">
                    {item.sensitive ? t("teleport.review.secret") : item.bytes > 0 ? teleport.bytes(item.bytes) : null}
                  </span>
                </label>
              </div>
            ))}
          </>
        </Group>
      ) : null}

      {r.offersPasswords ? (
        <Group>
          <label className="flex cursor-default items-start gap-3 px-4 py-2.5">
            <Checkbox
              className="mt-0.5"
              data-review-passwords=""
              checked={r.includePasswords}
              onCheckedChange={(value) => teleport.send({ type: "toggle-passwords", value })}
            />
            <span className="min-w-0 flex-1">
              <span className="block text-[13px]">{r.passwordsLabel}</span>
              <span className="block text-xs text-muted-foreground">{t("teleport.review.passwords_hint")}</span>
            </span>
            {r.includePasswords && r.passwordSummary ? (
              <span className="shrink-0 text-xs text-muted-foreground tabular-nums" data-review-passwords-summary>
                {r.passwordSummary}
              </span>
            ) : null}
          </label>
          {/* The picker only where the Keyvault keeps the choice (the core lists rows then). */}
          {r.includePasswords && r.passwordSummary ? <Passwords review={r} teleport={teleport} /> : null}
        </Group>
      ) : null}

      {r.steps.length ? (
        <Group title={t("teleport.review.what_happens")}>
          <>
            {r.steps.map((s, i) => (
              <div key={i} className="px-4 py-2.5 text-[13px]" data-review-step={s.kind}>
                {s.summary}
              </div>
            ))}
          </>
        </Group>
      ) : null}

      {installs.length || r.warnings.length ? (
        <Group>
          <>
            {installs.map((i) => (
              <div key={i.key} className="flex items-baseline justify-between gap-4 px-4 py-2.5" data-review-item={i.key} data-kind="install">
                <span className="text-[13px]" data-review-label>
                  {i.label}
                </span>
                <span className="text-xs text-muted-foreground">{i.detail}</span>
              </div>
            ))}
            {r.warnings.map((w) => (
              <div key={w} className="px-4 py-2.5 text-xs text-muted-foreground" data-review-warning>
                {w}
              </div>
            ))}
          </>
        </Group>
      ) : null}

      {r.needsAcknowledgement || (r.offersSaveToKeyvault && r.source === "live") || r.needsRelayPlaintextAcknowledgement ? (
        <div className="space-y-2.5 px-1">
          {r.needsAcknowledgement ? (
            <Gate data="ack" checked={r.acknowledged} onChange={(value) => teleport.send({ type: "acknowledge", value })}>
              {t("teleport.review.send_secrets")}
            </Gate>
          ) : null}
          {r.offersSaveToKeyvault && r.source === "live" ? (
            <Gate data="save" checked={r.saveToKeyvault} onChange={(value) => teleport.send({ type: "save-to-keyvault", value })}>
              {t("teleport.review.save_to_keyvault")}
            </Gate>
          ) : null}
          {r.needsRelayPlaintextAcknowledgement ? (
            <Gate
              data="ack-relay"
              checked={r.acknowledgedRelayPlaintext}
              onChange={(value) => teleport.send({ type: "acknowledge-relay-plaintext", value })}
              note={t("teleport.review.relay_plaintext_note")}
            >
              {t("teleport.review.send_unencrypted")}
            </Gate>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

/** Live app or saved items (`flow.review`'s labels and note). */
function Source({ review: r, teleport }: { review: ReviewView; teleport: TeleportStore }) {
  const t = useT();
  const options = [
    { value: "live", label: r.liveLabel },
    { value: "vault", label: r.vaultLabel },
  ] as const;
  return (
    <Group>
      <RadioGroup
        value={r.source}
        onValueChange={(v) => void teleport.sendFrom(v as "live" | "vault")}
        aria-label={t("teleport.review.send_from")}
        data-review-source
      >
        {options.map((o) => (
          <label key={o.value} className="flex cursor-default items-center gap-3 px-4 py-2.5 text-[13px]" data-source={o.value}>
            <Radio.Root
              value={o.value}
              className="flex size-4 shrink-0 items-center justify-center rounded-full border border-input bg-card shadow-xs outline-none focus-visible:ring-2 focus-visible:ring-ring/60 data-checked:border-brand data-checked:bg-brand dark:bg-input/30" // design-ok: radio control ring, not a content box
            >
              <Radio.Indicator className="size-1.5 rounded-full bg-white" />
            </Radio.Root>
            {o.label}
          </label>
        ))}
      </RadioGroup>
      {r.sourceNote ? (
        <p className="px-4 py-2 text-xs text-muted-foreground" data-review-source-note>
          {r.sourceNote}
        </p>
      ) : null}
    </Group>
  );
}

function Reading() {
  const t = useT();
  return (
    <p className="flex items-center gap-2 px-4 py-3 text-[13px] text-muted-foreground">
      <LoaderCircleIcon className="size-3.5 animate-spin" /> {t("teleport.review.reading_saved_items")}
    </p>
  );
}

function Group({ title, aside, children }: { title?: string; aside?: ReactNode; children: ReactNode }) {
  return (
    <section>
      {title ? (
        <SectionHeading
          className="mt-0"
          action={
            aside ? (
              <span className="text-muted-foreground tabular-nums" data-review-sites-summary>
                {aside}
              </span>
            ) : null
          }
        >
          {title}
        </SectionHeading>
      ) : null}
      <GroupedSection>{children}</GroupedSection>
    </section>
  );
}

function Gate({
  data,
  checked,
  onChange,
  note,
  children,
}: {
  data: string;
  checked: boolean;
  onChange: (v: boolean) => void;
  note?: string;
  children: ReactNode;
}) {
  return (
    <label className="flex cursor-default items-start gap-2.5" data-gate={data} data-checked={checked || undefined}>
      <Checkbox className="mt-0.5" checked={checked} onCheckedChange={onChange} />
      <span>
        <span className="block text-[13px]">{children}</span>
        {note ? <span className="block text-xs text-muted-foreground">{note}</span> : null}
      </span>
    </label>
  );
}

/** The saved passwords to pick, as the sites are: a site with how many it
 * holds (reading the app), or each saved password's site and username (from
 * the Keyvault). Never a value. */
function Passwords({ review: r, teleport }: { review: ReviewView; teleport: TeleportStore }) {
  const t = useT();
  const rows = r.passwords ?? [];
  return (
    <>
      <div className="flex items-center gap-2 px-4 py-1.5">
        <SearchIcon className="size-3.5 shrink-0 text-muted-foreground" />
        <input
          aria-label={t("teleport.review.search_passwords")}
          placeholder={t("teleport.review.search_passwords")}
          value={r.passwordQuery ?? ""}
          onChange={(e) => teleport.send({ type: "password-query", text: e.target.value })}
          className="h-7 min-w-0 flex-1 bg-transparent text-[13px] outline-none placeholder:text-muted-foreground"
        />
        <button type="button" className="text-xs text-brand hover:underline" onClick={() => teleport.send({ type: "select-shown-passwords", value: true })}>
          {t("teleport.review.select_all")}
        </button>
        <button type="button" className="text-xs text-brand hover:underline" onClick={() => teleport.send({ type: "select-shown-passwords", value: false })}>
          {t("teleport.review.select_none")}
        </button>
      </div>
      {rows.length ? (
        <div className="max-h-52 overflow-y-auto">
          {rows.map((p) => (
            <div key={p.key} data-review-password={p.key} data-selected={p.selected || undefined}>
              <label className="flex cursor-default items-center gap-2.5 px-4 py-2">
                <Checkbox
                  aria-label={t("teleport.review.send_item", { item: [p.site, p.username].filter(Boolean).join(" ") })}
                  checked={p.selected}
                  onCheckedChange={() => teleport.send({ type: "toggle-password", key: p.key })}
                />
                <KeyRoundIcon className="size-3.5 shrink-0 text-muted-foreground" />
                <span className="truncate text-[13px]">{p.site}</span>
                {p.username ? <span className="truncate text-xs text-muted-foreground">{p.username}</span> : null}
                <span className="flex-1" />
                {p.counts ? <span className="shrink-0 text-xs text-muted-foreground">{p.counts}</span> : null}
              </label>
            </div>
          ))}
        </div>
      ) : (
        <p className="px-4 py-3 text-[13px] text-muted-foreground">{t("teleport.review.no_matching_passwords")}</p>
      )}
    </>
  );
}

/** The browser's sites, with counts and a search. */
function Sites({ review: r, reading, teleport }: { review: ReviewView; reading: boolean; teleport: TeleportStore }) {
  const t = useT();
  if (reading) {
    return (
      <p className="flex items-center gap-2 px-4 py-3 text-[13px] text-muted-foreground">
        <LoaderCircleIcon className="size-3.5 animate-spin" /> {t("teleport.review.reading_sites")}
      </p>
    );
  }
  if (!r.domains.length && !r.domainQuery) {
    return <p className="px-4 py-3 text-[13px] text-muted-foreground">{t("teleport.review.no_sites")}</p>;
  }
  return (
    <>
      <div className="flex items-center gap-2 px-4 py-1.5">
        <SearchIcon className="size-3.5 shrink-0 text-muted-foreground" />
        <input
          aria-label={t("teleport.review.search_sites")}
          placeholder={t("teleport.review.search_sites")}
          value={r.domainQuery}
          onChange={(e) => teleport.send({ type: "domain-query", text: e.target.value })}
          className="h-7 min-w-0 flex-1 bg-transparent text-[13px] outline-none placeholder:text-muted-foreground"
        />
        <button type="button" className="text-xs text-brand hover:underline" onClick={() => teleport.send({ type: "select-shown-domains", value: true })}>
          {t("teleport.review.select_all")}
        </button>
        <button type="button" className="text-xs text-brand hover:underline" onClick={() => teleport.send({ type: "select-shown-domains", value: false })}>
          {t("teleport.review.select_none")}
        </button>
      </div>
      <div className="max-h-52 overflow-y-auto">
        {r.domains.map((d) => (
          <div key={d.domain} data-review-site={d.domain} data-selected={d.selected || undefined} className={cn(!d.selectable && "opacity-55")}>
            <label className="flex cursor-default items-center gap-2.5 px-4 py-2">
              <Checkbox
                aria-label={t("teleport.review.send_item", { item: d.domain })}
                checked={d.selected}
                disabled={!d.selectable}
                onCheckedChange={() => teleport.send({ type: "toggle-domain", domain: d.domain })}
              />
              <GlobeIcon className="size-3.5 shrink-0 text-muted-foreground" />
              <span className="truncate text-[13px]">{d.domain}</span>
              <span className="truncate text-xs text-muted-foreground">{d.counts}</span>
              <span className="flex-1" />
              {d.identityProvider ? (
                <span className="shrink-0 text-xs text-amber-600 dark:text-amber-400" title={t("teleport.review.identity_provider_tooltip")}>
                  {t("teleport.review.identity_provider")}
                </span>
              ) : d.signin ? (
                <span className="shrink-0 text-xs text-muted-foreground">{t("teleport.review.signs_you_in")}</span>
              ) : null}
            </label>
            {d.unavailable > 0 ? <p className="-mt-1 pr-4 pb-2 pl-[66px] text-xs text-muted-foreground/70">{d.unavailableNote}</p> : null}
          </div>
        ))}
      </div>
    </>
  );
}

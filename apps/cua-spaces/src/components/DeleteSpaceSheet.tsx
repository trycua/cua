// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import type { ReactNode } from "react";

import { useT } from "../i18n";
import type { DeleteSpaceFlow } from "../state/deleteSpace";

/** A small sheet over the notch panel; a click outside it is `onClose`. */
function NotchSheet({
  role,
  label,
  onClose,
  children,
}: {
  role: "alertdialog" | "alert";
  label?: string;
  onClose: () => void;
  children: ReactNode;
}) {
  return (
    <div
      className="teleport-backdrop"
      role="presentation"
      onClick={onClose}
      // The panel behind folds away on a press outside its controls.
      onMouseDown={(event) => event.stopPropagation()}
    >
      <section
        className="teleport-sheet"
        role={role}
        aria-modal={role === "alertdialog" ? true : undefined}
        aria-label={label}
        onClick={(event) => event.stopPropagation()}
      >
        {children}
      </section>
    </div>
  );
}

/** The notch's Delete question: the app core's words and buttons. */
export function DeleteSpaceSheet({ flow }: { flow: DeleteSpaceFlow }) {
  if (!flow.asking) return null;
  const { confirm } = flow.asking;
  return (
    <NotchSheet role="alertdialog" label={confirm.title} onClose={flow.cancel}>
      <h2 className="teleport-title">{confirm.title}</h2>
      <p className="teleport-warning">{confirm.message}</p>
      {confirm.disabledReason && <p className="teleport-hint">{confirm.disabledReason}</p>}
      <div className="teleport-actions">
        <button type="button" className="secondary-button" data-owns-enter autoFocus onClick={flow.cancel}>
          {confirm.cancelLabel}
        </button>
        {confirm.removeLabel && (
          <button type="button" className="secondary-button" data-owns-enter onClick={() => flow.confirm(true)}>
            {confirm.removeLabel}
          </button>
        )}
        <button
          type="button"
          className="primary-button danger"
          data-owns-enter
          disabled={!confirm.confirmEnabled}
          onClick={() => flow.confirm()}
        >
          {confirm.confirmLabel}
        </button>
      </div>
    </NotchSheet>
  );
}

/** Why a delete failed; it stays until dismissed. */
export function DeleteFailedSheet({ text, onClose }: { text: string; onClose: () => void }) {
  const t = useT("common");
  return (
    <NotchSheet role="alert" onClose={onClose}>
      <p className="teleport-warning">{text}</p>
      <div className="teleport-actions">
        <button type="button" className="secondary-button" data-owns-enter autoFocus onClick={onClose}>
          {t("common.action.dismiss")}
        </button>
      </div>
    </NotchSheet>
  );
}

// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { CheckIcon, CopyIcon } from "lucide-react";
import { useRef, type ComponentProps } from "react";

import { Button } from "@/components/ui/button";
import { useCopy } from "@/hooks/use-copy";
import { useT } from "@/i18n";
import { cn } from "@/lib/utils";

/**
 * A prompt the user copies into an agent: a read-only, filled text box with
 * no border and Copy inside it, the way every agent prompt in the app looks.
 * Copy writes `value` to the clipboard and says "Copied" for a moment
 * (`copied` keeps it saying so). When the clipboard refuses, the text is
 * selected instead, ready to copy by hand, which counts the same. Selecting
 * the text selects all of it.
 */
export function PromptBox({
  value,
  onCopy,
  copied: held,
  disabled,
  className,
  ...props
}: {
  value: string;
  /** After the text is on the clipboard. */
  onCopy?: () => void;
  /** Keep showing "Copied" (a sheet that then waits for the agent). */
  copied?: boolean;
  disabled?: boolean;
  className?: string;
} & Omit<ComponentProps<"textarea">, "value" | "onCopy" | "readOnly" | "className">) {
  const t = useT();
  const box = useRef<HTMLTextAreaElement | null>(null);
  const { copied: flash, copy: write, say } = useCopy(1500);
  const copied = held || flash;
  const copy = async () => {
    if (disabled) return;
    if (await write(value)) return onCopy?.();
    box.current?.focus();
    box.current?.select();
  };
  return (
    <div data-prompt-box="" className={cn("relative rounded-lg bg-muted", disabled && "opacity-60", className)}>
      <textarea
        ref={box}
        readOnly
        value={value}
        rows={1}
        onFocus={(e) => e.currentTarget.select()}
        onCopy={(e) => {
          // Copied by hand, all of it.
          if (disabled || e.currentTarget.selectionStart !== 0 || e.currentTarget.selectionEnd !== value.length) return;
          say();
          onCopy?.();
        }}
        className="block w-full resize-none bg-transparent py-2.5 pr-24 pl-3 font-sans text-[13px] leading-relaxed text-foreground outline-none [field-sizing:content] focus-visible:ring-2 focus-visible:ring-ring/60 rounded-lg"
        {...props}
      />
      <Button
        size="sm"
        variant={copied ? "ghost" : "default"}
        disabled={disabled}
        data-prompt-copy={copied ? "copied" : ""}
        onClick={() => void copy()}
        className="absolute top-1.5 right-1.5"
      >
        {copied ? <CheckIcon className="size-3.5" /> : <CopyIcon className="size-3.5" />}
        {copied ? t("shell.toast.copied") : t("shell.toast.copy")}
      </Button>
    </div>
  );
}

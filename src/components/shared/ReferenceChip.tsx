import { useState } from "react";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import { Check, Copy } from "lucide-react";
import { cn } from "@/lib/utils";

/** How long the chip reports the copy before going quiet again. */
const COPIED_MS = 1200;

/**
 * A task's T-number, which copies on click. Feedback is a colour flash, so width never shifts the
 * title.
 * The click must not reach the row, or it collapses a multi-selection.
 * Renders a `<button>`, so it can't sit inside a card that is a button (see `MissionControl`).
 */
export function ReferenceChip({
  reference,
  className,
  icon = false,
}: {
  reference: string;
  className?: string;
  /** Show a copy/check glyph beside the reference. */
  icon?: boolean;
}) {
  const [copied, setCopied] = useState(false);
  return (
    <button
      type="button"
      data-copied={copied ? "" : undefined}
      title={`Copy ${reference}`}
      aria-label={copied ? `Copied ${reference}` : `Copy ${reference}`}
      onClick={(e) => {
        e.stopPropagation();
        void writeText(reference).then(() => {
          setCopied(true);
          window.setTimeout(() => setCopied(false), COPIED_MS);
        });
      }}
      className={cn(
        "inline-flex shrink-0 items-center gap-1 font-mono tabular-nums transition-colors duration-75",
        copied ? "text-success" : "text-content-faint hover:text-content",
        className
      )}
    >
      {reference}
      {icon && (copied ? <Check size={11} /> : <Copy size={11} />)}
    </button>
  );
}

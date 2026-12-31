import { useLayoutEffect, useRef } from "react";
import { Markdown } from "@/components/shared/Markdown";
import { splitDetails, splitRunCompletion } from "@/lib/runCompletion";

/**
 * The tall-by-default cap this box opens at, in px — what `max-h-56` was.
 * A handoff is several thousand characters, so an uncapped run turns the
 * detail pane into one long scroll with the comment log pushed off the end.
 */
const DEFAULT_HEIGHT = 224;

/** Below this a dragged-shut box has no grip left to drag back open. */
const MIN_HEIGHT = 40;

/**
 * A run's handoff in a resizable box. PIN the height on mount rather than `max-height`, which
 * clamps the UA resizer.
 * Skip the pin once there is an inline height, or live refreshes snap back a box the user dragged.
 */
export function RunResult({ children }: { children: string }) {
  const ref = useRef<HTMLDivElement>(null);
  const { text, completion } = splitRunCompletion(children);
  // The reply is what a person reads; the record under `## Details` is for
  // the next run, so it starts folded.
  const { reply, details } = splitDetails(text);

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el || el.style.height) return;
    if (el.scrollHeight > DEFAULT_HEIGHT) el.style.height = `${DEFAULT_HEIGHT}px`;
  }, [children]);

  return (
    <div
      ref={ref}
      // Opts out of custom scrollbars, which would replace the macOS resize grip (see
      // globals.css).
      data-resizable
      style={{ minHeight: MIN_HEIGHT }}
      className="mt-1.5 resize-y overflow-y-auto"
    >
      {completion && completion.remaining.length > 0 && (
        <div className="mb-2 rounded border border-warning/20 bg-warning/5 px-2 py-1.5 text-[11px]">
          <p className="font-medium text-warning">Still needed</p>
          <ul className="mt-1 list-disc space-y-0.5 pl-4 text-content-secondary">
            {completion.remaining.map((item, index) => <li key={index}>{item}</li>)}
          </ul>
        </div>
      )}
      {completion?.question && (
        <div className="mb-2 rounded border border-accent/25 bg-accent/5 px-2 py-1.5 text-[11px]">
          <p className="font-medium text-content">{completion.question.text}</p>
          <ul className="mt-1 space-y-0.5 text-content-secondary">
            {completion.question.options.map((o, index) => (
              <li key={index}>
                <span className="font-medium text-accent">{o.label}</span>
                {o.description ? ` — ${o.description}` : ""}
              </li>
            ))}
          </ul>
        </div>
      )}
      <Markdown className="text-[11px]">{reply}</Markdown>
      {details && (
        <details className="mt-2 text-[11px]">
          <summary className="cursor-pointer text-content-muted">Details</summary>
          <Markdown className="mt-1 text-[11px]">{details}</Markdown>
        </details>
      )}
      {completion && completion.verified.length > 0 && (
        <details className="mt-2 text-[11px] text-content-secondary">
          <summary className="cursor-pointer text-content-muted">Evidence reported</summary>
          <ul className="mt-1 list-disc space-y-0.5 pl-4">
            {completion.verified.map((item, index) => <li key={index}>{item}</li>)}
          </ul>
        </details>
      )}
    </div>
  );
}

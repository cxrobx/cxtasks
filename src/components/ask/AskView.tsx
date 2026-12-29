import { useEffect, useRef, type ReactNode } from "react";
import {
  ArrowUp,
  CornerUpLeft,
  Eye,
  MessageCircleQuestion,
  MessageSquareText,
  MessagesSquare,
  Pencil,
  Terminal,
  X,
} from "lucide-react";

import { AskTurnView } from "@/components/ask/AskTurn";
import { formatShortId } from "@/lib/format";
import type { ToolTier } from "@/lib/tauri";
import { cn } from "@/lib/utils";
import { turnTask, useAskStore } from "@/stores/askStore";
import type { AskTurn } from "@/types/ask";

const TIERS: { tier: ToolTier; label: string; icon: typeof Eye; caption: string }[] = [
  { tier: "read-only", label: "Read only", icon: Eye, caption: "Can read the repo and nothing else." },
  { tier: "shell", label: "Shell", icon: Terminal, caption: "Can run commands. A shell can write." },
  { tier: "write", label: "Write", icon: Pencil, caption: "Can edit files and run commands." },
];

/**
 * Ask: say what you want done, and read the answer where you asked.
 *
 * The iPhone's Ask tab on the Mac (2026-12-29), wording included. It takes the
 * list AND the detail pane's room, because a conversation needs neither.
 */
export function AskView() {
  const turns = useAskStore((s) => s.turns);
  const resume = useAskStore((s) => s.resume);
  const end = useRef<HTMLDivElement>(null);

  useEffect(resume, [resume]);

  // Follow the end of the list when something is asked, when a thread first
  // speaks or needs you, and when a form opens. Not on every change: an answer
  // replacing words you are reading must not move them.
  const last: AskTurn | undefined = turns[turns.length - 1];
  const moment = !last
    ? ""
    : [
        last.id,
        last.phase.kind === "running" ? (last.thread?.state === "needs_you" ? "needs" : last.thread?.reply ? "spoke" : "") : last.phase.kind,
        last.newProject != null ? "form" : "",
      ].join(":");
  useEffect(() => {
    end.current?.scrollIntoView?.({ block: "end" });
  }, [turns.length, moment]);

  return (
    <div className="flex h-full min-h-0 flex-col" data-testid="ask-view">
      <div className="min-h-0 flex-1 overflow-y-auto px-5">
        <div className="mx-auto flex min-h-full max-w-[720px] flex-col gap-7 py-5">
          {turns.length === 0 ? (
            <div className="m-auto flex max-w-[340px] flex-col items-center gap-2 pb-10 text-center">
              <MessageSquareText size={26} className="text-content-faint" />
              <p className="text-[15px] font-semibold text-content">Ask for something</p>
              <p className="text-[12.5px] leading-relaxed text-content-muted">
                Say what you want done. It gets filed against the right project, an agent picks it
                up, and the answer shows here.
              </p>
            </div>
          ) : (
            turns.map((turn) => <AskTurnView key={turn.id} turn={turn} />)
          )}
          <div ref={end} />
        </div>
      </div>
      <Composer />
    </div>
  );
}

function Composer() {
  const { draft, target, tier, inThread, turns } = useAskStore();
  const { setDraft, chooseTier, chooseThread, clearTarget, send } = useAskStore.getState();
  const field = useRef<HTMLTextAreaElement>(null);

  // Opening Ask, and pressing Reply, both mean "I am about to type".
  useEffect(() => {
    field.current?.focus();
  }, [target]);

  const about = target.kind === "request" ? undefined : turns.find((t) => t.id === target.turn);
  const task = about && turnTask(about);
  const inOpenThread = target.kind === "replying" && about?.threadRun !== undefined;
  const banner =
    target.kind === "answering" && about ? (
      <>
        <MessageCircleQuestion size={13} className="shrink-0" />
        <span className="truncate">Answering: “{about.text}”</span>
      </>
    ) : target.kind === "replying" && task ? (
      <>
        <CornerUpLeft size={13} className="shrink-0" />
        <span className="truncate">Replying to {formatShortId(task.short_id) ?? "this task"}</span>
      </>
    ) : null;

  const placeholder =
    target.kind === "answering"
      ? "Which project or repo? Type a name…"
      : target.kind === "replying"
        ? "Reply…"
        : "Ask for something…";
  const caption = inOpenThread
    ? "Goes to the same CX Code thread, which has full access."
    : inThread
      ? "Opens a CX Code thread with full access and no token or time limit."
      : TIERS.find((t) => t.tier === tier)!.caption;

  return (
    <div className="shrink-0 border-t border-border-subtle px-5 pb-4 pt-3">
      <div className="mx-auto flex max-w-[720px] flex-col gap-2">
        {!inOpenThread && (
          <div role="radiogroup" aria-label="What it may do" className="flex flex-wrap gap-1.5">
            {TIERS.map((t) => (
              <Choice
                key={t.tier}
                icon={t.icon}
                on={!inThread && tier === t.tier}
                onClick={() => chooseTier(t.tier)}
              >
                {t.label}
              </Choice>
            ))}
            <Choice icon={MessagesSquare} on={inThread} onClick={chooseThread}>
              CX Code
            </Choice>
          </div>
        )}
        {banner && (
          <div
            data-testid="ask-target"
            className="flex items-center gap-1.5 rounded-lg bg-accent/12 py-1 pl-2.5 pr-1 text-[12px] font-medium text-accent"
          >
            {banner}
            <button
              type="button"
              aria-label="Start a new request instead"
              title="Start a new request instead"
              onClick={clearTarget}
              className="ml-auto rounded p-1 hover:bg-accent/15"
            >
              <X size={12} />
            </button>
          </div>
        )}
        <div className="cx-notes flex items-end gap-2 rounded-xl border border-border bg-input p-1.5 pl-3">
          {/* Sized by an invisible copy of the text in the same grid cell. */}
          <div className="grid max-h-40 min-w-0 flex-1 overflow-y-auto text-[14px] leading-[1.5]">
            <span aria-hidden className="invisible col-start-1 row-start-1 whitespace-pre-wrap break-words py-1">
              {draft + "\u200b"}
            </span>
            <textarea
              ref={field}
              rows={1}
              aria-label="Ask"
              value={draft}
              placeholder={placeholder}
              onChange={(e) => setDraft(e.target.value)}
              onKeyDown={(e) => {
                if (e.key !== "Enter" || e.shiftKey || e.nativeEvent.isComposing) return;
                e.preventDefault();
                void send();
              }}
              className="cx-bare-input col-start-1 row-start-1 w-full resize-none overflow-hidden bg-transparent py-1 text-content placeholder:text-content-faint"
            />
          </div>
          <button
            type="button"
            aria-label="Send"
            disabled={!draft.trim()}
            onClick={() => void send()}
            className="flex size-[29px] shrink-0 items-center justify-center rounded-full bg-accent text-on-accent hover:bg-accent-hover disabled:opacity-35"
          >
            <ArrowUp size={15} strokeWidth={2.4} />
          </button>
        </div>
        <p className="text-[11px] text-content-faint">{caption}</p>
      </div>
    </div>
  );
}

function Choice({
  icon: Icon,
  on,
  onClick,
  children,
}: {
  icon: typeof Eye;
  on: boolean;
  onClick: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      role="radio"
      aria-checked={on}
      onClick={onClick}
      className={cn(
        "flex items-center gap-1.5 rounded-full border px-2.5 py-1 text-[12px]",
        on
          ? "border-accent/40 bg-accent/12 font-semibold text-accent"
          : "border-border-subtle text-content-muted hover:bg-content/6 hover:text-content"
      )}
    >
      <Icon size={12} />
      {children}
    </button>
  );
}

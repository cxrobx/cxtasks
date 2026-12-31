import { useLayoutEffect, useRef, useState } from "react";
import { Markdown } from "@/components/shared/Markdown";
import { cn } from "@/lib/utils";
import { useImagePaste } from "@/hooks/useImagePaste";

/**
 * The FLOOR in px for how a long note opens (see `openingHeight`); uncapped, long briefs make the
 * pane one long scroll.
 */
const DEFAULT_HEIGHT = 260;

/** What is left visible under an opened note: the "Add images" line and the CX
 *  Code buttons, so a long brief never hides the way to start the work. */
const ROOM_BELOW = 215;

/**
 * The height a long note opens at: down to the bottom of the nearest scrolling ancestor (the PANE,
 * not the window).
 * With no scroller it opens at the floor.
 */
function openingHeight(el: HTMLElement): number {
  let scroller: HTMLElement | null = el.parentElement;
  while (scroller && !/(auto|scroll)/.test(getComputedStyle(scroller).overflowY)) {
    scroller = scroller.parentElement;
  }
  if (!scroller) return DEFAULT_HEIGHT;
  const room = Math.floor(
    scroller.getBoundingClientRect().bottom - el.getBoundingClientRect().top - ROOM_BELOW
  );
  return Math.max(DEFAULT_HEIGHT, room);
}

/** Roughly the five rows the plain textarea used to open at. */
const MIN_HEIGHT = 96;

/**
 * Notes, rendered as markdown until clicked, through the single `Markdown` surface.
 * The WRAPPER owns a *pinned* height, not the textarea, so a dragged size survives the swap (see
 * `RunResult`).
 * Every path out of edit mode must go through `leave()`, not `onBlur`: an unmounted textarea may
 * not fire blur
 * and the draft is later erased (gotcha #24).
 */
export function NotesField({
  value,
  stored,
  onChange,
  onCommit,
  onPasteImage,
}: {
  /** The live draft — owned by `TaskDetailForm` alongside every other field. */
  value: string;
  /** What is actually on the task, so `leave()` can no-op when nothing changed. */
  stored: string;
  onChange: (next: string) => void;
  onCommit: (next: string) => void;
  onPasteImage?: (quiet?: boolean) => void | Promise<unknown>;
}) {
  const imagePaste = useImagePaste(onPasteImage);
  const [editing, setEditing] = useState(false);
  const boxRef = useRef<HTMLDivElement>(null);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  /**
   * Where the pointer went down, so a resize drag ending inside the preview isn't taken as a click
   * into the editor.
   */
  const pressedAt = useRef<{ x: number; y: number } | null>(null);

  useLayoutEffect(() => {
    const el = boxRef.current;
    if (!el || el.style.height) return;
    const opening = openingHeight(el);
    if (el.scrollHeight > opening) el.style.height = `${opening}px`;
    // Only ever pins a box the user has not sized themselves — an inline height
    // is the resizer's own mark, and re-running would snap a dragged box back
    // on the next live refresh.
  }, [value, editing]);

  const enter = () => {
    const el = boxRef.current;
    // Pin the preview height before the textarea replaces it (`h-full` needs a definite parent
    // height).
    // Skip `offsetHeight` 0, which would collapse the field.
    if (el && !el.style.height && el.offsetHeight > 0) {
      el.style.height = `${el.offsetHeight}px`;
    }
    setEditing(true);
  };

  const leave = () => {
    setEditing(false);
    if (value !== stored) onCommit(value);
  };

  return (
    <div
      ref={boxRef}
      onPaste={imagePaste.onPaste}
      onKeyDown={imagePaste.onKeyDown}
      data-image-paste
      tabIndex={editing ? undefined : 0}
      // Opts out of the app's custom scrollbars, which would swap the macOS
      // grip for WebKit's boxed one — see the scrollbar block in globals.css.
      // The rule there covers `textarea` by name; this is a div.
      data-resizable
      style={{ minHeight: MIN_HEIGHT }}
      onPointerDown={(e) => (pressedAt.current = { x: e.clientX, y: e.clientY })}
      onClick={(e) => {
        if (editing) return;
        const from = pressedAt.current;
        pressedAt.current = null;
        // A drag, not a click. 4px is generous enough to survive the hand
        // wobble in a deliberate tap and far below any real resize.
        if (from && Math.hypot(e.clientX - from.x, e.clientY - from.y) > 4) return;
        // Links inside the render open in the OS browser; clicking one must not
        // also drop the render for a textarea.
        if ((e.target as HTMLElement).closest("a")) return;
        enter();
      }}
      className={cn(
        // `cx-notes` moves the focus ring to this box and takes it off the
        // textarea — see the rule in globals.css, and note that doing it with
        // a utility class instead does not work.
        "cx-notes cx-panel w-full resize-y overflow-auto px-3 py-2",
        !editing && "cursor-text"
      )}
    >
      {editing ? (
        <textarea
          ref={textareaRef}
          autoFocus
          value={value}
          onChange={(e) => onChange(e.target.value)}
          onBlur={leave}
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.preventDefault();
              //  *Escape COMMITS, it does not discard**, unlike the blocked-reason field: clicking
              // *away saves too (gotcha #16).
              // Blur rather than call `leave()`, to keep one exit path and sane focus.
              textareaRef.current?.blur();
            }
          }}
          // The wrapper is the resizable one — a second grip inside it reads as
          // a different control and drags a box that isn't the visible one.
          className="h-full w-full resize-none bg-transparent leading-relaxed text-content placeholder:text-content-faint"
          placeholder="Notes — markdown renders when you click away"
        />
      ) : value.trim() ? (
        // `reflow` + `breaks` are Notes-only, since people type here as often as agents (see the
        // props on `Markdown`).
        <Markdown className="text-content" reflow breaks>
          {value}
        </Markdown>
      ) : (
        <span className="text-content-faint">Add notes…</span>
      )}
    </div>
  );
}

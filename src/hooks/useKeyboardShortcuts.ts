import { useEffect, type RefObject } from "react";
import { focusedTasks } from "@/lib/urgency";
import { useTaskStore } from "@/stores/taskStore";
import { useUiStore } from "@/stores/uiStore";
import { useImagePaste } from "@/hooks/useImagePaste";

/** True when focus is in a field, so a bare `j` types a `j` instead of moving. */
function isTyping(target: EventTarget | null): boolean {
  const el = target as HTMLElement | null;
  if (!el) return false;
  const tag = el.tagName;
  return (
    tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || el.isContentEditable
  );
}

export function useKeyboardShortcuts(
  quickAddRef: RefObject<HTMLInputElement | HTMLTextAreaElement | null>,
  searchRef: RefObject<HTMLInputElement | null>
) {
  const imagePaste = useImagePaste((quiet) => {
    const store = useTaskStore.getState();
    const task = store.tasks.find((task) => task.id === store.selectedId);
    if (task && !task.deleted_at && !task.archived_at) return store.pasteNoteImage(task.id, quiet);
  });

  useEffect(() => {
    const eligible = (target: EventTarget | null) => !isTyping(target) &&
      !(target as HTMLElement | null)?.closest?.("[data-image-paste], [role='dialog'], [role='alertdialog']") &&
      !useUiStore.getState().settingsOpen && !useUiStore.getState().ask;
    const onKeyDown = (event: KeyboardEvent) => {
      if (eligible(event.target)) imagePaste.onKeyDown(event);
    };
    const onPaste = (event: ClipboardEvent) => {
      if (eligible(event.target)) imagePaste.onPaste(event);
    };
    window.addEventListener("keydown", onKeyDown);
    window.addEventListener("paste", onPaste);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("paste", onPaste);
    };
  }, [imagePaste.onKeyDown, imagePaste.onPaste]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const store = useTaskStore.getState();
      const typing = isTyping(e.target);

      // ⌘N / ⌘F work from anywhere, including inside a field.
      if (e.metaKey && e.key.toLowerCase() === "n") {
        e.preventDefault();
        quickAddRef.current?.focus();
        return;
      }
      if (e.metaKey && e.key.toLowerCase() === "f") {
        e.preventDefault();
        searchRef.current?.focus();
        return;
      }
      // ⌘\ hides/shows the detail pane.
      if (e.metaKey && e.key === "\\") {
        e.preventDefault();
        useUiStore.getState().toggleDetail();
        return;
      }
      if (typing) return;
      // Ask covers the list, so a bare key must not act on a row you can't see.
      // ⌘Z still works: it undoes the last thing you did, wherever you are.
      if (useUiStore.getState().ask && !(e.metaKey && e.key.toLowerCase() === "z")) return;

      // ⌘⌫ = Move to Trash, as in Finder. Keep it BELOW the `typing` guard: in a text field ⌘⌫
      // means delete to
      // line start, and above the guard it destroyed a real task. Recoverable by ⌘Z and the Trash
      // for 30 days.
      if (e.metaKey && e.key === "Backspace") {
        // The checked set wins over the focused row, as for Enter: "delete" means the ticked rows.
        if (store.checkedIds.length > 0) {
          e.preventDefault();
          void store.bulkTrash();
          return;
        }
        if (store.selectedId) {
          e.preventDefault();
          void store.trash(store.selectedId);
          return;
        }
      }

      // ⌘Z walks back through recent actions, not just the toast's. It stays below the `typing`
      // guard,
      // so ⌘Z in a text field remains the field's own undo.
      if (e.metaKey && e.key.toLowerCase() === "z") {
        if (store.undoStack.length === 0) return;
        e.preventDefault();
        void store.undoLast();
        return;
      }

      const { selectedId } = store;
      // The rows on screen: with the urgency pill pressed that is fewer.
      const tasks = focusedTasks(
        store.tasks,
        store.tripwireByTask,
        useUiStore.getState().todayFocus
      );
      const index = tasks.findIndex((t) => t.id === selectedId);

      switch (e.key) {
        case "j":
        case "ArrowDown": {
          e.preventDefault();
          const next = tasks[Math.min(index + 1, tasks.length - 1)];
          if (next) void store.select(next.id);
          break;
        }
        case "k":
        case "ArrowUp": {
          e.preventDefault();
          const prev = tasks[Math.max(index - 1, 0)];
          if (prev) void store.select(prev.id);
          break;
        }
        // `x` ticks the selected row's checkbox — the Gmail/Superhuman verb for
        // exactly this, and the only way to build a selection without a mouse.
        case "x": {
          if (!selectedId) break;
          e.preventDefault();
          store.toggleChecked(selectedId);
          break;
        }
        // Enter only — Space used to complete too, and closed tasks by accident:
        // it is the key a stray press is most likely to be, and completing is
        // the one verb here that makes a row leave the list.
        case "Enter": {
          // A checked set wins over the focused row; completing the focused one instead would be
          // silent.
          if (store.checkedIds.length > 0) {
            e.preventDefault();
            void store.bulkComplete();
            break;
          }
          if (!selectedId) break;
          e.preventDefault();
          void store.complete(selectedId);
          break;
        }
        case "0":
        case "1":
        case "2":
        case "3": {
          if (!selectedId) break;
          e.preventDefault();
          void store.patch(selectedId, { priority: Number(e.key) });
          break;
        }
        case "Escape": {
          // Escape clears the selection before the search, since clearing the query would
          // reshuffle the list under it.
          if (store.checkedIds.length > 0) {
            store.clearChecked();
            break;
          }
          // Text and chips go together: they are one filter state, and
          // clearing only the text would leave the board narrowed by chips
          // whose bar the user just backed out of.
          if (store.query || store.filters.length > 0) void store.clearSearch();
          break;
        }
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [quickAddRef, searchRef]);
}

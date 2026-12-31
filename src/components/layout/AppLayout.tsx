import { useEffect, useRef } from "react";
import { listen } from "@tauri-apps/api/event";
import { Moon, PanelRight, Radar, SquarePen, Sun } from "lucide-react";
import { FilterStrip } from "@/components/layout/FilterStrip";
import { SearchBox } from "@/components/layout/SearchBox";
import { Sidebar } from "@/components/layout/Sidebar";
import { GsdBoard } from "@/components/gsd/GsdBoard";
import { useAskStore } from "@/stores/askStore";
import { AskView } from "@/components/ask/AskView";
import { MissionControl } from "@/components/mission/MissionControl";
import { TaskList } from "@/components/tasks/TaskList";
import { TaskDetail } from "@/components/tasks/TaskDetail";
import { QuickAdd } from "@/components/tasks/QuickAdd";
import { UrgencyPill } from "@/components/tasks/UrgencyPill";
import { UndoToast } from "@/components/shared/UndoToast";
import { SettingsDialog } from "@/components/layout/SettingsDialog";
import { useKeyboardShortcuts } from "@/hooks/useKeyboardShortcuts";
import { useMcpActivity } from "@/hooks/useMcpActivity";
import { useVaultLookSync } from "@/hooks/useVaultLookSync";
import { cn } from "@/lib/utils";
import { useTaskStore } from "@/stores/taskStore";
import { resolveTheme, useUiStore } from "@/stores/uiStore";

/**
 * Detail pane width when open. One CSS value for both the grid track and the clipped inner pane
 * prevents reflow during the collapse animation.
 */
const DETAIL_WIDTH = "clamp(340px, 30vw, 420px)";

export function AppLayout() {
  const refresh = useTaskStore((s) => s.refresh);
  const loadRepos = useTaskStore((s) => s.loadRepos);
  const error = useTaskStore((s) => s.error);
  const tasks = useTaskStore((s) => s.tasks);
  const board = useTaskStore((s) => s.board);
  const view = useTaskStore((s) => s.view);
  const activeProject = useTaskStore((s) => s.activeProject);
  const ask = useUiStore((s) => s.ask);
  const asked = useAskStore((s) => s.turns.length > 0);
  // Ask takes the detail pane's room: nothing in a conversation is selected.
  const collapsed = useUiStore((s) => s.detailCollapsed) || ask;
  const toggleDetail = useUiStore((s) => s.toggleDetail);
  const mission = useUiStore((s) => s.missionControl);
  const toggleMission = useUiStore((s) => s.toggleMissionControl);
  // The PAINTED theme, not the preference: under `vault` the icon must follow
  // the palette's own mode. Subscribing to `vaultLook` is what re-renders this
  // when Obsidian flips and the preference does not change.
  const theme = useUiStore((s) => resolveTheme(s.theme, s.vaultLook));
  const toggleTheme = useUiStore((s) => s.toggleTheme);

  const quickAddRef = useRef<HTMLTextAreaElement>(null);
  const searchRef = useRef<HTMLInputElement>(null);
  useKeyboardShortcuts(quickAddRef, searchRef);
  useMcpActivity();
  // The Obsidian vault's palette, via Onyx — asked only while the theme is
  // `vault` or Settings is open. A change repaints through `setVaultLook`.
  useVaultLookSync();

  useEffect(() => {
    void refresh();
    void loadRepos();
  }, [refresh, loadRepos]);

  useEffect(() => {
    const unlisten = listen<string>("dock-action", (event) => {
      switch (event.payload) {
        case "quick-add":
          useUiStore.getState().setSettingsOpen(false);
          if (quickAddRef.current) requestAnimationFrame(() => quickAddRef.current?.focus());
          else void useTaskStore.getState().setView("today").then(() => {
            requestAnimationFrame(() => quickAddRef.current?.focus());
          });
          break;
        case "settings":
          useUiStore.getState().setSettingsOpen(true);
          break;
        case "open":
          break;
        case "today":
        case "inbox":
          useUiStore.getState().setSettingsOpen(false);
          void useTaskStore.getState().setView(event.payload);
          break;
      }
    });
    return () => { void unlisten.then((stop) => stop()); };
  }, []);

  // The GSD view renders projects, not tasks — but only at its top level.
  // Clicking a project name from the board drills into that project's task
  // list, which is a normal list and needs the normal chrome.
  const showingBoard = view === "gsd" && !activeProject;
  const heading = activeProject ?? VIEW_TITLES[view];

  // NO background on the root element below: an opaque layer under everything caps how transparent
  // any pane
  // can be. Each pane paints its own background, and the gaps are meant to be the blurred desktop.
  return (
    <div className="flex h-full flex-col text-content">
      {error && (
        // Opaque-backed: an error is the one thing that must stay readable
        // whatever the wallpaper is doing behind it.
        <div role="alert" className="bg-elevated px-3 py-1.5 text-error">
          {error}
        </div>
      )}

      {/* CRITICAL: every grid child carries `min-h-0`. Otherwise a tall pane overflows, its
          `overflow-y-auto`
          never scrolls, and content is cropped at the window's bottom. */}
      {/* The last track is `auto` to follow the detail pane's width: animating
          `grid-template-columns` snaps
          where WebKit's grid-track interpolation isn't supported. */}
      <div className="grid min-h-0 flex-1 grid-cols-[200px_minmax(260px,1fr)_auto]">
        {/* No border here: it lives on `Sidebar`'s `<nav>` over `bg-sidebar`. An alpha border on an
            element with no
            background is a hairline window to the blurred desktop. */}
        <div className="min-h-0 overflow-hidden">
          <Sidebar />
        </div>

        {/* `bg-base` lives HERE, not on the root — see the note there. This is
            the content pane, and it is the only thing that should be painting
            the content colour. */}
        <main className="flex min-h-0 min-w-0 flex-col bg-base">
          {/* `deep`, not a bare attribute: bare drags only on a direct click, leaving the heading
              and count dead.
              Buttons and inputs are excluded from dragging automatically. */}
          <header
            data-tauri-drag-region="deep"
            className="flex shrink-0 items-center gap-3 border-b border-border-subtle px-3 pb-2"
            style={{ paddingTop: "var(--titlebar-height)" }}
          >
            {/* In Mission Control the secondary slot shows the SCOPE, so "Your queue" doesn't read
                as everything. */}
            <h1 className="shrink-0 text-[15px] font-semibold">
              {ask ? "Ask" : mission ? "Mission Control" : heading}
            </h1>
            {!ask && (
              <>
                <span className="shrink-0 tabular-nums text-content-faint">
                  {mission ? heading : showingBoard ? board.length : tasks.length}
                </span>
                {view === "today" && !activeProject && !mission && <UrgencyPill />}
                <SearchBox searchRef={searchRef} />
              </>
            )}
            {ask && <span className="flex-1" />}
            {ask && asked && (
              // Clears the list, not the work: every turn is a task.
              <button
                type="button"
                aria-label="New thread"
                title="New thread. The tasks stay where they are."
                onClick={() => useAskStore.getState().clear()}
                className="shrink-0 rounded-md p-1 text-content-faint transition-colors duration-75 hover:bg-content/10 hover:text-content"
              >
                <SquarePen size={14} />
              </button>
            )}

            {!ask && (
              <>
                {/* A lens, so a toolbar toggle. The active state is filled so "why is my list gone"
                    is answerable from the chrome. */}
                <button
                  type="button"
                  aria-label={mission ? "Hide Mission Control" : "Show Mission Control"}
                  aria-pressed={mission}
                  title="Mission Control — live agent runs and spend"
                  onClick={toggleMission}
                  className={cn(
                    "shrink-0 rounded-md p-1 transition-colors duration-75",
                    mission
                      ? "bg-accent/15 text-accent"
                      : "text-content-faint hover:bg-content/10 hover:text-content"
                  )}
                >
                  <Radar size={14} />
                </button>
              </>
            )}

            {/* Shows the theme you'd get by clicking, so the label carries the direction too.
                It stays in the header because it gets toggled often, unlike transparency, which
                sits behind the gear. */}
            <button
              type="button"
              aria-label={theme === "dark" ? "Switch to light mode" : "Switch to dark mode"}
              title={theme === "dark" ? "Light mode" : "Dark mode"}
              onClick={toggleTheme}
              className={cn(
                "shrink-0 rounded-md p-1 transition-colors duration-75",
                "text-content-faint hover:bg-content/10 hover:text-content"
              )}
            >
              {theme === "dark" ? <Sun size={14} /> : <Moon size={14} />}
            </button>

            {!ask && (
              <>
                {/* Sits at the far right of the header, directly above the pane it
                    opens and closes, and stays put in both states — a close button
                    inside the pane would vanish along with the way back. */}
                <button
                  type="button"
                  aria-label={collapsed ? "Show details" : "Hide details"}
                  aria-expanded={!collapsed}
                  title={`${collapsed ? "Show" : "Hide"} details (⌘\\)`}
                  onClick={toggleDetail}
                  className={cn(
                    "-mr-1 shrink-0 rounded-md p-1 transition-colors duration-75",
                    "hover:bg-content/10",
                    collapsed
                      ? "text-content-secondary"
                      : "text-content-faint hover:text-content"
                  )}
                >
                  <PanelRight size={14} />
                </button>
              </>
            )}
          </header>

          {/* Everything the list is applying, said out loud (invariant 21).
              Not on the board, which renders projects rather than tasks, and
              not under Mission Control, whose panel is not this list. */}
          {!showingBoard && !mission && !ask && <FilterStrip />}

          {/* No quick-add on the board: there is no task list to add to, and a
              capture field that files into whatever project happens to be
              selected would be a trap. */}
          {!showingBoard && !ask && (
            <div className="shrink-0">
              <QuickAdd ref={quickAddRef} />
            </div>
          )}

          <div className="min-h-0 flex-1">
            {ask ? (
              <AskView />
            ) : mission ? (
              <MissionControl />
            ) : showingBoard ? (
              <GsdBoard />
            ) : (
              <TaskList />
            )}
          </div>
        </main>

        {/* The pane keeps full width inside a clipping wrapper so fields don't reflow; the border
            goes too,
            or a 0-width pane leaves a stray line. */}
        <div
          className={cn(
            // `bg-surface` sits on the element with the border, since an alpha border over no
            // background is a hairline
            // of desktop. The border is conditional on `collapsed`, and this element still
            // contains the drag headroom.
            "min-h-0 min-w-0 overflow-hidden bg-surface transition-[width] duration-200 ease-out",
            collapsed ? "border-l-0" : "border-l border-border-subtle"
          )}
          style={{ width: collapsed ? 0 : DETAIL_WIDTH }}
        >
          {/* Traffic-light headroom lives here to cover both `TaskDetail` branches and to sit
              OUTSIDE its scroller,
              where a drag region would scroll away. */}
          {/* `bg-surface` belongs HERE, on the column holding both headroom and pane, or the
              headroom and empty state
              are raw blurred desktop. MOVE it rather than add it twice: stacked alpha composites
              denser (gotcha #22). */}
          <div
            className="flex h-full min-h-0 flex-col"
            style={{ width: DETAIL_WIDTH }}
          >
            <div
              data-tauri-drag-region="deep"
              className="shrink-0"
              style={{ height: "var(--titlebar-height)" }}
            />
            <div className="min-h-0 flex-1">
              <TaskDetail />
            </div>
          </div>
        </div>
      </div>

      {/* Fixed-position overlay, so it sits outside the grid rather than
          competing with it for space. */}
      <UndoToast />
      <SettingsDialog />
    </div>
  );
}

const VIEW_TITLES: Record<string, string> = {
  gsd: "GSD",
  inbox: "Inbox",
  today: "Today",
  waiting: "Waiting",
  in_review: "In Review",
  monitors: "Monitors",
  open: "Open",
  // Kept although no sidebar row selects it anymore — `listView` still maps
  // the GSD drill-down onto "all", and a title has to exist for that state.
  all: "All Open",
  done: "Done",
  trash: "Trash",
  archive: "Archive",
};

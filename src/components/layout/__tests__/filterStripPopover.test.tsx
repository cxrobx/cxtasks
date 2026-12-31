/**
 * Popover dismissal. Tauri's bubble-phase `mousedown` calls `stopImmediatePropagation()` in drag
 * regions
 * (gotcha #15), and the strip opens downward from a row under one.
 * `dragRegion()` IS the test: drop it and this passes against the broken version.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";

import { FilterStrip } from "@/components/layout/FilterStrip";
import { useTaskStore } from "@/stores/taskStore";

vi.mock("@/lib/tauri", () => ({
  api: {
    tasks: {
      get: vi.fn(async () => null),
      list: vi.fn(async () => []),
      search: vi.fn(async () => []),
      filter: vi.fn(async () => []),
      subtasks: vi.fn(async () => []),
      projects: vi.fn(async () => []),
      counts: vi.fn(async () => ({ inbox: 0, today: 0, upcoming: 0, in_review: 0 })),
      countdowns: vi.fn(async () => ({})),
    },
    runs: { list: vi.fn(async () => []) },
    tags: {
      list: vi.fn(async () => []),
      forTask: vi.fn(async () => []),
      byTask: vi.fn(async () => ({})),
    },
    deps: {
      blockedIds: vi.fn(async () => []),
      forTask: vi.fn(async () => ({ blocked_by: [], blocking: [], is_blocked: false })),
    },
    comments: { list: vi.fn(async () => []) },
    attachments: { list: vi.fn(async () => []) },
    sections: { list: vi.fn(async () => []) },
    projects: {
      list: vi.fn(async () => []),
      board: vi.fn(async () => []),
      repos: { list: vi.fn(async () => []) },
    },
  },
}));

/**
 * Stand-in for Tauri's `drag.js`: bubble phase on `document`, swallowing events in drag regions.
 * It also `preventDefault()`s, keeping the caret in search, so reopening can't rely on `onFocus`.
 */
function installTauriDragScript(): () => void {
  const onDown = (e: MouseEvent) => {
    const el = e.target as HTMLElement | null;
    if (el?.closest("[data-tauri-drag-region]")) {
      e.preventDefault();
      e.stopImmediatePropagation();
    }
  };
  document.addEventListener("mousedown", onDown);
  return () => document.removeEventListener("mousedown", onDown);
}

function renderStrip() {
  const view = render(
    <div>
      {/* The real header carries `deep` and sits directly above the strip —
          see AppLayout. */}
      <header data-tauri-drag-region="deep">
        <h1>Today</h1>
      </header>
      <FilterStrip />
      <main>
        <button type="button">a task row</button>
      </main>
    </div>
  );
  return { ...view, trigger: screen.getByRole("button", { name: "Filter" }) };
}

/** The pane opens on Status, so its own values are the tell. */
const popoverOpen = () => screen.queryByText("In review") !== null;

let uninstall: () => void;

beforeEach(() => {
  uninstall = installTauriDragScript();
  useTaskStore.setState({
    query: "",
    filters: [],
    allTags: [],
    projectRecords: [],
    view: "today",
    activeProject: null,
  });
});

afterEach(() => uninstall());

describe("the facet popover", () => {
  it("closes on a click in the header, which is a window drag region", () => {
    const { trigger } = renderStrip();
    fireEvent.click(trigger);
    expect(popoverOpen()).toBe(true);

    // The exact click that did nothing: the heading, inside the drag region,
    // two inches from the popover.
    fireEvent.mouseDown(screen.getByText("Today"));
    expect(popoverOpen()).toBe(false);
  });

  it("closes on a click anywhere else in the window", () => {
    const { trigger } = renderStrip();
    fireEvent.click(trigger);
    fireEvent.mouseDown(screen.getByText("a task row"));
    expect(popoverOpen()).toBe(false);
  });

  it("stays open for a click inside itself", () => {
    const { trigger } = renderStrip();
    fireEvent.click(trigger);
    fireEvent.mouseDown(screen.getByText("In review"));
    expect(popoverOpen()).toBe(true);
  });

  it("reopens on the next click on the trigger", () => {
    const { trigger } = renderStrip();
    fireEvent.click(trigger);
    fireEvent.mouseDown(screen.getByText("Today"));
    expect(popoverOpen()).toBe(false);

    fireEvent.click(trigger);
    expect(popoverOpen()).toBe(true);
  });

  /** The operator toggle is what makes a negative filter reachable at all —
   * `is not` has no other entry point in the UI. */
  it("offers is / is not on a value pane", () => {
    const { trigger } = renderStrip();
    fireEvent.click(trigger);
    expect(screen.getByRole("button", { name: "is not" })).toBeTruthy();
  });
});

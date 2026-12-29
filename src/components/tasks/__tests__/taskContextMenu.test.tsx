/**
 * The rendered right-click menu (gotcha #9).
 *
 * 1. **The menu has to OPEN.** The row lives inside Radix's trigger, so the
 *    `stopPropagation()` the native version needed in the row's own
 *    `onContextMenu` — to keep the event off ancestors — stops the event
 *    reaching the trigger, and nothing appears at all. That failure is
 *    invisible in a type check and invisible in a diff; it only shows up when
 *    something actually dispatches a `contextmenu`.
 *
 * 2. **Its one session item returns before it starts.** A task that already has
 *    a CX Code thread opens that thread; starting a second one is the task
 *    page's job, where the menu says so.
 */
import { afterEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";

import TaskContextMenu from "@/components/tasks/TaskContextMenu";
import { useTaskStore } from "@/stores/taskStore";
import type { Task } from "@/types/task";

const list = vi.hoisted(() => vi.fn());
const request = vi.hoisted(() => vi.fn(async () => Promise.reject(new Error("not in this test"))));
const openThread = vi.hoisted(() => vi.fn(async () => {}));

vi.mock("@/lib/tauri", () => ({
  api: {
    dispatch: {
      foreground: vi.fn(async () => ({ repo_path: "/tmp" })),
      prompt: vi.fn(async () => "seed"),
    },
    runs: { list },
    sessions: { request, openThread },
  },
}));

vi.mock("@tauri-apps/plugin-shell", () => ({ open: vi.fn() }));
vi.mock("@tauri-apps/plugin-clipboard-manager", () => ({ writeText: vi.fn() }));

function fixture(over: Partial<Task> = {}): Task {
  return {
    id: "t1",
    title: "Wire the retry queue",
    body: null,
    status: "todo",
    priority: 2,
    project: "acme",
    due_at: null,
    defer_until: null,
    recurrence: null,
    parent_id: null,
    sort_order: 0,
    created_at: "2026-08-01T00:00:00Z",
    updated_at: "2026-08-01T00:00:00Z",
    completed_at: null,
    repo_path: "~/clients/acme",
    prompt: null,
    bg_allowed: true,
    bg_executor: "claude",
    bg_intent: "work",
    bg_writes_allowed: false,
    bg_shell_allowed: false,
    bg_remote_allowed: false,
    run_on: null,
    archive_at: null,
    bg_mcp_servers: null,
    reminded_at: null,
    model: null,
    section_id: null,
    deleted_at: null,
    archived_at: null,
    short_id: 41,
    tripwire: null,
    tripwire_every_minutes: null,
    tripwire_on_trip: null,
    tripwire_state: null,
    tripwire_tripped_at: null,
    blocked_reason: null,
    ...over,
  };
}

function openMenu(task = fixture()) {
  render(
    <TaskContextMenu task={task}>
      <div data-testid="row">row</div>
    </TaskContextMenu>
  );
  fireEvent.contextMenu(screen.getByTestId("row"));
}

afterEach(() => {
  vi.clearAllMocks();
});

describe("the rendered right-click menu", () => {
  it("opens on contextmenu — the row must not swallow the event", async () => {
    openMenu();
    // If the row ever regains a `stopPropagation()` in its own handler, this is
    // the assertion that fails, and it fails loudly rather than silently
    // shipping a menu nobody can open.
    expect(await screen.findByText("Open in CX Code")).toBeTruthy();
  });

  it("opens the thread a task already has, and starts one only when there is none", async () => {
    useTaskStore.setState({ refresh: vi.fn(async () => {}), selectedId: null } as never);
    list.mockResolvedValueOnce([
      { id: "r1", task_id: "t1", session_id: "t3:env/thread", status: "dispatched" },
    ]);
    openMenu();
    fireEvent.click(await screen.findByText("Open in CX Code"));
    await waitFor(() => expect(openThread).toHaveBeenCalledWith("t3:env/thread"));
    expect(request).not.toHaveBeenCalled();

    list.mockResolvedValueOnce([]);
    fireEvent.contextMenu(screen.getByTestId("row"));
    fireEvent.click(await screen.findByText("Open in CX Code"));
    await waitFor(() => expect(request).toHaveBeenCalledWith("t1", "t3"));
  });

  it("sets any human status from the Status submenu, and Done goes through complete", async () => {
    const patch = vi.fn(async () => {});
    const complete = vi.fn(async () => {});
    useTaskStore.setState({ patch, complete } as never);

    openMenu();
    const trigger = (await screen.findByText("Status")).closest("[role='menuitem']") as HTMLElement;
    trigger.focus();
    fireEvent.keyDown(trigger, { key: "ArrowRight" });

    // `queued` is the runner's claim key — offering it would skip every check
    // `queue_background` runs, so it must not be here.
    expect(screen.queryByText("Queued")).toBeNull();
    const current = (await screen.findByText("To do")).closest("[role='menuitem']") as HTMLElement;
    expect(current.querySelector(".lucide-check")).toBeTruthy();

    fireEvent.click(await screen.findByText("In review"));
    await waitFor(() => expect(patch).toHaveBeenCalledWith("t1", { status: "in_review" }));
    expect(complete).not.toHaveBeenCalled();
  });

  it("routes Done through complete, so a recurring task materializes its next instance", async () => {
    const patch = vi.fn(async () => {});
    const complete = vi.fn(async () => {});
    useTaskStore.setState({ patch, complete } as never);

    openMenu();
    const trigger = (await screen.findByText("Status")).closest("[role='menuitem']") as HTMLElement;
    trigger.focus();
    fireEvent.keyDown(trigger, { key: "ArrowRight" });
    fireEvent.click(await screen.findByText("Done"));

    await waitFor(() => expect(complete).toHaveBeenCalledWith("t1"));
    expect(patch).not.toHaveBeenCalled();
  });
});

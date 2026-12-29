/**
 * Starting a task in CX Code, and getting back to it.
 *
 * What a glance at the buttons can't tell you: "stay" must not pull CX Code to
 * the front, a refusal has to say why in the machine's own words, and a request
 * for ANOTHER Mac only goes up early if this one pushes it.
 */
import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";

import { CodeSession } from "@/components/tasks/CodeSession";
import { useSessionStore } from "@/stores/sessionStore";
import { useTaskStore } from "@/stores/taskStore";
import type { Task, TaskRun } from "@/types/task";

const mocks = vi.hoisted(() => ({
  hosts: vi.fn(),
  get: vi.fn(),
  request: vi.fn(),
  openThread: vi.fn(async () => {}),
  sync: vi.fn(async () => {}),
}));

vi.mock("@/lib/tauri", () => ({
  api: {
    hosts: { list: mocks.hosts },
    runs: { get: mocks.get },
    sessions: { request: mocks.request, openThread: mocks.openThread },
    sync: { now: mocks.sync },
    dispatch: { foreground: vi.fn(), prompt: vi.fn() },
    appearance: { setNative: vi.fn(async () => {}) },
  },
}));
vi.mock("@tauri-apps/plugin-clipboard-manager", () => ({ writeText: vi.fn(async () => {}) }));

const task = { id: "t1", status: "todo", run_on: null, archived_at: null, deleted_at: null } as Task;
const THREAD = "t3:env/thread";

function mount(runs: Partial<TaskRun>[] = [], runsFor: string | null = "t1") {
  useTaskStore.setState({ runs, runsFor, selectedId: null, refresh: vi.fn(async () => {}) } as never);
  render(<CodeSession task={task} />);
}

beforeEach(() => {
  vi.clearAllMocks();
  useSessionStore.setState({ byTask: {} });
  mocks.hosts.mockResolvedValue([{ capability: { id: "mini" }, is_this_host: true }]);
  mocks.request.mockResolvedValue({
    run: { id: "r9" }, host_id: "mini", host_label: "Mac mini", message: "Requested.", warning: null,
  });
  mocks.get.mockResolvedValue({ id: "r9", status: "dispatched", session_id: THREAD });
});

describe("the CX Code block", () => {
  it("starts and stays put, or starts and shows the thread", async () => {
    mount();
    fireEvent.click(screen.getByRole("button", { name: "Start & stay" }));
    expect(await screen.findByText("Started on Mac mini")).toBeInTheDocument();
    expect(mocks.request).toHaveBeenCalledWith("t1", "t3");
    expect(mocks.openThread).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Start & open" }));
    await waitFor(() => expect(mocks.openThread).toHaveBeenCalledWith(THREAD));
  });

  it("says why the machine refused, in its own words", async () => {
    mocks.get.mockResolvedValue({ id: "r9", status: "failed", result_text: "The repo is missing on Mac mini." });
    mount();
    fireEvent.click(screen.getByRole("button", { name: "Start & open" }));
    expect(await screen.findByText("The repo is missing on Mac mini.")).toBeInTheDocument();
    expect(mocks.openThread).not.toHaveBeenCalled();
  });

  it("pushes a request meant for another machine instead of waiting for the next sync", async () => {
    mocks.hosts.mockResolvedValue([{ capability: { id: "mini" }, is_this_host: false }]);
    mount();
    fireEvent.click(screen.getByRole("button", { name: "Start & stay" }));
    await waitFor(() => expect(mocks.sync).toHaveBeenCalled());
  });

  it("returns to the newest thread", () => {
    const run = (id: string, session_id: string | null) => ({ id, task_id: "t1", session_id });
    mount([run("r3", null), run("r2", THREAD), run("r1", "t3:env/older")]);
    fireEvent.click(screen.getByRole("button", { name: "Open latest thread" }));
    expect(mocks.openThread).toHaveBeenCalledWith(THREAD);
  });

  it("does not offer to start while it is still checking for a thread", () => {
    mount([], "another-task");
    expect(screen.getByText("Checking for threads…")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Start & open" })).toBeNull();
  });
});

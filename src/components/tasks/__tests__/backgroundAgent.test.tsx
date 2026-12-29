/**
 * The executor choice, as the user actually meets it.
 *
 * These assert on rendered text and on the exact patch sent, because those are
 * the two places this feature can be wrong in a way nothing else catches: a
 * label that names the wrong agent sends work somewhere the user didn't intend,
 * and a patch that carries extra fields undoes the atomic executor switch the
 * backend performs.
 */
import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";

import { BackgroundAgentPicker } from "@/components/tasks/TaskDetail";
import { useTaskStore } from "@/stores/taskStore";
import type { BackgroundExecutor, Task } from "@/types/task";

const executorAvailable = vi.fn<(e: BackgroundExecutor) => Promise<string | null>>();

vi.mock("@/lib/tauri", () => ({
  api: {
    dispatch: {
      executorAvailable: (e: BackgroundExecutor) => executorAvailable(e),
      foreground: vi.fn(),
      prompt: vi.fn(),
    },
  },
}));

vi.mock("@tauri-apps/plugin-clipboard-manager", () => ({
  writeText: vi.fn(async () => {}),
}));

function task(overrides: Partial<Task> = {}): Task {
  return {
    id: "t1",
    title: "fix the retry",
    body: null,
    status: "todo",
    blocked_reason: null,
    priority: 3,
    project: null,
    due_at: null,
    defer_until: null,
    recurrence: null,
    parent_id: null,
    sort_order: 0,
    created_at: "2026-07-30 10:00:00",
    updated_at: "2026-07-30 10:00:00",
    completed_at: null,
    repo_path: "/tmp/repo",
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
    short_id: 42,
    tripwire: null,
    tripwire_every_minutes: null,
    tripwire_on_trip: null,
    tripwire_state: null,
    tripwire_tripped_at: null,
    ...overrides,
  };
}

const patch = vi.fn(async () => {});

beforeEach(() => {
  vi.clearAllMocks();
  executorAvailable.mockResolvedValue(null);
  useTaskStore.setState({
    patch,
    refresh: vi.fn(async () => {}),
  } as never);
});

describe("BackgroundAgentPicker", () => {
  it("offers both agents and marks the current one", () => {
    render(<BackgroundAgentPicker task={task({ bg_executor: "codex" })} />);
    const claude = screen.getByRole("radio", { name: /Claude Code/ });
    const codex = screen.getByRole("radio", { name: /Codex/ });
    expect(claude).not.toBeChecked();
    expect(codex).toBeChecked();
  });

  /**
   * **Only `bg_executor` may be in the patch.** The backend moves the enabled
   * flag between the per-executor columns and clears an incompatible model in
   * the same write. Sending `bg_allowed` or `model` alongside would either
   * fight that or split it into two writes with a visibly wrong state between
   * them.
   */
  it("sends the switch and nothing else", async () => {
    render(<BackgroundAgentPicker task={task({ bg_executor: "claude" })} />);
    fireEvent.click(screen.getByRole("radio", { name: /Codex/ }));
    await waitFor(() => expect(patch).toHaveBeenCalled());
    expect(patch).toHaveBeenCalledWith("t1", { bg_executor: "codex" });
  });

  // Re-selecting the current agent would be a no-op patch — but the backend
  // treats any executor write as a potential switch, and a same-executor write
  // must not look like one to the model-clearing rule.
  it("does not patch when the current agent is re-selected", () => {
    render(<BackgroundAgentPicker task={task({ bg_executor: "codex" })} />);
    fireEvent.click(screen.getByRole("radio", { name: /Codex/ }));
    expect(patch).not.toHaveBeenCalled();
  });

  it("warns when the selected agent is not usable", async () => {
    executorAvailable.mockResolvedValue("Codex is not logged in. Run `codex login`.");
    render(<BackgroundAgentPicker task={task({ bg_executor: "codex" })} />);
    expect(await screen.findByText(/not logged in/i)).toBeInTheDocument();
  });

  // Claude is the incumbent and is checked by the runner anyway; probing it on
  // every render would put a subprocess behind opening a task.
  it("does not probe availability for Claude", () => {
    render(<BackgroundAgentPicker task={task({ bg_executor: "claude" })} />);
    expect(executorAvailable).not.toHaveBeenCalled();
  });

  // A failed probe is not the same claim as "the agent is missing". Rendering
  // it as one would put a false warning in front of a working setup.
  it("stays quiet when the availability probe itself fails", async () => {
    executorAvailable.mockRejectedValue(new Error("ipc down"));
    render(<BackgroundAgentPicker task={task({ bg_executor: "codex" })} />);
    await waitFor(() => expect(executorAvailable).toHaveBeenCalled());
    expect(screen.queryByRole("radio", { name: /Codex/ })).toBeChecked();
    expect(screen.queryByText(/not installed|not logged in/i)).toBeNull();
  });
});

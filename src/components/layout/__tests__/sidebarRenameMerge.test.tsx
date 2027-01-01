/**
 * Renaming onto a name already in use merges the two for good, so it asks first, and a plain
 * rename never does.
 */
import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { message } from "@tauri-apps/plugin-dialog";

import { Sidebar } from "@/components/layout/Sidebar";
import { api } from "@/lib/tauri";
import { useTaskStore } from "@/stores/taskStore";
import { useUiStore } from "@/stores/uiStore";
import type { Project } from "@/types/task";

vi.mock("@/lib/tauri", () => ({
  api: {
    tags: { usage: vi.fn(async () => 0) },
    tasks: { projects: vi.fn(async () => []) },
    projects: { list: vi.fn(async () => []) },
    budget: { status: vi.fn(async () => null) },
    runner: { isInstalled: vi.fn(async () => false) },
    runs: { recent: vi.fn(async () => []) },
  },
}));

vi.mock("@tauri-apps/plugin-dialog", () => ({ message: vi.fn(async () => "Cancel") }));

function area(name: string, overrides: Partial<Project> = {}): Project {
  return {
    id: `p-${name}`,
    name,
    color: null,
    icon: null,
    sort_order: 0,
    archived: false,
    open_count: 2,
    health: null,
    kind: "area",
    parent: null,
    target_date: null,
    closed_at: null,
    ...overrides,
  };
}

const SHOWN = [area("Acme"), area("Globex")];
const renameProject = vi.fn(async () => null);
const renameTag = vi.fn(async () => null);

beforeEach(() => {
  vi.clearAllMocks();
  localStorage.clear();
  vi.mocked(api.projects.list).mockResolvedValue([
    ...SHOWN,
    area("Initech", { archived: true }),
  ]);
  vi.mocked(api.tasks.projects).mockResolvedValue([{ project: "Umbrella", open_count: 1 }]);
  useTaskStore.setState({
    projectRecords: SHOWN,
    activeProject: null,
    allTags: [
      { id: "t1", name: "billable", color: null, icon: null, open_count: 1 },
      { id: "t2", name: "paid", color: null, icon: null, open_count: 1 },
    ],
    view: "today",
    query: "",
    filters: [],
    renameProject,
    renameTag,
  } as never);
  useUiStore.setState({ areasCollapsed: false, collapsedAreas: [], tagsCollapsed: false });
});

/** Open the rename field on a row, type, and press Enter. */
function rename(row: string, to: string): HTMLElement {
  fireEvent.doubleClick(screen.getByRole("button", { name: new RegExp(`^#?${row}`) }));
  const field = screen.getByDisplayValue(row);
  fireEvent.change(field, { target: { value: to } });
  fireEvent.keyDown(field, { key: "Enter" });
  return field;
}

describe("renaming onto a name already in use", () => {
  it.each([
    ["a listed project", "globex", "Globex"],
    ["an archived one", "Initech", "Initech"],
    ["a name only tasks carry", "Umbrella", "Umbrella"],
  ])("asks before merging into %s, and Cancel changes nothing", async (_, typed, target) => {
    render(<Sidebar />);
    rename("Acme", typed);

    await waitFor(() => expect(screen.queryByDisplayValue(typed)).toBeNull());
    expect(message).toHaveBeenCalledTimes(1);
    expect(vi.mocked(message).mock.calls[0][0]).toContain(`Merge "Acme" into "${target}"?`);
    expect(renameProject).not.toHaveBeenCalled();
  });

  it("merges once when confirmed, though the dialog blurs the field", async () => {
    let answer = (_: string) => {};
    vi.mocked(message).mockReturnValueOnce(new Promise((r) => (answer = r)));
    render(<Sidebar />);
    const field = rename("Acme", "Globex");
    await waitFor(() => expect(message).toHaveBeenCalled());
    fireEvent.blur(field);
    answer("Merge");

    await waitFor(() => expect(renameProject).toHaveBeenCalledWith("Acme", "Globex"));
    await waitFor(() => expect(screen.queryByDisplayValue("Globex")).toBeNull());
    expect(message).toHaveBeenCalledTimes(1);
    expect(renameProject).toHaveBeenCalledTimes(1);
  });

  it("never puts Merge where a second Return would press it", async () => {
    render(<Sidebar />);
    rename("Acme", "Globex");

    await waitFor(() => expect(message).toHaveBeenCalled());
    // `ok` is the first button, and macOS gives Return to the first button.
    expect(vi.mocked(message).mock.calls[0][1]).toMatchObject({
      buttons: { ok: "Cancel", cancel: "Merge" },
    });
  });

  it("asks for tags too", async () => {
    render(<Sidebar />);
    rename("billable", "#Paid");

    await waitFor(() => expect(message).toHaveBeenCalledTimes(1));
    expect(renameTag).not.toHaveBeenCalled();
  });

  it("never merges when it can't tell whether the name is taken", async () => {
    vi.mocked(api.projects.list).mockRejectedValueOnce("database is locked");
    render(<Sidebar />);
    rename("Acme", "Globex");

    expect(await screen.findByText("database is locked")).toBeInTheDocument();
    expect(renameProject).not.toHaveBeenCalled();
  });
});

it.each([["Hooli"], ["ACME"]])("renames Acme to %s without asking", async (to) => {
  render(<Sidebar />);
  rename("Acme", to);

  await waitFor(() => expect(renameProject).toHaveBeenCalledWith("Acme", to));
  expect(message).not.toHaveBeenCalled();
});

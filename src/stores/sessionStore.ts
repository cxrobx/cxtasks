import { create } from "zustand";

import { isThreadRef, newestThread } from "@/lib/codeThread";
import { api } from "@/lib/tauri";
import { useTaskStore } from "@/stores/taskStore";
import { useUiStore } from "@/stores/uiStore";

/**
 * Starting a session on a task, and what came of it.
 *
 * A store rather than component state: a start takes seconds, and it has to
 * finish (and open the thread you asked for) after you have clicked to another
 * task. The right-click menu starts sessions on tasks that aren't open at all.
 *
 * The request is the phone's own verb (`request_session`), so the machine in
 * the task's Run on opens the thread and this Mac only watches the run row.
 */
export interface SessionProgress {
  /** Which button is working. `stay` starts it there, `open` also shows it. */
  busy: "stay" | "open" | "latest" | null;
  /** The machine it started on, once it has. */
  startedOn: string | null;
  note: string | null;
  problem: boolean;
}

export const IDLE: SessionProgress = { busy: null, startedOn: null, note: null, problem: false };

interface SessionState {
  byTask: Record<string, SessionProgress>;
  /** Start a new session. Resolves `false` when it didn't start. */
  start: (taskId: string, follow: boolean) => Promise<boolean>;
  /** Show a thread that already exists. */
  openThread: (taskId: string, ref: string) => Promise<void>;
  /** The right-click menu's one item: the latest thread, or a new one. */
  open: (taskId: string) => Promise<void>;
}

const POLL_MS = 1000;
/** The runner looks every 3 s, so this is several looks' worth. */
const POLLS_HERE = 20;
/** Another machine hears of it through the hub, and answers the same way. */
const POLLS_ELSEWHERE = 45;
const SYNC_EVERY = 4;

const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

const text = (e: unknown) => String(e).replace(/^Error: /, "");

/** Reload the board, and the open task's runs with it. */
async function reload(taskId: string): Promise<void> {
  const store = useTaskStore.getState();
  await store.refresh();
  if (useTaskStore.getState().selectedId === taskId) await store.select(taskId);
}

export const useSessionStore = create<SessionState>((set, get) => {
  const put = (taskId: string, next: Partial<SessionProgress>) =>
    set((s) => ({
      byTask: { ...s.byTask, [taskId]: { ...(s.byTask[taskId] ?? IDLE), ...next } },
    }));

  /** Watch the run until its thread is open, and return the thread. */
  const threadFor = async (runId: string, hostId: string): Promise<string | null> => {
    const hosts = await api.hosts.list().catch(() => []);
    const here = hosts.find((h) => h.capability.id === hostId)?.is_this_host ?? true;
    for (let i = 0; i < (here ? POLLS_HERE : POLLS_ELSEWHERE); i += 1) {
      // Nothing else sends a request for ANOTHER machine up early
      // (`sync/auto.rs` looks for runs of this one), so it is pushed here.
      if (!here && i % SYNC_EVERY === 0) await api.sync.now().catch(() => undefined);
      const run = await api.runs.get(runId);
      if (run?.status === "failed") {
        throw new Error(run.result_text ?? "The runner could not open this session.");
      }
      if (run?.status === "dispatched" && isThreadRef(run.session_id)) return run.session_id;
      await wait(POLL_MS);
    }
    return null;
  };

  return {
    byTask: {},

    async start(taskId, follow) {
      if (get().byTask[taskId]?.busy) return false;
      put(taskId, { ...IDLE, busy: follow ? "open" : "stay" });
      try {
        if (useUiStore.getState().sessionTarget === "herdr") {
          const opened = await api.dispatch.foreground(taskId);
          put(taskId, { busy: null, note: `Opened a Claude session in ${opened.repo_path}` });
          return true;
        }
        const asked = await api.sessions.request(taskId, "t3");
        put(taskId, { note: asked.warning ?? asked.message, problem: asked.warning !== null });
        const thread = await threadFor(asked.run.id, asked.host_id);
        if (thread === null) {
          put(taskId, {
            busy: null,
            problem: true,
            note:
              asked.warning ??
              `${asked.host_label} hasn't opened this yet. The thread shows here once it does.`,
          });
          return false;
        }
        put(taskId, { startedOn: asked.host_label, note: null, problem: false });
        if (follow) {
          try {
            await api.sessions.openThread(thread);
          } catch {
            put(taskId, {
              note: `Started on ${asked.host_label}, but couldn't open CX Code.`,
              problem: true,
            });
          }
        }
        put(taskId, { busy: null });
        return true;
      } catch (e) {
        put(taskId, { busy: null, startedOn: null, note: text(e), problem: true });
        return false;
      } finally {
        void reload(taskId);
      }
    },

    async openThread(taskId, ref) {
      put(taskId, { ...IDLE, busy: "latest" });
      try {
        await api.sessions.openThread(ref);
        put(taskId, IDLE);
      } catch {
        put(taskId, {
          ...IDLE,
          note: "Couldn't open the latest CX Code thread. Try again.",
          problem: true,
        });
      }
    },

    async open(taskId) {
      if (useUiStore.getState().sessionTarget === "t3") {
        const thread = newestThread(await api.runs.list(taskId).catch(() => []), taskId);
        if (thread) return get().openThread(taskId, thread);
      }
      await get().start(taskId, true);
      // The menu closes on click, so a refusal has nowhere to show unless this
      // task is the open one.
      const { note, problem } = get().byTask[taskId] ?? IDLE;
      if (problem && note && useTaskStore.getState().selectedId !== taskId) {
        useTaskStore.setState({ error: note });
      }
    },
  };
});

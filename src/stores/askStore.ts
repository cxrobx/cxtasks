import { create } from "zustand";

import { isThreadRef } from "@/lib/codeThread";
import { api, type HostEntry, type ToolTier } from "@/lib/tauri";
import { useTaskStore } from "@/stores/taskStore";
import type { AskTarget, AskTurn, IntakeResult, Places, Routing, RoutingCandidate } from "@/types/ask";
import type { BudgetStatus, Task } from "@/types/task";
import type { RunQuestion } from "@/lib/runCompletion";

/**
 * Ask, on the Mac: the iPhone's `AskViewModel`, over the same verbs.
 *
 * Every rule here is the phone's, so the two read the same way. The one that
 * differs is the machine. The phone always talks to the mini, which opened the
 * thread and can describe it (`ask_thread`). This app may be on ANOTHER Mac,
 * where that verb answers null: there the reply is read off the run row, which
 * is where the mini puts it and which syncs (`waitsForSync`).
 *
 * The list of turns is this Mac's own. The tasks, runs and threads behind it
 * are shared, as they always were.
 */
interface AskState {
  turns: AskTurn[];
  draft: string;
  target: AskTarget;
  tier: ToolTier;
  /** The next new request opens a CX Code thread. Remembered; the tier isn't,
   *  because Write should be chosen each time. */
  inThread: boolean;
  places: Places | null;
  setDraft: (draft: string) => void;
  chooseTier: (tier: ToolTier) => void;
  chooseThread: () => void;
  /** The ✕ on the banner: the next message is a new request. */
  clearTarget: () => void;
  replyTo: (turn: string) => void;
  send: () => Promise<void>;
  choose: (turn: string, candidate: RoutingCandidate) => Promise<void>;
  openNewProject: (turn: string) => Promise<void>;
  cancelNewProject: (turn: string) => void;
  createProject: (turn: string, name: string, repo: string | null) => Promise<void>;
  pickOption: (turn: string, question: RunQuestion, label: string) => Promise<void>;
  /** Empty the list. The tasks stay where they are. */
  clear: () => void;
  /** Pick up what was still going when the app last closed. */
  resume: () => void;
}

const KEY = "cxtasks.ask";
/** A working surface, not an archive: the board has the history. */
const KEEP = 40;
/** Looks before "opening" stops being the likely explanation. */
const PATIENT_LOOKS = 10;
const SYNC_EVERY = 3;

interface Place {
  project?: string;
  repo_path?: string;
}

type Step = "waiting" | "running" | "over";

/** 3 s, easing out to 20 s: what a queued task is worth asking about. */
export const backoff = (n: number) => Math.min(20_000, 3000 * 1.4 ** Math.max(0, n - 1));

const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
const message = (e: unknown) => String(e).replace(/^(Error|Invalid input): /, "");
const placed = (r: Routing) => r.pick !== null || r.repo !== null;

/** A short answer is probably the name itself; a sentence is not. */
export function suggestedName(text: string): string {
  const name = text.trim().replace(/^[\p{P}\s]+|[\p{P}\s]+$/gu, "");
  if (!name || name.split(/\s+/).length > 4) return "";
  return name[0].toUpperCase() + name.slice(1);
}

/** Why a queued request hasn't started, in one sentence, hardest block first. */
export function waitReason(task: Task, budget: BudgetStatus | null, hosts: HostEntry[]): string {
  const host =
    hosts.find((h) => h.capability.id === task.run_on) ??
    hosts.find((h) => h.capability.takes_unassigned);
  const on = host ? `Queued on ${host.capability.label}` : "Queued";
  if (budget?.paused) return `${on}. Background runs are paused; it starts when they resume.`;
  if (host && !host.alive) return `${on}, which hasn't checked in lately. It starts when it's back.`;
  if (budget) {
    const cap = budget.settings.daily_token_cap;
    if (cap > 0 && budget.total_tokens_today >= cap) {
      return `${on}. Today's token budget is spent, so it waits for the next window.`;
    }
    const slots = budget.settings.max_concurrent;
    if (slots > 0 && budget.running >= slots) return `${on}, behind ${budget.running} running.`;
  }
  return `${on}. It usually starts within a minute or two.`;
}

type Saved = Pick<AskState, "turns" | "target" | "inThread">;

function load(): Saved {
  try {
    const saved = JSON.parse(localStorage.getItem(KEY) ?? "null") as Saved | null;
    if (saved && Array.isArray(saved.turns)) return saved;
  } catch {
    // A list that can't be read is an empty one; the tasks are all still there.
  }
  return { turns: [], target: { kind: "request" }, inThread: false };
}

export function turnTask(turn: AskTurn): Task | null {
  return "result" in turn.phase ? turn.phase.result.task : null;
}

export const useAskStore = create<AskState>((set, get) => {
  /** Turns with a watch alive, so resuming never starts a second one. */
  const watching = new Set<string>();
  /** Looks in a row that learned nothing, per turn. Never stored. */
  const looks = new Map<string, number>();
  const waitCheckedAt = new Map<string, number>();

  const find = (id: string) => get().turns.find((t) => t.id === id);
  const isLast = (id: string) => get().turns.slice(-1)[0]?.id === id;
  const edit = (id: string, next: Partial<AskTurn>) =>
    set((s) => ({ turns: s.turns.map((t) => (t.id === id ? { ...t, ...next } : t)) }));

  const hostsNow = () => api.hosts.list().catch(() => [] as HostEntry[]);

  function finish(id: string, result: IntakeResult, text: string | null) {
    edit(id, { phase: { kind: "finished", result, text }, wait: null });
    // The next message continues this task, but only while this is still the end
    // of the list and nothing else has the composer.
    if (isLast(id) && get().target.kind === "request") {
      set({ target: { kind: "replying", turn: id } });
    }
    void useTaskStore.getState().refresh();
  }

  async function file(
    id: string,
    place: Place,
    follow?: { task: string; continueRun?: string }
  ) {
    const start = find(id);
    if (!start) return;
    // What to put back if this fails: a failed ANSWER must leave the question
    // standing, or one bad pick costs the request.
    const previous = start.phase;
    edit(id, { phase: { kind: "sending" } });
    try {
      const result = await api.ask.send({
        text: start.text,
        id,
        ...place,
        follow_up_of: follow?.task,
        arm: true,
        ...(start.toThread
          ? { run_in: "t3" as const, continue_run: follow?.continueRun }
          : { tier: start.tier }),
      });
      edit(id, { notice: null, newProject: null, threadRun: result.session?.run.id });
      void useTaskStore.getState().refresh();
      const started = result.queued !== null || Boolean(result.session);
      const asking = !started && result.held !== null && !placed(result.routing);
      const target = get().target;
      if (!asking && target.kind === "answering" && target.turn === id) {
        set({ target: { kind: "request" } });
      }
      if (started) {
        edit(id, { phase: { kind: "running", result }, wait: result.session?.warning ?? null });
        void watch(id);
      } else if (asking) {
        edit(id, { phase: { kind: "needsProject", result, routing: result.routing } });
        if (isLast(id)) set({ target: { kind: "answering", turn: id } });
        // Only now, when you are already being asked: a judge may know better
        // than the names did. It can only add choices, so a failure is nothing.
        const judged = await api.ask.route(start.text).catch(() => null);
        const now = find(id);
        if (judged && now?.phase.kind === "needsProject") {
          edit(id, { phase: { ...now.phase, routing: judged.routing } });
        }
      } else if (result.held !== null) {
        edit(id, { phase: { kind: "notRun", result, why: result.held } });
      } else {
        edit(id, { phase: { kind: "filed", result } });
      }
    } catch (e) {
      if (previous.kind === "needsProject") edit(id, { phase: previous, notice: message(e) });
      else edit(id, { phase: { kind: "failed", message: message(e) } });
    }
  }

  async function watch(id: string) {
    if (watching.has(id)) return;
    watching.add(id);
    let waited = 0;
    let n = 0;
    try {
      for (;;) {
        const step = await look(id, n);
        n += 1;
        if (step === "over") return;
        waited = step === "running" ? 0 : waited + 1;
        await wait(step === "running" ? 2000 : backoff(waited));
      }
    } finally {
      watching.delete(id);
      looks.delete(id);
    }
  }

  async function look(id: string, n: number): Promise<Step> {
    const turn = find(id);
    if (turn?.phase.kind !== "running") return "over";
    const { result } = turn.phase;
    const hosts = await hostsNow();
    const task = result.task;
    const hostId =
      result.session?.host_id ??
      task.run_on ??
      hosts.find((h) => h.capability.takes_unassigned)?.capability.id;
    const host = hosts.find((h) => h.capability.id === hostId);
    const elsewhere = host !== undefined && !host.is_this_host;
    // Another Mac hears of this, and answers, only through sync.
    if (elsewhere && n % SYNC_EVERY === 0) await api.sync.now().catch(() => undefined);
    try {
      return turn.threadRun
        ? await lookAtThread(id, turn.threadRun, elsewhere ? host.capability.label : null)
        : await lookAtRun(id, result, hosts);
    } catch {
      // A failed look is not an answer.
      return "waiting";
    }
  }

  async function lookAtRun(id: string, result: IntakeResult, hosts: HostEntry[]): Promise<Step> {
    const runs = await api.runs.list(result.task.id);
    const turn = find(id);
    if (turn?.phase.kind !== "running") return "over";
    // A CX Code thread on the same task isn't the background run this waits for.
    const run = runs.find((r) => r.mode !== "foreground" && !turn.ignoreRuns.includes(r.id));
    if (run) {
      edit(id, { run, wait: null });
      if (run.status === "running" || run.status === "requested") return "running";
      finish(id, result, run.result_text);
      return "over";
    }
    if (turn.wait && Date.now() - (waitCheckedAt.get(id) ?? 0) < 30_000) return "waiting";
    const [task, budget] = await Promise.all([
      api.tasks.get(result.task.id).catch(() => null),
      api.budget.status().catch(() => null),
    ]);
    if (find(id)?.phase.kind !== "running") return "over";
    waitCheckedAt.set(id, Date.now());
    if (task && task.status !== "queued" && task.status !== "in_progress") {
      // It left the queue some other way, so nothing will ever claim it.
      edit(id, {
        phase:
          task.status === "done"
            ? { kind: "finished", result, text: null }
            : { kind: "notRun", result, why: "It left the queue without running, so nothing will pick it up." },
      });
      return "over";
    }
    edit(id, { wait: waitReason(task ?? result.task, budget, hosts) });
    return "waiting";
  }

  /** One look at a message in a CX Code thread. `label` names the Mac that has
   *  it, when that isn't this one. */
  async function lookAtThread(id: string, runId: string, label: string | null): Promise<Step> {
    const run = await api.runs.get(runId);
    const thread = label === null ? await api.ask.thread(runId).catch(() => null) : null;
    const turn = find(id);
    if (turn?.phase.kind !== "running") return "over";
    const { result } = turn.phase;
    if (!run) return "waiting";
    const sessionRef = isThreadRef(run.session_id) ? run.session_id! : turn.sessionRef;
    edit(id, { run, sessionRef, ...(thread ? { thread } : {}) });
    const empty = () => {
      const count = (looks.get(id) ?? 0) + 1;
      looks.set(id, count);
      return count;
    };

    if (run.status === "requested") {
      if (empty() >= PATIENT_LOOKS) {
        edit(id, { wait: `${label ?? "This Mac"} hasn't opened it yet. It may be asleep or busy.` });
      }
      return "waiting";
    }
    // Refused, lapsed or failed to open: the row has the reason.
    if (run.status !== "dispatched") {
      finish(id, result, run.result_text);
      return "over";
    }
    if (label !== null) {
      if (run.result_text) {
        finish(id, result, run.result_text);
        return "over";
      }
      edit(id, { wait: `Working in CX Code on ${label}. The reply shows here when it's done.` });
      return "waiting";
    }
    edit(id, { wait: null });
    if (!thread) {
      // The record lands a moment after the claim, and the link not until CX
      // Code answers, which can take a minute.
      if (empty() < (sessionRef ? 3 : PATIENT_LOOKS)) return "waiting";
      finish(
        id,
        result,
        run.result_text ??
          (sessionRef
            ? null
            : "This Mac started opening it and never said how it went. Look for it in CX Code before sending it again.")
      );
      return "over";
    }
    looks.delete(id);
    if (thread.state === "needs_you") return "waiting";
    if (thread.state === "working") return "running";
    finish(id, result, thread.reply ?? thread.error ?? run.result_text);
    return "over";
  }

  function add(text: string, more: Partial<AskTurn> = {}): string {
    const id = crypto.randomUUID();
    const { inThread, tier } = get();
    const turn: AskTurn = {
      id, text, replies: [], phase: { kind: "sending" }, ignoreRuns: [],
      toThread: inThread, tier, ...more,
    };
    set((s) => ({ turns: [...s.turns, turn], target: { kind: "request" } }));
    return id;
  }

  /** The next thing said on a task: a comment on it, worked from where the last
   *  run stopped. */
  async function followUp(text: string, from: string) {
    const source = find(from);
    const task = source && turnTask(source);
    if (!source || !task) return void (await file(add(text), {}));
    const continueRun = source.threadRun;
    const toThread = get().inThread || continueRun !== undefined;
    const ignoreRuns = toThread
      ? []
      : (await api.runs.list(task.id).catch(() => [])).map((r) => r.id);
    const id = add(text, { continuesTask: task.id, toThread, ignoreRuns, sessionRef: source.sessionRef });
    await file(id, {}, { task: task.id, continueRun });
  }

  /** A typed answer to "which project?", read by name. */
  async function answer(text: string, id: string) {
    const turn = find(id);
    if (!turn) return;
    edit(id, { replies: [...turn.replies, text], notice: null });
    try {
      const routing = await api.ask.resolve(text);
      const now = find(id);
      if (now?.phase.kind !== "needsProject") return;
      if (routing.pick) await file(id, { project: routing.pick });
      else if (routing.repo) await file(id, { repo_path: routing.repo });
      else if (routing.candidates.length > 0) {
        edit(id, {
          phase: { ...now.phase, routing },
          notice: "That could be more than one. Pick the one you mean.",
        });
      } else {
        edit(id, {
          newProject: suggestedName(text),
          notice: "No project or repo by that name. Make it a project?",
        });
        await loadPlaces();
      }
    } catch (e) {
      edit(id, { notice: message(e) });
    }
  }

  async function loadPlaces() {
    const places = await api.ask.places().catch(() => null);
    if (places) set({ places });
  }

  return {
    ...load(),
    draft: "",
    tier: "read-only",
    places: null,

    setDraft: (draft) => set({ draft }),
    chooseTier: (tier) => set({ tier, inThread: false }),
    chooseThread: () => set({ inThread: true }),
    clearTarget: () => set({ target: { kind: "request" } }),
    replyTo: (turn) => set({ target: { kind: "replying", turn } }),

    async send() {
      const text = get().draft.trim();
      if (!text) return;
      set({ draft: "" });
      const { target } = get();
      if (target.kind === "answering" && find(target.turn)) await answer(text, target.turn);
      else if (target.kind === "replying" && find(target.turn)) await followUp(text, target.turn);
      else await file(add(text), {});
    },

    async choose(turn, c) {
      // The SAME id: the task already filed is placed, not filed again.
      await file(turn, c.kind === "repo" && c.repo_path ? { repo_path: c.repo_path } : { project: c.project });
    },

    async openNewProject(turn) {
      edit(turn, { newProject: "" });
      await loadPlaces();
    },
    cancelNewProject: (turn) => edit(turn, { newProject: null }),
    async createProject(turn, name, repo) {
      if (!name.trim()) return;
      await file(turn, { project: name.trim(), repo_path: repo ?? undefined });
    },

    async pickOption(turn, question, label) {
      if (find(turn)?.answered) return;
      edit(turn, { answered: label });
      await followUp(`${question.text} — ${label}`, turn);
    },

    clear: () => set({ turns: [], target: { kind: "request" }, draft: "" }),

    resume() {
      for (const turn of get().turns) {
        if (watching.has(turn.id)) continue;
        if (turn.phase.kind === "running") void watch(turn.id);
        else if (turn.phase.kind === "sending") {
          // A new request is safe to send again: same id, filed once. A reply
          // isn't, so it is said rather than retried.
          if (!turn.continuesTask) void file(turn.id, {});
          else {
            edit(turn.id, {
              phase: {
                kind: "failed",
                message: "The app closed before this reply was confirmed. Check the task before sending it again.",
              },
            });
          }
        }
      }
    },
  };
});

useAskStore.subscribe((s, before) => {
  if (s.turns === before.turns && s.target === before.target && s.inThread === before.inThread) return;
  const turns = s.turns.slice(-KEEP).map((t) => ({ ...t, wait: null, newProject: null }));
  try {
    localStorage.setItem(KEY, JSON.stringify({ turns, target: s.target, inThread: s.inThread }));
  } catch {
    // Full storage costs the list after a relaunch, never a request.
  }
});

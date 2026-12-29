import type { Task, TaskRun } from "@/types/task";
import type { SessionRequest, ToolTier } from "@/lib/tauri";

/** What decided where a request went. `intake::Basis`. */
export type RoutingBasis = "explicit" | "name" | "history" | "jev" | "thread";

export interface RoutingCandidate {
  /** A project's name, or a bare repo's folder name. */
  project: string;
  score: number;
  support: number;
  basis: RoutingBasis;
  /** `repo` is a folder no project owns. */
  kind: "project" | "repo";
  repo_path?: string | null;
}

/** Nothing chosen is a normal answer: the core declines rather than guessing. */
export interface Routing {
  pick: string | null;
  repo: string | null;
  basis: RoutingBasis | null;
  candidates: RoutingCandidate[];
}

export interface Assessed {
  routing: Routing;
  too_vague: boolean;
}

export interface IntakeRequest {
  text: string;
  /** Minted here, so sending twice never files twice. */
  id: string;
  project?: string;
  repo_path?: string;
  /** Continue this task instead of filing a new one. */
  follow_up_of?: string;
  arm: boolean;
  tier?: ToolTier;
  /** Opens a CX Code thread instead of a background run. */
  run_in?: "t3";
  /** The run whose thread this reply goes into. */
  continue_run?: string;
}

export interface IntakeResult {
  task: Task;
  routing: Routing;
  /** Set when a background run was queued. */
  queued: unknown | null;
  /** Set when a CX Code thread was asked for: the run to follow. */
  session?: SessionRequest | null;
  /** Why an armed request was filed without starting. */
  held: string | null;
}

/** `ask_thread::Snapshot`. */
export interface AskThread {
  run_id: string;
  session_ref: string;
  state: "working" | "needs_you" | "done" | "failed" | "stopped";
  reply: string | null;
  error: string | null;
  /** Ended with the task on hold: the reply is a question, not a result. */
  on_hold: boolean;
  /** Nobody has managed to look lately, so `state` may be old. */
  stale: boolean;
}

export interface BareRepo {
  label: string;
  path: string;
}

export interface Places {
  projects: string[];
  repos: BareRepo[];
}

export type AskPhase =
  | { kind: "sending" }
  | { kind: "running"; result: IntakeResult }
  | { kind: "needsProject"; result: IntakeResult; routing: Routing }
  | { kind: "notRun"; result: IntakeResult; why: string }
  | { kind: "filed"; result: IntakeResult }
  | { kind: "finished"; result: IntakeResult; text: string | null }
  | { kind: "failed"; message: string };

/** One thing you asked for, and what came of it. A view of a task, not a second
 *  record of one: everything durable is on the task and its runs. */
export interface AskTurn {
  id: string;
  text: string;
  /** Answers you typed to "which project?". */
  replies: string[];
  continuesTask?: string;
  phase: AskPhase;
  run?: TaskRun;
  /** Why nothing has started yet. Never stored. */
  wait?: string | null;
  /** Runs that existed when a reply was sent, so an old answer is never read as
   *  the new one. */
  ignoreRuns: string[];
  /** Non-null while the new-project form is open; the name it starts with. */
  newProject?: string | null;
  notice?: string | null;
  /** Decided when Send was pressed: placing a held request later must not run it
   *  with whatever the picker says by then, since one choice has full access. */
  toThread: boolean;
  tier: ToolTier;
  /** The run this message was given, when it is in a CX Code thread. Never "the
   *  task's latest run", which may be someone else's. */
  threadRun?: string;
  thread?: AskThread;
  sessionRef?: string;
  /** The option picked on this turn's question. */
  answered?: string;
}

/** Where the next message goes: shown above the field, with a way out. */
export type AskTarget =
  | { kind: "request" }
  | { kind: "answering"; turn: string }
  | { kind: "replying"; turn: string };

import { useState, type ReactNode } from "react";
import {
  AlertTriangle,
  ArrowUpRight,
  CheckCircle2,
  Clock,
  CornerUpLeft,
  FileCode2,
  Folder,
  Hand,
  HelpCircle,
  Inbox,
  Info,
  Loader2,
  PauseCircle,
  Plus,
  StopCircle,
  WifiOff,
  XOctagon,
} from "lucide-react";

import { Markdown } from "@/components/shared/Markdown";
import { Select } from "@/components/shared/Select";
import { RunTimeline } from "@/components/tasks/RunTimeline";
import { isThreadRef } from "@/lib/codeThread";
import { formatShortId, repoName, RUN_STATUS_LABELS } from "@/lib/format";
import { splitDetails, splitRunCompletion, type RunQuestion } from "@/lib/runCompletion";
import { api } from "@/lib/tauri";
import { cn } from "@/lib/utils";
import { turnTask, useAskStore } from "@/stores/askStore";
import { useTaskStore } from "@/stores/taskStore";
import type { AskTurn, Routing, RoutingBasis, RoutingCandidate } from "@/types/ask";
import type { Task } from "@/types/task";

const WHY: Record<RoutingBasis, string> = {
  explicit: "you picked it",
  name: "named in the request",
  history: "from similar tasks",
  jev: "best guess",
  thread: "continuing this task",
};

type Tone = "muted" | "success" | "warning" | "error";
const TONE: Record<Tone, string> = {
  muted: "text-content-muted",
  success: "text-success",
  warning: "text-warning",
  error: "text-error",
};

/** One thing you asked for, and everything that came of it. */
export function AskTurnView({ turn }: { turn: AskTurn }) {
  const { phase } = turn;
  return (
    <article className="flex flex-col gap-2.5" data-testid="ask-turn">
      <Bubble>{turn.text}</Bubble>

      {phase.kind === "sending" && (
        <Line icon={Loader2} spin>
          Filing…
        </Line>
      )}
      {phase.kind === "failed" && (
        <Line icon={AlertTriangle} tone="error">
          {phase.message}
        </Line>
      )}
      {phase.kind === "filed" && (
        <Line icon={Inbox}>Filed as {formatShortId(phase.result.task.short_id)}</Line>
      )}
      {phase.kind === "needsProject" && <WhichProject turn={turn} routing={phase.routing} />}
      {phase.kind === "notRun" && (
        <>
          <Where task={phase.result.task} basis={phase.result.routing.basis} />
          <Line icon={PauseCircle}>
            {formatShortId(phase.result.task.short_id)} is filed. {phase.why}
          </Line>
        </>
      )}
      {(phase.kind === "running" || phase.kind === "finished") && (
        <>
          <Where task={phase.result.task} basis={phase.result.routing.basis} />
          {phase.kind === "running" &&
            (turn.threadRun ? <ThreadProgress turn={turn} /> : !turn.run && (
              <Line icon={Clock}>{turn.wait ?? "Waiting for a runner…"}</Line>
            ))}
          {!turn.threadRun && turn.run && <RunTimeline key={turn.run.id} run={turn.run} />}
          {phase.kind === "finished" && <Answer turn={turn} text={phase.text} />}
          {isThreadRef(turn.sessionRef) && <ThreadActions turn={turn} />}
        </>
      )}
    </article>
  );
}

function Bubble({ children }: { children: string }) {
  return (
    <p className="ml-auto max-w-[85%] whitespace-pre-wrap break-words rounded-2xl bg-accent/14 px-3 py-2 text-[13.5px] leading-relaxed text-content">
      {children}
    </p>
  );
}

function Line({
  icon: Icon,
  tone = "muted",
  spin = false,
  children,
}: {
  icon: typeof Clock;
  tone?: Tone;
  spin?: boolean;
  children: ReactNode;
}) {
  return (
    <p role="status" className={cn("flex items-start gap-1.5 text-[12.5px] leading-snug", TONE[tone])}>
      <Icon size={13} className={cn("mt-[2px] shrink-0", spin && "animate-spin")} />
      <span>{children}</span>
    </p>
  );
}

/** Where it went and why. The way to the task itself, too. */
function Where({ task, basis }: { task: Task; basis: RoutingBasis | null }) {
  const place = task.project || (task.repo_path ? repoName(task.repo_path) : null);
  const Icon = task.project ? Folder : FileCode2;
  return (
    <button
      type="button"
      title="Show this task"
      onClick={() => void useTaskStore.getState().reveal(task.id)}
      className="flex max-w-full items-center gap-1.5 self-start rounded-full border border-border-subtle bg-content/4 px-2.5 py-1 text-[12px] text-content-secondary hover:bg-content/8 hover:text-content"
    >
      <span className="tabular-nums text-content-faint">{formatShortId(task.short_id)}</span>
      {place && (
        <>
          <Icon size={12} className="shrink-0" />
          <span className="truncate font-medium">{place}</span>
        </>
      )}
      {basis && <span className="shrink-0 text-content-faint">· {WHY[basis]}</span>}
    </button>
  );
}

function WhichProject({ turn, routing }: { turn: AskTurn; routing: Routing }) {
  const { choose, openNewProject } = useAskStore.getState();
  // Name matches and history votes arrive as separate rows; to a person they
  // are one choice each.
  const seen = new Set<string>();
  const choices = routing.candidates.filter((c) => {
    const key = `${c.kind}-${c.repo_path ?? c.project}`;
    return !seen.has(key) && seen.add(key);
  });
  const name = (c: RoutingCandidate) =>
    choices.filter((x) => x.project === c.project).length > 1 && c.repo_path
      ? c.repo_path.split("/").slice(-2).join("/")
      : c.project;
  const chip =
    "flex items-center gap-1.5 rounded-full border border-border bg-surface px-2.5 py-1 text-[12px] font-medium hover:bg-content/8";
  return (
    <>
      {turn.replies.map((r, i) => (
        <Bubble key={i}>{r}</Bubble>
      ))}
      <Line icon={HelpCircle} tone="warning">
        Which project?
      </Line>
      <div className="flex flex-wrap gap-1.5">
        <button type="button" className={cn(chip, "text-accent")} onClick={() => void openNewProject(turn.id)}>
          <Plus size={12} />
          New project
        </button>
        {choices.map((c) => (
          <button
            key={`${c.kind}-${c.repo_path ?? c.project}`}
            type="button"
            className={cn(chip, "text-content")}
            onClick={() => void choose(turn.id, c)}
          >
            {c.kind === "repo" ? <FileCode2 size={12} /> : <Folder size={12} />}
            {name(c)}
          </button>
        ))}
      </div>
      {turn.notice && <Line icon={Info}>{turn.notice}</Line>}
      {turn.newProject != null && <NewProject key={turn.newProject} turn={turn} suggestion={turn.newProject} />}
    </>
  );
}

function NewProject({ turn, suggestion }: { turn: AskTurn; suggestion: string }) {
  const repos = useAskStore((s) => s.places?.repos) ?? [];
  const { createProject, cancelNewProject } = useAskStore.getState();
  const [name, setName] = useState(suggestion);
  const [picked, setPicked] = useState<string | null>(null);
  // A folder whose name IS the project's is nearly always the one.
  const match = repos.find((r) => r.label.toLowerCase() === suggestion.toLowerCase())?.path;
  const repo = picked ?? match ?? "";
  const folder = repo && repo !== "none" ? repo : null;
  return (
    <form
      className="cx-panel flex flex-col gap-2.5 p-3"
      onSubmit={(e) => {
        e.preventDefault();
        void createProject(turn.id, name, folder);
      }}
    >
      <input
        autoFocus
        aria-label="Project name"
        placeholder="Project name"
        value={name}
        onChange={(e) => setName(e.target.value)}
        className="rounded-md border border-border bg-input px-2.5 py-1.5 text-[13px]"
      />
      <div className="flex items-center gap-2 text-[12px] text-content-muted">
        <span className="shrink-0">Folder it works in</span>
        <div className="min-w-0 flex-1">
          <Select
            aria-label="Folder it works in"
            value={folder ?? "none"}
            // Radix reports "" when the options arrive after it mounts. That is
            // not a choice, and keeping it would drop the matching folder.
            onValueChange={(v) => v && setPicked(v)}
            options={[{ value: "none", label: "None" }, ...repos.map((r) => ({ value: r.path, label: r.label }))]}
          />
        </div>
      </div>
      <div className="flex items-center justify-between">
        <button type="button" onClick={() => cancelNewProject(turn.id)} className="text-[12px] text-content-muted hover:text-content">
          Cancel
        </button>
        <button
          type="submit"
          disabled={!name.trim()}
          className="rounded-md bg-accent px-3 py-1 text-[12px] font-semibold text-on-accent hover:bg-accent-hover disabled:opacity-40"
        >
          {folder ? "Create and run" : "Create project"}
        </button>
      </div>
    </form>
  );
}

function ThreadProgress({ turn }: { turn: AskTurn }) {
  const { thread, wait } = turn;
  return (
    <>
      {wait ? (
        <Line icon={Clock}>{wait}</Line>
      ) : thread?.stale ? (
        <Line icon={WifiOff} tone="warning">
          CX Code isn't answering. This may be out of date.
        </Line>
      ) : thread?.state === "needs_you" ? (
        <Line icon={Hand} tone="warning">
          Waiting for your answer
        </Line>
      ) : (
        <Line icon={Loader2} spin>
          {thread ? "Working in CX Code…" : turn.sessionRef ? "Sending to CX Code…" : "Opening in CX Code…"}
        </Line>
      )}
      {thread?.reply && (
        <div className="cx-panel p-3.5">
          <Markdown className="text-[13px]">{thread.reply}</Markdown>
        </div>
      )}
    </>
  );
}

function ThreadActions({ turn }: { turn: AskTurn }) {
  const replyTo = useAskStore((s) => s.replyTo);
  const [failed, setFailed] = useState(false);
  const needsYou = turn.phase.kind === "running" && turn.thread?.state === "needs_you";
  const button =
    "flex items-center gap-1.5 rounded-lg border px-2.5 py-1.5 text-[12px] font-medium";
  const quiet = "border-border bg-surface text-content-secondary hover:bg-content/8 hover:text-content";
  return (
    <div className="flex flex-wrap items-center gap-2">
      <button
        type="button"
        onClick={() => {
          setFailed(false);
          api.sessions.openThread(turn.sessionRef!).catch(() => setFailed(true));
        }}
        className={cn(button, needsYou ? "border-transparent bg-accent text-on-accent hover:bg-accent-hover" : quiet)}
      >
        <ArrowUpRight size={13} />
        {needsYou ? "Answer in CX Code" : "Open in CX Code"}
      </button>
      {!needsYou && (
        <button type="button" onClick={() => replyTo(turn.id)} className={cn(button, quiet)}>
          <CornerUpLeft size={13} />
          Reply
        </button>
      )}
      {failed && <span className="text-[11.5px] text-warning">Couldn't open it. Try again.</span>}
    </div>
  );
}

/** How it ended, in a verb: a run that broke must not read as finished. */
export function outcome(turn: AskTurn): { verb: string; icon: typeof Clock; tone: Tone } {
  const done = { icon: CheckCircle2, tone: "success" as const };
  switch (turn.thread?.state) {
    case "done":
      return turn.thread.on_hold ? { verb: "is on hold", icon: Hand, tone: "warning" } : { verb: "answered", ...done };
    case "failed":
      return { verb: "failed in CX Code", icon: XOctagon, tone: "error" };
    case "stopped":
      return { verb: "was stopped", icon: StopCircle, tone: "error" };
  }
  const status = turn.run?.status;
  if (turn.threadRun && status === "dispatched") {
    if (turn.run?.result_text) return { verb: "answered", ...done };
    return turn.sessionRef
      ? { verb: "is open in CX Code", ...done }
      : { verb: "may not have opened", icon: HelpCircle, tone: "warning" };
  }
  switch (status) {
    case undefined:
    case "succeeded":
      return { verb: "finished", ...done };
    case "ready_for_review":
      return { verb: "is ready for review", ...done };
    case "needs_action":
      return { verb: "needs you", icon: Hand, tone: "warning" };
    case "unverified":
      return { verb: "finished, unverified", icon: HelpCircle, tone: "warning" };
    case "failed":
      return { verb: "failed", icon: XOctagon, tone: "error" };
    default:
      return { verb: `ended: ${RUN_STATUS_LABELS[status].toLowerCase()}`, icon: AlertTriangle, tone: "warning" };
  }
}

function Answer({ turn, text }: { turn: AskTurn; text: string | null }) {
  const { verb, icon, tone } = outcome(turn);
  const { text: prose, completion } = splitRunCompletion(text ?? "");
  const { reply, details } = splitDetails(prose);
  return (
    <>
      <Line icon={icon} tone={tone}>
        {formatShortId(turnTask(turn)?.short_id ?? null)} {verb}
      </Line>
      {(reply.trim() || details) && (
        <div className="cx-panel flex flex-col gap-2.5 p-3.5">
          {reply.trim() && <Markdown className="text-[13px]">{reply}</Markdown>}
          {details && (
            <details className="text-[12px]">
              <summary className="cursor-pointer text-content-muted">Details</summary>
              <Markdown className="mt-1.5 text-[12px]">{details}</Markdown>
            </details>
          )}
        </div>
      )}
      {completion?.question && <Question turn={turn} question={completion.question} />}
    </>
  );
}

/** The run's own question. The first option is what it recommends; picking one
 *  replies on the task with the question and the choice. */
function Question({ turn, question }: { turn: AskTurn; question: RunQuestion }) {
  const pickOption = useAskStore((s) => s.pickOption);
  return (
    <div className="flex flex-col gap-1.5">
      <p className="text-[13px] font-semibold text-content">{question.text}</p>
      {question.options.map((o, i) => {
        const picked = turn.answered === o.label;
        return (
          <button
            key={o.label}
            type="button"
            disabled={turn.answered !== undefined}
            onClick={() => void pickOption(turn.id, question, o.label)}
            className={cn(
              "rounded-lg border px-3 py-2 text-left text-[12.5px]",
              picked ? "border-accent/40 bg-accent/12" : "border-border bg-surface enabled:hover:bg-content/8",
              turn.answered !== undefined && !picked && "opacity-50"
            )}
          >
            <span className={cn("font-semibold", picked ? "text-accent" : "text-content")}>{o.label}</span>
            {i === 0 && turn.answered === undefined && (
              <span className="ml-1.5 text-[11px] text-content-muted">Recommended</span>
            )}
            {o.description && <span className="block text-content-muted">{o.description}</span>}
          </button>
        );
      })}
    </div>
  );
}

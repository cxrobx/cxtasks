import { useCallback, useEffect, useRef, useState } from "react";
import {
  ChevronDown,
  ChevronRight,
  Pause,
  Play,
  RotateCcw,
  Settings,
} from "lucide-react";
import { cn } from "@/lib/utils";
import { Select } from "@/components/shared/Select";
import { api } from "@/lib/tauri";
import {
  formatShortId,
  formatTokenCap,
  formatTokens,
  parseDbTimestamp,
  parseTokens,
} from "@/lib/format";
import {
  BG_MODELS,
  type BudgetSettings,
  type BudgetStatus,
  type RunWithTask,
} from "@/types/task";
import { useUiStore } from "@/stores/uiStore";
import { useTaskStore } from "@/stores/taskStore";
import { CancelRunButton } from "@/components/tasks/CancelRunButton";

/**
 * Background consumption, always visible: runs burn the Claude **subscription** rate limit, so
 * overuse is
 * otherwise invisible.
 * Collapsed by default so permanent zeros don't train you to skip it; the token bar and capped
 * warning stay outside the disclosure.
 */
export function BudgetPanel() {
  const [status, setStatus] = useState<BudgetStatus | null>(null);
  const [runnerInstalled, setRunnerInstalled] = useState<boolean | null>(null);
  /** Names WHICH tasks are live, not just how many, so each can be opened or stopped. */
  const [live, setLive] = useState<RunWithTask[]>([]);
  const [open, setOpen] = useState(false);
  const setSettingsOpen = useUiStore((s) => s.setSettingsOpen);
  const select = useTaskStore((s) => s.select);

  const load = useCallback(() => {
    api.budget
      .status()
      .then(setStatus)
      .catch(() => {
        /* the panel is informational — never block the app on it */
      });
    api.runner.isInstalled().then(setRunnerInstalled).catch(() => {});
    // `recent` is ordered running-first, so a small limit is enough to name
    // everything live — concurrency is capped in the low single digits.
    api.runs
      .recent(12)
      .then((rows) => setLive(rows.filter((r) => r.status === "running")))
      .catch(() => {});
  }, []);

  useEffect(() => {
    load();
    const id = setInterval(load, 15_000);
    return () => clearInterval(id);
  }, [load]);

  /**
   * The 15s poll is too slow for the live list (a stopped run lingers), so re-read on any run
   * event.
   */
  const runActivity = useTaskStore((s) => s.runActivity);
  useEffect(() => {
    if (runActivity) load();
  }, [load, runActivity?.key]);

  const toggleRunner = async () => {
    try {
      setRunnerInstalled(
        runnerInstalled ? await api.runner.uninstall() : await api.runner.install()
      );
    } catch {
      load();
    }
  };

  if (!status) return null;

  const {
    settings,
    running,
    runs_today,
    total_tokens_today,
    tripwire_tokens_today,
    paused,
    window_reset,
    window_started_at,
  } = status;
  const runCapped = settings.daily_run_cap > 0 && runs_today >= settings.daily_run_cap;
  const tokenCapped =
    settings.daily_token_cap > 0 && total_tokens_today >= settings.daily_token_cap;
  const capped = runCapped || tokenCapped;
  const tokenPct =
    settings.daily_token_cap > 0
      ? Math.min(100, (total_tokens_today / settings.daily_token_cap) * 100)
      : 0;

  // After a manual reset these counters are not today's spend, so the word changes with the
  // window.
  const since = window_reset ? "since reset" : "today";
  const resetAt = window_reset ? parseDbTimestamp(window_started_at) : null;
  // Nothing to forgive, nothing to offer. Runs count too: the run cap can trip
  // on cheap runs with the token meter barely moved.
  const spentSomething = total_tokens_today > 0 || runs_today > 0;

  const togglePause = async () => {
    try {
      await api.budget.setPaused(!paused);
    } finally {
      load();
    }
  };

  const resetWindow = async () => {
    try {
      setStatus(await api.budget.reset());
    } catch {
      load();
    }
  };

  // T-numbers only — the panel is ~200px wide and a title would truncate to
  // nothing. A task with no short id contributes none, which is what the
  // length check below compares against.
  const liveLabels = live
    .map((r) => (r.task_short_id !== null ? formatShortId(r.task_short_id) : null))
    .filter((v): v is string => v !== null);

  // One word for the whole subsystem, most-urgent-first: a paused or capped
  // runner is why nothing is happening, and that outranks the run count.
  const state: { label: string; tone: string; dot?: string; title?: string } = capped
    ? { label: "Capped", tone: "text-warning", dot: "bg-warning" }
    : paused
      ? { label: "Paused", tone: "text-warning", dot: "bg-warning" }
      : running > 0
        ? {
            // No word "running": the pulsing dot says it, and the row would overflow and truncate
            // "BACKGROUND".
            // One run names itself; more show a count. `running` is the source of the count and
            // `live` can lag a beat,
            // so a name shows only when they agree.
            label:
              running === 1 && liveLabels.length === 1
                ? liveLabels[0]
                : String(running),
            title: `${running} background run${running === 1 ? "" : "s"} in progress`,
            tone: "text-content-secondary",
            dot: "bg-info",
          }
        : runnerInstalled === false
          ? { label: "Off", tone: "text-content-faint" }
          : { label: "Idle", tone: "text-content-faint" };

  const Chevron = open ? ChevronDown : ChevronRight;

  return (
    <div className="flex shrink-0 flex-col border-t border-border-subtle pb-2 pt-1.5 text-[11px]">
      {/* The gear is a SIBLING of the disclosure, not a child of it. Nesting it
          inside would be invalid markup and, more practically, every click on
          the gear would also toggle the panel open behind the dialog. */}
      <div className="mx-1 flex items-center gap-1">
        <button
          type="button"
          onClick={() => setOpen((v) => !v)}
          aria-expanded={open}
          aria-controls="background-detail"
          className="flex min-w-0 flex-1 items-center justify-between gap-1.5 rounded px-1 py-1 text-left hover:bg-content/8"
        >
          {/* `tracking-wide`, not `tracking-wider`: this header shares its row with a pill, chevron
              and gear,
              and the extra spacing pushed it into an ellipsis. */}
          <span className="min-w-0 truncate font-semibold uppercase tracking-wide text-content-faint">
            Background
          </span>
          {/* The state phrase never wraps or shrinks, or the footer grows and jumps; the label
              truncates instead. */}
          <span className="flex shrink-0 items-center gap-1 whitespace-nowrap">
            {state.dot && (
              <span
                className={cn(
                  "size-1.5 rounded-full",
                  state.dot,
                  running > 0 && !capped && !paused && "animate-pulse"
                )}
              />
            )}
            <span className={cn("tabular-nums", state.tone)} title={state.title}>
              {state.label}
            </span>
            <Chevron size={11} className="text-content-faint" />
          </span>
        </button>

        {/* App settings live in the footer to keep the header clear; unrelated to background spend. */}
        <button
          type="button"
          aria-label="Appearance settings"
          title="Appearance"
          onClick={() => setSettingsOpen(true)}
          className="shrink-0 rounded p-1 text-content-faint transition-colors duration-75 hover:bg-content/8 hover:text-content"
        >
          <Settings size={12} />
        </button>
      </div>

      {/* Outside the disclosure: this is the only number that gates runs, so collapsing must not
          hide it.
          Absent when there's no cap or nothing spent. */}
      {tokenPct > 0 && (
        <div className="mx-2.5 mt-1 h-[3px] overflow-hidden rounded-full bg-content/10">
          <div
            className={cn(
              "h-full rounded-full transition-all",
              tokenPct > 85 ? "bg-warning" : "bg-info/70"
            )}
            style={{ width: `${tokenPct}%` }}
          />
        </div>
      )}

      {open && (
        <div id="background-detail" className="mt-1.5 flex flex-col gap-0.5 px-2.5">
          {/* Running tasks with a Stop on each. HORIZONTAL on purpose, so the footer keeps a fixed
              height as runs
              start and finish. `overscroll-contain` stops a flick scrolling the sidebar. */}
          {live.length > 0 && (
            <div className="-mx-0.5 mb-1.5 flex gap-1 overflow-x-auto overscroll-contain border-b border-border-subtle px-0.5 pb-1.5">
              {live.map((r) => (
                <span
                  key={r.id}
                  className="flex shrink-0 items-center gap-1 rounded border border-border-subtle bg-content/5 py-0.5 pl-1.5 pr-0.5"
                >
                  <button
                    type="button"
                    onClick={() => void select(r.task_id)}
                    // The title carries what the chip cannot — the strip is
                    // ~180px and a truncated title is worse than none.
                    title={r.task_title}
                    className="shrink-0 font-mono text-[10px] tabular-nums text-content-secondary hover:text-accent"
                  >
                    {r.task_short_id !== null
                      ? formatShortId(r.task_short_id)
                      : "run"}
                  </button>
                  <CancelRunButton runId={r.id} className="px-1" />
                </span>
              ))}
            </div>
          )}
          <Row
            label={`Runs ${since}`}
            value={
              settings.daily_run_cap > 0
                ? `${runs_today} / ${settings.daily_run_cap}`
                : String(runs_today)
            }
            warn={runCapped}
          />
          <Row
            label={`Tokens ${since}`}
            value={
              settings.daily_token_cap > 0
                ? `${formatTokens(total_tokens_today)} / ${formatTokenCap(settings.daily_token_cap)}`
                : formatTokens(total_tokens_today)
            }
            warn={tokenCapped}
          />
          {/* Agent-tripwire share of the token total (a breakdown, not extra). Shown only once
              spent or a sub-cap is set,
              to avoid permanent zeros. */}
          {(tripwire_tokens_today > 0 || settings.tripwire_daily_token_cap > 0) && (
            <Row
              label={`  of which checks`}
              value={
                settings.tripwire_daily_token_cap > 0
                  ? `${formatTokens(tripwire_tokens_today)} / ${formatTokenCap(settings.tripwire_daily_token_cap)}`
                  : formatTokens(tripwire_tokens_today)
              }
              warn={
                settings.tripwire_daily_token_cap > 0 &&
                tripwire_tokens_today >= settings.tripwire_daily_token_cap
              }
            />
          )}
          <Row label="Concurrent" value={`${running} / ${settings.max_concurrent}`} />

          {/* All three are editable: a cap only its author can change gets switched off instead of
              tuned,
              and a turn cap of 30 was too low for honest runs. */}
          <CapField
            label="Daily token cap"
            stored={settings.daily_token_cap}
            parse={parseTokens}
            format={formatTokenCap}
            onCommit={(daily_token_cap) => ({ ...settings, daily_token_cap })}
            onSaved={setStatus}
            warn={tokenCapped}
          />
          <CapField
            label="Per-run token cap"
            stored={settings.run_token_cap}
            parse={parseTokens}
            format={formatTokenCap}
            onCommit={(run_token_cap) => ({ ...settings, run_token_cap })}
            onSaved={setStatus}
          />
          <CapField
            label="Turn cap"
            stored={settings.max_turns}
            parse={parseCount}
            format={String}
            onCommit={(max_turns) => ({ ...settings, max_turns })}
            onSaved={setStatus}
          />
          {/* A sub-cap on `agent:` tripwire checks; each check is admitted only if its whole
              ceiling still fits under it. */}
          <CapField
            label="Tripwire check cap"
            stored={settings.tripwire_daily_token_cap}
            parse={parseTokens}
            format={formatTokenCap}
            onCommit={(tripwire_daily_token_cap) => ({ ...settings, tripwire_daily_token_cap })}
            onSaved={setStatus}
          />

          {/* The picker is the model readout. Labelled "Claude default" because it has no effect on
              a Codex run;
              the counters above span both agents. */}
          <div className="flex items-center justify-between gap-2">
            <span className="text-content-muted">Claude default model</span>
            <Select
              value={settings.model}
              aria-label="Claude default background model"
              onValueChange={(v) => {
                void api.budget.save({ ...settings, model: v }).then(setStatus);
              }}
              options={BG_MODELS.map((m) => ({ value: m.value, label: m.label }))}
              className="w-auto -mr-1 border-transparent bg-transparent py-0 pl-1 pr-0.5 text-[11px] text-content-secondary"
            />
          </div>
          <p className="pb-0.5 text-[10px] leading-snug text-content-faint">
            Codex uses its own CLI default unless a task sets a model. The token
            caps and the pause switch cover both agents; the turn cap is
            Claude&apos;s only, and is there to catch a loop rather than to bound
            cost.
          </p>

          <div className="mt-1 flex flex-col gap-0.5">
            {/* Manual reset, so one legitimate run doesn't force raising the cap, which would
                weaken the guard every day after. */}
            {spentSomething && (
              <button
                type="button"
                onClick={() => void resetWindow()}
                title={
                  resetAt
                    ? `Counting since ${resetAt.toLocaleTimeString(undefined, {
                        hour: "numeric",
                        minute: "2-digit",
                      })}. Reset again to start from now.`
                    : "Start the daily counters from now. Runs keep their recorded cost."
                }
                className="-mx-1 flex items-center gap-1.5 rounded px-1 py-1 text-left text-content-faint hover:bg-content/8 hover:text-content"
              >
                <RotateCcw size={10} />
                Reset usage counter
              </button>
            )}

            <button
              type="button"
              onClick={() => void togglePause()}
              title={paused ? "Resume background runs" : "Pause all background runs"}
              className={cn(
                "-mx-1 flex items-center gap-1.5 rounded px-1 py-1 text-left",
                paused
                  ? "text-warning hover:bg-warning/10"
                  : "text-content-faint hover:bg-content/8 hover:text-content"
              )}
            >
              {paused ? <Play size={10} /> : <Pause size={10} />}
              {paused ? "Resume runs" : "Pause runs"}
            </button>

            {/* The runner drains queued tasks unattended and spends the Claude subscription rate
                limit,
                so it stays OFF until deliberately switched on. */}
            {runnerInstalled !== null && (
              <button
                type="button"
                onClick={() => void toggleRunner()}
                className={cn(
                  "-mx-1 rounded px-1 py-1 text-left",
                  runnerInstalled
                    ? "text-content-faint hover:bg-content/8 hover:text-content"
                    : "text-accent hover:bg-accent/10"
                )}
              >
                {runnerInstalled ? "Disable the runner" : "Enable the background runner…"}
              </button>
            )}
          </div>
        </div>
      )}

      {/* Also outside the disclosure: being capped should interrupt, and it carries its own reset
          button. */}
      {capped && (
        <p className="mt-1 px-2.5 text-warning">
          {tokenCapped ? "Token budget spent" : "Daily run cap reached"} — no new runs{" "}
          {since === "today" ? "today" : "in this window"}.{" "}
          <button
            type="button"
            onClick={() => void resetWindow()}
            className="underline underline-offset-2 hover:text-warning/80"
          >
            Reset the counter
          </button>
        </p>
      )}
    </div>
  );
}

/**
 * A whole positive count, or null (the turn cap). Not `parseInt`, which reads `"12abc"` as 12:
 * an unreadable value reverts, as in `parseTokens`.
 */
function parseCount(raw: string): number | null {
  const trimmed = raw.trim().replace(/,/g, "");
  return /^\d+$/.test(trimmed) && Number(trimmed) > 0 ? Number(trimmed) : null;
}

/**
 * One editable budget number. Collapsing the panel unmounts a focused input without firing blur
 * (gotcha #24),
 * so the unmount cleanup also commits through a ref; keep one generalized component for that fix.
 * `parse` returning null reverts: for tokens 0 means *no cap*, so a typo must never become
 * uncapped.
 */
function CapField({
  label,
  stored,
  parse,
  format,
  onCommit,
  onSaved,
  warn,
}: {
  label: string;
  stored: number;
  parse: (raw: string) => number | null;
  format: (n: number) => string;
  /** The settings this value belongs to, with the new value written in. */
  onCommit: (value: number) => BudgetSettings;
  onSaved: (s: BudgetStatus) => void;
  warn?: boolean;
}) {
  const [draft, setDraft] = useState(() => format(stored));

  // Adopt an externally-changed value (another window, a migration) — but never
  // while it is being typed into, which would rewrite the draft mid-edit.
  const [focused, setFocused] = useState(false);
  useEffect(() => {
    if (!focused) setDraft(format(stored));
  }, [stored, focused, format]);

  const commit = () => {
    const parsed = parse(draft);
    if (parsed === null || parsed === stored) {
      setDraft(format(stored));
      return;
    }
    void api.budget
      .save(onCommit(parsed))
      .then(onSaved)
      .catch(() => setDraft(format(stored)));
  };

  // Latest closure, read only by the unmount cleanup below.
  const commitRef = useRef(commit);
  commitRef.current = commit;
  useEffect(() => () => commitRef.current(), []);

  return (
    <div className="flex items-center justify-between gap-2">
      <span className="text-content-muted">{label}</span>
      <input
        value={draft}
        aria-label={label}
        spellCheck={false}
        onChange={(e) => setDraft(e.target.value)}
        onFocus={() => setFocused(true)}
        onBlur={() => {
          setFocused(false);
          commit();
        }}
        onKeyDown={(e) => {
          if (e.key === "Enter") e.currentTarget.blur();
          if (e.key === "Escape") {
            setDraft(format(stored));
            e.currentTarget.blur();
          }
        }}
        className={cn(
          "w-14 rounded border border-transparent bg-transparent px-1 py-0 text-right text-[11px] tabular-nums",
          "hover:border-border-subtle focus:border-accent/60 focus:outline-none",
          warn ? "text-warning" : "text-content-secondary"
        )}
      />
    </div>
  );
}

function Row({
  label,
  value,
  warn,
}: {
  label: string;
  value: string;
  warn?: boolean;
}) {
  return (
    <div className="flex items-center justify-between gap-2">
      <span className="text-content-muted">{label}</span>
      <span className={cn("tabular-nums", warn ? "text-warning" : "text-content-secondary")}>
        {value}
      </span>
    </div>
  );
}

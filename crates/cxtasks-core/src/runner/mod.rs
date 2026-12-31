//! Background runner: drains queued tasks through a background agent and
//! writes the result back onto the task.
//!
//! Since v8 there are two agents — Claude Code and Codex — and the split is
//! deliberate about where it falls. **Everything that makes an unattended run
//! safe lives here and is written once**: claiming work, the budget gates, the
//! repo preflight, the checkpoint, the wall-clock kill, recording the run,
//! moving the task to `needs_review`. A provider ([`providers`]) only decides
//! how to phrase the invocation and how to read the output back. A provider
//! cannot skip a checkpoint, raise a budget, or start a run.
//!
//! # Why the guards are the design
//!
//! Per `feedback_subscription_not_api`, these runs burn Chris's Claude
//! **subscription** rate limit, not metered API — there is no bill to notice,
//! only a session that suddenly says he's out of usage. (Codex spends a
//! different allowance, his ChatGPT plan, but the shape of the problem is
//! identical: an invisible quota with no invoice.) Per
//! `reference_headless_claude_cost_overhead`, every `claude -p` reloads the
//! root + repo `CLAUDE.md` before doing any work (~41.5k tokens floor), so
//! even a trivial task is not cheap. Two prior agent-swarm experiments were
//! aborted for burn. So:
//!
//! * **Max 2 concurrent** (hard-clamped to 4 even if the DB says more), shared
//!   across both executors — the point is that no combination of tasks starts
//!   a swarm, and a per-executor limit would let two become four.
//! * **Per-run wall-clock timeout**, default 20 min, enforced by killing the
//!   child — not just by giving up on it.
//! * **Per-run token ceiling**, default 25M, polled while the child is alive
//!   and likewise enforced by killing it. This is the real per-run cost bound;
//!   the turn cap above it is only a loop detector, because turns correlate
//!   with spend far too loosely to be one (see
//!   [`crate::db::meta::DEFAULT_MAX_TURNS`]). It lives in the shared poll loop
//!   in [`process`] rather than per provider, so there is one implementation
//!   to keep correct — **but in practice it only bites Claude**, because
//!   `codex exec --json` reports usage exactly once, at the end. See
//!   [`providers::Provider::live_total`]; a Codex run is bounded by the
//!   wall-clock timeout and the daily cap alone.
//! * **Daily run cap**, counted from local midnight.
//! * **A kill switch that is a file**, checked every tick and again before
//!   each spawn, so it can be tripped from a terminal mid-run without opening
//!   the app.
//! * **Read-only tools by default**, enforced per provider — for Claude by
//!   `--disallowedTools` and not merely by omission from `--allowedTools` (see
//!   [`ToolTier`], where the difference is written up, because getting it wrong
//!   once made every "read-only" run write-capable); for Codex by the OS-level
//!   `--sandbox read-only`. Anything above `ReadOnly` first captures a
//!   [`crate::checkpoint`] — a snapshot of the whole working tree on a hidden
//!   git ref — so its changes can always be diffed and undone.
//! * **stderr is drained on its own thread** ([`process`]). Per
//!   `reference_claude_cli_subprocess`, not draining it deadlocks the child
//!   once the pipe buffer fills — the run just hangs forever, looking like a
//!   slow task rather than a bug.

pub mod completion;
pub mod process;
pub mod progress;
pub mod providers;
pub mod session;
pub mod tripwire;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;

use crate::db::{self, meta::BudgetSettings, runs::RunOutcome, tasks::Task};
use crate::dispatch::{resolve_repo, write_scratch, PromptTarget};
use crate::error::AppError;
use crate::executor::BackgroundExecutor;
use crate::mcp::bridge::Envelope;

pub use providers::{Provider, RunKind, RunRequest, RunSummary};

/// How often the runner wakes up to look for queued work.
pub const TICK_SECONDS: u64 = 20;

pub fn open_db() -> Result<Connection, AppError> {
    let path = crate::paths::db_path();
    // Create the root if missing: a fresh `CXTASKS_DATA_DIR` volume may be empty, and SQLite
    // reports that as "unable to open database file".
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            log::warn!("could not create data dir {}: {e}", parent.display());
        }
    }
    let conn = Connection::open(&path)?;
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    Ok(conn)
}

/// Why a tick declined to start more work. Logged so a runner that looks idle
/// can always explain itself.
#[derive(Debug, PartialEq, Eq)]
pub enum Gate {
    Paused,
    /// This host alone was paused from the app. Separate from [`Gate::Paused`] so a stopped runner
    /// says WHICH guard fired (gotcha #31).
    HostPaused,
    /// The host is switched off in the registry, or declares no usable
    /// executor. Distinct from `HostPaused`: paused is a temporary decision,
    /// this is a configuration one.
    HostDisabled,
    AtConcurrencyLimit {
        running: i64,
        max: i64,
    },
    DailyCapReached {
        today: i64,
        cap: i64,
    },
    TokenCapReached {
        today: i64,
        cap: i64,
    },
    /// This host must leave a share of the daily pool for somebody else.
    /// **A ceiling, not a second budget** — see [`HostCapability::headroom_pct`].
    HostHeadroomReached {
        today: i64,
        ceiling: i64,
    },
    Open {
        slots: i64,
    },
}

impl Gate {
    /// The three SWITCHES stop everything, including the script lane. Budget gates do not: a spent
    /// budget is no reason not to run a shell script (gotcha #42).
    pub fn is_switched_off(&self) -> bool {
        matches!(self, Gate::Paused | Gate::HostPaused | Gate::HostDisabled)
    }
}

/// What one tick may do, split by lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lanes {
    /// Run the script-tripwire pass at all.
    pub scripts: bool,
    /// Agent runs this tick may start.
    pub slots: i64,
}

/// The tick's ordering, as a pure function of the gate so it can be pinned by
/// a test rather than by reading `tick` carefully.
pub fn lanes(gate: &Gate) -> Lanes {
    if gate.is_switched_off() {
        return Lanes {
            scripts: false,
            slots: 0,
        };
    }
    Lanes {
        scripts: true,
        slots: match gate {
            Gate::Open { slots } => (*slots).max(0),
            _ => 0,
        },
    }
}

/// Decide how many runs (if any) this tick may start.
///
/// Pure so it can be tested without spawning anything — the interesting bugs
/// in a runner are all in this arithmetic.
///
/// **Executor-blind on purpose.** Every counter it reads spans both agents, so
/// a mixed Claude/Codex queue can never exceed the same ceilings a
/// single-agent queue would. Splitting the budget per executor is a later
/// decision if combined accounting turns out to be confusing in practice; the
/// unsafe direction — two budgets that each look fine while together doubling
/// the burn — is the one it must not start out in.
///
/// **Host-blind in the same way, and for the same reason.** `cap` narrows this
/// host's share; it never widens it. Every counter still spans every host, so
/// two machines draining one queue burn one budget. A per-host budget is the
/// same trap as a per-executor one, one level up: two pools that each look fine
/// while together spending twice what either was allowed.
///
/// The order matters and is deliberate — global guards first, host ceilings
/// after. A host asked to explain itself should say "the daily cap is gone",
/// not "I am at my share of a cap that is already gone", which sends the reader
/// to fix the wrong number.
pub fn gate(
    paused: bool,
    settings: &BudgetSettings,
    cap: &crate::routing::HostCapability,
    running: i64,
    runs_today: i64,
    tokens_today: i64,
) -> Gate {
    if paused {
        return Gate::Paused;
    }
    if !cap.enabled {
        return Gate::HostDisabled;
    }
    if !cap.is_scripts_only() && cap.effective_executors().is_empty() {
        // Nothing declared, or all of it missing: this host can spawn nothing, so say so.
        return Gate::HostDisabled;
    }
    if cap.paused {
        return Gate::HostPaused;
    }
    // Token cap first: it's the guard that actually tracks subscription burn.
    // A run cap can't, because measured runs span ~46k-234k tokens each.
    if settings.daily_token_cap > 0 && tokens_today >= settings.daily_token_cap {
        return Gate::TokenCapReached {
            today: tokens_today,
            cap: settings.daily_token_cap,
        };
    }
    if settings.daily_run_cap > 0 && runs_today >= settings.daily_run_cap {
        return Gate::DailyCapReached {
            today: runs_today,
            cap: settings.daily_run_cap,
        };
    }
    // The host's share of the token pool. `headroom_pct = 50` means "stop once
    // half the pool is gone", which RESERVES headroom for the machine Chris is
    // sitting at and never creates any: the ceiling is always at or below the
    // global cap, so a host can only ever spend less than it could before.
    if settings.daily_token_cap > 0 && cap.headroom_pct > 0 {
        let ceiling = settings.daily_token_cap * (100 - cap.headroom_pct.clamp(0, 100)) / 100;
        if tokens_today >= ceiling {
            return Gate::HostHeadroomReached {
                today: tokens_today,
                ceiling,
            };
        }
    }
    // 0 means "no host opinion", not "no runs" — a host that has never been
    // configured must behave exactly as it did before this column existed.
    let max_concurrent = if cap.max_concurrent > 0 {
        settings.max_concurrent.min(cap.max_concurrent)
    } else {
        settings.max_concurrent
    };
    if running >= max_concurrent {
        return Gate::AtConcurrencyLimit {
            running,
            max: max_concurrent,
        };
    }
    let by_concurrency = max_concurrent - running;
    let slots = if settings.daily_run_cap > 0 {
        by_concurrency.min(settings.daily_run_cap - runs_today)
    } else {
        by_concurrency
    };
    Gate::Open {
        slots: slots.max(0),
    }
}

/// Refuse a task the runner must not touch. Checked immediately before spawn,
/// because the world can change between queueing and running: the tree gets
/// dirty, a repo gets moved — or the agent's CLI gets uninstalled or logged out.
pub fn preflight(task: &Task) -> Result<std::path::PathBuf, String> {
    preflight_for(task, RunKind::Work)
}

/// [`preflight`] with the purpose stated. A CHECK skips the `bg_allowed` opt-in (arming `agent:` is
/// its own) and needs no git repo, being read-only.
pub fn preflight_for(task: &Task, kind: RunKind) -> Result<std::path::PathBuf, String> {
    if kind == RunKind::Work && !task.bg_allowed {
        return Err("task is not opted into background runs".into());
    }
    let repo = resolve_repo(task).map_err(|e| e.to_string())?;
    if kind == RunKind::Check {
        // Claude only, and always: a check is the runner's run, not the
        // task's, and Codex reports usage once at the end (invariant 7), so a
        // Codex check could not be bounded by the ceiling it exists to respect.
        Provider::Claude.preflight()?;
        return Ok(repo);
    }
    // A mutation-capable run needs a git repo — not a CLEAN one. The checkpoint
    // (see `crate::checkpoint`) snapshots whatever state exists onto a hidden
    // ref, so dirty WIP is fine: the diff afterwards is still exactly the
    // agent's changes, and it's still undoable.
    //
    // Refuse rather than quietly downgrading to read-only: a task that asked
    // for a shell and silently didn't get one still "succeeds", and hands back
    // a confidently wrong answer built from whatever it could reach instead.
    if ToolTier::for_task(task).needs_checkpoint() && !crate::checkpoint::is_git_repo(&repo) {
        return Err(format!(
            "{} is not a git repository. A background run that can run a shell or write files \
             needs one so its changes can be diffed and undone.",
            repo.display()
        ));
    }
    // Last, because it can shell out. Repeats the queue-time CLI check in case it stopped being
    // true.
    Provider::for_task(task).preflight()?;
    Ok(repo)
}

/// A resolved place for one run to work, and what it is.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub path: std::path::PathBuf,
    pub kind: crate::routing::WorkspaceKind,
    /// Set for a mirror, and reported to the agent so it can judge how far to trust the tree.
    pub snapshot: Option<crate::mirror::Snapshot>,
}

/// Resolve — or build — the tree this run will execute in.
///
/// The execute-time half of the preflight split. [`crate::dispatch::admit`]
/// answered "could any host do this" at queue time with no filesystem and no
/// subprocess; this answers "can I do it, right now, here", and it is allowed
/// to be expensive because it runs once per run on the host about to spawn.
///
/// It takes a **run id** because a mirror workspace is per-run and disposable,
/// which is also why it must be called after the claim.
pub fn ready(
    conn: &Connection,
    cap: &crate::routing::HostCapability,
    task: &Task,
    run_id: &str,
) -> Result<Workspace, String> {
    ready_for(conn, cap, task, run_id, RunKind::Work)
}

/// [`ready`] with the purpose stated. See [`preflight_for`] for what a check
/// skips; what it ADDS is the `read_only` gate on extra MCP servers, because a
/// check's tool surface is the whole of its bound and a server that can write
/// would widen it past what "read-only, unattended, on a timer" promised.
pub fn ready_for(
    conn: &Connection,
    cap: &crate::routing::HostCapability,
    task: &Task,
    run_id: &str,
    kind: RunKind,
) -> Result<Workspace, String> {
    let req = match kind {
        RunKind::Work => crate::routing::RunRequirement::for_task(task),
        // A check's requirement is derived from the KIND, never the task's
        // flags: read-only, Claude, no checkpoint, whatever the task's work
        // was granted.
        RunKind::Check => crate::routing::RunRequirement {
            tier: ToolTier::ReadOnly,
            executor: BackgroundExecutor::Claude,
            repo_path: task
                .repo_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            needs_checkpoint: false,
        },
        // An interpretation asks no workspace question, so it must not be
        // routed as if it did. `satisfies` answers "where do this run's files
        // come from" and an interpretation has none — it holds zero tools
        // (`ToolTier::denied_for_interpret`), so there is nothing for a
        // workspace to serve and nothing for one to bound. Its cwd is built
        // directly by `runner::tripwire::interpret_one`, which is also the only
        // thing that starts one. Refused loudly rather than given a plausible
        // requirement, because a plausible one would route a repo-less
        // interpretation through the Mac's `Live`-only capability and report
        // "has no workspace kind that fits" for a run that needed no workspace.
        RunKind::Interpret | RunKind::Brief => {
            return Err(
                "an interpretation has no workspace to resolve — `ready_for` is not its path"
                    .into(),
            )
        }
    };
    let mirrors = db::hosts::mirrors(conn, &cap.id).unwrap_or_default();

    if kind == RunKind::Check {
        let specs =
            crate::mcp_registry::parse_list(task.bg_mcp_servers.as_deref().unwrap_or_default())
                .map_err(|e| e.to_string())?;
        let writable = crate::mcp_registry::writable_servers(&specs);
        if !writable.is_empty() {
            return Err(format!(
                "a tripwire check may only reach read-only MCP servers, and this task grants {}",
                writable.join(", ")
            ));
        }
    }

    // Last check before an unattended agent starts, in case the capability was narrowed since
    // claim.
    // EVERY run: an extra MCP server this host can't resolve must refuse the run, or it reports
    // confidently on what it couldn't see.
    let (_, missing) =
        crate::mcp_registry::resolve_all(task.bg_mcp_servers.as_deref().unwrap_or_default())
            .map_err(|e| e.to_string())?;
    if !missing.is_empty() {
        return Err(format!(
            "this host cannot provide the MCP server(s) this task asks for: {}",
            missing.join(", ")
        ));
    }

    let workspace_kind =
        crate::routing::satisfies(cap, &req, &mirrors).map_err(|u| format!("this host {u}"))?;
    match workspace_kind {
        crate::routing::WorkspaceKind::Live => {
            // Exactly today's behaviour, unchanged.
            let repo = preflight_for(task, kind)?;
            Ok(Workspace {
                path: repo,
                kind: workspace_kind,
                snapshot: None,
            })
        }
        crate::routing::WorkspaceKind::Mirror => {
            if kind == RunKind::Work && !task.bg_allowed {
                return Err("task is not opted into background runs".into());
            }
            let repo = task
                .repo_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("a mirror run needs a repo to be a mirror OF")?;
            let key = crate::mirror::repo_key(std::path::Path::new(repo));
            let bare = crate::paths::mirrors_dir().join(format!("{key}.git"));
            if !bare.join("HEAD").exists() {
                return Err(format!(
                    "no mirror of {repo} at {} — the host that owns it has not pushed one",
                    bare.display()
                ));
            }
            let sha = crate::mirror::snapshot_sha(&bare).map_err(|e| e.to_string())?;
            let into = crate::paths::run_workspace(run_id);
            let path = crate::mirror::materialize(&bare, &sha, &into).map_err(|e| e.to_string())?;

            // Last, because it can shell out — same ordering as `preflight`.
            provider_for(task, kind).preflight()?;

            Ok(Workspace {
                path,
                kind: workspace_kind,
                snapshot: Some(crate::mirror::describe(&bare, &sha)),
            })
        }
        crate::routing::WorkspaceKind::Detached => {
            if kind == RunKind::Work && !task.bg_allowed {
                return Err("task is not opted into background runs".into());
            }
            // A scratch directory under the DATA DIR, inside the container's mounts. Not `$HOME`,
            // which this kind exists to avoid.
            let path = crate::paths::run_workspace(run_id);
            std::fs::create_dir_all(&path)
                .map_err(|e| format!("could not create {}: {e}", path.display()))?;

            provider_for(task, kind).preflight()?;
            Ok(Workspace {
                path,
                kind: workspace_kind,
                snapshot: None,
            })
        }
    }
}

/// The provider a run of this kind spawns: the task's own for work, Claude
/// for a check (see [`preflight_for`]).
pub fn provider_for(task: &Task, kind: RunKind) -> Provider {
    match kind {
        RunKind::Work => Provider::for_task(task),
        RunKind::Check | RunKind::Interpret | RunKind::Brief => Provider::Claude,
    }
}

/// Best-effort removal of a materialized workspace. Only ever for `Mirror`: deleting a `Live` one
/// would delete the user's repo.
pub fn release(ws: &Workspace) {
    if ws.kind == crate::routing::WorkspaceKind::Live {
        return;
    }
    if let Err(e) = std::fs::remove_dir_all(&ws.path) {
        log::warn!(
            "could not remove the run workspace {}: {e}",
            ws.path.display()
        );
    }
}

/// Every tool that can execute code, mutate the tree, or reach the network.
///
/// A tier denies its own complement of this list, so adding an entry here
/// denies it in every tier that doesn't explicitly allow it. That direction —
/// new tool defaults to denied — is the only one it's safe to fail in.
///
/// **Claude-specific.** Codex has no equivalent list: its tiers are enforced by
/// the OS sandbox `codex --sandbox` selects, which is a stronger mechanism than
/// a name-matched allow/deny list and needs no complement to stay in sync.
///
/// **Every name must be a real tool.** The CLI answers an unknown one with
/// `Permission deny rule "X" matches no known tool — check for typos` on stderr
/// and carries on, so a typo here is a silently absent guard, not an error. It
/// costs one run to check: `strings $(zsh -lc 'command -v claude') | grep -x
/// SlashCommand` returned nothing, which is how that entry came back out.
const DANGEROUS_TOOLS: &[&str] = &[
    "Task",
    "Bash",
    "BashOutput",
    "KillShell",
    "Edit",
    "Write",
    "NotebookEdit",
    "WebFetch",
    "WebSearch",
    "Skill",
];

/// Read tools, as a **deny** list for [`ToolTier::denied_for_interpret`]: with no repo, `Read`
/// takes absolute paths and could reach `~/.ssh`.
const READ_TOOLS: &[&str] = &["Read", "Glob", "Grep"];

/// What a background run is allowed to touch.
///
/// Shared across both executors as the **user-facing** grant — one choice, three
/// levels, same words in the detail pane whichever agent is selected — but
/// enforced by completely different mechanisms underneath (see
/// [`providers::codex::sandbox_for`] for Codex's side). The tier also decides
/// two things that are provider-independent and must stay that way: whether a
/// git repo is required, and whether the working tree is checkpointed first.
///
/// # Omission is NOT denial — this is the whole lesson (Claude side)
///
/// `--allowedTools` is **additive on top of the user's own
/// `~/.claude/settings.json`**, not a replacement for it. The runner spawns
/// `claude` as the user, with the user's `$HOME`, so every rule in that file's
/// `permissions.allow` applies to an unattended run too. Chris's holds 70 of
/// them, including `Bash(bash:*)`, `Bash(ssh:*)`, `Bash(curl:*)` and
/// `Bash(git push:*)`.
///
/// So the original design here — "read-only is an allowlist; in headless `-p`
/// mode an unlisted tool is simply denied" — was measurably false. Spawned
/// with `--allowedTools "Read,Glob,Grep"` and nothing else, a run executed
/// `echo` and then wrote a file to disk. The tier was decoration; invariant 7
/// rested on it, and `bg_writes_allowed` gated a checkpoint for runs that could
/// already write without one.
///
/// `--disallowedTools` *does* enforce, and beats the settings allowlist — that
/// is what makes the tiers real. So every tier states **both** halves, and
/// `denied()` is the load-bearing one: a tool that must not run has to be
/// **named** there. Leaving it out of `allowed()` accomplishes nothing.
/// `denied()` is computed as the complement of `allowed()` over
/// `DANGEROUS_TOOLS` precisely so the two can never drift apart by hand.
///
/// The `CXTASKS_BACKGROUND_RUN` env var set by both providers remains a
/// belt-and-braces marker for a `PreToolUse` hook. It was never the primary
/// gate, and after this it isn't the only real one either.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolTier {
    /// Read the repo and nothing else. The only tier that provably cannot
    /// mutate anything, and so the only one that needs no checkpoint.
    ReadOnly,
    /// Read plus a shell. A shell *is* write-capable — `>` is a write and
    /// `git push` is a publish — so this tier is checkpointed and repo-gated
    /// exactly like `Write`. What it buys is a smaller accident surface, not
    /// safety: an agent given only `Bash` won't casually reach for `Edit`, and
    /// running a test suite that drops files in `target/` is expected rather
    /// than a violation.
    Shell,
    /// Read, a shell, and the file-editing tools.
    Write,
}

impl ToolTier {
    /// The tier a task's flags ask for.
    pub fn for_task(task: &Task) -> Self {
        if task.bg_writes_allowed {
            Self::Write
        } else if task.bg_shell_allowed {
            Self::Shell
        } else {
            Self::ReadOnly
        }
    }

    /// `--allowedTools`. Shapes what the agent reaches for first; on its own it
    /// enforces nothing (see the type docs). Claude only.
    pub fn allowed(self) -> &'static str {
        match self {
            Self::ReadOnly => "Read,Glob,Grep",
            Self::Shell => "Read,Glob,Grep,Bash,BashOutput,KillShell",
            Self::Write => "Read,Glob,Grep,Bash,BashOutput,KillShell,Edit,Write",
        }
    }

    /// `--allowedTools` plus the write-back tools. **They must be named**: an unlisted MCP tool is
    /// a permission prompt nobody answers. Every tier may leave a handoff.
    /// Codex pre-approves them via `mcp_servers.cxtasks.enabled_tools` (see [`providers::codex`]).
    pub fn allowed_with_writeback(self) -> String {
        format!(
            "{},{}",
            self.allowed(),
            crate::mcp::server::BACKGROUND_TOOLS_CSV
        )
    }

    /// `--allowedTools` for an agent tripwire CHECK: read tools plus ONE MCP tool, which must be
    /// named or it prompts. Not a tier, so nothing can store it on a row.
    pub fn allowed_for_check() -> String {
        format!(
            "{},{}",
            Self::ReadOnly.allowed(),
            crate::mcp::server::CHECK_TOOLS_CSV
        )
    }

    /// `--disallowedTools` for a check: the whole dangerous list, because the
    /// check allows none of it. Spelled through `ReadOnly` so the two grants
    /// can never disagree about what "read-only" denies.
    pub fn denied_for_check() -> String {
        Self::ReadOnly.denied()
    }

    /// Nothing at all for an INTERPRETATION; the caller omits the flag rather than passing `""`.
    pub fn allowed_for_interpret() -> &'static str {
        ""
    }

    /// The dangerous list **plus the read tools**, which the safety argument rests on: an
    /// interpretation runs with **no repo on the Mac**, so nothing may be reachable.
    /// `--allowedTools` is additive over `permissions.allow` (invariant 7), so `Read`/`Glob`/`Grep`
    /// must be *named* here.
    pub fn denied_for_interpret() -> String {
        DANGEROUS_TOOLS
            .iter()
            .chain(READ_TOOLS.iter())
            .copied()
            .collect::<Vec<_>>()
            .join(",")
    }

    /// `--disallowedTools`: everything dangerous this tier doesn't allow. `WebFetch`/`WebSearch`
    /// are denied by **every** tier.
    /// Not a complete egress guard: `Shell`/`Write` runs still have `curl` (see
    /// [`providers::codex::NETWORK_OFF`]).
    pub fn denied(self) -> String {
        let allowed: Vec<&str> = self.allowed().split(',').collect();
        DANGEROUS_TOOLS
            .iter()
            .filter(|t| !allowed.contains(*t))
            .copied()
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Whether a run must be snapshotted first (invariant 7): true for anything that can mutate the
    /// tree, including `Shell`, not just Edit/Write. Applies to Codex too.
    pub fn needs_checkpoint(self) -> bool {
        !matches!(self, Self::ReadOnly)
    }

    /// The stored / wire name for a tier.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Shell => "shell",
            Self::Write => "write",
        }
    }

    /// Strict parse, for a `hosts` row or anything a caller typed.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read-only" | "readonly" | "read_only" => Ok(Self::ReadOnly),
            "shell" => Ok(Self::Shell),
            "write" => Ok(Self::Write),
            other => Err(format!(
                "unknown tool tier '{other}' (expected read-only, shell or write)"
            )),
        }
    }

    /// Tier reach, low to high. Written out, not `derive(Ord)`: reordering variants would silently
    /// invert the ceiling checks in [`crate::routing`], a security boundary.
    pub fn rank(self) -> u8 {
        match self {
            Self::ReadOnly => 0,
            Self::Shell => 1,
            Self::Write => 2,
        }
    }
}

/// The bounds on one run, resolved from the budget settings at claim time.
///
/// A struct rather than four positional arguments because the fourth was the
/// one that tipped `run_one` over clippy's argument limit — and answering that
/// with a second `#[allow(too_many_arguments)]` is how a call site ends up
/// passing `timeout` where `model` was meant, silently.
#[derive(Debug, Clone)]
pub struct RunLimits {
    /// The mirror snapshot, passed in because `run_one_inner` must not learn about the host
    /// registry (see `build_prompt_full`).
    pub mirror: Option<crate::mirror::Snapshot>,
    /// MCP servers this run was granted, already resolved on this host.
    pub extra_mcp: Vec<crate::mcp_registry::ResolvedServer>,
    pub timeout: Duration,
    pub model: Option<String>,
    /// Claude's turn ceiling. A loop detector — see
    /// [`crate::db::meta::DEFAULT_MAX_TURNS`].
    pub max_turns: i64,
    /// The per-run token ceiling, enforced live by [`process`]. `0` disables.
    pub token_ceiling: i64,
}

/// Timeout for the one-turn, tool-less handoff salvage. Short so it can't hold a concurrency slot.
const SALVAGE_TIMEOUT: Duration = Duration::from_secs(180);

/// Whether a stopped run spends one more turn rescuing its handoff.
/// A run **we killed** never salvages: the transcript may make `--resume` a 400, and after the
/// token ceiling more spend is incoherent. Nor does one that ended on its own.
fn should_salvage(kill: Option<process::KillReason>, stop: Option<providers::StopReason>) -> bool {
    kill.is_none() && matches!(stop, Some(providers::StopReason::MaxTurns { .. }))
}

/// One agent invocation, blocking. Never panics on a malformed stream. The CLI path is passed in so
/// tests can use a fake executable.
pub fn run_one(
    task: &Task,
    repo: &std::path::Path,
    provider: Provider,
    cli: &std::path::Path,
    limits: &RunLimits,
) -> RunOutcome {
    run_one_inner(task, repo, provider, cli, limits, None, RunKind::Work)
}

/// [`run_one`] for a tripwire CHECK — the un-recorded path, for tests that
/// drive the check prompt, grant and verdict against a fake CLI.
pub fn run_one_check(
    task: &Task,
    repo: &std::path::Path,
    cli: &std::path::Path,
    limits: &RunLimits,
) -> RunOutcome {
    run_one_inner(
        task,
        repo,
        Provider::Claude,
        cli,
        limits,
        None,
        RunKind::Check,
    )
}

/// [`run_one`] for an INTERPRETATION, unrecorded, for tests. Evidence must already be on disk
/// (`dispatch::write_interpret_evidence`).
pub fn run_one_interpret(
    task: &Task,
    repo: &std::path::Path,
    cli: &std::path::Path,
    limits: &RunLimits,
) -> RunOutcome {
    run_one_inner(
        task,
        repo,
        Provider::Claude,
        cli,
        limits,
        None,
        RunKind::Interpret,
    )
}

/// The production path: [`run_one`] plus a run id for live trace commits. The unrecorded wrapper
/// keeps tests off the user's database.
pub(crate) fn run_one_recorded(
    task: &Task,
    repo: &std::path::Path,
    provider: Provider,
    cli: &std::path::Path,
    limits: &RunLimits,
    run_id: &str,
    kind: RunKind,
) -> RunOutcome {
    let outcome = run_one_inner(task, repo, provider, cli, limits, Some(run_id), kind);
    // ALWAYS, and on this side of the call rather than inside it — every early
    // return in `run_one_inner` is a path where the run ended, and a flag that
    // outlives its run is litter. Run ids are unique so it could never fire
    // again, but a cancelled run would leave one file behind forever.
    //
    // It also covers the race worth naming: a cancel arriving in the moment
    // between the last poll and the process exiting on its own. The run reports
    // whatever it actually did, and the request is cleared rather than left
    // armed for a run id that no longer exists.
    crate::paths::clear_cancel(run_id);
    outcome
}

fn run_one_inner(
    task: &Task,
    repo: &std::path::Path,
    provider: Provider,
    cli: &std::path::Path,
    limits: &RunLimits,
    run_id: Option<&str>,
    kind: RunKind,
) -> RunOutcome {
    let executor = provider.executor();
    // A check's tier is PINNED, whatever the task's flags say. The task's
    // `bg_writes_allowed` describes what its work may do; the check is a
    // different run with a different question and never inherits it.
    let tier = match kind {
        RunKind::Work => ToolTier::for_task(task),
        // There is no variant for `Interpret`, since nothing may store "no tools";
        // `claude::command` pins the grant from the KIND, and this is only the ceiling.
        RunKind::Check | RunKind::Interpret | RunKind::Brief => ToolTier::ReadOnly,
    };
    // Starts before scratch preparation; Drop joins the writer on every return path.
    // Fatal if it can't start: it carries the heartbeat, so a run without it gets reclaimed as
    // `abandoned` mid-flight.
    let progress = match run_id {
        Some(run_id) => {
            match progress::ProgressReporter::start(run_id, &task.id, repo.to_path_buf()) {
                Ok(p) => Some(p),
                Err(e) => {
                    return failed(
                    executor,
                    format!("could not start progress reporting (the run would not be able to report that it is alive): {e}"),
                );
                }
            }
        }
        None => None,
    };

    let (scratch, prompt_file) = match kind {
        RunKind::Work => (
            write_scratch(
                task,
                repo,
                PromptTarget::Background(executor),
                limits.mirror.as_ref(),
            ),
            "prompt.txt",
        ),
        RunKind::Check => (
            crate::dispatch::write_check_scratch(task, repo),
            "check-prompt.txt",
        ),
        RunKind::Interpret => (
            crate::dispatch::write_interpret_scratch(task, repo),
            crate::dispatch::INTERPRET_PROMPT_FILE,
        ),
        RunKind::Brief => (
            crate::dispatch::write_brief_scratch(task),
            crate::dispatch::BRIEF_PROMPT_FILE,
        ),
    };
    let scratch = match scratch {
        Ok(s) => s,
        Err(e) => {
            return failed(executor, format!("could not prepare the scratch dir: {e}"));
        }
    };
    let prompt = match std::fs::read_to_string(scratch.join(prompt_file)) {
        Ok(p) => p,
        Err(e) => {
            return failed(executor, format!("could not read the seed prompt: {e}"));
        }
    };
    // Codex writes its final message here and we read it back in `finalize`. A
    // stale file from a previous run of the SAME task would otherwise be
    // reported as this run's answer — the scratch dir is per-task, not per-run.
    let _ = std::fs::remove_file(scratch.join(providers::codex::LAST_MESSAGE_FILE));

    let req = RunRequest {
        task_id: task.id.clone(),
        repo: repo.to_path_buf(),
        tier,
        kind,
        prompt,
        scratch,
        model: limits.model.clone(),
        max_turns: limits.max_turns,
        timeout: limits.timeout,
        token_ceiling: limits.token_ceiling,
        extra_mcp: limits.extra_mcp.clone(),
    };

    // Built once rather than per poll: `cancel_flag_path` formats a string, and
    // the loop below asks four times a second for as long as the run lasts.
    let cancel_check: Option<Box<dyn Fn() -> bool>> = run_id.map(|id| {
        let path = crate::paths::cancel_flag_path(id);
        Box::new(move || path.exists()) as Box<dyn Fn() -> bool>
    });

    let summary = Arc::new(std::sync::Mutex::new(RunSummary::default()));
    let outcome = match process::run_to_completion(
        provider.command(cli, &req),
        provider,
        limits.timeout,
        limits.token_ceiling,
        &summary,
        progress.as_ref().map(progress::ProgressReporter::sender),
        // A run with no id cannot be cancelled, because there is nothing to
        // address the request to. That is only the un-recorded path
        // (`run_one` without a row), which nothing user-facing reaches.
        cancel_check.as_ref().map(|f| f as &dyn Fn() -> bool),
    ) {
        Ok(o) => o,
        Err(e) => {
            return failed(executor, format!("could not spawn {executor}: {e}"));
        }
    };

    let mut summary = process::take_summary(&summary);
    // On EVERY exit path, timeout included: finalize de-duplicates Codex's token buckets, or the
    // cached prefix is double-counted in the daily budget.
    provider.finalize(&mut summary, &req);

    // The event states the turn it died on; the ceiling is ours, so fill it in
    // when the event didn't bother.
    let stop = summary.stop_reason.map(|s| s.resolved(limits.max_turns));

    match outcome.kill {
        Some(process::KillReason::Timeout) => {
            return RunOutcome {
                status: "timeout".into(),
                exit_code: None,
                result_text: Some(format!(
                    "Run exceeded its {} minute limit and was killed.\n\n{}",
                    limits.timeout.as_secs() / 60,
                    summary.best_text()
                )),
                ..from_summary(executor, summary)
            };
        }
        Some(process::KillReason::TokenCeiling { spent, cap }) => {
            let detail =
                format!("was stopped by its per-run token ceiling ({spent} of {cap} tokens)");
            return RunOutcome {
                status: "budget_stopped".into(),
                exit_code: None,
                result_text: Some(format!(
                    "Run {detail} and was killed.\n\n{}",
                    summary.best_text()
                )),
                stop_detail: Some(detail),
                ..from_summary(executor, summary)
            };
        }
        Some(process::KillReason::Cancelled) => {
            // NOT a failure; keep `best_text()` so work done before the cancel survives.
            return RunOutcome {
                status: "cancelled".into(),
                exit_code: None,
                result_text: Some(format!("Run was cancelled.\n\n{}", summary.best_text())),
                stop_detail: Some("cancelled".into()),
                ..from_summary(executor, summary)
            };
        }
        None => {}
    }

    if let Some(stop) = stop {
        // A cut-off run gets one tool-less turn to write its handoff (invariants 18 and 19 key on
        // `finished_at` and `result_text`, not status).
        // `outcome.kill` is already `None` here, but asking keeps reordering from enabling a
        // salvage after a kill. A check never salvages: it failed without a VERDICT.
        let salvaged = kind == RunKind::Work
            && should_salvage(outcome.kill, Some(stop))
            && salvage_handoff(provider, cli, &req, task, &mut summary);
        let detail = format!(
            "{} — {}",
            stop.describe(),
            if salvaged {
                "a handoff was salvaged"
            } else {
                "no handoff could be salvaged"
            }
        );
        return RunOutcome {
            status: "turns_exhausted".into(),
            exit_code: outcome.exit_code.map(i64::from),
            // The notice leads, the same way the timeout branch's does: what
            // happened to the run has to be readable before what the run found,
            // and `handoff_summary` lifts this line into the comment log.
            result_text: Some(format!("Run {detail}.\n\n{}", summary.best_text())),
            stop_detail: Some(detail),
            ..from_summary(executor, summary)
        };
    }

    let ok = outcome.exit_code == Some(0) && summary.error_text.is_none();
    let mut text = summary.best_text();
    if !ok && !outcome.stderr.trim().is_empty() {
        text.push_str("\n\n--- stderr ---\n");
        text.push_str(outcome.stderr.trim());
    }

    let assessment =
        (ok && kind == RunKind::Work && task.bg_intent == crate::intent::BackgroundIntent::Work)
            .then(|| completion::assess(&text));
    let status = assessment
        .as_ref()
        .map(|result| result.status)
        .unwrap_or(if ok { "succeeded" } else { "failed" });
    let detail = assessment.and_then(|result| result.reason);
    if let Some(reason) = detail.as_deref() {
        text = format!("{}: {reason}\n\n{text}", completion::label(status));
    }
    RunOutcome {
        status: status.into(),
        stop_detail: detail,
        exit_code: outcome.exit_code.map(i64::from),
        result_text: Some(text),
        ..from_summary(executor, summary)
    }
}

/// One more turn for a cut-off run's handoff; returns whether it produced anything. **Fails open**:
/// any failure leaves `summary` as it was. Its tokens are counted regardless.
fn salvage_handoff(
    provider: Provider,
    cli: &std::path::Path,
    req: &RunRequest,
    task: &Task,
    summary: &mut RunSummary,
) -> bool {
    let Some(session_id) = summary.session_id.clone() else {
        log::warn!("runner: a cut-off run left no session id, so its handoff cannot be salvaged");
        return false;
    };
    let Some(cmd) = provider.salvage_command(cli, req, task, &session_id) else {
        return false;
    };

    let salvaged = Arc::new(std::sync::Mutex::new(RunSummary::default()));
    // No token ceiling and no cancel check: the run has already stopped, and neither a second
    // guard nor a stale flag may kill the rescue.
    let outcome =
        process::run_to_completion(cmd, provider, SALVAGE_TIMEOUT, 0, &salvaged, None, None);
    let salvaged = process::take_summary(&salvaged);

    for (slot, spent) in [
        (&mut summary.output_tokens, salvaged.output_tokens),
        (&mut summary.input_tokens, salvaged.input_tokens),
        (&mut summary.cache_read_tokens, salvaged.cache_read_tokens),
        (&mut summary.cache_write_tokens, salvaged.cache_write_tokens),
    ] {
        if let Some(n) = spent {
            RunSummary::add(slot, n);
        }
    }

    match outcome {
        Ok(o) if o.kill.is_none() && o.exit_code == Some(0) => {}
        Ok(o) => {
            log::warn!(
                "runner: the handoff salvage exited {:?} ({:?})",
                o.exit_code,
                o.kill
            );
            return false;
        }
        Err(e) => {
            log::warn!("runner: could not spawn the handoff salvage: {e}");
            return false;
        }
    }

    let text = salvaged
        .result_text
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| salvaged.assistant_text.trim().to_string());
    if text.trim().is_empty() {
        return false;
    }
    summary.result_text = Some(text);
    true
}

/// A run that never got off the ground. Still a recorded run — a failure with a
/// reason on it is what stops the task looping through the queue forever.
fn failed(executor: BackgroundExecutor, reason: String) -> RunOutcome {
    RunOutcome {
        status: "failed".into(),
        result_text: Some(reason),
        executor,
        ..Default::default()
    }
}

fn from_summary(executor: BackgroundExecutor, s: RunSummary) -> RunOutcome {
    RunOutcome {
        output_tokens: s.output_tokens,
        session_id: s.session_id,
        input_tokens: s.input_tokens,
        cache_read_tokens: s.cache_read_tokens,
        cache_write_tokens: s.cache_write_tokens,
        model: s.model,
        executor,
        // Filled in by the caller — listed so the struct-update syntax above is
        // exhaustive and adding a field to RunOutcome is a compile error here
        // rather than a silently dropped value.
        status: String::new(),
        exit_code: None,
        result_text: None,
        stop_detail: None,
    }
}

/// The model for a run: the task's own override, else the executor's default.
///
/// Claude's default is a deliberate cost decision (Sonnet, not the session's
/// Opus), so it is always filled in. Codex gets `None` — meaning "use the CLI's
/// own default" — because hard-coding an OpenAI model name in this repo means
/// shipping a value that goes stale on someone else's release schedule.
pub fn model_for(task: &Task, settings: &BudgetSettings) -> Option<String> {
    let explicit = task
        .model
        .as_deref()
        .filter(|m| !m.trim().is_empty())
        .map(crate::db::meta::current_model_id);
    match task.bg_executor {
        BackgroundExecutor::Claude => explicit.or_else(|| Some(settings.model.clone())),
        BackgroundExecutor::Codex => explicit,
    }
}

/// Task override, else global setting, clamped to the same bounds.
///  *Must be recorded on the run row** (`db::runs::start`), or [`crate::db::runs::sweep_abandoned`]
/// *uses the global cutoff and reclaims a healthy long run (invariant 20).
pub fn timeout_for(task: &Task, settings: &BudgetSettings) -> i64 {
    task.bg_timeout_minutes
        .unwrap_or(settings.timeout_minutes)
        .clamp(db::meta::MIN_TIMEOUT_MINUTES, db::meta::MAX_TIMEOUT_MINUTES)
}

/// Per-run token ceiling: task override, else global; `0` disables it. A longer clock needs a
/// higher cap or the run dies on tokens first. The daily cap is separate and un-overridable
/// (invariant 6).
pub fn token_cap_for(task: &Task, settings: &BudgetSettings) -> i64 {
    task.bg_run_token_cap
        .unwrap_or(settings.run_token_cap)
        .clamp(db::meta::MIN_RUN_TOKEN_CAP, db::meta::MAX_RUN_TOKEN_CAP)
}

/// The concurrency ceiling THIS host runs under: the global setting, narrowed
/// by the host's own opinion when it has one (`0` = none).
pub fn host_max_concurrent(settings: &BudgetSettings, cap: &crate::routing::HostCapability) -> i64 {
    if cap.max_concurrent > 0 {
        settings.max_concurrent.min(cap.max_concurrent)
    } else {
        settings.max_concurrent
    }
}

/// Keeps remote mirrors warm so dispatch doesn't stall; correctness doesn't depend on it (see
/// [`crate::mirror::fingerprint`]).
/// Only repos with a queued or in-flight remote-eligible task are mirrored.
pub fn mirror_pass(conn: &Connection) -> Result<usize, AppError> {
    // A mirror is fed by the machine that owns the repo, and a scripts-only
    // host owns none of what it can see.
    if db::hosts::get(conn, &crate::host::host_id())?.is_some_and(|h| h.is_scripts_only()) {
        return Ok(0);
    }
    let mut pushed = 0usize;
    for host in db::hosts::list(conn)? {
        if !host.enabled || host.is_local() {
            continue;
        }
        let Some(remote_base) = db::hosts::mirror_remote(conn, &host.id)? else {
            continue;
        };
        for repo in repos_wanting_a_mirror(conn)? {
            match sync_one_mirror(conn, &host.id, &remote_base, &repo) {
                Ok(true) => pushed += 1,
                Ok(false) => {}
                // A failed mirror DEGRADES rather than refusing: the repo stays
                // absent from that host's mirror set, so `routing::satisfies`
                // simply does not offer it there. A loud failure here would
                // turn "the NAS is unreachable" into "queueing is broken".
                Err(e) => log::warn!("mirror: {} -> {}: {e}", repo, host.label),
            }
        }
    }
    Ok(pushed)
}

/// Repos that some remote-eligible task is waiting on.
fn repos_wanting_a_mirror(conn: &Connection) -> Result<Vec<String>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT repo_path FROM tasks
          WHERE deleted_at IS NULL AND archived_at IS NULL
            AND bg_remote_allowed = 1
            AND status IN ('queued', 'in_progress')
            AND repo_path IS NOT NULL AND TRIM(repo_path) <> ''",
    )?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Push if changed; returns whether it did. The fingerprint is cached in `app_meta` so a restart
/// doesn't re-push every mirror.
pub fn sync_one_mirror(
    conn: &Connection,
    host_id: &str,
    remote_base: &str,
    repo: &str,
) -> Result<bool, AppError> {
    let path = std::path::Path::new(repo);
    if !crate::checkpoint::is_git_repo(path) {
        return Err(AppError::General(format!("{repo} is not a git repository")));
    }
    let key = crate::mirror::repo_key(path);
    let cache_key = format!("mirror_fp_{host_id}_{key}");
    let now = crate::mirror::fingerprint(path)?;
    if db::meta::get(conn, &cache_key)?.as_deref() == Some(now.as_str()) {
        return Ok(false);
    }

    let remote = format!("{}/{key}.git", remote_base.trim_end_matches('/'));
    crate::mirror::ensure_remote(&remote)?;
    let snap = crate::mirror::push(path, &remote)?;
    log::info!(
        "mirror: pushed {repo} to {host_id} ({} · {} dirty file(s))",
        &snap.sha[..8.min(snap.sha.len())],
        snap.dirty_files
    );

    // Record BOTH, and the order matters: the host's mirror set is what makes
    // routing offer this repo there, so it must not be claimed before the bytes
    // are actually across.
    db::hosts::record_mirror(conn, host_id, repo)?;
    db::meta::set(conn, &cache_key, &now)?;
    Ok(true)
}

/// The control loop asks "was I told to stop", so it runs much faster than [`TICK_SECONDS`].
pub const CONTROL_TICK_SECONDS: u64 = 3;

/// Deliberately NOT the control tick: a heartbeat puts the `hosts` row on the sync wire (see
/// [`crate::sync::sweep::SWEEP`]), and liveness is judged in minutes.
pub const HEARTBEAT_SECONDS: u64 = 60;

/// React to anything addressed to this host, then heartbeat if `beat`; returns whether one was
/// written. Keep it cheap: it runs beside agents.
pub fn control_pass(conn: &Connection, beat: bool) -> Result<bool, AppError> {
    let cap = db::hosts::local(
        conn,
        &crate::routing::HostCapability::declared_for_this_host(),
    )?;

    // Cancels addressed to me become the local file `process.rs` already polls.
    for run_id in db::runs::pending_cancels(conn)? {
        if let Err(e) = crate::paths::request_cancel(&run_id) {
            log::warn!("control: could not raise the cancel flag for {run_id}: {e}");
        }
    }

    // `hosts.paused` lands in the global kill-switch file, so the drain loop consults ONE thing
    // and pausing works even when this loop isn't running.
    let switch = crate::paths::kill_switch_path();
    // Only a pause requested since this host's last beat, never an echo of
    // that beat: otherwise lowering the switch by hand or from the app's
    // resume re-raises it at once and the pause can never be lifted.
    if cap.paused && !switch.exists() && db::hosts::pause_requested_since_last_beat(conn, &cap.id)? {
        if let Err(e) = std::fs::write(&switch, "paused from the host registry\n") {
            log::warn!("control: could not raise the kill switch: {e}");
        }
    }

    if !beat {
        return Ok(false);
    }

    // Observed capability: what this host can actually reach RIGHT NOW. The
    // probe shells out (a login shell to find the CLI, `codex login status`),
    // which is exactly why it is on the slow cadence.
    let ready: Vec<crate::executor::BackgroundExecutor> = crate::executor::BackgroundExecutor::ALL
        .into_iter()
        .filter(|e| cap.executors.contains(e) && Provider::for_executor(*e).preflight().is_ok())
        .collect();

    let settings = db::meta::budget_settings(conn);
    let gate_now = gate(
        crate::paths::background_paused(),
        &settings,
        &cap,
        db::runs::count_running_background(conn)?,
        db::runs::count_background_runs_today(conn)?,
        db::runs::total_tokens_today(conn)?,
    );

    db::hosts::heartbeat(
        conn,
        &cap.id,
        crate::paths::background_paused(),
        Some(&format!("{gate_now:?}")),
        &ready,
    )?;
    Ok(true)
}

/// One tick: claim what the gate allows and spawn a thread per claimed task.
/// Returns the number of runs started.
pub fn tick(in_flight: &Arc<AtomicUsize>) -> Result<usize, AppError> {
    let mut conn = open_db()?;
    let settings = db::meta::budget_settings(&conn);
    // Register before anything reads the registry. Re-registering never changes the declared half
    // (see `db::hosts`), so it is safe every tick.
    let cap = db::hosts::local(
        &conn,
        &crate::routing::HostCapability::declared_for_this_host(),
    )?;
    // Sweep BEFORE the gate on every tick, not only at startup, so a stranded run's slot comes
    // back without relaunching the app.
    if let Err(e) = db::runs::sweep_abandoned(&conn) {
        // Never fatal to a tick. A tick that refuses to run because the
        // cleanup failed is strictly worse than one that runs with a slot
        // still held.
        log::warn!("runner: abandoned-run sweep failed: {e}");
    }
    // Housekeeping on the same footing as the sweep above: before the gate, so
    // a paused queue or a spent budget still retires what is due, and never
    // fatal to the tick.
    if let Err(e) = db::tasks::auto_archive_due(&conn, &cap) {
        log::warn!("runner: auto-archive sweep failed: {e}");
    }
    let running = db::runs::count_running_background(&conn)?;
    let runs_today = db::runs::count_background_runs_today(&conn)?;

    let tokens_today = db::runs::total_tokens_today(&conn)?;
    let decision = gate(
        crate::paths::background_paused(),
        &settings,
        &cap,
        running,
        runs_today,
        tokens_today,
    );
    let Lanes { scripts, slots } = lanes(&decision);
    // The SESSION lane sits above every return below: a requested interactive session doesn't
    // spend the background budget (gotcha #42). The switches still refuse it; expiry runs
    // regardless.
    let refusal = session::refusal_for(&decision, &cap.label);
    let label = cap.label.clone();
    match session::session_pass(
        &conn,
        &cap,
        refusal.as_deref(),
        &session::claims_dir(),
        |task, run| crate::session::launch_here(&conn, task, run, &label),
    ) {
        Ok(0) => {}
        Ok(n) => log::info!("runner: opened {n} requested session(s)"),
        Err(e) => log::warn!("runner: session pass failed: {e}"),
    }
    if !scripts {
        // One of the switches. Nothing runs — not even a script.
        log::debug!("runner: switched off ({decision:?})");
        return Ok(0);
    }
    // The free script lane, BEFORE the budget return, or a spent budget silently stops zero-token
    // checks (gotcha #42).
    // Re-arm monitors completed elsewhere first, so they are checked on THIS tick.
    match db::tripwires::rearm_handled_monitors(&conn) {
        Ok(ids) if !ids.is_empty() => {
            log::info!(
                "runner: re-armed {} handled monitor(s): {}",
                ids.len(),
                ids.join(", ")
            )
        }
        Ok(_) => {}
        Err(e) => log::warn!("runner: could not re-arm handled monitors: {e}"),
    }
    match tripwire::script_pass(&conn, in_flight, !cap.is_scripts_only()) {
        Ok(0) => {}
        Ok(n) => log::info!("runner: evaluating {n} tripwire script(s)"),
        Err(e) => log::warn!("runner: tripwire pass failed: {e}"),
    }
    // Before anything below can start an agent. The drain alone would be safe,
    // since its query says `0 = 1` here, but the agent lane reads no query.
    if cap.is_scripts_only() {
        return Ok(0);
    }
    if slots <= 0 {
        log::debug!("runner: not starting agent work ({decision:?})");
        return Ok(0);
    }

    // At most ONE agent-check slot, before the drain, so neither work nor tripwires starve the
    // other. Below the budget return because a check costs tokens.
    let checks = match tripwire::agent_pass(&mut conn, in_flight, &settings, &cap, slots.min(1)) {
        Ok(n) => n,
        Err(e) => {
            log::warn!("runner: agent tripwire pass failed: {e}");
            0
        }
    };
    let slots = slots - checks as i64;
    if slots <= 0 {
        return Ok(checks);
    }

    let queued = db::tasks::list_queued_for_background(&conn, &cap, slots as u32)?;
    let mut started = checks;

    for task in queued {
        // Re-check the switch between spawns: a long tick shouldn't start a
        // second run after the user has already hit stop.
        if crate::paths::background_paused() {
            log::info!("runner: kill switch tripped mid-tick; stopping");
            break;
        }

        let provider = Provider::for_task(&task);
        // Cheap pre-claim check. On a mirror host it doesn't touch the filesystem, so no workspace
        // is built for a claim that may be lost.
        let precheck = if cap.is_local() {
            preflight(&task).map(|_| ())
        } else {
            Provider::for_task(&task).preflight()
        };
        if let Err(reason) = precheck {
            log::warn!("runner: skipping task {}: {reason}", task.id);
            // Park it rather than looping on it every 20s forever: back to
            // `todo` with the explanation as its HOLD (`blocked_reason`), which
            // takes it out of the drain and into Waiting until someone reads
            // it. NOT appended to `body`: the body is the task's definition and
            // folding a run log into it leaves a body nobody dares edit (see
            // the comments module).
            let _ = db::tasks::update(
                &conn,
                &task.id,
                &db::tasks::TaskPatch {
                    status: Some("todo".into()),
                    blocked_reason: Some(Some(format!("Background run refused: {reason}"))),
                    ..Default::default()
                },
            );
            continue;
        }
        // Resolved before the claim so a missing binary parks the task rather
        // than claiming it into `in_progress` and immediately failing it.
        let Some(cli) = provider.find_cli() else {
            log::warn!(
                "runner: {} CLI not found; skipping {}",
                provider.executor(),
                task.id
            );
            continue;
        };

        // Resolved BEFORE the run row is written, which must record the clock for
        // `sweep_abandoned` (invariant 20).
        let timeout_minutes = timeout_for(&task, &settings);

        // Claim and record in ONE write transaction, which re-checks the
        // concurrency count inside the write lock. The gate above is still
        // what decides whether to bother; this is what makes it true.
        let host_max = host_max_concurrent(&settings, &cap);
        let Some(run) = db::runs::claim_and_start(
            &mut conn,
            &cap,
            &task.id,
            host_max,
            provider.executor(),
            task.bg_intent,
            timeout_minutes,
        )?
        else {
            // Lost the race, or filled the last slot between the gate and here.
            continue;
        };

        // The tree this run works in. On a local host that is the repo; on a
        // mirror host it is a fresh clone of a snapshot, which is why it needs
        // the run id and therefore has to happen after the claim.
        let workspace = match ready(&conn, &cap, &task, &run.id) {
            Ok(w) => w,
            Err(reason) => {
                log::warn!(
                    "runner: could not prepare a workspace for {}: {reason}",
                    task.id
                );
                let _ = db::runs::finish(
                    &conn,
                    &run.id,
                    &failed(
                        provider.executor(),
                        format!("Could not prepare a workspace: {reason}"),
                    ),
                );
                let _ = db::tasks::update(
                    &conn,
                    &task.id,
                    &db::tasks::TaskPatch {
                        status: Some("todo".into()),
                        blocked_reason: Some(Some(format!("Background run refused: {reason}"))),
                        ..Default::default()
                    },
                );
                continue;
            }
        };
        let repo = workspace.path.clone();

        // Snapshot BEFORE the agent touches anything and AFTER the run row, so the ref is named
        // per RUN; keyed on `task.id`, a second run overwrote the first. Mirror hosts never reach
        // this.
        if ToolTier::for_task(&task).needs_checkpoint() {
            match crate::checkpoint::capture(&repo, &run.id) {
                Ok(r) => {
                    db::runs::set_checkpoint(&conn, &run.id, &r)?;
                }
                Err(e) => {
                    log::warn!("runner: checkpoint failed for run {}: {e}", run.id);
                    // A RECORDED failure now, not a task parked with no run row.
                    // The old shape left the history showing nothing happened,
                    // which is the one place somebody would have looked.
                    let _ = db::runs::finish(
                        &conn,
                        &run.id,
                        &failed(
                            provider.executor(),
                            format!(
                                "Could not capture a checkpoint ({e}). Without one the \
                                 agent's writes would not be reviewable or undoable, so \
                                 the run was refused before it started."
                            ),
                        ),
                    );
                    let _ = db::tasks::update(
                        &conn,
                        &task.id,
                        &db::tasks::TaskPatch {
                            status: Some("todo".into()),
                            blocked_reason: Some(Some(format!(
                                "Background run refused: could not capture a checkpoint \
                                 ({e}). Without one the agent's writes would not be \
                                 reviewable or undoable."
                            ))),
                            ..Default::default()
                        },
                    );
                    continue;
                }
            }
        }
        started += 1;
        in_flight.fetch_add(1, Ordering::SeqCst);

        let limits = RunLimits {
            mirror: workspace.snapshot.clone(),
            // Only what the task named. `ready` already refused unresolvable servers, so the empty
            // fallback is unreachable.
            extra_mcp: crate::mcp_registry::resolve_all(
                task.bg_mcp_servers.as_deref().unwrap_or_default(),
            )
            .map(|(ready, _)| ready)
            .unwrap_or_default(),
            timeout: Duration::from_secs((timeout_minutes as u64) * 60),
            model: model_for(&task, &settings),
            max_turns: settings.max_turns,
            token_ceiling: token_cap_for(&task, &settings),
        };
        let in_flight = in_flight.clone();
        let task_for_thread = task.clone();
        let run_id = run.id.clone();
        let workspace = workspace.clone();

        std::thread::spawn(move || {
            // Decrement on EVERY exit path, including a panic inside run_one.
            // Without this an aborted run leaks a slot and the runner slowly
            // throttles itself to zero with nothing visibly wrong.
            struct SlotGuard(Arc<AtomicUsize>);
            impl Drop for SlotGuard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            let _slot = SlotGuard(in_flight);

            log::info!(
                "runner: starting {} run {run_id} for task {} in {}",
                provider.executor(),
                task_for_thread.id,
                repo.display()
            );
            let mut outcome = run_one_recorded(
                &task_for_thread,
                &repo,
                provider,
                &cli,
                &limits,
                &run_id,
                RunKind::Work,
            );

            // Before recording, so the handoff the next agent reads says where
            // the work went. A commit that fails costs the commit, never the run.
            let committed = commit_finished_work(
                &task_for_thread,
                &repo,
                &workspace,
                &run_id,
                &outcome,
            );
            if let (Some(note), Some(text)) = (&committed, outcome.result_text.as_mut()) {
                text.push_str("\n\n");
                text.push_str(note);
            }

            if let Err(e) = finish_run(&task_for_thread, &run_id, &outcome) {
                log::error!("runner: could not record run {run_id}: {e}");
            }
            if let (Some(note), Ok(conn)) = (&committed, open_db()) {
                if let Err(e) = db::comments::add(
                    &conn,
                    &task_for_thread.id,
                    outcome.executor.as_str(),
                    note,
                ) {
                    log::warn!("runner: could not record the commit as a comment: {e}");
                }
            }
            // AFTER recording, so a failed cleanup never costs the result. `release` is a no-op on
            // a live workspace, which is all that stops an `rm -rf` of the user's repo.
            release(&workspace);
        });
    }

    Ok(started)
}

/// Only finished, verified runs in a real tree are committed. Keyed on the outcome: `needs_action`,
/// `unverified` and stops aren't claims the work holds.
fn commits_its_work(task: &Task, workspace: &Workspace, outcome_status: &str) -> bool {
    outcome_status == completion::READY
        && workspace.snapshot.is_none()
        && ToolTier::for_task(task).needs_checkpoint()
}

/// The commit message: the agent's own, or the task's name failing that.
/// The trailers tie the commit back to the task and the run either way.
fn run_commit_message(task: &Task, run_id: &str, outcome: &RunOutcome) -> String {
    let reference = task
        .short_id
        .map(|n| format!("T{n}"))
        .unwrap_or_else(|| task.id.clone());
    let body = outcome
        .result_text
        .as_deref()
        .and_then(completion::commit_message)
        .unwrap_or_else(|| {
            format!("{reference}: {}", providers::bounded(task.title.trim(), 200))
        });
    let author = match outcome.executor {
        crate::executor::BackgroundExecutor::Codex => "Codex <noreply@openai.com>",
        _ => "Claude <noreply@anthropic.com>",
    };
    format!(
        "{body}\n\nCXTasks-Task: {reference}\nCXTasks-Run: {run_id}\n\
         Co-Authored-By: {author}"
    )
}

/// Commit a finished run's work (invariant 31). Returns the sentence to put on
/// the task, or `None` when there is nothing to say.
///
/// Every refusal leaves the work exactly where it is, in the working tree.
fn commit_finished_work(
    task: &Task,
    repo: &std::path::Path,
    workspace: &Workspace,
    run_id: &str,
    outcome: &RunOutcome,
) -> Option<String> {
    if !commits_its_work(task, workspace, &outcome.status) {
        return None;
    }
    let repo_path = task.repo_path.as_deref()?;
    match open_db().map(|conn| db::runs::overlapped_in_repo(&conn, run_id, repo_path)) {
        Ok(Ok(false)) => {}
        Ok(Ok(true)) => {
            return Some(
                "Not committed: another run worked in this repo at the same time, so \
                 their changes can't be told apart. The work is in the working tree."
                    .into(),
            )
        }
        Ok(Err(e)) | Err(e) => {
            log::warn!("runner: could not check run {run_id} for overlap: {e}");
            return Some("Not committed: couldn't check for overlapping runs.".into());
        }
    }
    let message = run_commit_message(task, run_id, outcome);
    let ref_name = crate::checkpoint::ref_for_run(run_id);
    match crate::checkpoint::commit_run(repo, &ref_name, &message) {
        Ok(done) => commit_note(&done),
        Err(e) => {
            log::warn!("runner: could not commit run {run_id}: {e}");
            Some(format!("Not committed: {e}. The work is in the working tree."))
        }
    }
}

/// What a commit attempt tells the task. Silent only if nothing changed at all.
fn commit_note(done: &crate::checkpoint::RunCommit) -> Option<String> {
    let names = |paths: &[String]| {
        let shown: Vec<String> = paths.iter().take(10).map(|p| format!("`{p}`")).collect();
        let more = paths.len().saturating_sub(10);
        if more > 0 {
            format!("{} and {more} more", shown.join(", "))
        } else {
            shown.join(", ")
        }
    };
    let mut parts = Vec::new();
    if let Some(sha) = done.sha.as_deref() {
        let n = done.committed.len();
        let short = sha.get(..9).unwrap_or(sha);
        parts.push(format!(
            "Committed `{short}` ({n} file{}).",
            if n == 1 { "" } else { "s" }
        ));
    }
    if !done.left_out.is_empty() {
        parts.push(format!(
            "Left uncommitted because they already had changes before the run: {}.",
            names(&done.left_out)
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// How much of a handoff the comment log carries.
const SUMMARY_CHARS: usize = 200;

/// Reduce a handoff to the one line a human scanning the task should see.
///
/// The full text lives on the run row and is replayed to the next agent by
/// [`crate::dispatch::history_block`]; this is purely the human-facing pointer,
/// so it optimises for "can I tell at a glance what came of this" rather than
/// completeness.
///
/// Markdown markers are stripped rather than rendered because the summary also
/// travels into a prompt, where a stray `##` is noise. A leading heading is kept
/// AND the following line appended — agents habitually open with a title
/// (`## Handoff: …`), which names the task back at you without saying what
/// happened, so a heading alone would make every summary useless.
pub fn handoff_summary(text: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("```") {
            continue;
        }
        // A rule (`---`, `===`, `***`) carries no words.
        if line.len() >= 3 && line.chars().all(|c| c == '-' || c == '=' || c == '*') {
            continue;
        }
        let was_heading = line.starts_with('#');
        let cleaned = strip_markdown(line);
        if cleaned.is_empty() {
            continue;
        }
        parts.push(cleaned);
        // A heading is a title, not an outcome — keep reading for one line more.
        if !was_heading || parts.len() >= 2 {
            break;
        }
    }
    providers::bounded(&parts.join(" — "), SUMMARY_CHARS)
}

/// Flatten one line of markdown to its words.
fn strip_markdown(line: &str) -> String {
    let mut s = line.trim_start_matches('#').trim().to_string();
    for prefix in ["- ", "* ", "+ ", "> "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.to_string();
            break;
        }
    }
    s = s.replace("**", "").replace("__", "").replace('`', "");
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What a finished run does to its task row; `None` = leave it. Pure for testing.
/// Only advance a task still mid-run: a human's decision wins.
/// The `bg_intent` reset lives INSIDE that guard and happens only on success, so a failed review
/// stays armed.
/// `stop_detail` names which of our guards stopped the run.
fn after_run_patch(
    current_status: Option<&str>,
    outcome_status: &str,
    stop_detail: Option<&str>,
) -> Option<db::tasks::TaskPatch> {
    if current_status != Some("in_progress") {
        return None;
    }
    if outcome_status == "succeeded" || outcome_status == completion::READY {
        return Some(db::tasks::TaskPatch {
            status: Some("in_review".into()),
            // One-shot: the next dispatch is work again unless re-armed. A
            // sticky review would audit its own verdict, forever.
            bg_intent: Some(crate::intent::BackgroundIntent::Work),
            ..Default::default()
        });
    }
    // A failed run parks the task: back to `todo`, held by a written reason
    // (`blocked_reason` — a HOLD since v27, not a status). Held even for a run
    // we stopped ourselves: there IS no completed work to review, and the hold
    // is exactly "waiting on a human to look at that run". Re-queueing releases
    // it (`db::tasks::update`).
    //
    // The generic fallback is the run's own status vocabulary (`failed` /
    // `timeout` / `cancelled`), which at least names the shape. A guard that
    // knows more says so.
    Some(db::tasks::TaskPatch {
        status: Some("todo".into()),
        blocked_reason: Some(Some(match (outcome_status, stop_detail) {
            (completion::NEEDS_ACTION | completion::UNVERIFIED, Some(detail)) => {
                format!("{}: {detail}", completion::label(outcome_status))
            }
            (_, Some(detail)) => format!("Background run {detail}; see the latest run"),
            (_, None) => {
                format!("Background run {outcome_status} — see the latest run for details")
            }
        })),
        ..Default::default()
    })
}

/// A successful watch run re-arms or retires its tripwire. A failed one never reaches here, so it
/// stays tripped until a person completes the task.
/// Read the current row: a tripwire changed mid-run belongs to whoever changed it.
fn settle_watch(conn: &Connection, task: &Task, outcome: &RunOutcome) -> Result<(), AppError> {
    if task.bg_intent != crate::intent::BackgroundIntent::Work {
        return Ok(());
    }
    let Some(now) = db::tasks::get(conn, &task.id)? else { return Ok(()) };
    if !now.is_run_watch() || now.tripwire != task.tripwire {
        return Ok(());
    }
    let spec = now.tripwire.clone().unwrap_or_default();
    match completion::watch(outcome.result_text.as_deref().unwrap_or("")) {
        completion::Watch::Continue => {
            db::tasks::update(
                conn,
                &task.id,
                &db::tasks::TaskPatch { tripwire_state: Some("armed".into()), ..Default::default() },
            )?;
        }
        completion::Watch::Finished => {
            db::tasks::update(
                conn,
                &task.id,
                &db::tasks::TaskPatch { tripwire: Some(None), ..Default::default() },
            )?;
            db::comments::add(
                conn,
                &task.id,
                db::comments::AUTHOR_RUNNER,
                &format!(
                    "Watch finished: the run reported nothing left to watch, so `{spec}` is \
                     retired. Completing this task now closes it for good."
                ),
            )?;
        }
    }
    Ok(())
}

/// Record a finished run and request review, or hold unfinished work with its reason.
///
/// The task never goes to `done` on its own: an unattended agent's own
/// assessment that it succeeded is exactly the thing a human should check.
fn finish_run(task: &Task, run_id: &str, outcome: &RunOutcome) -> Result<(), AppError> {
    let conn = open_db()?;
    finish_run_with_conn(&conn, task, run_id, outcome)
}

fn finish_run_with_conn(
    conn: &Connection,
    task: &Task,
    run_id: &str,
    outcome: &RunOutcome,
) -> Result<(), AppError> {
    db::runs::finish(conn, run_id, outcome)?;

    // A **one-line summary**, not the handoff; the run row holds the full artifact. The comment
    // must still exist for the task's history.
    // `dispatch::history_block` replays `result_text`, so don't shorten without that.
    // Best-effort: never turn a completed run into a failed one.
    if let Some(text) = outcome
        .result_text
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        // A critique headed "Background run" is indistinguishable in the
        // chronology from the work it critiques — which is the whole thing this
        // feature exists to keep apart.
        let noun = if task.bg_intent.is_review() {
            "Background review"
        } else {
            "Background run"
        };
        let header = if outcome.status == "succeeded" {
            format!("{noun} · {}", outcome.executor.label())
        } else {
            format!(
                "{noun} · {} · {}",
                outcome.executor.label(),
                completion::label(&outcome.status)
            )
        };
        // Signed by the agent that ran — a Codex run's entry must not read as
        // Claude's in the log.
        if let Err(e) = db::comments::add(
            conn,
            &task.id,
            outcome.executor.as_str(),
            &format!(
                "{header}\n\n{}\n\n_Full handoff on the run._",
                handoff_summary(text)
            ),
        ) {
            log::warn!("runner: could not record the run result as a comment: {e}");
        }

        // A cheap second opinion over the handoff. It never changes status or
        // declares the work accepted; it only leaves a fixed-format flag in
        // the chronology when one of the bounded checks is concerning.
        match crate::jev::review_run(conn, task, text) {
            Ok(Some(review)) if review.needs_attention => {
                if let Err(e) = db::comments::add(
                    conn,
                    &task.id,
                    db::comments::AUTHOR_JEV,
                    &format!(
                        "Jev review · needs attention\n\n{}\n\n_Request match {:.0}% · verification {:.0}% · unresolved {:.0}%_",
                        review.note,
                        review.addresses_request * 100.0,
                        review.verification_present * 100.0,
                        review.unresolved_questions * 100.0,
                    ),
                ) {
                    log::warn!("runner: could not record Jev review: {e}");
                }
            }
            Ok(_) => {}
            Err(e) => log::warn!("runner: Jev post-run review skipped: {e}"),
        }
    }

    let current = db::tasks::get(conn, &task.id)?;
    match after_run_patch(
        current.as_ref().map(|t| t.status.as_str()),
        &outcome.status,
        outcome.stop_detail.as_deref(),
    ) {
        Some(patch) => {
            let reviewing = patch.status.as_deref() == Some("in_review");
            db::tasks::update(conn, &task.id, &patch)?;
            if reviewing {
                settle_watch(conn, task, outcome)?;
            }
        }
        None => log::info!(
            "runner: leaving task {} at status {:?} — it changed while the run was in flight",
            task.id,
            current.as_ref().map(|t| t.status.as_str())
        ),
    }

    let summary = outcome
        .result_text
        .as_deref()
        .unwrap_or("")
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("(no output)")
        .chars()
        .take(120)
        .collect::<String>();

    // Offer the app the envelope first so it words the banner; post from here only if nothing is
    // listening.
    let env = Envelope::new("run-finished", &task.id)
        .with_tool("runner")
        .with_run_id(run_id)
        .with_summary(&summary);

    let delivered = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|rt| rt.block_on(crate::mcp::bridge::notify_delivered(&env)))
        .unwrap_or(false);

    if !delivered {
        // Through the hook, not `notify_macos`: this module must build for Linux.
        crate::notify::post(
            &task.id,
            &format!(
                "{} {} {}",
                outcome.executor.label(),
                if task.bg_intent.is_review() {
                    "review"
                } else {
                    "run"
                },
                completion::label(&outcome.status)
            ),
            &format!("{}\n{}", task.title, summary),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;

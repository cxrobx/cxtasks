//! Running unattended agents lives in [`super`], written once; CLI-specific things (binary, flags,
//! event stream, tokens) live per provider.
//! A provider builds a [`Command`], fills a [`RunSummary`] and finalizes. It can't decide whether a
//! run starts or skip the checkpoint.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::db::tasks::Task;
use crate::executor::BackgroundExecutor;
use crate::runner::ToolTier;

pub mod claude;
pub mod codex;

/// The PATH for agent shell commands. launchd gives a bare one that Claude Code keeps, so tools are
/// missing and `/usr/bin/xcodebuild` bypasses the Mac mini's guard in `~/.local/bin`.
/// Fixed here because the app rewrites the plist. A host with no zsh keeps what it inherited.
pub fn agent_path() -> String {
    let inherited = std::env::var("PATH").unwrap_or_default();
    merge_path(login_shell_path().as_deref(), &inherited)
}

fn login_shell_path() -> Option<String> {
    let out = Command::new("/bin/zsh")
        .arg("-lc")
        .arg(r#"printf '%s\n' "$PATH""#)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    // The last line, because a login file may print something of its own.
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().last().map(str::to_string)
}

/// The login shell's directories first, then anything only the runner had.
fn merge_path(login: Option<&str>, inherited: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    login
        .unwrap_or_default()
        .split(':')
        .chain(inherited.split(':'))
        .filter(|dir| dir.starts_with('/') && seen.insert(*dir))
        .collect::<Vec<_>>()
        .join(":")
}

/// The write-back MCP binary, if launchable. Command line and prompt tail both derive from this, so
/// a missing binary never yields a prompt naming a tool that can't exist.
pub(crate) fn writeback_binary() -> Option<PathBuf> {
    let bin = crate::paths::sibling_binary("cxtasks-mcp");
    bin.is_file().then_some(bin)
}

/// What a run is FOR at process level: picks tool grant and prompt file.
/// Never stored, unlike [`crate::intent::BackgroundIntent`] (invariant 19 forbids deriving
/// capability from it): the runner lane that starts the run decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunKind {
    /// A task's work (or its review): the tier is the task's, the prompt is
    /// `prompt.txt`, the write-back router serves three tools.
    #[default]
    Work,
    /// An `agent:` tripwire evaluation: read-only pinned, `check-prompt.txt`,
    /// one MCP tool (`get_task`), no salvage, no checkpoint.
    Check,
    /// Explaining a tripped tripwire's evidence: `interpret-prompt.txt`, **zero tools**, no
    /// salvage, checkpoint or repo.
    /// The lack of tools is the safety argument: a repo-less run on the Mac can't be bounded by its
    /// workspace.
    Interpret,
    /// A trip in two lines for the phone: `brief-prompt.txt`. The same zero-tool
    /// grant as `Interpret` and the same intent on its run row.
    Brief,
}

/// Everything a provider needs to build one invocation.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub task_id: String,
    pub repo: PathBuf,
    pub tier: ToolTier,
    /// Work or a tripwire check. See [`RunKind`].
    pub kind: RunKind,
    /// The seed prompt, already assembled by [`crate::dispatch`] — identical in
    /// structure to the one a foreground session gets, with a provider-specific
    /// tail.
    pub prompt: String,
    /// Per-task scratch dir. A provider may write into it (Codex puts its
    /// final message there); nothing else may.
    pub scratch: PathBuf,
    /// `None` lets the CLI pick (no hard-coded OpenAI name to go stale). Claude's path always sets
    /// it: Sonnet is a deliberate cost choice.
    pub model: Option<String>,
    /// Claude's per-run turn ceiling, now a **loop detector** rather than the cost guard: set low
    /// enough to bound cost, it fires on healthy runs. Codex has none.
    pub max_turns: i64,
    pub timeout: Duration,
    /// Per-run token ceiling enforced live by [`crate::runner::process`]; `0` disables it. Only
    /// [`Provider::live_total`] is per-provider.
    pub token_ceiling: i64,
    /// Extra MCP servers, resolved from [`crate::mcp_registry`] on this host
    /// ([`crate::runner::ready`] refused otherwise). Empty by DEFAULT for every run; grantable to
    /// detached or repo-bound ones.
    pub extra_mcp: Vec<crate::mcp_registry::ResolvedServer>,
}

/// Why a run ended early by the provider's own report, not our kill
/// ([`crate::runner::process::KillReason`]).
/// Separate from [`RunSummary::error_text`]: a turn cutoff isn't a failure, and
/// [`RunSummary::best_text`] would never surface it there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Claude's `error_max_turns`: our `--max-turns` was reached.
    MaxTurns { limit: i64, reached: i64 },
}

impl StopReason {
    /// Fill in a limit the terminating event omitted, since we passed it; never report a `0-turn
    /// ceiling`.
    pub fn resolved(self, configured_limit: i64) -> Self {
        match self {
            Self::MaxTurns { limit, reached } => Self::MaxTurns {
                limit: if limit > 0 { limit } else { configured_limit },
                reached,
            },
        }
    }

    /// The clause naming the guard, to follow "Run" / "Background run". Without a turn count it
    /// just names the ceiling.
    pub fn describe(self) -> String {
        match self {
            Self::MaxTurns { limit, reached } if reached > 0 => {
                format!("hit its {limit}-turn ceiling at turn {reached}")
            }
            Self::MaxTurns { limit, .. } => format!("hit its {limit}-turn ceiling"),
        }
    }
}

/// What we extracted from a run. All optional: event shapes change across versions, and garbage
/// output is a failed run, not a crashed runner.
#[derive(Debug, Default, Clone)]
pub struct RunSummary {
    pub session_id: Option<String>,
    pub output_tokens: Option<i64>,
    pub input_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub model: Option<String>,
    /// The authoritative final answer, when the provider gives us one.
    pub result_text: Option<String>,
    /// Fallback: concatenated assistant text, if no final-result event arrives.
    pub assistant_text: String,
    /// A failure the provider reported in-band. Surfaced even on a zero exit,
    /// because "the CLI exited 0 having told us it failed" is a real shape.
    pub error_text: Option<String>,
    /// One of **our own** guards stopped a healthy run — see [`StopReason`].
    pub stop_reason: Option<StopReason>,
}

/// One safe execution-trace event. Only provider adapters see raw tool inputs; raw JSON, reasoning
/// and tool output never reach persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceEvent {
    pub kind: String,
    pub call_id: Option<String>,
    pub tool_name: Option<String>,
    pub phase: String,
    pub summary: String,
}

impl TraceEvent {
    pub fn tool_started(call_id: Option<String>, tool_name: String, summary: String) -> Self {
        Self {
            kind: "tool".into(),
            call_id,
            tool_name: Some(tool_name),
            phase: "started".into(),
            summary,
        }
    }

    pub fn tool_finished(call_id: Option<String>, failed: bool) -> Self {
        Self {
            kind: "tool".into(),
            call_id,
            tool_name: None,
            phase: if failed { "failed" } else { "succeeded" }.into(),
            // The progress writer replaces these from the matching start. The
            // result event intentionally carries no tool output of its own.
            summary: String::new(),
        }
    }

    pub fn notice(summary: String) -> Self {
        Self {
            kind: "notice".into(),
            call_id: None,
            tool_name: None,
            phase: "failed".into(),
            summary,
        }
    }
}

/// One line, whitespace-normalized and Unicode-safe, capped for DB/UI use.
pub(crate) fn bounded(value: &str, max_chars: usize) -> String {
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let mut out = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// A conservative command label: full shell strings can hold credentials, so keep only the
/// executable and a few known subcommands.
/// A WRAPPER precedes the command IN THE SAME SEGMENT, so skip its token and keep scanning
/// (`/bin/zsh -lc 'cargo test'`).
const SHELL_WRAPPERS: &[&str] = &[
    "sh", "bash", "zsh", "env", "time", "nohup", "exec", "command", "sudo",
];

/// SETUP takes its own arguments, so discard the whole segment, or `cd /repo` names `/repo` as the
/// program.
const SHELL_SETUP: &[&str] = &["cd", "export", "set", "unset", "source", ".", "then", "do"];

/// The first token of `segment` that looks like the program being run, plus the
/// argument after it if there is one.
fn segment_parts(segment: &str) -> Option<(String, Option<String>)> {
    let mut executable: Option<String> = None;
    let mut candidate_arg: Option<String> = None;
    for token in segment.split_whitespace() {
        if token.contains('=') || token.starts_with('-') {
            continue;
        }
        let clean = token.trim_matches(|c: char| c == '\'' || c == '"');
        let basename = clean.rsplit('/').next().unwrap_or(clean);
        if executable.is_none() && SHELL_SETUP.contains(&basename) {
            // Discard the SEGMENT, not just the word — see `SHELL_SETUP`.
            return None;
        }
        if executable.is_none() && SHELL_WRAPPERS.contains(&basename) {
            continue;
        }
        if executable.is_none() {
            executable = Some(basename.to_string());
        } else {
            candidate_arg = Some(clean.to_string());
            break;
        }
    }
    executable.map(|e| (e, candidate_arg))
}

/// The fallback for a command that is nothing but shell noise (`export FOO=1`
/// on its own). Same scan, minus the noise rejection, so the label is still the
/// word the user typed rather than "command".
fn first_token_parts(segment: &str) -> Option<(String, Option<String>)> {
    segment
        .split_whitespace()
        .find(|t| !t.contains('=') && !t.starts_with('-'))
        .map(|t| {
            let clean = t.trim_matches(|c: char| c == '\'' || c == '"');
            (
                clean.rsplit('/').next().unwrap_or(clean).to_string(),
                None,
            )
        })
}

pub(crate) fn command_label(command: &str) -> String {
    // Take the first segment that isn't setup noise, falling back to the first segment.
    let segments: Vec<&str> = command
        .split(|c| c == ';' || c == '|' || c == '&')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    let (executable, candidate_arg) = match segments
        .iter()
        .find_map(|segment| segment_parts(segment))
        .or_else(|| segments.first().and_then(|s| first_token_parts(s)))
    {
        Some(parts) => parts,
        None => return "command".into(),
    };
    // A positional argument may itself be a password, token, URL or source
    // snippet. Preserve only a small allow-list of familiar, non-sensitive
    // developer subcommands; every other command still identifies its binary.
    let safe_arg = candidate_arg.filter(|arg| {
        matches!(
            (executable.as_str(), arg.as_str()),
            (
                "cargo",
                "test" | "check" | "build" | "fmt" | "clippy" | "run"
            ) | ("npm" | "pnpm" | "yarn", "test" | "run" | "build" | "install")
                | ("git", "status" | "diff" | "log" | "show" | "rev-parse")
        )
    });
    match safe_arg {
        Some(arg) => bounded(&format!("{executable} {arg}"), 80),
        None => bounded(&executable, 80),
    }
}

#[cfg(test)]
mod trace_tests {
    use super::*;

    #[test]
    /// Labelling a command after setup ("Bash export") looks like information and is worse than
    /// "Bash".
    #[test]
    fn a_label_names_the_command_that_ran_not_the_setup() {
        assert_eq!(
            command_label("export SP=/tmp/x; cd $SP && python3 build.py"),
            "python3"
        );
        assert_eq!(command_label("cd /repo && cargo test"), "cargo test");
        assert_eq!(command_label("set -e; npm run build"), "npm run");
        // A pipe is a segment boundary too — the first real program wins.
        assert_eq!(command_label("cat foo.txt | head -20"), "cat");
    }

    /// A command that is ONLY setup still has to say something. Falling through
    /// to the generic "command" here would lose the one word there was.
    #[test]
    fn a_pure_setup_command_still_names_itself() {
        assert_eq!(command_label("export FOO=1"), "export");
        assert_eq!(command_label("cd /somewhere"), "cd");
    }

    #[test]
    fn command_labels_skip_shell_wrappers_and_inline_assignments() {
        assert_eq!(command_label("/bin/zsh -lc 'cargo test'"), "cargo test");
        assert_eq!(
            command_label("API_TOKEN=do-not-store curl -H 'Authorization: secret' /health"),
            "curl"
        );
    }

    ///  *Keeps the ceiling and daily counter agreeing on tokens**: live sums ask the provider and
    /// *must equal what `finalize` settles on.
    #[test]
    fn the_live_total_reads_each_providers_buckets_in_its_own_units() {
        let mut s = RunSummary {
            input_tokens: Some(1000),
            cache_read_tokens: Some(800),
            output_tokens: Some(50),
            ..Default::default()
        };

        // Claude's four buckets are independent: exactly `TaskRun::total_tokens`.
        assert_eq!(Provider::Claude.live_total(&s), 1850);
        // Codex reports `input_tokens` INCLUDING the cached prefix, so the naive
        // sum counts 800 of them twice.
        assert_eq!(
            Provider::Codex.live_total(&s),
            1050,
            "a live Codex sum must not double-count the cached prefix"
        );

        // And it agrees with what the run will actually be charged: run the real
        // normalization and total the row the way the daily counter does.
        let mut settled = s.clone();
        let req = RunRequest {
            task_id: "t".into(),
            repo: PathBuf::from("/tmp"),
            tier: crate::runner::ToolTier::ReadOnly,
            prompt: String::new(),
            scratch: std::env::temp_dir().join("cxtasks-live-total-test"),
            kind: RunKind::Work,
            model: None,
            max_turns: 150,
            timeout: Duration::from_secs(60),
            token_ceiling: 0,
            extra_mcp: Vec::new(),
        };
        codex::finalize(&mut settled, &req);
        let charged = settled.input_tokens.unwrap_or(0)
            + settled.cache_read_tokens.unwrap_or(0)
            + settled.cache_write_tokens.unwrap_or(0)
            + settled.output_tokens.unwrap_or(0);
        assert_eq!(Provider::Codex.live_total(&s), charged);

        // The clamp too, so the two stay equal on the shape that would underflow
        // rather than only on the normal one.
        s.input_tokens = Some(100);
        s.cache_read_tokens = Some(900);
        let mut settled = s.clone();
        codex::finalize(&mut settled, &req);
        assert_eq!(
            Provider::Codex.live_total(&s),
            settled.input_tokens.unwrap_or(0)
                + settled.cache_read_tokens.unwrap_or(0)
                + settled.output_tokens.unwrap_or(0)
        );
    }

    /// A limit the terminating event didn't state is still ours, so the sentence
    /// a user reads names a real ceiling rather than `0-turn`.
    #[test]
    fn a_stop_reason_without_a_stated_limit_borrows_the_one_we_passed() {
        let stated = StopReason::MaxTurns {
            limit: 30,
            reached: 31,
        };
        assert_eq!(stated.resolved(150), stated, "a stated limit is not ours to rewrite");
        assert_eq!(
            StopReason::MaxTurns {
                limit: 0,
                reached: 31
            }
            .resolved(150)
            .describe(),
            "hit its 150-turn ceiling at turn 31"
        );
        // No turn count is a degradation, not an invitation to invent one.
        assert_eq!(
            StopReason::MaxTurns {
                limit: 0,
                reached: 0
            }
            .resolved(150)
            .describe(),
            "hit its 150-turn ceiling"
        );
    }
}

impl RunSummary {
    /// The final answer if we got one, else whatever the agent said along the
    /// way, else an honest admission that there was nothing.
    pub fn best_text(&self) -> String {
        if let Some(r) = self.result_text.as_deref().filter(|r| !r.trim().is_empty()) {
            return r.to_string();
        }
        let fallback = self.assistant_text.trim();
        if !fallback.is_empty() {
            return fallback.to_string();
        }
        if let Some(e) = self.error_text.as_deref().filter(|e| !e.trim().is_empty()) {
            return e.trim().to_string();
        }
        "(the run produced no output)".to_string()
    }

    /// Add `n` to a bucket, treating `None` as zero. Usage arrives per message
    /// or per turn and has to accumulate.
    pub(crate) fn add(slot: &mut Option<i64>, n: i64) {
        *slot = Some(slot.unwrap_or(0) + n);
    }
}

/// Which CLI a run goes to. A plain enum rather than a boxed trait: there are
/// exactly two, dispatch is a `match`, and the concrete type stays visible in
/// every test assertion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
}

impl Provider {
    pub fn for_executor(executor: BackgroundExecutor) -> Self {
        match executor {
            BackgroundExecutor::Claude => Self::Claude,
            BackgroundExecutor::Codex => Self::Codex,
        }
    }

    pub fn executor(self) -> BackgroundExecutor {
        match self {
            Self::Claude => BackgroundExecutor::Claude,
            Self::Codex => BackgroundExecutor::Codex,
        }
    }

    pub fn for_task(task: &Task) -> Self {
        Self::for_executor(task.bg_executor)
    }

    /// Locate the CLI, or `None` if it isn't installed.
    pub fn find_cli(self) -> Option<PathBuf> {
        match self {
            Self::Claude => crate::dispatch::find_claude_cli(),
            Self::Codex => codex::find_cli(),
        }
    }

    /// Read-only check at **queue** time, so a missing install is reported while the user is
    /// looking. It never touches credentials; re-auth is the user's job.
    pub fn preflight(self) -> Result<(), String> {
        match self {
            Self::Claude => match self.find_cli() {
                Some(_) => Ok(()),
                None => Err("The Claude Code CLI (`claude`) wasn't found on PATH. Install it \
                             (e.g. `npm install -g @anthropic-ai/claude-code`) and try again."
                    .into()),
            },
            Self::Codex => codex::preflight(),
        }
    }

    /// The instructions appended to the shared task context. See
    /// [`crate::dispatch::build_prompt`] for the part both share.
    pub fn prompt_tail(self, task: &Task) -> String {
        match self {
            Self::Claude => claude::prompt_tail(task),
            Self::Codex => codex::prompt_tail(task),
        }
    }

    /// Build the invocation. Pure — spawning is [`crate::runner::process`]'s
    /// job — so a test can assert on the exact argv without running anything.
    pub fn command(self, cli: &Path, req: &RunRequest) -> Command {
        match self {
            Self::Claude => claude::command(cli, req),
            Self::Codex => codex::command(cli, req),
        }
    }

    /// One extra turn for a cut-off run's handoff, or `None` if there's no safe resume. Codex has
    /// no `--max-turns`, so never triggers one.
    pub fn salvage_command(
        self,
        cli: &Path,
        req: &RunRequest,
        task: &Task,
        session_id: &str,
    ) -> Option<Command> {
        match self {
            Self::Claude => Some(claude::salvage_command(cli, req, task, session_id)),
            Self::Codex => None,
        }
    }

    /// Everything this run has touched **so far**, in the units the daily
    /// counter will eventually charge it.
    ///
    /// The per-run ceiling is enforced in the shared poll loop (invariant 7's
    /// neighbourhood: a per-provider copy is how one of them ends up
    /// unbounded), so this is the one piece of it that has to know which CLI
    /// produced the numbers — and it exists because a naive sum of the four
    /// buckets is **wrong for Codex**.
    ///
    /// **"So far" is the load-bearing phrase, and it is only true of Claude.**
    /// Measured against Codex CLI 0.140.0: `codex exec --json` emits exactly
    /// ONE `turn.completed` — the only event carrying usage — at the very end
    /// of the run, even for a multi-step one (verified with a three-tool-call
    /// probe, and again by a real 170-second background run that reported
    /// 1.22M tokens in a single event and was never stopped by a 300k
    /// ceiling). So for Codex this returns 0 for the run's entire life and the
    /// ceiling **cannot fire**; Codex stays bounded by the wall-clock timeout
    /// and the daily cap alone. Claude reports per message and is genuinely
    /// bounded (verified live: killed at 327,875 against a 300,000 ceiling).
    ///
    /// This is not a reason to delete the Codex arm. The normalization is what
    /// the ceiling *would* read the moment that CLI reports incrementally, and
    /// getting it wrong then would be silent. It is a reason not to write
    /// "background runs are bounded at 25M" without saying which agent — the
    /// same discipline [`codex::NETWORK_OFF`] already documents for the
    /// network claim.
    ///
    /// Codex reports `input_tokens` *including* `cached_input_tokens`, and
    /// [`codex::absorb_line`] stores both as reported; the subtraction that
    /// makes those buckets mean what Claude's mean happens in
    /// [`codex::finalize`], at the end of the run. So a live sum would
    /// over-count a Codex run by its whole cache-read volume — nearly 2× on a
    /// cache-heavy run. The ceiling would fire early (the safe direction) but
    /// the number it *recorded* would be one the daily counter later disagreed
    /// with, which is the worse failure: a guard that misreports its own scope.
    ///
    /// Deliberately the same arithmetic `finalize` will settle on, clamp
    /// included, rather than a shortcut that happens to agree in the normal
    /// case. Do **not** move the normalization into `absorb_line` instead:
    /// `finalize`'s doc explains it must run on every exit path, and
    /// per-event subtraction diverges from once-at-the-end the moment an event
    /// carries one field without the other.
    pub fn live_total(self, s: &RunSummary) -> i64 {
        let (input, cached, output, written) = (
            s.input_tokens.unwrap_or(0),
            s.cache_read_tokens.unwrap_or(0),
            s.output_tokens.unwrap_or(0),
            s.cache_write_tokens.unwrap_or(0),
        );
        match self {
            // Four independent buckets, exactly as `TaskRun::total_tokens` sums
            // them.
            Self::Claude => input + cached + output + written,
            Self::Codex => (input - cached).max(0) + cached + output,
        }
    }

    /// Fold one line of stdout into the summary. Must never panic.
    pub fn absorb(self, summary: &mut RunSummary, line: &str) -> Vec<TraceEvent> {
        match self {
            Self::Claude => claude::absorb_line(summary, line),
            Self::Codex => codex::absorb_line(summary, line),
        }
    }

    /// Last word after the process exits — where Codex reads the file it was
    /// told to write its final message into.
    pub fn finalize(self, summary: &mut RunSummary, req: &RunRequest) {
        match self {
            Self::Claude => {}
            Self::Codex => codex::finalize(summary, req),
        }
    }
}

#[cfg(test)]
mod path_tests {
    use super::merge_path;

    #[test]
    fn a_run_gets_the_login_paths_first_and_keeps_the_runners_own() {
        assert_eq!(
            merge_path(Some("/h/.cargo/bin:/h/.local/bin:/usr/bin"), "/usr/bin:/bin"),
            "/h/.cargo/bin:/h/.local/bin:/usr/bin:/bin"
        );
    }

    #[test]
    fn a_host_with_no_login_shell_keeps_what_it_inherited() {
        assert_eq!(merge_path(None, "/usr/bin:/bin"), "/usr/bin:/bin");
    }

    #[test]
    fn a_login_line_that_is_not_a_path_adds_nothing() {
        assert_eq!(merge_path(Some("welcome back"), "/usr/bin"), "/usr/bin");
        assert_eq!(merge_path(Some(""), "/usr/bin"), "/usr/bin");
    }
}

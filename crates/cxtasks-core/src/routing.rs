//! Which host may run which task. A task states a derived [`RunRequirement`], each host a
//! [`HostCapability`] (row in `hosts`), and [`satisfies`] matches them; no per-task locus.
//! `tasks.run_on` optionally names a machine, and such work waits rather than moving.
//! Exactly one host takes unassigned work ([`HostCapability::takes_unassigned`]): two Macs have
//! separate databases and could both claim it.
//! Effective capability is declared (policy, including the `max_tier` ceiling) intersected with
//! observed.
//! Fail closed: `bg_remote_allowed` defaults to 0 and no pre-v23 binary reads it; [`queue_sql`] is
//! generated from the capability, so future task shapes are refused.

use serde::{Deserialize, Serialize};

use crate::db::tasks::Task;
use crate::executor::BackgroundExecutor;
use crate::runner::ToolTier;

/// Where a run's files come from.
///
/// Not "which host" — a kind, so that two mirror hosts are the same case and
/// the routing code never learns a machine's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceKind {
    /// The repo itself, on the machine that owns it. Always preferred: it is
    /// the only kind that is not, by construction, a snapshot of the past.
    Live,
    /// A git mirror of the repo, materialized from a checkpoint commit. The
    /// tree is real and complete as of `snapshot_at`, and stale after it.
    Mirror,
    /// No repo: a scratch directory inside the container's mount set. Invariant 12 is refused
    /// outside a DECLARED workspace; `$HOME` is never one, so the MacBook doesn't declare this.
    /// The mount set is the filesystem guard, and the tool surface (`tasks.bg_mcp_servers`)
    /// replaces the repo gate.
    Detached,
}

impl WorkspaceKind {
    pub const ALL: [WorkspaceKind; 3] = [Self::Live, Self::Mirror, Self::Detached];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Mirror => "mirror",
            Self::Detached => "detached",
        }
    }

    /// Strict parse, for anything a caller typed.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "live" => Ok(Self::Live),
            "mirror" => Ok(Self::Mirror),
            "detached" => Ok(Self::Detached),
            other => Err(format!(
                "unknown workspace kind '{other}' (expected one of {})",
                Self::ALL.iter().map(|w| w.as_str()).collect::<Vec<_>>().join(", ")
            )),
        }
    }

    /// Freshness order, low is better. `Live` beats `Mirror` **always**. `Detached` never competes:
    /// it fits only repo-less tasks (see [`workspace_fits`]).
    pub fn freshness_rank(self) -> i64 {
        match self {
            Self::Live => 0,
            Self::Mirror => 1,
            Self::Detached => 2,
        }
    }
}

impl std::fmt::Display for WorkspaceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a task needs from a host. **Derived, stored nowhere**, so it can't drift from the task row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRequirement {
    pub tier: ToolTier,
    pub executor: BackgroundExecutor,
    /// The repo this task is bound to, if any. A `None` here is not yet
    /// legal — [`crate::dispatch::queue_for_background`] refuses it — and is
    /// the seam Phase 4's detached runs open.
    pub repo_path: Option<String>,
    /// Whether a run at this tier has to be snapshotted first (invariant 7).
    pub needs_checkpoint: bool,
}

impl RunRequirement {
    pub fn for_task(task: &Task) -> Self {
        let tier = ToolTier::for_task(task);
        Self {
            tier,
            executor: task.bg_executor,
            repo_path: task
                .repo_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            needs_checkpoint: tier.needs_checkpoint(),
        }
    }
}

/// What a host says it can do, and what it last reported about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCapability {
    // declared: policy, set by Chris, never probed
    pub id: String,
    /// What to call it in a sentence. "the NAS", not a uuid — every refusal
    /// this module produces gets read by a human deciding what to fix.
    pub label: String,
    pub max_tier: ToolTier,
    pub executors: Vec<BackgroundExecutor>,
    pub workspaces: Vec<WorkspaceKind>,
    pub can_checkpoint: bool,
    pub max_concurrent: i64,
    /// Percent of the global daily budget this host must leave unspent. A **ceiling**, never a
    /// second budget, which could double the burn (see [`crate::runner::gate`]).
    pub headroom_pct: i64,
    /// Tie-break among hosts of equal workspace freshness. Lower wins.
    pub priority: i64,
    pub enabled: bool,
    /// Does this host run tasks that don't name a machine? True for exactly one
    /// host (see the module docs); [`crate::db::hosts::set_default`] moves it.
    #[serde(default)]
    pub takes_unassigned: bool,

    // observed: what the host last said about itself
    pub last_seen_at: Option<String>,
    pub paused: bool,
    /// The host's last [`crate::runner::Gate`], as its debug string. Advisory:
    /// a closed gate warns, it never refuses (see [`satisfies`]).
    pub gate: Option<String>,
    /// Which executors this host actually found installed and logged in.
    /// Intersected with `executors` to give effective capability.
    pub executors_ready: Vec<BackgroundExecutor>,
}

impl HostCapability {
    /// This machine as always: everything, locally.
    /// `queue_sql_for_the_local_host_is_byte_identical_to_the_pre_v23_filter` keeps single-host
    /// behaviour unchanged.
    pub fn local_default(id: String, label: String) -> Self {
        Self {
            id,
            label,
            max_tier: ToolTier::Write,
            executors: BackgroundExecutor::ALL.to_vec(),
            workspaces: vec![WorkspaceKind::Live],
            can_checkpoint: true,
            max_concurrent: 0, // 0 = defer to the global setting
            headroom_pct: 0,
            priority: 0,
            enabled: true,
            takes_unassigned: true,
            last_seen_at: None,
            paused: false,
            gate: None,
            executors_ready: BackgroundExecutor::ALL.to_vec(),
        }
    }

    /// What THIS process declares itself to be (containers via `CXTASKS_HOST_*`); only used to
    /// INSERT a missing row (see [`crate::db::hosts::register_self`]).
    /// `can_checkpoint` is DERIVED, so a mirror host is structurally incapable of write-tier work
    /// ([`Unmet::CannotCheckpoint`]).
    pub fn declared_for_this_host() -> Self {
        let env = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let id = crate::host::host_id();
        let label = env("CXTASKS_HOST_LABEL").unwrap_or_else(|| id.chars().take(8).collect());
        let mut cap = Self::local_default(id, label);

        if let Some(raw) = env("CXTASKS_HOST_WORKSPACES") {
            cap.workspaces = raw
                .split(',')
                .filter_map(|w| WorkspaceKind::parse(w).ok())
                .collect();
        }
        if let Some(raw) = env("CXTASKS_HOST_MAX_TIER") {
            if let Ok(t) = ToolTier::parse(&raw) {
                cap.max_tier = t;
            }
        }
        if let Some(raw) = env("CXTASKS_HOST_EXECUTORS") {
            cap.executors = raw
                .split(',')
                .filter_map(|e| BackgroundExecutor::parse(e).ok())
                .collect();
        }
        let num = |k: &str| env(k).and_then(|v| v.parse::<i64>().ok());
        if let Some(v) = num("CXTASKS_HOST_MAX_CONCURRENT") {
            cap.max_concurrent = v;
        }
        if let Some(v) = num("CXTASKS_HOST_HEADROOM_PCT") {
            cap.headroom_pct = v;
        }
        if let Some(v) = num("CXTASKS_HOST_PRIORITY") {
            cap.priority = v;
        }

        // Derived last, so it reflects whatever the workspace declaration
        // ended up being rather than what it started as.
        cap.can_checkpoint = cap.is_local();
        // Only a machine holding the trees can be the default, and
        // `db::hosts::register_self` refuses a second one.
        cap.takes_unassigned = cap.is_local();
        // Observed starts empty and is filled by the first heartbeat. Declaring
        // an executor READY before looking would defeat the whole intersection.
        cap.executors_ready = Vec::new();
        cap
    }

    /// Does this host hold the working trees? Derived from having a `Live` workspace.
    pub fn is_local(&self) -> bool {
        self.workspaces.contains(&WorkspaceKind::Live)
    }

    /// A host with no workspace only evaluates its scripts; [`queue_sql`] and [`satisfies`] already
    /// give it no tasks. Declared by `CXTASKS_HOST_WORKSPACES=none`.
    pub fn is_scripts_only(&self) -> bool {
        self.workspaces.is_empty()
    }

    /// "Whose is it" for the queue and agent lane. A script tripwire with no `run_on` belongs
    /// instead to whichever hosts hold the file.
    pub fn is_mine(&self, run_on: Option<&str>) -> bool {
        match run_on {
            Some(id) => id == self.id,
            None => self.takes_unassigned,
        }
    }

    /// The opt-in column this host's drain tests. Skew guard: a remote-only task is invisible to
    /// older binaries, which all test `bg_allowed`.
    pub fn enabled_column(&self, executor: BackgroundExecutor) -> &'static str {
        if self.is_local() {
            executor.enabled_column()
        } else {
            "bg_remote_allowed"
        }
    }

    /// Declared ∩ observed, but only once there IS an observation: an unheartbeated host is taken
    /// at its word, or a fresh install could queue nothing. At worst one failed preflight.
    pub fn effective_executors(&self) -> Vec<BackgroundExecutor> {
        if self.last_seen_at.is_none() {
            return self.executors.clone();
        }
        self.executors
            .iter()
            .copied()
            .filter(|e| self.executors_ready.contains(e))
            .collect()
    }

    /// Never-reported (`last_seen_at IS NULL`) or unparsable stamps count as alive, so neither a
    /// new host nor a bad timestamp breaks queueing.
    pub fn is_alive(&self, stale_after_minutes: i64) -> bool {
        let Some(seen) = self.last_seen_at.as_deref() else {
            return true;
        };
        let Some(at) = parse_stamp(seen) else {
            return true;
        };
        chrono::Utc::now().signed_duration_since(at).num_minutes() < stale_after_minutes
    }
}

///  *Two timestamp formats coexist**: Rust's ISO-8601 with `Z` and SQLite's zoneless
/// *`datetime('now')`. A `last_seen_at` synced from another host may be either.
pub fn parse_stamp(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let raw = raw.trim();
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(d.with_timezone(&chrono::Utc));
    }
    for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"] {
        if let Ok(n) = chrono::NaiveDateTime::parse_from_str(raw, fmt) {
            return Some(n.and_utc());
        }
    }
    None
}

/// Why a host can't run a task. Each variant carries what the reader needs to fix it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unmet {
    Disabled,
    TierExceeded { max: ToolTier, needs: ToolTier },
    ExecutorNotDeclared { executor: BackgroundExecutor },
    ExecutorNotReady { executor: BackgroundExecutor },
    NoWorkspaceKind,
    /// The host could run it, but has no mirror of this repo yet.
    NoMirror { repo: String },
    CannotCheckpoint,
}

impl Unmet {
    /// How informative a refusal is, used to choose among one host's workspace kinds (see
    /// [`satisfies`]).
    fn specificity(&self) -> u8 {
        match self {
            Self::NoWorkspaceKind => 0,
            Self::NoMirror { .. } => 1,
            Self::CannotCheckpoint => 2,
            Self::ExecutorNotReady { .. } => 3,
            Self::ExecutorNotDeclared { .. } => 3,
            Self::TierExceeded { .. } => 4,
            Self::Disabled => 5,
        }
    }
}

impl std::fmt::Display for Unmet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => write!(f, "is switched off"),
            Self::TierExceeded { max, needs } => write!(
                f,
                "is capped at {max} and this task asks for {needs}",
                max = max.as_str(),
                needs = needs.as_str()
            ),
            Self::ExecutorNotDeclared { executor } => {
                write!(f, "is not set up to run {}", executor.label())
            }
            Self::ExecutorNotReady { executor } => write!(
                f,
                "has {} declared but last reported it missing or logged out",
                executor.label()
            ),
            Self::NoWorkspaceKind => write!(f, "has no workspace kind that fits this task"),
            Self::NoMirror { repo } => {
                write!(f, "has no mirror of {repo} yet")
            }
            Self::CannotCheckpoint => write!(
                f,
                "cannot take a checkpoint, and this task may write to the tree"
            ),
        }
    }
}

/// Can this host run this task, and with what workspace? Pure for testing: a mistake gives an
/// unattended agent more reach than granted. `mirrors` is unused on a local host.
pub fn satisfies(
    cap: &HostCapability,
    req: &RunRequirement,
    mirrors: &[String],
) -> Result<WorkspaceKind, Unmet> {
    if !cap.enabled {
        return Err(Unmet::Disabled);
    }
    if req.tier.rank() > cap.max_tier.rank() {
        return Err(Unmet::TierExceeded {
            max: cap.max_tier,
            needs: req.tier,
        });
    }
    if !cap.executors.contains(&req.executor) {
        return Err(Unmet::ExecutorNotDeclared {
            executor: req.executor,
        });
    }
    if !cap.effective_executors().contains(&req.executor) {
        return Err(Unmet::ExecutorNotReady {
            executor: req.executor,
        });
    }
    if req.needs_checkpoint && !cap.can_checkpoint {
        return Err(Unmet::CannotCheckpoint);
    }

    // Try the freshest declared workspace first, so `Live` beats `Mirror` as a property of the
    // type.
    let mut kinds: Vec<WorkspaceKind> = cap.workspaces.clone();
    kinds.sort_by_key(|k| k.freshness_rank());

    // Keep the MOST SPECIFIC refusal, so "has no mirror of /repo yet" isn't replaced by a dead-end
    // `NoWorkspaceKind`.
    let mut best: Option<Unmet> = None;
    for kind in kinds {
        match workspace_fits(kind, req, mirrors) {
            Ok(()) => return Ok(kind),
            Err(e) => {
                if best.as_ref().map(|b| e.specificity() > b.specificity()).unwrap_or(true) {
                    best = Some(e);
                }
            }
        }
    }
    Err(best.unwrap_or(Unmet::NoWorkspaceKind))
}

/// Whether one workspace kind can serve one requirement.
fn workspace_fits(
    kind: WorkspaceKind,
    req: &RunRequirement,
    mirrors: &[String],
) -> Result<(), Unmet> {
    match kind {
        // Invariant 12, unchanged: a background run is refused outside a
        // bounded workspace, and for a live host a repo is the only kind there
        // is.
        WorkspaceKind::Live => match req.repo_path.as_deref() {
            Some(_) => Ok(()),
            None => Err(Unmet::NoWorkspaceKind),
        },
        WorkspaceKind::Mirror => match req.repo_path.as_deref() {
            Some(repo) => {
                if mirrors.iter().any(|m| m == repo) {
                    Ok(())
                } else {
                    Err(Unmet::NoMirror { repo: repo.into() })
                }
            }
            None => Err(Unmet::NoWorkspaceKind),
        },
        // A task WITH a repo must never land detached: it would report the code doesn't exist.
        WorkspaceKind::Detached => match req.repo_path.as_deref() {
            None => Ok(()),
            Some(_) => Err(Unmet::NoWorkspaceKind),
        },
    }
}

/// The capability half of [`crate::db::tasks::list_queued_for_background`]'s query. Generated from
/// the capability, not hand-written, so a new tier or flag is refused by default.
/// [`BackgroundExecutor::enabled_sql`]: crate::executor::BackgroundExecutor::enabled_sql
pub fn queue_sql(cap: &HostCapability) -> String {
    let mut clauses: Vec<String> = Vec::new();

    // opt-in, per executor, in the column this host is entitled to read
    let enabled: Vec<String> = cap
        .effective_executors()
        .iter()
        .map(|e| {
            format!(
                "(bg_executor = '{}' AND {} = 1)",
                e.as_str(),
                cap.enabled_column(*e)
            )
        })
        .collect();
    clauses.push(if enabled.is_empty() {
        // A host with no usable executor drains nothing. Not an error: it is
        // exactly what a NAS whose Claude login expired should do, and it must
        // be expressible in SQL rather than as a special case above it.
        "0 = 1".to_string()
    } else {
        format!("({})", enabled.join(" OR "))
    });

    let mut workspace: Vec<String> = cap
        .workspaces
        .iter()
        .map(|k| workspace_sql(*k).to_string())
        .collect();
    workspace.dedup();
    if workspace.is_empty() {
        clauses.push("0 = 1".to_string());
    } else if workspace.len() == 1 {
        clauses.push(workspace.remove(0));
    } else {
        clauses.push(format!(
            "({})",
            workspace
                .iter()
                .map(|w| format!("({w})"))
                .collect::<Vec<_>>()
                .join(" OR ")
        ));
    }

    // tier ceiling, and ONLY when it constrains
    //
    // A `Write` host adds nothing, which is what keeps the local host's query
    // byte-identical to the one that predates this module.
    if let Some(tier) = tier_sql(cap.max_tier) {
        clauses.push(tier);
    }

    // ownership: a claim here is the claim, so two hosts can't both match
    let id = cap.id.replace('\'', "''");
    clauses.push(if cap.takes_unassigned {
        format!("(run_on IS NULL OR run_on = '{id}')")
    } else {
        format!("run_on = '{id}'")
    });

    clauses.join(" AND ")
}

/// `Live` and `Mirror` agree today; the duplication is deliberate, for when a kind doesn't need a
/// repo.
fn workspace_sql(kind: WorkspaceKind) -> &'static str {
    match kind {
        WorkspaceKind::Live => "repo_path IS NOT NULL AND TRIM(repo_path) <> ''",
        WorkspaceKind::Mirror => "repo_path IS NOT NULL AND TRIM(repo_path) <> ''",
        // **The fail-closed encoding is free.** Every drain query that predates
        // Phase 4 — including this one for any host not declaring `Detached` —
        // already carries `repo_path IS NOT NULL`, so a detached task is
        // invisible to a leftover runner with NO new column. The existing guard
        // is the skew guard, which is worth saying out loud because the next
        // reader will go looking for a third flag and not find one.
        WorkspaceKind::Detached => "repo_path IS NULL OR TRIM(repo_path) = ''",
    }
}

/// SQL that is true only for tasks at or below a ceiling — `None` when the
/// ceiling is the top tier and therefore constrains nothing.
fn tier_sql(max: ToolTier) -> Option<String> {
    match max {
        ToolTier::Write => None,
        ToolTier::Shell => Some("bg_writes_allowed = 0".to_string()),
        ToolTier::ReadOnly => {
            Some("bg_writes_allowed = 0 AND bg_shell_allowed = 0".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nas() -> HostCapability {
        HostCapability {
            id: "nas".into(),
            label: "the NAS".into(),
            max_tier: ToolTier::ReadOnly,
            executors: vec![BackgroundExecutor::Claude],
            workspaces: vec![WorkspaceKind::Mirror],
            can_checkpoint: false,
            max_concurrent: 1,
            headroom_pct: 50,
            priority: 10,
            enabled: true,
            takes_unassigned: false,
            last_seen_at: None,
            paused: false,
            gate: None,
            executors_ready: vec![BackgroundExecutor::Claude],
        }
    }

    fn mac() -> HostCapability {
        HostCapability::local_default("mac".into(), "this Mac".into())
    }

    fn req(tier: ToolTier, repo: Option<&str>) -> RunRequirement {
        RunRequirement {
            tier,
            executor: BackgroundExecutor::Claude,
            repo_path: repo.map(str::to_string),
            needs_checkpoint: tier.needs_checkpoint(),
        }
    }

    ///  *Protects the single-host case**: the Mac's drain query is compared byte for byte. If this
    /// *fails, ask why local behaviour changed before updating it.
    #[test]
    fn a_task_belongs_to_the_machine_it_names_and_the_rest_to_the_default() {
        let mut laptop = mac();
        laptop.id = "laptop".into();
        laptop.takes_unassigned = false;
        let mini = mac();
        assert!(mini.is_mine(None));
        assert!(!laptop.is_mine(None), "two hosts draining unassigned work is a double claim");
        assert!(laptop.is_mine(Some("laptop")));
        assert!(!mini.is_mine(Some("laptop")));
        assert!(!nas().is_mine(None));
    }

    /// The drain predicate, not just the helper: this SQL is the last gate
    /// before an unattended agent starts on a tree.
    #[test]
    fn only_the_default_host_drain_can_match_an_unassigned_task() {
        let mut laptop = mac();
        laptop.id = "o'brien".into();
        laptop.takes_unassigned = false;
        assert!(queue_sql(&mac()).contains("(run_on IS NULL OR run_on = 'mac')"));
        let sql = queue_sql(&laptop);
        assert!(sql.ends_with("run_on = 'o''brien'"), "quoted, and no NULL arm: {sql}");
        assert!(!sql.contains("run_on IS NULL"));
    }

    #[test]
    fn queue_sql_for_the_local_host_is_byte_identical_to_the_pre_v23_filter() {
        // Identical but for ownership, the one clause a lone Mac can't skip: a
        // task naming another machine has to stay invisible to it.
        let cap = mac();
        let pre_v23 = format!(
            "{} AND repo_path IS NOT NULL AND TRIM(repo_path) <> '' \
             AND (run_on IS NULL OR run_on = '{}')",
            BackgroundExecutor::enabled_sql(),
            cap.id
        );
        assert_eq!(queue_sql(&cap), pre_v23);
    }

    /// The generated half of failing closed: a read-only host's own SQL denies
    /// the two flags it is not allowed to honour, so it cannot claim a
    /// write-tier task even if one is somehow marked remote-eligible.
    #[test]
    fn a_read_only_host_denies_write_and_shell_in_its_own_drain_sql() {
        let sql = queue_sql(&nas());
        assert!(sql.contains("bg_writes_allowed = 0"), "{sql}");
        assert!(sql.contains("bg_shell_allowed = 0"), "{sql}");
        // And it reads the remote column, not the legacy one.
        assert!(sql.contains("bg_remote_allowed = 1"), "{sql}");
        assert!(
            !sql.contains("bg_allowed = 1"),
            "a remote host must never test the column a pre-v23 runner owns: {sql}"
        );
    }

    /// The skew guard, stated as the property rather than the mechanism: a
    /// task marked remote-only is invisible to the query the local host runs.
    #[test]
    fn the_local_hosts_query_cannot_see_the_remote_opt_in_column() {
        assert!(!queue_sql(&mac()).contains("bg_remote_allowed"));
    }

    #[test]
    fn a_host_that_looked_and_found_no_executor_drains_nothing() {
        let mut h = nas();
        h.executors_ready.clear();
        h.last_seen_at = Some(chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string());
        assert!(queue_sql(&h).contains("0 = 1"));
    }

    /// **The fresh-install case.** A host that has never heartbeated is taken
    /// at its word, or the app refuses to queue on a new machine until a
    /// process the user may not have started yet has ticked once.
    #[test]
    fn a_host_that_has_never_looked_is_taken_at_its_word() {
        let mut h = nas();
        h.executors_ready.clear();
        assert!(h.last_seen_at.is_none());
        assert_eq!(h.effective_executors(), vec![BackgroundExecutor::Claude]);
        assert!(satisfies(&h, &req(ToolTier::ReadOnly, Some("/repo")), &["/repo".into()]).is_ok());
    }

    #[test]
    fn a_read_only_host_refuses_a_write_task_naming_both_tiers() {
        let mirrors = vec!["/repo".to_string()];
        let err = satisfies(&nas(), &req(ToolTier::Write, Some("/repo")), &mirrors).unwrap_err();
        assert_eq!(
            err,
            Unmet::TierExceeded {
                max: ToolTier::ReadOnly,
                needs: ToolTier::Write
            }
        );
        // The message is the product here — it is what the user reads when a
        // queue is refused, and "no host available" would be a dead end.
        let msg = err.to_string();
        assert!(msg.contains("read-only"), "{msg}");
        assert!(msg.contains("write"), "{msg}");
    }

    #[test]
    fn a_mirror_host_refuses_a_repo_it_has_not_mirrored_yet() {
        let err = satisfies(&nas(), &req(ToolTier::ReadOnly, Some("/repo")), &[]).unwrap_err();
        assert_eq!(
            err,
            Unmet::NoMirror {
                repo: "/repo".into()
            }
        );
    }

    #[test]
    fn a_mirror_host_accepts_a_read_only_task_it_has_a_mirror_for() {
        let mirrors = vec!["/repo".to_string()];
        assert_eq!(
            satisfies(&nas(), &req(ToolTier::ReadOnly, Some("/repo")), &mirrors).unwrap(),
            WorkspaceKind::Mirror
        );
    }

    /// Freshness dominates. A host that has both must use the live tree, or a
    /// local run silently starts answering questions about the past.
    #[test]
    fn live_beats_mirror_when_a_host_declares_both() {
        let mut h = mac();
        h.workspaces = vec![WorkspaceKind::Mirror, WorkspaceKind::Live];
        assert_eq!(
            satisfies(&h, &req(ToolTier::ReadOnly, Some("/repo")), &[]).unwrap(),
            WorkspaceKind::Live,
            "declaring a mirror must not demote a host that holds the real tree"
        );
    }

    /// Declared ∩ observed. A NAS whose Claude login expired is not a NAS that
    /// can run Claude tasks, however it is configured.
    #[test]
    fn a_declared_executor_that_is_not_ready_refuses_and_says_which_half_failed() {
        let mut h = nas();
        h.executors_ready.clear();
        // A heartbeat is what makes an empty ready-list mean "I looked and it
        // is not there" rather than "nobody has looked yet".
        h.last_seen_at = Some(chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string());
        let err = satisfies(&h, &req(ToolTier::ReadOnly, Some("/repo")), &[]).unwrap_err();
        assert_eq!(
            err,
            Unmet::ExecutorNotReady {
                executor: BackgroundExecutor::Claude
            }
        );
        assert!(err.to_string().contains("logged out"), "{err}");
    }

    #[test]
    fn a_host_that_cannot_checkpoint_refuses_anything_that_may_write() {
        let mut h = mac();
        h.can_checkpoint = false;
        let err = satisfies(&h, &req(ToolTier::Write, Some("/repo")), &[]).unwrap_err();
        assert_eq!(err, Unmet::CannotCheckpoint);
        // ...but a read-only task is still fine, because it needs no snapshot.
        assert!(satisfies(&h, &req(ToolTier::ReadOnly, Some("/repo")), &[]).is_ok());
    }

    #[test]
    fn a_disabled_host_refuses_everything_before_looking_at_anything_else() {
        let mut h = mac();
        h.enabled = false;
        assert_eq!(
            satisfies(&h, &req(ToolTier::ReadOnly, Some("/repo")), &[]).unwrap_err(),
            Unmet::Disabled
        );
    }

    /// A host that has never checked in is new, not dead. Refusing here would
    /// mean registering a host breaks queueing until its first tick.
    #[test]
    fn a_host_that_has_never_reported_counts_as_alive() {
        assert!(mac().is_alive(10));
    }

    #[test]
    fn a_host_that_reported_long_ago_counts_as_dead() {
        let mut h = mac();
        h.last_seen_at = Some(
            (chrono::Utc::now() - chrono::Duration::hours(3))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
        );
        assert!(!h.is_alive(10));
        h.last_seen_at = Some(chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string());
        assert!(h.is_alive(10));
    }

    #[test]
    fn workspace_kind_round_trips_and_rejects_junk() {
        for k in WorkspaceKind::ALL {
            assert_eq!(WorkspaceKind::parse(k.as_str()).unwrap(), k);
        }
        assert!(WorkspaceKind::parse("ephemeral").is_err());
        assert!(WorkspaceKind::parse("").is_err());
    }

    // detached

    fn container() -> HostCapability {
        let mut c = nas();
        c.workspaces = vec![WorkspaceKind::Mirror, WorkspaceKind::Detached];
        c
    }

    /// **The reason the MacBook does not declare it.** A detached run gets
    /// unsupervised read over whatever its workspace can reach, and on the Mac
    /// that would be every client repo, ~/.ssh and the notes vault.
    #[test]
    fn the_local_host_refuses_a_detached_task() {
        let req = RunRequirement {
            tier: ToolTier::ReadOnly,
            executor: BackgroundExecutor::Claude,
            repo_path: None,
            needs_checkpoint: false,
        };
        assert_eq!(
            satisfies(&mac(), &req, &[]).unwrap_err(),
            Unmet::NoWorkspaceKind
        );
        assert_eq!(satisfies(&container(), &req, &[]).unwrap(), WorkspaceKind::Detached);
    }

    /// Repo-less interpretations don't go through `satisfies` (they hold no tools). Repo-less WORK
    /// must still get `NoWorkspaceKind` from the Mac at every tier, or an unattended agent gets
    /// `$HOME`.
    #[test]
    fn the_local_host_still_refuses_repo_less_WORK_at_every_tier() {
        for tier in [ToolTier::ReadOnly, ToolTier::Shell, ToolTier::Write] {
            let r = req(tier, None);
            let err = satisfies(&mac(), &r, &[]).unwrap_err();
            assert!(
                matches!(err, Unmet::NoWorkspaceKind | Unmet::CannotCheckpoint),
                "a repo-less {tier:?} run was admitted on the Mac: {err:?}"
            );
        }
    }

    /// The skew guard, for the shape that did not exist before: a repo-less
    /// task is invisible to the drain query of **every** host that does not
    /// declare `Detached` — including this Mac, and including a leftover runner
    /// that has never heard of an on-trip policy. Nothing was added to make
    /// that true; the pre-Phase-4 `repo_path IS NOT NULL` is still the guard,
    /// which is why no new flag exists and the next reader should not add one.
    #[test]
    fn a_repo_less_task_stays_invisible_to_the_local_drain_however_its_tripwire_is_set() {
        let sql = queue_sql(&mac());
        assert!(sql.contains("repo_path IS NOT NULL"), "{sql}");
        assert!(!sql.contains("repo_path IS NULL"), "{sql}");
        // And the drain predicate knows nothing about tripwires at all — a
        // policy a leftover binary cannot read can therefore not change what it
        // claims.
        assert!(!sql.contains("tripwire"), "{sql}");
        assert!(!sql.contains("interpret"), "{sql}");
    }

    /// The complement, and it matters as much: a task WITH a repo must never
    /// land detached, or it runs against an empty scratch directory and
    /// reports — confidently — that the code does not exist.
    #[test]
    fn a_task_with_a_repo_never_lands_in_a_detached_workspace() {
        let mirrors = vec!["/repo".to_string()];
        assert_eq!(
            satisfies(&container(), &req(ToolTier::ReadOnly, Some("/repo")), &mirrors).unwrap(),
            WorkspaceKind::Mirror,
            "a repo-bound task took the detached branch"
        );
        // ...and with no mirror it refuses rather than falling through to
        // detached, which would look like success.
        assert_eq!(
            satisfies(&container(), &req(ToolTier::ReadOnly, Some("/repo")), &[]).unwrap_err(),
            Unmet::NoMirror { repo: "/repo".into() }
        );
    }

    /// The fail-closed encoding, in the SQL rather than in prose: a host that
    /// does not declare `Detached` generates a query carrying
    /// `repo_path IS NOT NULL`, so a detached task is invisible to it — and to
    /// every runner that predates the whole idea.
    #[test]
    fn a_host_without_a_detached_workspace_cannot_express_the_claim() {
        let sql = queue_sql(&mac());
        assert!(sql.contains("repo_path IS NOT NULL"), "{sql}");
        assert!(!sql.contains("repo_path IS NULL"), "{sql}");

        // The container's query admits BOTH shapes, because it declares both.
        let sql = queue_sql(&container());
        assert!(sql.contains("repo_path IS NOT NULL"), "{sql}");
        assert!(sql.contains("repo_path IS NULL"), "{sql}");
    }
}

//! Free text in, a routed task out.
//!
//! One sentence typed on a phone — "rerun the seo report for globex" — has to
//! become a task in the right project, against the right repo, optionally with
//! an agent already running against it. This module is the composition that
//! does it, and [`route`] is the part that earns its keep.
//!
//! # Why routing is SQL and not a model
//!
//! The obvious design is to hand the sentence and the project list to a judge.
//! It was measured against the real database first, and it loses on the only
//! cases that matter, for a reason already written down in a different repo:
//!
//! > "A vocabulary gap. No reranker can fix it: a judge never sees a row the
//! > retriever dropped. Only more evidence on the row can."
//! > — `vault-mcp/docs/launcher.md`
//!
//! A judge that is shown project NAMES cannot know that "globex" means
//! `CXVentures`, because Globex is a client whose name appears in no project. That
//! knowledge exists in exactly one place — the tasks already filed — which is
//! what [`history_candidates`] reads. Measured on the live database, the
//! history vote put `CXVentures` at 23.1 against a 6.7 runner-up for that
//! sentence.
//!
//! So the order is: what the caller said, then the project's own name, then
//! what history says. [`crate::jev`] is consulted for the fuzzy judgments it IS
//! good at — priority, whether the brief is actionable, whether it is too vague
//! to hand an unattended agent — and it gets the last word on the project only
//! when nothing deterministic cleared the bar.
//!
//! # Why the thresholds are what they are
//!
//! [`MIN_SHARE`], [`MIN_SUPPORT`] and [`MIN_RATIO`] were fitted to four real
//! sentences against the live database, which is a small sample and is stated
//! here rather than hidden. All three are deliberately **scale-free**, because
//! the first cut used an absolute bm25 floor and it only worked on a database
//! the size of the one it was measured on. Their job is not to be right every
//! time; it is to
//! **decline** rather than guess, because the client renders the pick as a chip
//! the user can change in one tap. A wrong confident answer costs a task filed
//! against the wrong repo. A declined answer costs one tap.
//!
//! The case that set the floor is "buy milk", which has no project and whose
//! best history vote was 9.5 from 2 supporting tasks — over [`MIN_RATIO`], so a
//! ratio test alone would have wrongly filed a grocery errand under a software
//! project.

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::db;
use crate::db::projects::Project;
use crate::db::tasks::{NewTask, Task, NOT_DELETED};
use crate::error::AppError;
use crate::executor::BackgroundExecutor;
use crate::runner::ToolTier;

/// How many FTS hits get a vote. Beyond this the tail is noise: every weakly
/// matching task in the database would otherwise add a little weight to its own
/// project, which favours whichever project simply has the most tasks.
const VOTE_WINDOW: usize = 12;

/// The winner needs this share of all weight in the window. A share, not an absolute bm25 score,
/// because bm25 is corpus-relative and a fixed floor would route nothing on a fresh install.
const MIN_SHARE: f64 = 0.5;

/// ...supported by at least this many distinct tasks, so one freak match never routes anything
/// ("buy milk" has 2).
const MIN_SUPPORT: usize = 3;

/// ...and lead the runner-up by this factor.
const MIN_RATIO: f64 = 2.0;

/// A name word shorter than this never matches.
///
/// Two-letter fragments of a project name ("x" in "Chris X") appear in ordinary
/// prose constantly and would route on nothing.
const MIN_NAME_WORD: usize = 3;

/// Where a title stops and the body begins.
const TITLE_CHARS: usize = 72;

/// How many of a project's own task words enrich its Jev criterion (free text).
const CRITERION_TERMS: usize = 8;

/// What decided the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    /// The caller named it. Never second-guessed.
    Explicit,
    /// A word of the project's own name appears in the text.
    Name,
    /// Tasks already filed under it match the text.
    History,
    /// Nothing deterministic cleared the bar and Jev chose.
    Jev,
    /// The request continues a task already in the thread, so it is filed
    /// where that task is. Nothing was routed.
    Thread,
}

/// A repo can be a destination on its own: `project` and `repo_path` are independent, and many
/// tasks have a repo but no project.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestKind {
    #[default]
    Project,
    /// A working directory no project owns.
    Repo,
}

/// `score` is only comparable within one `basis`, so [`route`] resolves the bases in order instead
/// of merging numbers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    /// What to call it: a project's name, or for a bare repo its folder name.
    /// The field keeps its old name because the installed phone build decodes it.
    pub project: String,
    pub score: f64,
    /// Distinct tasks behind a history vote. Always 0 for a name match.
    pub support: usize,
    pub basis: Basis,
    #[serde(default)]
    pub kind: DestKind,
    /// Set when `kind` is [`DestKind::Repo`]: the directory itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_path: Option<String>,
}

impl Candidate {
    fn of(dest: &Dest, score: f64, support: usize, basis: Basis) -> Self {
        match dest {
            Dest::Project(name) => Candidate {
                project: name.clone(),
                score,
                support,
                basis,
                kind: DestKind::Project,
                repo_path: None,
            },
            Dest::Repo { label, path } => Candidate {
                project: label.clone(),
                score,
                support,
                basis,
                kind: DestKind::Repo,
                repo_path: Some(path.clone()),
            },
        }
    }

    fn dest(&self) -> Dest {
        match (&self.kind, &self.repo_path) {
            (DestKind::Repo, Some(path)) => {
                Dest::Repo { label: self.project.clone(), path: path.clone() }
            }
            _ => Dest::Project(self.project.clone()),
        }
    }
}

/// A place work can go. The internal spelling of [`Candidate`], with equality
/// so a history vote can tally by destination.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Dest {
    Project(String),
    Repo { label: String, path: String },
}

/// The routing decision, including the runners-up.
///
/// `pick` is `None` when nothing cleared the bar. That is a normal outcome and
/// not an error: the client shows `candidates` and the user taps one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Routing {
    /// The project chosen. `None` when nothing was chosen OR when the choice is
    /// a bare repo, which is [`Routing::repo`].
    pub pick: Option<String>,
    /// The directory chosen, when the destination is a repo no project owns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub basis: Option<Basis>,
    pub candidates: Vec<Candidate>,
}

impl Routing {
    /// Is there anywhere for the work to go?
    pub fn placed(&self) -> bool {
        self.pick.is_some() || self.repo.is_some()
    }
}

/// Lowercase alphanumeric words, punctuation dropped.
///
/// `split_whitespace` alone leaves "globex," and "globex" as different words, which
/// is the difference between routing a sentence and not.
fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect()
}

/// A directory work is filed against that no project owns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BareRepo {
    /// The folder's own name, which is what a person calls it.
    pub label: String,
    pub path: String,
}

/// Rejects the filesystem root and anyone's home directory (invariant 12). Structural, not "MY
/// home", because the NAS server reads paths written on the Mac.
fn is_workspace(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    match parts.as_slice() {
        [] | [_] => false,
        [root, _] if matches!(*root, "Users" | "home") => false,
        _ => true,
    }
}

fn folder_label(path: &str) -> String {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path).to_string()
}

/// Repos the tasks use that no project owns, most-used first; there is no registry. Owned repos are
/// omitted to avoid two chips for one place.
pub fn bare_repos(conn: &Connection) -> Result<Vec<BareRepo>, AppError> {
    let sql = format!(
        "SELECT repo_path, COUNT(*) AS n FROM tasks
          WHERE {NOT_DELETED} AND repo_path IS NOT NULL AND TRIM(repo_path) <> ''
          GROUP BY repo_path COLLATE NOCASE
          ORDER BY n DESC, repo_path ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let raw = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out: Vec<BareRepo> = Vec::new();
    for path in raw {
        let path = db::projects::normalize_repo_path(&path);
        if !is_workspace(&path)
            || out.iter().any(|r| r.path.eq_ignore_ascii_case(&path))
            || db::projects::for_repo_path(conn, &path)?.is_some()
        {
            continue;
        }
        out.push(BareRepo { label: folder_label(&path), path });
    }
    Ok(out)
}

/// The WHOLE folder name must appear, as one word or with every hyphenated part
/// (`globex-course-studio` needs all three). Folder names are generic, so "studio" alone must not
/// match.
fn repo_name_score(label: &str, hay: &[String]) -> usize {
    let parts = words(label);
    let compact: String = parts.concat();
    let len = compact.chars().count();
    if len < MIN_NAME_WORD {
        return 0;
    }
    if hay.contains(&compact) || (!parts.is_empty() && parts.iter().all(|p| hay.contains(p))) {
        len
    } else {
        0
    }
}

/// Scored by matched characters, not words, so the longer, more specific name wins.
fn name_candidates(projects: &[Project], repos: &[BareRepo], text: &str) -> Vec<Candidate> {
    let hay = words(text);
    let mut out: Vec<Candidate> = projects
        .iter()
        .filter_map(|p| {
            let score: usize = words(&p.name)
                .iter()
                .filter(|w| w.chars().count() >= MIN_NAME_WORD && hay.contains(w))
                .map(|w| w.chars().count())
                .sum();
            (score > 0).then(|| {
                Candidate::of(&Dest::Project(p.name.clone()), score as f64, 0, Basis::Name)
            })
        })
        .collect();
    out.extend(repos.iter().filter_map(|r| {
        let score = repo_name_score(&r.label, &hay);
        (score > 0).then(|| {
            Candidate::of(
                &Dest::Repo { label: r.label.clone(), path: r.path.clone() },
                score as f64,
                0,
                Basis::Name,
            )
        })
    }));
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    out
}

/// ORs the tokens, unlike [`crate::db::search::build_match_expr`]: bm25's IDF downweights common
/// words, so there is deliberately no stopword list.
/// Quote every token and double an interior `"` (gotcha #26), or input like "budget (" is a syntax
/// error that silently matches nothing.
fn or_match_expr(text: &str) -> Option<String> {
    let parts: Vec<String> = text
        .split_whitespace()
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    (!parts.is_empty()).then(|| parts.join(" OR "))
}

fn has_fts(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='tasks_fts')",
        [],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

/// Places that already own tasks matching this text. bm25 is summed in Rust because SQLite refuses
/// `bm25()` inside an aggregate.
/// A task votes for its project, else the project owning its repo, else the repo itself. Tasks with
/// neither are excluded, so the absence of a decision can't vote on it.
fn history_candidates(conn: &Connection, text: &str) -> Result<Vec<Candidate>, AppError> {
    if !has_fts(conn) {
        return Ok(Vec::new());
    }
    let Some(expr) = or_match_expr(text) else {
        return Ok(Vec::new());
    };
    // Over-fetched, because the two windows below are filled independently and a
    // row whose only repo is somebody's home directory is dropped.
    let sql = format!(
        "SELECT t.project, t.repo_path, -bm25(tasks_fts, 4.0, 1.0, 2.0) AS w
           FROM tasks_fts f
           JOIN tasks t ON t.rowid = f.rowid
          WHERE tasks_fts MATCH ?1
            AND ((t.project IS NOT NULL AND t.project <> '')
                 OR (t.repo_path IS NOT NULL AND TRIM(t.repo_path) <> ''))
            AND t.{NOT_DELETED}
          ORDER BY bm25(tasks_fts, 4.0, 1.0, 2.0)
          LIMIT {}",
        VOTE_WINDOW * 5
    );
    // A malformed expression must degrade to "no opinion", never to a failed
    // capture: the task still has to be filed.
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("intake: history vote unavailable: {e}");
            return Ok(Vec::new());
        }
    };
    let rows = match stmt.query_map([&expr], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, f64>(2)?,
        ))
    }) {
        Ok(rows) => rows.collect::<Result<Vec<_>, _>>()?,
        Err(e) => {
            log::warn!("intake: history vote failed for {expr:?}: {e}");
            return Ok(Vec::new());
        }
    };

    // TWO windows, filled independently: in one shared window, bare-repo tasks take slots from a
    // project's own tasks and dilute its share below [`MIN_SHARE`]. [`route_with`] weighs the two.
    let mut tally: Vec<(Dest, f64, usize)> = Vec::new();
    let (mut project_votes, mut repo_votes) = (0, 0);
    for (project, repo, weight) in rows {
        let project = project.map(|p| p.trim().to_string()).filter(|p| !p.is_empty());
        let dest = match (project, repo.as_deref().map(str::trim).filter(|r| !r.is_empty())) {
            (Some(p), _) => Dest::Project(p),
            (None, Some(raw)) => {
                let path = db::projects::normalize_repo_path(raw);
                match db::projects::for_repo_path(conn, &path)? {
                    Some(owner) => Dest::Project(owner),
                    None if is_workspace(&path) => Dest::Repo { label: folder_label(&path), path },
                    None => continue,
                }
            }
            (None, None) => continue,
        };
        let votes = if matches!(dest, Dest::Project(_)) { &mut project_votes } else { &mut repo_votes };
        if *votes == VOTE_WINDOW {
            continue;
        }
        *votes += 1;
        match tally.iter_mut().find(|(d, _, _)| *d == dest) {
            Some((_, score, support)) => {
                *score += weight;
                *support += 1;
            }
            None => tally.push((dest, weight, 1)),
        }
    }
    let mut out: Vec<Candidate> = tally
        .iter()
        .map(|(d, score, support)| Candidate::of(d, *score, *support, Basis::History))
        .collect();
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    Ok(out)
}

/// Decide the destination, or decline. Name beats history unconditionally, because work for one
/// project is often discussed in another project's tasks and the history vote then picks the wrong
/// one.
pub fn route(conn: &Connection, text: &str, projects: &[Project]) -> Result<Routing, AppError> {
    route_with(conn, text, projects, true)
}

/// Names only, for reading a typed ANSWER: history already failed on the request, and letting it
/// vote again would put the answer back where the question came from.
pub fn route_names(conn: &Connection, text: &str, projects: &[Project]) -> Result<Routing, AppError> {
    route_with(conn, text, projects, false)
}

fn route_with(
    conn: &Connection,
    text: &str,
    projects: &[Project],
    use_history: bool,
) -> Result<Routing, AppError> {
    let repos = bare_repos(conn)?;
    let names = name_candidates(projects, &repos, text);
    let history = if use_history { history_candidates(conn, text)? } else { Vec::new() };

    // A tie on name match is not a pick. Two places whose names both appear
    // is exactly the case where the user meant one of them and only they know
    // which.
    let name_pick = match names.split_first() {
        Some((top, rest)) if rest.first().is_none_or(|next| next.score < top.score) => {
            Some(top.clone())
        }
        _ => None,
    };

    // Does the top of a tally clear the bar, judged within that tally?
    let clears = |votes: &[&Candidate]| -> Option<Candidate> {
        let top = votes.first()?;
        let runner_up = votes.get(1).map_or(0.0, |c| c.score);
        let total: f64 = votes.iter().map(|c| c.score).sum();
        // bm25 can score every hit 0.0; guarding `total` keeps the share from being NaN.
        (total > 0.0
            && top.score / total >= MIN_SHARE
            && top.support >= MIN_SUPPORT
            && top.score >= runner_up * MIN_RATIO)
            .then(|| (*top).clone())
    };
    let project_votes: Vec<&Candidate> =
        history.iter().filter(|c| c.kind == DestKind::Project).collect();
    let repo_votes: Vec<&Candidate> =
        history.iter().filter(|c| c.kind == DestKind::Repo).collect();
    // A bare repo is only picked when no project clears the bar AND the repo outweighs the
    // strongest project, so a small folder can't take work from the project that owns the topic.
    let history_pick = clears(&project_votes).or_else(|| {
        let best_project = project_votes.first().map_or(0.0, |c| c.score);
        clears(&repo_votes).filter(|c| c.score >= best_project * MIN_RATIO)
    });

    let (chosen, basis) = match (name_pick, history_pick) {
        (Some(c), _) => (Some(c), Some(Basis::Name)),
        (None, Some(c)) => (Some(c), Some(Basis::History)),
        (None, None) => (None, None),
    };

    let mut candidates = names;
    candidates.extend(history);
    Ok(match chosen {
        Some(c) => match c.dest() {
            Dest::Project(name) => Routing { pick: Some(name), repo: None, basis, candidates },
            Dest::Repo { path, .. } => Routing { pick: None, repo: Some(path), basis, candidates },
        },
        None => Routing { pick: None, repo: None, basis, candidates },
    })
}

/// Describes each place to Jev in its own tasks' vocabulary, the only lever on a judge's vocabulary
/// gap.
fn describe(conn: &Connection, dest: &Dest) -> String {
    let (head, titles): (String, Vec<String>) = match dest {
        Dest::Project(project) => {
            let sql = format!(
                "SELECT title FROM tasks
                  WHERE project = ?1 COLLATE NOCASE AND {NOT_DELETED}
                  ORDER BY created_at DESC LIMIT 12"
            );
            (project.clone(), recent_titles(conn, &sql, project))
        }
        Dest::Repo { label, path } => {
            let sql = format!(
                "SELECT title FROM tasks
                  WHERE repo_path = ?1 COLLATE NOCASE AND {NOT_DELETED}
                  ORDER BY created_at DESC LIMIT 12"
            );
            // Said out loud: a judge shown a bare folder name has no way to
            // know it is a place work goes and not a word in the request.
            (format!("{label} (a repo with no project)"), recent_titles(conn, &sql, path))
        }
    };

    let mut terms: Vec<String> = Vec::new();
    for word in titles.iter().flat_map(|t| words(t)) {
        if word.chars().count() >= 4 && !terms.contains(&word) {
            terms.push(word);
        }
        if terms.len() >= CRITERION_TERMS {
            break;
        }
    }
    if terms.is_empty() {
        head
    } else {
        format!("{head} — recent work mentions: {}", terms.join(", "))
    }
}

fn recent_titles(conn: &Connection, sql: &str, key: &str) -> Vec<String> {
    conn.prepare(sql)
        .and_then(|mut s| {
            s.query_map([key], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_default()
}

/// What the caller asked for.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct IntakeRequest {
    pub text: String,
    /// Client-minted, so a phone replaying a timed-out capture does not create
    /// a second task. Passed straight to [`NewTask::id`], which documents why.
    #[serde(default)]
    pub id: Option<String>,
    /// Set by a user tapping the project chip. Outranks every inference.
    /// A name no project has yet CREATES the project — that is how the phone
    /// starts one, with no separate step to forget.
    #[serde(default)]
    pub project: Option<String>,
    /// A directory to file it against, chosen by hand. With `project`, the
    /// project is also given this repo, so the next request that names the
    /// project finds it. Alone, the work is filed against the bare repo.
    #[serde(default)]
    pub repo_path: Option<String>,
    /// Continue this task instead of filing a new one: `text` is added to it as
    /// the next thing you said, and it is worked again from where it stopped.
    #[serde(default)]
    pub follow_up_of: Option<String>,
    /// Queue a background run once it is filed.
    #[serde(default)]
    pub arm: bool,
    /// Defaults to the only tier that provably cannot mutate a repo.
    #[serde(default)]
    pub tier: Option<ToolTier>,
    #[serde(default)]
    pub executor: Option<BackgroundExecutor>,
    /// Where an armed request runs. Absent is the background runner, under
    /// `tier`. `"t3"` opens a T3 thread the phone follows
    /// (`crate::ask_thread`): T3's own permissions, so `tier` has no say.
    #[serde(default)]
    pub run_in: Option<RunIn>,
    /// With `follow_up_of` and `run_in: "t3"`: the run whose thread this reply
    /// goes into. The caller names it; a thread is never guessed from the
    /// task, which may have several and not all of them Ask's.
    #[serde(default)]
    pub continue_run: Option<String>,
    /// Carried over from a prior [`assess`], which is where Jev's opinion is
    /// formed. Absent is normal — a one-shot capture never asks.
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub status: Option<String>,
}

/// See [`IntakeRequest::run_in`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunIn {
    T3,
}

/// What [`assess`] learned, before anything is written.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assessed {
    pub routing: Routing,
    /// `None` whenever capture judgments are off, or neither Decisions nor Jev
    /// answered.
    pub assessment: Option<crate::jev::CaptureAssessment>,
    /// The capture engine's read that the brief is too vague to hand an
    /// unattended agent, against that engine's own bar.
    /// The client decides what to do about it; nothing here refuses to arm.
    pub too_vague: bool,
}

/// Route and judge, writing nothing.
///
/// # Why this is a separate verb from [`intake`]
///
/// [`crate::api::dispatch_synced`] runs every WRITE verb inside
/// `BEGIN IMMEDIATE`, which takes SQLite's write lock for the whole verb. Jev's
/// HTTP call has a 12-second timeout, and four processes share this database —
/// so calling it from the write path would let a slow third-party API block the
/// app, the runner and the MCP from writing for twelve seconds. Here it is
/// read-only, `dispatch_synced` returns before opening any transaction, and the
/// lock is never held across the network.
///
/// The client calls this to populate the project chip and to decide whether to
/// arm, then calls [`intake`] with what it chose. A caller that wants one round
/// trip skips it and gets the deterministic route, which is the same answer
/// minus Jev's tiebreak.
pub fn assess(conn: &Connection, text: &str) -> Result<Assessed, AppError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(AppError::Validation("intake needs some text".into()));
    }
    let projects = db::projects::list(conn, false)?;
    let mut routing = route(conn, text, &projects)?;

    // Jev is offered projects first, then unowned repos. Its answer maps back by position, since
    // `assess_capture` returns whichever enriched string it was handed.
    let dests: Vec<Dest> = projects
        .iter()
        .map(|p| Dest::Project(p.name.clone()))
        .chain(bare_repos(conn)?.into_iter().map(|r| Dest::Repo { label: r.label, path: r.path }))
        .collect();
    let described: Vec<String> = dests.iter().map(|d| describe(conn, d)).collect();
    // Labels only: a model guessing `decision` or a person changes who acts.
    let tags = db::tags::listed(conn).unwrap_or_default();
    let assessment = match crate::jev::assess_capture(
        conn,
        &crate::jev::CaptureRequest {
            text: text.to_string(),
            projects: described.clone(),
            tags,
        },
    ) {
        Ok(a) => a,
        Err(e) => {
            log::warn!("intake: Jev unavailable, using the deterministic route: {e}");
            None
        }
    };
    let mut jev_pick: Option<Dest> = None;
    let assessment = assessment.map(|mut a| {
        jev_pick = a
            .project
            .take()
            .and_then(|d| described.iter().position(|x| *x == d))
            .map(|i| dests[i].clone());
        // `CaptureAssessment.project` means a PROJECT to every other caller, the
        // Mac's quick-capture included. A bare repo is not one, so it travels
        // only in `routing`.
        a.project = match &jev_pick {
            Some(Dest::Project(name)) => Some(name.clone()),
            _ => None,
        };
        a
    });

    // Jev only gets the place when nothing deterministic cleared the bar.
    if !routing.placed() {
        if let Some(dest) = jev_pick {
            let score = assessment.as_ref().map_or(0.0, |a| a.confidence);
            routing.candidates.push(Candidate::of(&dest, score, 0, Basis::Jev));
            match dest {
                Dest::Project(name) => routing.pick = Some(name),
                Dest::Repo { path, .. } => routing.repo = Some(path),
            }
            routing.basis = Some(Basis::Jev);
        }
    }

    // Read against the answering engine's own bar (`jev::CaptureBars`): the
    // engines are not calibrated alike, so there is no one constant for it.
    let too_vague = assessment.as_ref().is_some_and(|a| a.too_vague);
    Ok(Assessed { routing, assessment, too_vague })
}

/// What happened.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntakeResult {
    pub task: Task,
    pub routing: Routing,
    /// Present when a run was actually queued.
    pub queued: Option<crate::api::QueueResult>,
    /// Present when a T3 thread was asked for instead: the run to follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<crate::session::SessionRequest>,
    /// Why an armed request was filed without being queued. `None` means it
    /// either ran or was never armed.
    pub held: Option<String>,
}

/// First line, clipped at a word boundary.
fn title_of(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if line.chars().count() <= TITLE_CHARS {
        return line.to_string();
    }
    let clipped: String = line.chars().take(TITLE_CHARS).collect();
    match clipped.rsplit_once(char::is_whitespace) {
        Some((head, _)) if head.chars().count() >= TITLE_CHARS / 2 => format!("{head}…"),
        _ => format!("{clipped}…"),
    }
}

/// Queue the task if armed, or say why not. A `Dispatch` refusal is returned as data, since the
/// task is already filed and those guards run before any write. A database error still fails the
/// request.
fn arm(
    conn: &mut Connection,
    task: Task,
    armed: bool,
    routing: &Routing,
) -> Result<(Task, Option<crate::api::QueueResult>, Option<String>), AppError> {
    // An armed request with nowhere to run is filed and SAID SO, rather than
    // left at `queued` with no explanation — gotcha #18's failure one layer up.
    if armed && !routing.placed() && task.repo_path.is_none() {
        return Ok((task, None, Some(NO_PLACE.to_string())));
    }
    if !armed {
        return Ok((task, None, None));
    }
    match crate::dispatch::queue_for_background(|f| f(conn), &task.id) {
        Ok(outcome) => {
            let queued = crate::api::QueueResult {
                executor: outcome.task.bg_executor,
                task: outcome.task,
                runner_installed: outcome.runner_installed,
                paused: outcome.paused,
            };
            Ok((queued.task.clone(), Some(queued), None))
        }
        Err(AppError::Dispatch(why)) => Ok((task, None, Some(why))),
        Err(other) => Err(other),
    }
}

/// [`arm`] for a T3 thread: `continues` is the run whose thread gets the
/// message, or `None` for a new thread. A refusal is data here too.
///
/// `id` is the phone's id for this message, which makes sending it again safe.
fn arm_t3(
    conn: &Connection,
    task: Task,
    routing: Routing,
    id: &str,
    continues: Option<&db::runs::TaskRun>,
) -> Result<IntakeResult, AppError> {
    let mut out = IntakeResult { task, routing, queued: None, session: None, held: None };
    if !out.routing.placed() && out.task.repo_path.is_none() {
        out.held = Some(NO_PLACE.to_string());
        return Ok(out);
    }
    match crate::session::request_ask(conn, &out.task, id, continues) {
        Ok(session) => out.session = Some(session),
        Err(AppError::Dispatch(why)) => out.held = Some(why),
        Err(other) => return Err(other),
    }
    Ok(out)
}

/// The answer for a message that was already sent: its run, as it is now.
fn asked_before(
    conn: &Connection,
    task: Task,
    routing: Routing,
    run: db::runs::TaskRun,
) -> Result<IntakeResult, AppError> {
    let session = Some(crate::session::already_requested(conn, run)?);
    Ok(IntakeResult { task, routing, queued: None, session, held: None })
}

const NO_PLACE: &str = "no project — pick one and it will run";

fn blank(v: &Option<String>) -> bool {
    v.as_deref().is_none_or(|s| s.trim().is_empty())
}

/// Has this task no project and no repo — nowhere to go?
fn is_unplaced(task: &Task) -> bool {
    blank(&task.project) && blank(&task.repo_path)
}

/// Where a task actually is, as a routing. Never a claim about where it should
/// have gone: a replay and a follow-up both report the truth on the row.
fn routing_of(task: &Task, basis: Option<Basis>) -> Routing {
    Routing {
        pick: task.project.clone().filter(|p| !p.trim().is_empty()),
        repo: task
            .project
            .as_deref()
            .is_none_or(|p| p.trim().is_empty())
            .then(|| task.repo_path.clone())
            .flatten(),
        basis,
        candidates: Vec::new(),
    }
}

/// Is a run queued or in flight for this task?
fn underway(task: &Task) -> bool {
    matches!(task.status.as_str(), "queued" | "in_progress")
}

/// A replayed request for an already placed task changes nothing: queueing an `in_progress` run
/// would put it back at `queued`, where a second claim wins against the running one.
fn replay(
    conn: &mut Connection,
    task: Task,
    armed: bool,
    run_in: Option<RunIn>,
) -> Result<IntakeResult, AppError> {
    let routing = routing_of(&task, None);
    if armed && run_in == Some(RunIn::T3) {
        // The first send asked already: hand back that run, or a retry after a
        // lost reply would open a second thread for one request.
        let id = task.id.clone();
        if let Some(run) = db::runs::get(conn, &crate::ask_thread::run_id_for(&id))? {
            return asked_before(conn, task, routing, run);
        }
        return arm_t3(conn, task, routing, &id, None);
    }
    if armed && underway(&task) {
        let queued = crate::api::QueueResult {
            executor: task.bg_executor,
            task: task.clone(),
            runner_installed: crate::platform::drain_is_installed(),
            paused: crate::paths::background_paused(),
        };
        return Ok(IntakeResult { task, routing, queued: Some(queued), session: None, held: None });
    }
    let (task, queued, held) = arm(conn, task, armed, &routing)?;
    Ok(IntakeResult { task, routing, queued, session: None, held })
}

/// Gives an unplaced task its place on a late answer: `db::tasks::create` is idempotent on a client
/// id, so a chip tap re-filing the SAME id would otherwise do nothing.
/// Only a task with neither project nor repo is placed.
fn place(
    conn: &Connection,
    task: Task,
    routing: &Routing,
    workspace: Option<&str>,
) -> Result<Task, AppError> {
    if !is_unplaced(&task) || !routing.placed() {
        return Ok(task);
    }
    if let Some(project) = &routing.pick {
        db::projects::ensure_exists(conn, project)?;
    }
    db::tasks::update(
        conn,
        &task.id,
        &db::tasks::TaskPatch {
            project: routing.pick.clone().map(Some),
            repo_path: workspace.map(|w| Some(w.to_string())),
            ..Default::default()
        },
    )
}

/// Free text to a filed, routed, optionally running task.
/// Nothing here touches the network, so the write lock is held only briefly. Jev's judgment comes
/// from [`assess`] via `project` / `priority` / `status`; Jev being unreachable never loses a
/// captured sentence.
pub fn intake(conn: &mut Connection, req: &IntakeRequest) -> Result<IntakeResult, AppError> {
    let text = req.text.trim();
    if text.is_empty() {
        return Err(AppError::Validation("intake needs some text".into()));
    }
    if let Some(of) = req.follow_up_of.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return follow_up(conn, req, text, of);
    }

    let existing = match req.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => db::tasks::get(conn, id)?,
        None => None,
    };
    // Before anything is written: a replay of a placed task must not create the
    // project or claim the repo a tap named for a task it then declines to move.
    if let Some(task) = existing.as_ref().filter(|t| !is_unplaced(t)) {
        return replay(conn, task.clone(), req.arm, req.run_in);
    }

    let project = req.project.as_deref().map(str::trim).filter(|p| !p.is_empty());
    let repo = req
        .repo_path
        .as_deref()
        .map(db::projects::normalize_repo_path)
        .filter(|r| !r.is_empty());
    if let Some(r) = &repo {
        if !std::path::Path::new(r).is_absolute() {
            return Err(AppError::Validation(format!("repo path must be absolute, got '{r}'")));
        }
    }

    let routing = if project.is_some() || repo.is_some() {
        Routing {
            pick: project.map(str::to_string),
            // With a project the repo is the project's; alone it IS the place.
            repo: if project.is_none() { repo.clone() } else { None },
            basis: Some(Basis::Explicit),
            candidates: Vec::new(),
        }
    } else {
        let projects = db::projects::list(conn, false)?;
        route(conn, text, &projects)?
    };

    // A project made around a repo owns it from then on. Refused, naming the current owner, before
    // any row is written if another project has it.
    if let (Some(p), Some(r)) = (project, &repo) {
        db::projects::add_repo(conn, p, r, false)?;
    }
    let workspace = repo.or_else(|| routing.repo.clone());

    let task = match existing {
        Some(task) => place(conn, task, &routing, workspace.as_deref())?,
        None => {
            let tier = req.tier.unwrap_or(ToolTier::ReadOnly);
            db::tasks::create(
                conn,
                &NewTask {
                    id: req.id.clone(),
                    title: title_of(text),
                    // The full sentence is both what a human reads and what the
                    // agent is briefed with; the title is a clipped restatement.
                    body: (text.chars().count() > TITLE_CHARS).then(|| text.to_string()),
                    prompt: Some(text.to_string()),
                    project: routing.pick.clone(),
                    repo_path: workspace,
                    status: req.status.clone(),
                    priority: req.priority,
                    // A T3 thread is a session, not a background run, so it
                    // doesn't switch those on for the task.
                    bg_allowed: Some(req.arm && req.run_in.is_none()),
                    bg_executor: req.executor,
                    bg_writes_allowed: Some(matches!(tier, ToolTier::Write)),
                    bg_shell_allowed: Some(matches!(tier, ToolTier::Shell | ToolTier::Write)),
                    ..Default::default()
                },
            )?
        }
    };

    if req.arm && req.run_in == Some(RunIn::T3) {
        let id = task.id.clone();
        return arm_t3(conn, task, routing, &id, None);
    }
    let (task, queued, held) = arm(conn, task, req.arm, &routing)?;
    Ok(IntakeResult { task, routing, queued, session: None, held })
}

/// The next thing said in a thread: the comment IS the instruction, replayed by
/// `dispatch::history_block`.
/// A queued or running task is only commented on, or a second claim could win against the run in
/// flight.
fn follow_up(
    conn: &mut Connection,
    req: &IntakeRequest,
    text: &str,
    of: &str,
) -> Result<IntakeResult, AppError> {
    let task = db::tasks::get(conn, of)?
        .ok_or_else(|| AppError::NotFound(format!("task {of} not found")))?;
    let routing = routing_of(&task, Some(Basis::Thread));

    if req.arm && req.run_in == Some(RunIn::T3) {
        return reply_in_t3(conn, req, text, task, routing);
    }
    db::comments::add(conn, &task.id, db::comments::AUTHOR_ME, text)?;

    // The visible tier speaks for THIS send. Left alone, a reply would run
    // with whatever the first request was filed at, however the control now
    // reads.
    let task = match req.tier {
        Some(tier) => db::tasks::update(
            conn,
            &task.id,
            &db::tasks::TaskPatch {
                bg_writes_allowed: Some(matches!(tier, ToolTier::Write)),
                bg_shell_allowed: Some(matches!(tier, ToolTier::Shell | ToolTier::Write)),
                ..Default::default()
            },
        )?,
        None => task,
    };

    if underway(&task) {
        return Ok(IntakeResult {
            task,
            routing,
            queued: None,
            session: None,
            held: Some(
                "it is still working — your message is on the task and the next run will read it"
                    .into(),
            ),
        });
    }
    let (task, queued, held) = arm(conn, task, req.arm, &routing)?;
    Ok(IntakeResult { task, routing, queued, session: None, held })
}

/// A reply that runs in T3: into `continue_run`'s thread, or a new one. A busy thread doesn't hold
/// it, since T3 queues the message. A done task is reopened, because the session lane won't open
/// closed work.
/// The comment and run are both named after the phone's id, so a resend doesn't say it twice.
fn reply_in_t3(
    conn: &Connection,
    req: &IntakeRequest,
    text: &str,
    task: Task,
    routing: Routing,
) -> Result<IntakeResult, AppError> {
    let id = req.id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if let Some(run) = db::runs::get(conn, &crate::ask_thread::run_id_for(&id))?
        .filter(|r| r.task_id == task.id)
    {
        return asked_before(conn, task, routing, run);
    }
    if task.deleted_at.is_some() || task.archived_at.is_some() {
        return Err(AppError::Validation(
            "that task is in the trash or the archive. Bring it back to reply.".into(),
        ));
    }
    let continues = match req.continue_run.as_deref() {
        None => None,
        Some(id) => {
            let run = db::runs::get(conn, id)?
                .filter(|r| r.task_id == task.id && r.mode == "foreground")
                .ok_or_else(|| {
                    AppError::Validation("that reply names a run this task doesn't have".into())
                })?;
            run.session_id
                .as_deref()
                .is_some_and(|s| crate::ask_thread::thread_of(s).is_some())
                .then_some(run)
        }
    };
    // Every check above comes before the comment, so a refused reply leaves
    // nothing behind.
    db::comments::add_once(conn, &id, &task.id, db::comments::AUTHOR_ME, text)?;
    let task = if db::tasks::CLOSED_STATUSES.contains(&task.status.as_str()) {
        db::tasks::update(
            conn,
            &task.id,
            &db::tasks::TaskPatch { status: Some("todo".into()), ..Default::default() },
        )?
    } else {
        task
    };
    arm_t3(conn, task, routing, &id, continues.as_ref())
}

/// Read a typed ANSWER to "which project?": names only, writing nothing.
pub fn resolve(conn: &Connection, text: &str) -> Result<Routing, AppError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(AppError::Validation("resolve needs some text".into()));
    }
    let projects = db::projects::list(conn, false)?;
    route_names(conn, text, &projects)
}

/// Every place a request can go, for the picker and the new-project form.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Places {
    pub projects: Vec<String>,
    /// Repos no project owns. Only these can be given to a NEW project: a repo
    /// has one owner, and the rest already belong to a project listed above.
    pub repos: Vec<BareRepo>,
}

pub fn places(conn: &Connection) -> Result<Places, AppError> {
    Ok(Places {
        projects: db::projects::list(conn, false)?.into_iter().map(|p| p.name).collect(),
        repos: bare_repos(conn)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::test_conn;

    /// Fixture shaped like the real database, which the thresholds were fitted against. Keep the
    /// SHAPE: `Globex` has no project and its work lives in `CXVentures`; `Acme / Intake`'s subject
    /// is also discussed there.
    fn seeded() -> Connection {
        let conn = test_conn();
        let file = |title: &str, project: &str| {
            db::tasks::create(
                &conn,
                &NewTask {
                    title: title.into(),
                    project: Some(project.into()),
                    ..Default::default()
                },
            )
            .unwrap();
        };
        file("Ask Dana (Globex) for a testimonial and permission to name them", "CXVentures");
        file("Run the Globex SEO audit baseline and send Dana the findings", "CXVentures");
        file("Run the pSEO wave gate — decide whether Axis B survives", "CXVentures");
        file("Tighten cxventures.io DMARC to p=quarantine", "CXVentures");
        file("Globex oversight: review the Northwind agency SEO deliverables", "CXVentures");
        file("Acme demo: rehearse the intake chat responder walkthrough", "Acme / Intake");
        file("Act on PocketBuddy GSC and Trends findings for Coast", "pocketbuddy");
        file("Request indexing on the 9 never-crawled PocketBuddy pages", "pocketbuddy");
        file("Fix the PocketBuddy paywall copy before the SEO push", "pocketbuddy");
        file("Rebuild artist_vs_target_tier so target-tier gaps show", "Artist Advisory");
        file("Normalize bare text nodes in rich email bodies", "CXMail");
        conn
    }

    fn pick(conn: &Connection, text: &str) -> Option<String> {
        let projects = db::projects::list(conn, false).unwrap();
        route(conn, text, &projects).unwrap().pick
    }

    /// The case the module exists for: "globex" is in no project NAME, so only history can answer.
    #[test]
    fn a_client_named_in_no_project_routes_by_history() {
        let conn = seeded();
        assert_eq!(pick(&conn, "rerun seo report for globex").as_deref(), Some("CXVentures"));
    }

    /// Why name matching outranks history: the history vote gave `CXVentures` this sentence and
    /// ranked the correct `Acme / Intake` last.
    #[test]
    fn a_project_named_outright_beats_whatever_history_says() {
        let conn = seeded();
        assert_eq!(pick(&conn, "acme demo follow up").as_deref(), Some("Acme / Intake"));
    }

    /// Why there is an absolute floor: "buy milk" cleared [`MIN_RATIO`] on two weak matches.
    /// Declining is correct.
    #[test]
    fn an_errand_belonging_to_no_project_is_declined_not_guessed() {
        let conn = seeded();
        assert_eq!(pick(&conn, "buy milk"), None);
    }

    /// A specific name beats a generic word of another project's name.
    #[test]
    fn the_longer_name_match_wins() {
        let conn = seeded();
        db::projects::create(
            &conn,
            "Apollo Outreach Review",
            crate::db::projects::ProjectKind::Project,
            None,
        )
        .unwrap();
        // Matches `pocketbuddy` (11 chars) and `Apollo Outreach Review` (6, on
        // "review"). The one that names the actual subject has to win.
        assert_eq!(
            pick(&conn, "review the pocketbuddy paywall").as_deref(),
            Some("pocketbuddy")
        );
    }

    /// Two names present is exactly when the user knows and the code does not.
    #[test]
    fn a_tie_between_two_named_projects_declines() {
        let conn = test_conn();
        for name in ["alpha", "gamma"] {
            db::projects::create(&conn, name, crate::db::projects::ProjectKind::Project, None)
                .unwrap();
        }
        assert_eq!(pick(&conn, "move alpha over to gamma"), None);
    }

    /// FTS5 operators in a captured sentence are literal text (invariant 2), or a query error shows
    /// up as a silent no-match.
    #[test]
    fn punctuation_in_the_sentence_cannot_break_the_query() {
        let conn = seeded();
        for hostile in [
            "fix the pocketbuddy paywall (urgent)",
            "pocketbuddy AND paywall",
            "pocketbuddy \"paywall\"",
            "* OR pocketbuddy",
            "((((",
        ] {
            // Must not error. The first four should still find the project.
            let got = pick(&conn, hostile);
            if hostile != "((((" {
                assert_eq!(got.as_deref(), Some("pocketbuddy"), "for {hostile:?}");
            }
        }
    }

    /// An explicit project is never second-guessed, even against a sentence
    /// that routes elsewhere on its own.
    #[test]
    fn an_explicit_project_outranks_every_inference() {
        let mut conn = seeded();
        let out = intake(
            &mut conn,
            &IntakeRequest {
                text: "rerun seo report for globex".into(),
                id: None,
                project: Some("CXMail".into()),
                arm: false,
                tier: None,
                executor: None,
                priority: None,
                status: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(out.task.project.as_deref(), Some("CXMail"));
        assert_eq!(out.routing.basis, Some(Basis::Explicit));
    }

    /// An armed request with no project says why it did not run.
    ///
    /// The alternative is gotcha #18 one layer up: a task sitting at `queued`
    /// with nothing on screen explaining that nothing will ever claim it.
    #[test]
    fn an_armed_request_with_no_project_is_held_and_says_so() {
        let mut conn = seeded();
        let out = intake(
            &mut conn,
            &IntakeRequest {
                text: "buy milk".into(),
                id: None,
                project: None,
                arm: true,
                tier: None,
                executor: None,
                priority: None,
                status: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(out.queued.is_none());
        assert!(out.held.is_some(), "an armed request that did not run must say why");
    }

    /// The default tier is the only one that provably cannot mutate a repo.
    ///
    /// This is what keeps the `Scope::Board` reversal narrow: the phone may
    /// start an agent, but not a writing one unless it says so.
    #[test]
    fn the_default_tier_is_read_only() {
        let mut conn = seeded();
        let out = intake(
            &mut conn,
            &IntakeRequest {
                text: "look at the pocketbuddy paywall".into(),
                id: None,
                project: None,
                arm: false,
                tier: None,
                executor: None,
                priority: None,
                status: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!out.task.bg_writes_allowed);
        assert!(!out.task.bg_shell_allowed);
        assert_eq!(ToolTier::for_task(&out.task), ToolTier::ReadOnly);
    }

    /// A long capture keeps its whole text as the brief, and clips only the
    /// title.
    #[test]
    fn a_long_capture_keeps_its_full_text_as_the_prompt() {
        let mut conn = seeded();
        let long = "rerun the seo report for globex and then compare it against \
                    the baseline audit from last quarter, flagging anything \
                    that moved more than ten places";
        let out = intake(
            &mut conn,
            &IntakeRequest {
                text: long.into(),
                id: None,
                project: None,
                arm: false,
                tier: None,
                executor: None,
                priority: None,
                status: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(out.task.title.chars().count() <= TITLE_CHARS + 1, "title is clipped");
        assert_eq!(out.task.prompt.as_deref(), Some(long), "the brief is not clipped");
        assert!(out.task.body.is_some(), "the full text is readable on the task");
    }

    /// A phone replaying a timed-out capture must not create a second task.
    #[test]
    fn a_replayed_capture_is_idempotent_on_its_client_id() {
        let mut conn = seeded();
        let req = IntakeRequest {
            text: "fix the pocketbuddy paywall".into(),
            id: Some("client-minted-1".into()),
            project: None,
            arm: false,
            tier: None,
            executor: None,
            priority: None,
            status: None,
            ..Default::default()
        };
        let first = intake(&mut conn, &req).unwrap();
        let second = intake(&mut conn, &req).unwrap();
        assert_eq!(first.task.id, second.task.id);
    }

    // repos as destinations, and everything that hangs off that

    const TELLY: &str = "/Users/chris/Projects/telly";

    /// `seeded()` plus repos no project owns: `telly`, a generic-worded `globex-course-studio`, and
    /// a task whose repo is `$HOME`, which decided nothing.
    fn seeded_with_repos() -> Connection {
        let conn = seeded();
        let repo_task = |title: &str, repo: &str| {
            db::tasks::create(
                &conn,
                &NewTask { title: title.into(), repo_path: Some(repo.into()), ..Default::default() },
            )
            .unwrap();
        };
        repo_task("Build Connect Discord in Telly, a one-click Discord link", TELLY);
        repo_task("Telly: plexbot alert when a new episode lands", TELLY);
        repo_task("Telly timeline shows premiere dates to plexbot users", TELLY);
        repo_task("Add Library text and PDFs to the course studio", "/Users/chris/Projects/globex-course-studio");
        repo_task("disk-watch: weekly disk-creep tripwire", "/Users/chris");
        conn
    }

    fn route_of(conn: &Connection, text: &str) -> Routing {
        let projects = db::projects::list(conn, false).unwrap();
        route(conn, text, &projects).unwrap()
    }

    /// The sentence from the phone, verbatim in spirit.
    ///
    /// Before: no candidate was right — the history vote went to four unrelated
    /// projects because `telly` was not one. Now the repo is a destination.
    #[test]
    fn a_repo_no_project_owns_is_routed_by_its_name() {
        let conn = seeded_with_repos();
        let r = route_of(&conn, "I need to make it where mobile zoom is locked on telly");
        assert_eq!(r.pick, None, "a bare repo is not a project");
        assert_eq!(r.repo.as_deref(), Some(TELLY));
        assert_eq!(r.basis, Some(Basis::Name));
    }

    /// **The regression this design exists to prevent.** On the live database
    /// "rerun the seo report for globex" fell from CXVentures 23.1 to 18.1 once
    /// tasks living in a bare repo voted in the same window as the project's
    /// own, dropped below the share bar, and the router's flagship sentence
    /// began asking. A folder that talks about the same client must not be able
    /// to do that.
    #[test]
    fn a_bare_repos_tasks_do_not_dilute_a_projects_history_vote() {
        let conn = seeded_with_repos();
        for title in [
            "Globex learning hub: SEO report for the course pages",
            "Globex course studio: rerun the report on lesson uploads",
            "Send Dana the Globex course studio report",
            "Globex video SEO report for the academy videos",
        ] {
            db::tasks::create(
                &conn,
                &NewTask {
                    title: title.into(),
                    repo_path: Some("/Users/chris/Projects/globex-course-studio".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let r = route_of(&conn, "rerun seo report for globex");
        assert_eq!(r.pick.as_deref(), Some("CXVentures"), "{r:?}");
        assert_eq!(r.repo, None);
        // The folder is still offered — one tap — it just does not get the pick.
        assert!(r.candidates.iter().any(|c| c.kind == DestKind::Repo), "{:?}", r.candidates);
    }

    /// ...and a folder that DOES clearly outweigh every project still wins.
    #[test]
    fn a_repo_that_clearly_outweighs_every_project_still_wins() {
        let conn = seeded_with_repos();
        let r = route_of(&conn, "connect discord for plexbot alerts");
        assert_eq!(r.repo.as_deref(), Some(TELLY));
    }

    #[test]
    fn a_repo_routes_by_history_when_the_name_is_absent() {
        let conn = seeded_with_repos();
        let r = route_of(&conn, "connect discord for plexbot alerts");
        assert_eq!(r.repo.as_deref(), Some(TELLY));
        assert_eq!(r.basis, Some(Basis::History));
    }

    /// The folder name is the WHOLE name, not any word of it.
    #[test]
    fn one_generic_word_of_a_folder_name_does_not_route() {
        let conn = seeded_with_repos();
        assert!(!route_of(&conn, "studio session for the new beat").placed());
        assert!(!route_of(&conn, "plan the course outline").placed());
        // ...but the whole name does, hyphens and all.
        let r = route_of(&conn, "fix globex course studio uploads");
        assert_eq!(r.repo.as_deref(), Some("/Users/chris/Projects/globex-course-studio"));
    }

    /// `$HOME` is not a place work goes. Invariant 12, in the router.
    #[test]
    fn a_home_directory_is_never_a_destination() {
        let conn = seeded_with_repos();
        let repos = bare_repos(&conn).unwrap();
        assert!(repos.iter().all(|r| is_workspace(&r.path)), "{repos:?}");
        assert!(!repos.iter().any(|r| r.path == "/Users/chris"));
        for home in ["/", "/Users/chris", "/home/nas", "/tmp"] {
            assert!(!is_workspace(home), "{home}");
        }
    }

    /// A repo a project owns is reached through the project, once.
    #[test]
    fn a_repo_a_project_owns_is_not_offered_twice() {
        let conn = seeded_with_repos();
        db::projects::add_repo(&conn, "TellyCo", TELLY, true).unwrap();
        assert!(!bare_repos(&conn).unwrap().iter().any(|r| r.path == TELLY));
    }

    /// A task with a repo and no project votes for whoever owns the repo.
    #[test]
    fn a_task_with_only_a_repo_votes_for_the_project_that_owns_it() {
        let conn = seeded_with_repos();
        db::projects::add_repo(&conn, "TellyCo", TELLY, true).unwrap();
        let r = route_of(&conn, "connect discord for plexbot alerts");
        assert_eq!(r.pick.as_deref(), Some("TellyCo"));
        assert_eq!(r.repo, None);
    }

    fn req(text: &str) -> IntakeRequest {
        IntakeRequest { text: text.into(), ..Default::default() }
    }

    /// Filing against a bare repo gives the task that repo, and no project.
    #[test]
    fn a_task_filed_to_a_bare_repo_gets_the_repo_and_no_project() {
        let mut conn = seeded_with_repos();
        let out = intake(&mut conn, &req("lock mobile zoom on telly")).unwrap();
        assert_eq!(out.task.repo_path.as_deref(), Some(TELLY));
        assert_eq!(out.task.project, None);
        assert!(out.routing.placed());
        assert!(out.held.is_none());
    }

    /// The dead chip: re-filing a held task's id with a project must PLACE it.
    ///
    /// `create` is idempotent on the id, so before this the tap returned the old
    /// unplaced row untouched and the queue step then failed for want of a repo.
    #[test]
    fn a_chip_tap_places_the_task_it_answers() {
        let mut conn = seeded_with_repos();
        db::projects::add_repo(&conn, "pocketbuddy", "/Users/chris/Projects/finance-app", true).unwrap();
        let first = intake(
            &mut conn,
            &IntakeRequest { id: Some("turn-1".into()), arm: true, ..req("buy milk") },
        )
        .unwrap();
        assert!(first.held.is_some(), "nowhere to go yet");
        assert_eq!(first.task.project, None);

        let second = intake(
            &mut conn,
            &IntakeRequest {
                id: Some("turn-1".into()),
                project: Some("pocketbuddy".into()),
                ..req("buy milk")
            },
        )
        .unwrap();
        assert_eq!(second.task.id, first.task.id, "the same task, not a stray second one");
        assert_eq!(second.task.project.as_deref(), Some("pocketbuddy"));
        assert_eq!(
            second.task.repo_path.as_deref(),
            Some("/Users/chris/Projects/finance-app"),
            "and it inherited the project's repo, which is what lets it run"
        );
    }

    /// The same, answered with a bare repo instead of a project.
    #[test]
    fn a_chip_tap_can_answer_with_a_bare_repo() {
        let mut conn = seeded_with_repos();
        intake(&mut conn, &IntakeRequest { id: Some("t".into()), ..req("buy milk") }).unwrap();
        let out = intake(
            &mut conn,
            &IntakeRequest { id: Some("t".into()), repo_path: Some(TELLY.into()), ..req("buy milk") },
        )
        .unwrap();
        assert_eq!(out.task.repo_path.as_deref(), Some(TELLY));
        assert_eq!(out.task.project, None);
    }

    /// A replay never moves a task that already has a place.
    #[test]
    fn a_replay_does_not_move_a_placed_task() {
        let mut conn = seeded_with_repos();
        let first = intake(
            &mut conn,
            &IntakeRequest { id: Some("x".into()), project: Some("CXMail".into()), ..req("fix it") },
        )
        .unwrap();
        let again = intake(
            &mut conn,
            &IntakeRequest { id: Some("x".into()), project: Some("Ghost".into()), ..req("fix it") },
        )
        .unwrap();
        assert_eq!(again.task.id, first.task.id);
        assert_eq!(again.task.project.as_deref(), Some("CXMail"));
        assert_eq!(again.routing.pick.as_deref(), Some("CXMail"), "reports the row, not the tap");
        assert!(
            db::projects::get_by_name(&conn, "Ghost").unwrap().is_none(),
            "and a tap the replay declined must not have created a project as a side effect"
        );
    }

    /// Replaying an armed request for a run in flight must not re-queue it.
    #[test]
    fn a_replay_of_a_running_task_leaves_it_running() {
        let mut conn = seeded_with_repos();
        let t = db::tasks::create(
            &conn,
            &NewTask {
                id: Some("run-1".into()),
                title: "look at telly".into(),
                repo_path: Some(TELLY.into()),
                status: Some("in_progress".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let out = intake(
            &mut conn,
            &IntakeRequest { id: Some(t.id.clone()), arm: true, ..req("look at telly") },
        )
        .unwrap();
        assert_eq!(out.task.status, "in_progress", "not put back at queued for a second claim");
        assert!(out.queued.is_some(), "the screen follows it as running");
        assert!(out.held.is_none());
    }

    /// The phone can start a project — and it is FOUND by the next sentence.
    #[test]
    fn a_new_project_made_with_a_repo_owns_it_and_is_routed_to_by_name() {
        let mut conn = seeded_with_repos();
        let out = intake(
            &mut conn,
            &IntakeRequest {
                project: Some("Telly".into()),
                repo_path: Some(TELLY.into()),
                ..req("lock mobile zoom")
            },
        )
        .unwrap();
        assert_eq!(out.task.project.as_deref(), Some("Telly"));
        assert_eq!(out.task.repo_path.as_deref(), Some(TELLY));
        let repos = db::projects::list_repos(&conn, "Telly").unwrap();
        assert_eq!(repos.len(), 1);
        assert!(repos[0].is_primary, "the first repo a project gets is its primary");

        // Now a sentence that only names it lands there, through the project.
        let next = intake(&mut conn, &req("telly needs a dark mode")).unwrap();
        assert_eq!(next.task.project.as_deref(), Some("Telly"));
        assert_eq!(next.task.repo_path.as_deref(), Some(TELLY));
        assert_eq!(next.routing.basis, Some(Basis::Name));
    }

    /// A repo has one owner, and refusing must not leave a task behind.
    #[test]
    fn a_repo_another_project_owns_is_refused_and_files_nothing() {
        let mut conn = seeded_with_repos();
        db::projects::add_repo(&conn, "TellyCo", TELLY, true).unwrap();
        let before: i64 = conn.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0)).unwrap();
        let err = intake(
            &mut conn,
            &IntakeRequest {
                project: Some("Other".into()),
                repo_path: Some(TELLY.into()),
                ..req("lock mobile zoom")
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("TellyCo"), "names the owner: {err}");
        let after: i64 = conn.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0)).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn a_relative_repo_path_is_refused() {
        let mut conn = seeded_with_repos();
        let err = intake(
            &mut conn,
            &IntakeRequest { repo_path: Some("telly".into()), ..req("lock mobile zoom") },
        )
        .unwrap_err();
        assert!(err.to_string().contains("absolute"), "{err}");
    }

    // answering a question, and continuing a thread

    /// An ANSWER is read by name, so "telly is the project" finds telly.
    #[test]
    fn a_typed_answer_is_read_by_name() {
        let conn = seeded_with_repos();
        for said in ["Telly", "telly is the project", "it's the telly repo"] {
            let r = resolve(&conn, said).unwrap();
            assert_eq!(r.repo.as_deref(), Some(TELLY), "for {said:?}");
        }
        let r = resolve(&conn, "the pocketbuddy one").unwrap();
        assert_eq!(r.pick.as_deref(), Some("pocketbuddy"));
    }

    /// An answer that names nothing known says so — that is the create-a-project
    /// case, so it must be an empty result rather than an error or a guess.
    #[test]
    fn an_answer_naming_nothing_known_resolves_to_nothing() {
        let conn = seeded_with_repos();
        let r = resolve(&conn, "zebra").unwrap();
        assert!(!r.placed());
        assert!(r.candidates.is_empty());
    }

    /// The answer must not be routed by the history that already failed.
    #[test]
    fn an_answer_does_not_get_a_second_history_vote() {
        let conn = seeded_with_repos();
        // "globex" routes to CXVentures by history for a request; as an ANSWER it
        // names no place, so it must not.
        assert!(!resolve(&conn, "globex").unwrap().placed());
    }

    #[test]
    fn places_lists_projects_and_only_unowned_repos() {
        let conn = seeded_with_repos();
        db::projects::add_repo(&conn, "TellyCo", TELLY, true).unwrap();
        let p = places(&conn).unwrap();
        assert!(p.projects.iter().any(|n| n == "TellyCo"));
        assert!(!p.repos.iter().any(|r| r.path == TELLY), "owned repos come through their project");
        assert!(p.repos.iter().any(|r| r.label == "globex-course-studio"));
    }

    fn task_with_status(conn: &Connection, status: &str) -> Task {
        db::tasks::create(
            conn,
            &NewTask {
                title: "look at telly".into(),
                repo_path: Some(TELLY.into()),
                status: Some(status.into()),
                ..Default::default()
            },
        )
        .unwrap()
    }

    /// A reply is a comment from Chris on the SAME task, not a new one.
    #[test]
    fn a_follow_up_is_a_comment_on_the_same_task() {
        let mut conn = seeded_with_repos();
        let t = task_with_status(&conn, "in_review");
        let before: i64 = conn.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0)).unwrap();
        let out = intake(
            &mut conn,
            &IntakeRequest { follow_up_of: Some(t.id.clone()), ..req("also check the zoom on iPad") },
        )
        .unwrap();
        let after: i64 = conn.query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0)).unwrap();
        assert_eq!(before, after, "no new task");
        assert_eq!(out.task.id, t.id);
        assert_eq!(out.routing.basis, Some(Basis::Thread));
        let comments = db::comments::for_task(&conn, &t.id).unwrap();
        assert_eq!(comments.last().unwrap().author, db::comments::AUTHOR_ME);
        assert_eq!(comments.last().unwrap().body, "also check the zoom on iPad");
    }

    /// Queueing a task that is already running would let a second claim win.
    #[test]
    fn a_follow_up_on_a_running_task_comments_and_does_not_requeue() {
        let mut conn = seeded_with_repos();
        for status in ["queued", "in_progress"] {
            let t = task_with_status(&conn, status);
            let out = intake(
                &mut conn,
                &IntakeRequest {
                    follow_up_of: Some(t.id.clone()),
                    arm: true,
                    ..req("and the dark theme")
                },
            )
            .unwrap();
            assert_eq!(out.task.status, status, "status untouched");
            assert!(out.queued.is_none());
            assert!(out.held.as_deref().unwrap().contains("still working"));
            assert_eq!(db::comments::for_task(&conn, &t.id).unwrap().len(), 1, "but it was heard");
        }
    }

    /// The tier control speaks for the reply, not for the first request.
    #[test]
    fn a_follow_ups_tier_replaces_the_one_the_task_was_filed_at() {
        let mut conn = seeded_with_repos();
        let t = task_with_status(&conn, "in_review");
        let out = intake(
            &mut conn,
            &IntakeRequest {
                follow_up_of: Some(t.id.clone()),
                tier: Some(ToolTier::Write),
                ..req("go ahead and fix it")
            },
        )
        .unwrap();
        assert!(out.task.bg_writes_allowed);
        let out = intake(
            &mut conn,
            &IntakeRequest {
                follow_up_of: Some(t.id.clone()),
                tier: Some(ToolTier::ReadOnly),
                ..req("actually just look")
            },
        )
        .unwrap();
        assert!(!out.task.bg_writes_allowed && !out.task.bg_shell_allowed);
    }

    #[test]
    fn a_follow_up_on_a_missing_task_is_not_found() {
        let mut conn = seeded_with_repos();
        let err = intake(
            &mut conn,
            &IntakeRequest { follow_up_of: Some("nope".into()), ..req("hello") },
        )
        .unwrap_err();
        assert!(matches!(err, AppError::NotFound(_)), "{err}");
    }
    /// A conn with a machine that takes unassigned work, so a T3 thread has
    /// somewhere to open.
    fn with_mini() -> Connection {
        let conn = seeded_with_repos();
        for id in ["mini", "laptop"] {
            let mut cap = crate::routing::HostCapability::local_default(id.into(), id.into());
            cap.takes_unassigned = id == "mini";
            db::hosts::register_self(&conn, &cap).unwrap();
        }
        db::hosts::set_default(&conn, "mini").unwrap();
        conn
    }

    fn in_t3(id: &str, text: &str) -> IntakeRequest {
        IntakeRequest {
            id: Some(id.into()),
            repo_path: Some(TELLY.into()),
            arm: true,
            run_in: Some(RunIn::T3),
            ..req(text)
        }
    }

    fn opened_as(conn: &Connection, run: &str, host: &str, session_ref: &str) {
        assert!(db::runs::claim_session(conn, run, host).unwrap());
        db::runs::record_session_ref(conn, run, session_ref).unwrap();
    }

    fn runs_of(conn: &Connection, task: &str) -> Vec<db::runs::TaskRun> {
        db::runs::list_for_task(conn, task).unwrap()
    }

    #[test]
    fn a_t3_request_asks_for_a_thread_and_never_queues_the_runner() {
        let mut conn = with_mini();
        let out = intake(&mut conn, &in_t3("a1", "look at the telly timeline")).unwrap();
        assert!(out.queued.is_none() && out.held.is_none());
        let run = out.session.unwrap().run;
        assert_eq!(run.status, db::runs::STATUS_REQUESTED);
        assert_eq!(run.session_id.as_deref(), Some(db::runs::SESSION_TARGET_T3_ASK));
        assert_eq!(crate::session::SessionTarget::of_run(run.session_id.as_deref()),
                   crate::session::SessionTarget::T3, "a runner that predates Ask still opens T3");
        assert_eq!(out.task.status, "todo", "nothing for the background drain to claim");
        assert!(!out.task.bg_allowed);
    }

    /// The phone re-sends the same id when it never heard back.
    #[test]
    fn a_retried_t3_request_is_the_same_run_even_after_it_opened() {
        let mut conn = with_mini();
        let first = intake(&mut conn, &in_t3("a1", "look at telly")).unwrap().session.unwrap().run;
        opened_as(&conn, &first.id, "mini", "t3:env/thread-1");
        let again = intake(&mut conn, &in_t3("a1", "look at telly")).unwrap();
        assert_eq!(again.session.unwrap().run.id, first.id);
        assert_eq!(runs_of(&conn, &again.task.id).len(), 1);
    }

    #[test]
    fn a_t3_request_with_no_place_asks_which_project_then_opens_once_told() {
        let mut conn = with_mini();
        let ask = IntakeRequest { repo_path: None, ..in_t3("a1", "buy milk") };
        let out = intake(&mut conn, &ask).unwrap();
        assert!(out.session.is_none() && out.held.is_some());
        let out = intake(&mut conn, &in_t3("a1", "buy milk")).unwrap();
        assert!(out.session.is_some());
    }

    #[test]
    fn a_t3_reply_goes_into_the_named_thread_on_its_machine_and_reopens_the_task() {
        let mut conn = with_mini();
        let out = intake(&mut conn, &in_t3("a1", "look at telly")).unwrap();
        let first = out.session.unwrap().run;
        opened_as(&conn, &first.id, "mini", "t3:env/thread-1");
        crate::recurrence::complete_with_recurrence(&conn, &out.task.id, None).unwrap();
        // The task has since been moved: the thread hasn't.
        conn.execute("UPDATE tasks SET run_on = 'laptop' WHERE id = ?1", [&out.task.id]).unwrap();
        let reply = IntakeRequest {
            follow_up_of: Some(out.task.id.clone()),
            continue_run: Some(first.id.clone()),
            ..in_t3("a2", "and the dark theme?")
        };
        let out = intake(&mut conn, &reply).unwrap();
        let run = out.session.unwrap().run;
        assert_ne!(run.id, first.id);
        assert_eq!(run.session_id.as_deref(), Some("t3:env/thread-1"));
        assert_eq!(run.host.as_deref(), Some("mini"));
        assert_eq!(out.task.status, "todo");
        assert!(out.task.completed_at.is_none());
        assert_eq!(db::comments::for_task(&conn, &out.task.id).unwrap().last().unwrap().body,
                   "and the dark theme?");
    }

    /// Found in review 2026-12-28: a phone that never heard back re-sends, and
    /// two quick replies used to share one waiting request.
    #[test]
    fn a_t3_reply_is_said_once_and_two_replies_go_to_their_own_threads() {
        let mut conn = with_mini();
        let out = intake(&mut conn, &in_t3("a1", "look at telly")).unwrap();
        let a = out.session.unwrap().run;
        opened_as(&conn, &a.id, "mini", "t3:env/thread-a");
        let task = out.task.id;
        let reply = |id: &str, to: Option<&str>| IntakeRequest {
            follow_up_of: Some(task.clone()),
            continue_run: to.map(str::to_string),
            ..in_t3(id, &format!("say {id}"))
        };
        // A second thread on the same task.
        let b = intake(&mut conn, &reply("a2", None)).unwrap().session.unwrap().run;
        opened_as(&conn, &b.id, "mini", "t3:env/thread-b");

        let to_a = intake(&mut conn, &reply("a3", Some(&a.id))).unwrap().session.unwrap().run;
        let to_b = intake(&mut conn, &reply("a4", Some(&b.id))).unwrap().session.unwrap().run;
        let again = intake(&mut conn, &reply("a3", Some(&a.id))).unwrap().session.unwrap().run;
        assert_eq!(again.id, to_a.id);
        assert_eq!((to_a.session_id.as_deref(), to_b.session_id.as_deref()),
                   (Some("t3:env/thread-a"), Some("t3:env/thread-b")));
        for (run, said) in [(&to_a, "say a3"), (&to_b, "say a4")] {
            assert_eq!(crate::ask_thread::message_of(&conn, run).unwrap().as_deref(), Some(said));
        }
        assert_eq!(db::comments::for_task(&conn, &task).unwrap().len(), 3, "each said once");
    }

    #[test]
    fn a_t3_reply_to_a_trashed_task_changes_nothing() {
        let mut conn = with_mini();
        let out = intake(&mut conn, &in_t3("a1", "look at telly")).unwrap();
        conn.execute("UPDATE tasks SET deleted_at = datetime('now'), status = 'done' WHERE id = ?1", [&out.task.id]).unwrap();
        let reply = IntakeRequest { follow_up_of: Some(out.task.id.clone()), ..in_t3("a2", "more") };
        assert!(matches!(intake(&mut conn, &reply).unwrap_err(), AppError::Validation(_)));
        assert!(db::comments::for_task(&conn, &out.task.id).unwrap().is_empty());
        assert_eq!(db::tasks::get(&conn, &out.task.id).unwrap().unwrap().status, "done");
    }

    /// The runner holds a reply to work in progress; T3 queues it itself.
    #[test]
    fn a_t3_reply_to_a_busy_task_is_sent_not_held() {
        let mut conn = with_mini();
        let out = intake(&mut conn, &in_t3("a1", "look at telly")).unwrap();
        let first = out.session.unwrap().run;
        opened_as(&conn, &first.id, "mini", "t3:env/thread-1");
        conn.execute("UPDATE tasks SET status = 'in_progress' WHERE id = ?1", [&out.task.id]).unwrap();
        let out = intake(&mut conn, &IntakeRequest {
            follow_up_of: Some(out.task.id.clone()),
            continue_run: Some(first.id),
            ..in_t3("a2", "faster please")
        })
        .unwrap();
        assert!(out.session.is_some() && out.held.is_none());
        assert_eq!(out.task.status, "in_progress");
    }

    #[test]
    fn a_t3_reply_with_no_thread_to_go_to_opens_one_and_a_strangers_run_is_refused() {
        let mut conn = with_mini();
        let t = task_with_status(&conn, "in_review");
        let reply = |id: &str, run: Option<String>| IntakeRequest {
            follow_up_of: Some(t.id.clone()),
            continue_run: run,
            ..in_t3(id, "go on")
        };
        let out = intake(&mut conn, &reply("a2", None)).unwrap();
        assert_eq!(out.session.unwrap().run.session_id.as_deref(),
                   Some(db::runs::SESSION_TARGET_T3_ASK));

        let other = intake(&mut conn, &in_t3("b1", "something else on telly")).unwrap();
        let before = db::comments::for_task(&conn, &t.id).unwrap().len();
        let err = intake(&mut conn, &reply("a3", Some(other.session.unwrap().run.id))).unwrap_err();
        assert!(matches!(err, AppError::Validation(_)), "{err}");
        assert_eq!(db::comments::for_task(&conn, &t.id).unwrap().len(), before, "nothing half-sent");
    }
}

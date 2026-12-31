//! FTS5 search over tasks (gotcha #26): `tasks_fts` is written only by schema triggers and
//! [`rebuild`]; user keywords must go through [`build_match_expr`] (raw `MATCH` errors read as "No
//! results"); `verify_or_rebuild` never panics.

use crate::db::tasks::{Task, View, NOT_DELETED};
use crate::error::AppError;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

/// Quote every token so FTS5 operators are literal (`"` doubled), AND them, and prefix-match the
/// last with `*`.
pub fn build_match_expr(query: &str) -> Option<String> {
    // Drop punctuation-only tokens: a quoted `"("` matches nothing, so `budget (` would return
    // nothing. LIKE fallback only when the whole query is punctuation.
    let tokens: Vec<&str> = query
        .split_whitespace()
        .filter(|t| t.chars().any(|c| c.is_alphanumeric()))
        .collect();
    if tokens.is_empty() {
        return None;
    }
    let last = tokens.len() - 1;
    let parts: Vec<String> = tokens
        .iter()
        .enumerate()
        .map(|(i, tok)| {
            let escaped = tok.replace('"', "\"\"");
            if i == last && escaped.chars().all(|c| c.is_alphanumeric() || c == '_') {
                // Prefix-match the final token, but only when it has no
                // characters that would need quoting around the `*`.
                format!("\"{escaped}\"*")
            } else {
                format!("\"{escaped}\"")
            }
        })
        .collect();
    Some(parts.join(" AND "))
}

fn has_fts(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='tasks_fts')",
        [],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

/// Full-text search. Falls back to a LIKE scan when the FTS table is missing
/// (a stale DB from an older binary) so search degrades instead of erroring.
pub fn search(conn: &Connection, query: &str, limit: u32) -> Result<Vec<Task>, AppError> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let limit = limit.clamp(1, 200);
    let ids = text_match_ids(conn, query, limit)?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(t) = crate::db::tasks::get(conn, &id)? {
            out.push(t);
        }
    }
    Ok(out)
}

/// Ids matching free text, best first (FTS, else LIKE), shared by [`search`] and [`filtered`] so
/// text folds in as `id IN (…)`.
fn text_match_ids(conn: &Connection, query: &str, limit: u32) -> Result<Vec<String>, AppError> {
    // `short_id` isn't in the FTS index, so the T-number lane runs first: exact, then prefix band,
    // then text hits.
    let mut ids = short_id_ids(conn, query, limit)?;
    let text = text_only_ids(conn, query, limit)?;
    for id in text.into_iter().chain(tag_name_ids(conn, query, limit)?) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids.truncate(limit as usize);
    Ok(ids)
}

/// Only for a lone `T<digits>` query (case-insensitive), so `T11 embed` stays a text search. Exact
/// first, then by number.
fn short_id_ids(conn: &Connection, query: &str, limit: u32) -> Result<Vec<String>, AppError> {
    let Some(n) = crate::db::tasks::parse_short_ref(query) else {
        return Ok(Vec::new());
    };
    // Trashed out, archived in — the same scope as the text lanes.
    let sql = format!(
        "SELECT id FROM tasks
         WHERE {NOT_DELETED}
           AND short_id IS NOT NULL
           AND CAST(short_id AS TEXT) LIKE ?1
         ORDER BY CASE WHEN short_id = ?2 THEN 0 ELSE 1 END, short_id ASC
         LIMIT {limit}"
    );
    Ok(conn
        .prepare(&sql)?
        .query_map(params![format!("{n}%"), n], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Tasks carrying a tag the WHOLE query names, unlisted ones included. This is
/// how a tag hidden from the label list stays findable. System tags are out:
/// "decision" typed as a word is a text search.
fn tag_name_ids(conn: &Connection, query: &str, limit: u32) -> Result<Vec<String>, AppError> {
    let name = crate::db::tags::normalize(query);
    if name.is_empty() || crate::db::tags::SYSTEM_TAGS.contains(&name.as_str()) {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT id FROM tasks
         WHERE {NOT_DELETED}
           AND id IN (SELECT tt.task_id FROM task_tags tt JOIN tags g ON g.id = tt.tag_id
                       WHERE g.name = ?1 COLLATE NOCASE)
         ORDER BY datetime(updated_at) DESC
         LIMIT {limit}"
    );
    Ok(conn
        .prepare(&sql)?
        .query_map([&name], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?)
}

/// The text half of [`text_match_ids`]: FTS when it can be, LIKE otherwise.
fn text_only_ids(conn: &Connection, query: &str, limit: u32) -> Result<Vec<String>, AppError> {
    if has_fts(conn) {
        if let Some(expr) = build_match_expr(query) {
            // Trashed tasks are filtered here, not evicted from the index, so restore needs no
            // rebuild and row counts match. Archived tasks DO match.
            let sql = format!(
                "SELECT t.id FROM tasks_fts f
                 JOIN tasks t ON t.rowid = f.rowid
                 WHERE tasks_fts MATCH ?1 AND t.{NOT_DELETED}
                 ORDER BY bm25(tasks_fts, 4.0, 1.0, 2.0)
                 LIMIT {limit}"
            );
            let ids: Result<Vec<String>, _> = conn
                .prepare(&sql)?
                .query_map([&expr], |r| r.get::<_, String>(0))?
                .collect();
            match ids {
                Ok(ids) => return Ok(ids),
                Err(e) => {
                    // A malformed MATCH shouldn't lose the user's search.
                    log::warn!("tasks_fts MATCH failed ({e}); falling back to LIKE");
                }
            }
        }
    }
    like_ids(conn, query, limit)
}

fn like_ids(conn: &Connection, query: &str, limit: u32) -> Result<Vec<String>, AppError> {
    let pattern = format!("%{}%", query.replace('%', "\\%").replace('_', "\\_"));
    let sql = format!(
        "SELECT id FROM tasks
         WHERE {NOT_DELETED}
           AND (   title LIKE ?1 ESCAPE '\\'
                OR COALESCE(body,'') LIKE ?1 ESCAPE '\\'
                OR COALESCE(project,'') LIKE ?1 ESCAPE '\\')
         ORDER BY datetime(updated_at) DESC
         LIMIT {limit}"
    );
    Ok(conn
        .prepare(&sql)?
        .query_map([&pattern], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Filter bar query: facets AND, values within a facet OR (`tags` narrows), plus free text. Scope
/// is `NOT_DELETED` with no view (archived included), replacing the sidebar scope so chips can't
/// silently come up empty.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct FilterSpec {
    /// Free text, matched like [`search`]. Optional — chips alone are a query.
    pub query: Option<String>,
    /// Task is in ANY of these projects.
    pub projects: Option<Vec<String>>,
    /// Task holds ANY of these statuses. Validated like `ListFilters.status`.
    pub statuses: Option<Vec<String>>,
    /// Task holds ANY of these priorities (0–3, P0 highest — invariant 9).
    pub priorities: Option<Vec<i64>>,
    /// Task carries ALL of these tags — narrowing, matching the sidebar filter
    /// and `db::tasks::list`. The one facet that ANDs its values, because
    /// that's what the existing tag semantics everywhere else already mean.
    pub tags: Option<Vec<String>>,
    /// Local days `YYYY-MM-DD`; both bounds are exclusive of the named day.
    pub due_before: Option<String>,
    pub due_after: Option<String>,
    pub created_before: Option<String>,
    pub created_after: Option<String>,
    /// Tasks involving ANY of these people — `@name` tags, with or without
    /// the `@`. `["*"]` means "any person at all". OR within the facet,
    /// unlike `tags`: see `db::tags::task_ids_with_any_person`.
    pub people: Option<Vec<String>>,
    /// Exclude finished work. Defaults to TRUE, since views that hand out work exclude closed;
    /// yields to an explicit status facet (see [`filtered`]).
    pub exclude_closed: Option<bool>,

    // the view half (invariant 21)
    /// Sidebar view scope, or None for search (all live incl. archived). Chips REFINE a view;
    /// `db::tasks::list` fills this.
    pub view: Option<View>,
    /// The selected sidebar area or project (expanded via `projects::expand_scope`), separate from
    /// the OR-facet `projects`, which would widen instead of narrow.
    pub project: Option<String>,
    /// Hide tasks with an open blocker (deps only, unlike the `blocked`
    /// waiting kind, which also covers a hand-set `blocked` status).
    pub hide_blocked: Option<bool>,
    /// Include subtasks as top-level rows. Only consulted when `view` is set —
    /// the view-less search scope has always returned them.
    pub include_subtasks: Option<bool>,
    /// How to order the result. `None` = each view's own order.
    pub sort: Option<Sort>,

    // Negatives must be NULL-safe: `NOT IN` over a nullable column drops NULL rows, such as
    // unfiled tasks from "project is not X".
    pub exclude_statuses: Option<Vec<String>>,
    pub exclude_priorities: Option<Vec<i64>>,
    pub exclude_projects: Option<Vec<String>>,
    /// Tasks carrying NONE of these tags. ANY-negation, not ALL: "not tagged
    /// A, B" said out loud means neither, and ALL would return a task tagged
    /// only A.
    pub exclude_tags: Option<Vec<String>>,
    pub exclude_people: Option<Vec<String>>,

    /// Hold kinds to match: `deferred`, `tripwire`, `blocked`, or `*` for all of
    /// [`db::tasks::waiting_sql`]. The MCP's `waiting` bool maps to `["*"]`.
    pub waiting: Option<Vec<String>>,
    /// The complement — tasks held back in NONE of these ways.
    pub exclude_waiting: Option<Vec<String>>,

    pub limit: Option<u32>,
}

/// `Default` is each view's own order and the only sort under which manual drag-reorder means
/// anything (`sort_order` is a tiebreaker).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    #[default]
    Default,
    Due,
    Priority,
    Created,
    Updated,
    Title,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SortDir {
    #[default]
    Asc,
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
pub struct Sort {
    #[serde(default)]
    pub key: SortKey,
    #[serde(default)]
    pub dir: SortDir,
}

impl Sort {
    fn dir_sql(self) -> &'static str {
        match self.dir {
            SortDir::Asc => "ASC",
            SortDir::Desc => "DESC",
        }
    }

    /// ORDER BY keys, or None for the view's order. Undated rows sink LAST whichever direction
    /// `Due` runs.
    fn keys(self) -> Option<String> {
        let d = self.dir_sql();
        Some(match self.key {
            SortKey::Default => return None,
            SortKey::Due => {
                format!("CASE WHEN due_at IS NULL THEN 1 ELSE 0 END ASC, datetime(due_at) {d}")
            }
            SortKey::Priority => format!("priority {d}"),
            SortKey::Created => format!("datetime(created_at) {d}"),
            SortKey::Updated => format!("datetime(updated_at) {d}"),
            SortKey::Title => format!("title COLLATE NOCASE {d}"),
        })
    }
}

/// One name per row badge; `*` is the whole predicate (MCP `waiting: true`, the Waiting view).
fn waiting_kind_sql(kind: &str) -> Result<String, AppError> {
    Ok(match kind.trim().to_ascii_lowercase().as_str() {
        "deferred" | "date" => crate::db::tasks::DEFERRED_SQL.to_string(),
        "tripwire" | "condition" => format!("({})", crate::db::tasks::TRIPWIRE_ARMED),
        "blocked" => crate::db::tasks::blocked_sql(),
        "*" | "any" => crate::db::tasks::waiting_sql(),
        other => {
            return Err(AppError::Validation(format!(
                "unknown waiting kind '{other}' — expected deferred, tripwire, blocked or *"
            )))
        }
    })
}

/// `(k1 OR k2 OR …)` for a set of waiting kinds.
fn waiting_group_sql(kinds: &[String]) -> Result<String, AppError> {
    let parts: Result<Vec<String>, AppError> = kinds.iter().map(|k| waiting_kind_sql(k)).collect();
    Ok(format!("({})", parts?.join(" OR ")))
}

impl FilterSpec {
    fn has_facets(&self) -> bool {
        fn some<T>(v: &Option<Vec<T>>) -> bool {
            v.as_ref().is_some_and(|x| !x.is_empty())
        }
        some(&self.projects)
            || some(&self.statuses)
            || some(&self.priorities)
            || some(&self.tags)
            || some(&self.people)
            || some(&self.waiting)
            || some(&self.exclude_statuses)
            || some(&self.exclude_priorities)
            || some(&self.exclude_projects)
            || some(&self.exclude_tags)
            || some(&self.exclude_people)
            || some(&self.exclude_waiting)
            || self.project.as_deref().is_some_and(|p| !p.trim().is_empty())
            || self.due_before.is_some()
            || self.due_after.is_some()
            || self.created_before.is_some()
            || self.created_after.is_some()
    }
}

/// Validate date bounds via SQLite: an unparseable bound is NULL and silently matches nothing.
fn validate_date(conn: &Connection, label: &str, value: &str) -> Result<(), AppError> {
    let ok: bool = conn.query_row("SELECT datetime(?1) IS NOT NULL", [value], |r| r.get(0))?;
    if ok {
        Ok(())
    } else {
        Err(AppError::Validation(format!(
            "unparseable {label} date '{value}' — expected YYYY-MM-DD"
        )))
    }
}

/// An empty spec returns nothing: the UI only calls with chips, so empty is a caller bug.
pub fn filtered(conn: &Connection, spec: &FilterSpec) -> Result<Vec<Task>, AppError> {
    let limit = spec.limit.unwrap_or(500).min(2000);
    let Some((where_parts, binds)) = where_clause(conn, spec, limit)? else {
        return Ok(Vec::new());
    };

    // ORDER BY bands: sections (default sort only, never hidden views); sink deferred/armed rows
    // (not in Waiting, Trash, Archive); sort keys; tiebreakers ending in `rowid` for a total
    // order.
    let sort = spec.sort.unwrap_or_default();
    let hidden_view = spec.view.is_some_and(|v| v.is_hidden_view());
    let mut order: Vec<String> = Vec::new();
    // Not in Monitors either: its whole order is "fired first", and a quiet
    // monitor that happens to sit in a section would otherwise outrank every
    // fired one (seen on the real board: T619 above eight tripped checks).
    if !hidden_view && spec.view != Some(View::Monitors) && sort.key == SortKey::Default {
        order.push(crate::db::tasks::SECTION_ORDER.to_string());
    }
    if !matches!(
        spec.view,
        Some(View::Waiting) | Some(View::Trash) | Some(View::Archive)
    ) {
        order.push(format!(
            "CASE WHEN {} OR {} THEN 1 ELSE 0 END ASC",
            crate::db::tasks::DEFERRED_SQL,
            crate::db::tasks::TRIPWIRE_ARMED
        ));
    }
    order.push(
        sort.keys()
            .unwrap_or_else(|| crate::db::tasks::view_default_order(spec.view).to_string()),
    );
    order.push("sort_order ASC, datetime(created_at) ASC, rowid ASC".into());

    // One query, selecting the columns — not a list of ids re-fetched one
    // `tasks::get` at a time, which is what this did while it was only the
    // filter bar's path and is N+1 now that it is every list in the app.
    let columns = crate::db::tasks::COLUMNS;
    let sql = format!(
        "SELECT {columns} FROM tasks WHERE {} ORDER BY {} LIMIT {limit}",
        where_parts.join(" AND "),
        order.join(", ")
    );
    Ok(conn
        .prepare(&sql)?
        .query_map(
            rusqlite::params_from_iter(binds.iter().map(|b| b.as_ref())),
            crate::db::tasks::row_to_task,
        )?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Count [`filtered`] ignoring limit, for sidebar badges. Uses the same [`where_clause`] so badge
/// and list can't drift (an area once read "8" over an empty list).
pub fn count(conn: &Connection, spec: &FilterSpec) -> Result<i64, AppError> {
    let limit = spec.limit.unwrap_or(500).min(2000);
    let Some((where_parts, binds)) = where_clause(conn, spec, limit)? else {
        return Ok(0);
    };
    let sql = format!("SELECT COUNT(*) FROM tasks WHERE {}", where_parts.join(" AND "));
    Ok(conn.query_row(
        &sql,
        rusqlite::params_from_iter(binds.iter().map(|b| b.as_ref())),
        |r| r.get(0),
    )?)
}

/// [`count`] for several specs in one call — the sidebar asks for every node
/// at once rather than one round-trip per row.
pub fn count_many(conn: &Connection, specs: &[FilterSpec]) -> Result<Vec<i64>, AppError> {
    specs.iter().map(|s| count(conn, s)).collect()
}

/// WHERE clause and binds, or None when nothing can match. `limit` bounds only the text-match id
/// set.
fn where_clause(
    conn: &Connection,
    spec: &FilterSpec,
    limit: u32,
) -> Result<Option<(Vec<String>, Vec<Box<dyn rusqlite::ToSql>>)>, AppError> {
    let query = spec.query.as_deref().map(str::trim).unwrap_or("");
    // A VIEW is itself a query, so the empty-spec guard only applies to the
    // view-less search scope — where an empty spec really is a caller bug.
    if spec.view.is_none() && query.is_empty() && !spec.has_facets() {
        return Ok(None);
    }

    let mut where_parts: Vec<String> = Vec::new();
    let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

    // Scope. A view supplies its own (`LIVE`, or the Trash/Archive rules); the
    // view-less search scope is `NOT_DELETED` — trashed out, archived in.
    match spec.view {
        Some(view) => where_parts.extend(crate::db::tasks::view_where(view)),
        None => where_parts.push(NOT_DELETED.into()),
    }

    // The sidebar's selected node, through `expand_scope` (v19) so an AREA
    // brings the projects nested under it. Separate from the `projects` facet
    // so a project chip inside an area narrows instead of widening.
    if let Some(node) = spec.project.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        let scope = crate::db::projects::expand_scope(conn, node)?;
        let placeholders = crate::db::projects::scope_placeholders(&scope);
        where_parts.push(format!("project COLLATE NOCASE IN ({placeholders})"));
        for name in scope {
            binds.push(Box::new(name));
        }
    }

    if let Some(projects) = spec.projects.as_ref().filter(|p| !p.is_empty()) {
        // Facet values expand through `projects::expand_scope` (v19), so an AREA chip matches
        // nested projects, like the badges.
        let mut scoped: Vec<String> = Vec::new();
        for p in projects {
            for name in crate::db::projects::expand_scope(conn, p)? {
                if !scoped.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                    scoped.push(name);
                }
            }
        }
        if scoped.is_empty() {
            return Ok(None);
        }
        let placeholders = vec!["?"; scoped.len()].join(", ");
        where_parts.push(format!("project COLLATE NOCASE IN ({placeholders})"));
        for p in scoped {
            binds.push(Box::new(p));
        }
    }
    if let Some(statuses) = spec.statuses.as_ref().filter(|s| !s.is_empty()) {
        for s in statuses {
            if !crate::db::tasks::is_valid_status(s) {
                return Err(AppError::Validation(format!("unknown status '{s}'")));
            }
        }
        let placeholders = vec!["?"; statuses.len()].join(", ");
        where_parts.push(format!("status IN ({placeholders})"));
        for s in statuses {
            binds.push(Box::new(s.clone()));
        }
    }
    // Closed work is excluded unless a status facet asks for it, else `status is done` returns
    // nothing.
    // The default flips on `view`: view callers state it as a removable `exclude_statuses` chip;
    // view-less callers (MCP `search_tasks`) default true.
    let named_status = spec.statuses.as_ref().is_some_and(|s| !s.is_empty());
    if spec.exclude_closed.unwrap_or(spec.view.is_none()) && !named_status {
        let closed = crate::db::tasks::CLOSED_STATUSES
            .iter()
            .map(|s| format!("'{s}'"))
            .collect::<Vec<_>>()
            .join(", ");
        where_parts.push(format!("status NOT IN ({closed})"));
    }
    if let Some(priorities) = spec.priorities.as_ref().filter(|p| !p.is_empty()) {
        for p in priorities {
            if !(0..=3).contains(p) {
                return Err(AppError::Validation(format!("priority {p} is not 0–3")));
            }
        }
        let placeholders = vec!["?"; priorities.len()].join(", ");
        where_parts.push(format!("priority IN ({placeholders})"));
        for p in priorities {
            binds.push(Box::new(*p));
        }
    }
    if let Some(tags) = spec.tags.as_ref().filter(|t| !t.is_empty()) {
        let ids = crate::db::tags::task_ids_with_all(conn, tags)?;
        if ids.is_empty() {
            return Ok(None);
        }
        let placeholders = vec!["?"; ids.len()].join(", ");
        where_parts.push(format!("id IN ({placeholders})"));
        for id in ids {
            binds.push(Box::new(id));
        }
    }
    // People take the tags facet's shape (an id set) but OR within the facet.
    if let Some(people) = spec.people.as_ref().filter(|p| !p.is_empty()) {
        let ids = crate::db::tags::task_ids_with_any_person(conn, people)?;
        if ids.is_empty() {
            return Ok(None);
        }
        let placeholders = vec!["?"; ids.len()].join(", ");
        where_parts.push(format!("id IN ({placeholders})"));
        for id in ids {
            binds.push(Box::new(id));
        }
    }
    if let Some(kinds) = spec.waiting.as_ref().filter(|k| !k.is_empty()) {
        where_parts.push(waiting_group_sql(kinds)?);
    }
    if let Some(kinds) = spec.exclude_waiting.as_ref().filter(|k| !k.is_empty()) {
        where_parts.push(format!("NOT {}", waiting_group_sql(kinds)?));
    }

    // negatives
    if let Some(statuses) = spec.exclude_statuses.as_ref().filter(|s| !s.is_empty()) {
        for st in statuses {
            if !crate::db::tasks::is_valid_status(st) {
                return Err(AppError::Validation(format!("unknown status '{st}'")));
            }
        }
        let placeholders = vec!["?"; statuses.len()].join(", ");
        // `status` is NOT NULL, so a bare NOT IN is safe here — and only here.
        where_parts.push(format!("status NOT IN ({placeholders})"));
        for st in statuses {
            binds.push(Box::new(st.clone()));
        }
    }
    if let Some(priorities) = spec.exclude_priorities.as_ref().filter(|p| !p.is_empty()) {
        for pr in priorities {
            if !(0..=3).contains(pr) {
                return Err(AppError::Validation(format!("priority {pr} is not 0–3")));
            }
        }
        let placeholders = vec!["?"; priorities.len()].join(", ");
        where_parts.push(format!("priority NOT IN ({placeholders})"));
        for pr in priorities {
            binds.push(Box::new(*pr));
        }
    }
    if let Some(projects) = spec.exclude_projects.as_ref().filter(|p| !p.is_empty()) {
        let mut scoped: Vec<String> = Vec::new();
        for pr in projects {
            for name in crate::db::projects::expand_scope(conn, pr)? {
                if !scoped.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                    scoped.push(name);
                }
            }
        }
        if !scoped.is_empty() {
            let placeholders = vec!["?"; scoped.len()].join(", ");
            // COALESCE, because `project` is NULLABLE: a bare NOT IN is NULL
            // for an unfiled task, and NULL matches nothing — so "not in Acme"
            // would silently hide every task with no project at all.
            where_parts.push(format!(
                "COALESCE(project,'') COLLATE NOCASE NOT IN ({placeholders})"
            ));
            for pr in scoped {
                binds.push(Box::new(pr));
            }
        }
    }
    // Negate tags and people with NOT EXISTS, not `NOT IN (<id list>)`: never NULL and nothing
    // materialized.
    if let Some(tags) = spec.exclude_tags.as_ref().filter(|t| !t.is_empty()) {
        let names: Vec<String> = tags.iter().map(|t| crate::db::tags::normalize(t)).collect();
        let placeholders = vec!["?"; names.len()].join(", ");
        where_parts.push(format!(
            "NOT EXISTS (SELECT 1 FROM task_tags cxx_tt JOIN tags cxx_g ON cxx_g.id = cxx_tt.tag_id
                          WHERE cxx_tt.task_id = tasks.id
                            AND cxx_g.name COLLATE NOCASE IN ({placeholders}))"
        ));
        for n in names {
            binds.push(Box::new(n));
        }
    }
    if let Some(people) = spec.exclude_people.as_ref().filter(|p| !p.is_empty()) {
        if people.iter().any(|p| p.trim() == "*") {
            where_parts.push(
                "NOT EXISTS (SELECT 1 FROM task_tags cxp_tt JOIN tags cxp_g ON cxp_g.id = cxp_tt.tag_id
                              WHERE cxp_tt.task_id = tasks.id AND cxp_g.name LIKE '@_%')"
                    .into(),
            );
        } else {
            let names: Vec<String> = people
                .iter()
                .map(|p| crate::db::tags::person_tag(p))
                .collect();
            let placeholders = vec!["?"; names.len()].join(", ");
            where_parts.push(format!(
                "NOT EXISTS (SELECT 1 FROM task_tags cxp_tt JOIN tags cxp_g ON cxp_g.id = cxp_tt.tag_id
                              WHERE cxp_tt.task_id = tasks.id
                                AND cxp_g.name COLLATE NOCASE IN ({placeholders}))"
            ));
            for n in names {
                binds.push(Box::new(n));
            }
        }
    }

    // A VIEW rule: subtasks nest unless open under a finished parent (`own_row_sql`). View-less
    // search returns all; in Trash/Archive `batch_roots` does this.
    if let Some(view) = spec.view {
        if !spec.include_subtasks.unwrap_or(false) && !view.is_hidden_view() {
            if view == View::Today {
                // Today lets SUBTASK decisions through; nesting once hid three P1 decisions for
                // weeks.
                where_parts.push(format!(
                    "({} OR {})",
                    crate::db::tasks::own_row_sql("tasks"),
                    crate::db::tasks::is_decision_sql()
                ));
            } else {
                where_parts.push(crate::db::tasks::own_row_sql("tasks"));
            }
        }
    }

    if spec.hide_blocked.unwrap_or(false) {
        let blocked = crate::db::deps::blocked_task_ids(conn)?;
        if !blocked.is_empty() {
            let placeholders = vec!["?"; blocked.len()].join(", ");
            where_parts.push(format!("id NOT IN ({placeholders})"));
            for id in blocked {
                binds.push(Box::new(id));
            }
        }
    }

    // Date bounds compare LOCAL days: `datetime()` on both sides (invariant 1), column shifted to
    // 'localtime'. `before` is `< day`, `after` is `>= day+1`.
    if let Some(d) = spec.due_before.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        validate_date(conn, "due-before", d)?;
        where_parts.push("(due_at IS NOT NULL AND datetime(due_at,'localtime') < datetime(?))".into());
        binds.push(Box::new(d.to_string()));
    }
    if let Some(d) = spec.due_after.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        validate_date(conn, "due-after", d)?;
        where_parts.push(
            "(due_at IS NOT NULL AND datetime(due_at,'localtime') >= datetime(?, '+1 day'))".into(),
        );
        binds.push(Box::new(d.to_string()));
    }
    if let Some(d) = spec.created_before.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        validate_date(conn, "created-before", d)?;
        where_parts.push("datetime(created_at,'localtime') < datetime(?)".into());
        binds.push(Box::new(d.to_string()));
    }
    if let Some(d) = spec.created_after.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        validate_date(conn, "created-after", d)?;
        where_parts.push("datetime(created_at,'localtime') >= datetime(?, '+1 day')".into());
        binds.push(Box::new(d.to_string()));
    }

    // Text folds in as an id set; ranking is discarded so tasks hold their board order as chips
    // are added.
    if !query.is_empty() {
        let ids = text_match_ids(conn, query, limit)?;
        if ids.is_empty() {
            return Ok(None);
        }
        let placeholders = vec!["?"; ids.len()].join(", ");
        where_parts.push(format!("id IN ({placeholders})"));
        for id in ids {
            binds.push(Box::new(id));
        }
    }

    Ok(Some((where_parts, binds)))
}

/// Clear and re-populate the FTS index from `tasks`. The **only** sanctioned
/// direct writer of `tasks_fts`.
pub fn rebuild(conn: &Connection) -> Result<(), AppError> {
    conn.execute("DELETE FROM tasks_fts", [])?;
    conn.execute(
        "INSERT INTO tasks_fts(rowid, title, body, project)
         SELECT rowid, title, COALESCE(body,''), COALESCE(project,'') FROM tasks",
        [],
    )?;
    Ok(())
}

/// Startup integrity net: repair drift in either direction. Never panics.
pub fn verify_or_rebuild(conn: &Connection) {
    if !has_fts(conn) {
        return;
    }
    let tasks: i64 = conn
        .query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0))
        .unwrap_or(0);
    let indexed: i64 = conn
        .query_row("SELECT COUNT(*) FROM tasks_fts", [], |r| r.get(0))
        .unwrap_or(-1);
    if tasks != indexed {
        log::warn!("tasks_fts drift: {tasks} tasks vs {indexed} indexed — rebuilding");
        if let Err(e) = rebuild(conn) {
            log::warn!("tasks_fts rebuild failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::test_conn;
    use crate::db::tasks::{create, NewTask};

    fn seed(conn: &Connection, title: &str, body: Option<&str>, project: Option<&str>) {
        create(
            conn,
            &NewTask {
                title: title.into(),
                body: body.map(str::to_string),
                project: project.map(str::to_string),
                ..Default::default()
            },
        )
        .unwrap();
    }

    /// Archived tasks must be searchable; trashed ones must not, or delete looks broken.
    #[test]
    fn search_finds_archived_tasks_but_never_trashed_ones() {
        let conn = test_conn();
        seed(&conn, "webhook retry backoff", None, None);
        let ids: Vec<String> = search(&conn, "webhook", 10)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids.len(), 1);
        let id = ids[0].clone();

        crate::db::tasks::archive(&conn, &id).unwrap();
        assert_eq!(
            search(&conn, "webhook", 10).unwrap().len(),
            1,
            "archived work must stay findable by keyword"
        );

        crate::db::tasks::trash(&conn, &id).unwrap();
        assert!(
            search(&conn, "webhook", 10).unwrap().is_empty(),
            "trashed work must not surface in search"
        );

        crate::db::tasks::restore(&conn, &id).unwrap();
        assert_eq!(
            search(&conn, "webhook", 10).unwrap().len(),
            1,
            "restore must not require an FTS rebuild"
        );
    }

    /// Trashed rows stay in the index on purpose (that's what makes restore
    /// free), so the startup drift check must not read that as corruption and
    /// rebuild on every launch.
    #[test]
    fn trashed_tasks_stay_indexed_so_the_drift_check_stays_quiet() {
        let conn = test_conn();
        seed(&conn, "indexed", None, None);
        let id = search(&conn, "indexed", 10).unwrap()[0].id.clone();
        crate::db::tasks::trash(&conn, &id).unwrap();

        let tasks: i64 = conn
            .query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0))
            .unwrap();
        let indexed: i64 = conn
            .query_row("SELECT COUNT(*) FROM tasks_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tasks, indexed, "trashing must not desync the FTS index");
    }

    /// `short_id` is a number and the FTS index holds prose, so a T-number
    /// typed into the search box has to take its own lane — otherwise `T11`
    /// finds only the tasks whose notes mention T117 and never T11 itself.
    #[test]
    fn search_finds_a_task_by_its_t_number() {
        let conn = test_conn();
        // Numbers are claimed in creation order, so this pins the counter.
        crate::db::meta::set(&conn, crate::db::meta::KEY_NEXT_SHORT_ID, "11").unwrap();
        seed(&conn, "the eleventh", None, None); // T11
        seed(&conn, "the twelfth", None, None); // T12
        seed(&conn, "mentions T117 in its notes", Some("remainder of T117"), None); // T13

        let titles = |q: &str| -> Vec<String> {
            search(&conn, q, 10).unwrap().into_iter().map(|t| t.title).collect()
        };
        assert_eq!(
            titles("T11"),
            vec!["the eleventh", "mentions T117 in its notes"],
            "exact T-number leads; the text hit on 'T117' follows"
        );
        assert_eq!(titles("t12"), vec!["the twelfth"], "case-insensitive");
        // `T1` is a prefix of every number here: exact match would be T1 (none),
        // then the band ascends — search-as-you-type on the way to a number.
        assert_eq!(titles("T1"), vec!["the eleventh", "the twelfth", "mentions T117 in its notes"]);
        assert!(titles("T99").is_empty());
        // A T-number followed by words is a text search, not a reference.
        assert_eq!(titles("T11 twelfth"), Vec::<String>::new());

        // The filter bar's path folds the same id set.
        let spec = FilterSpec { query: Some("T12".into()), ..Default::default() };
        let hits = filtered(&conn, &spec).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "the twelfth");
    }

    #[test]
    fn match_expr_quotes_every_token() {
        assert_eq!(build_match_expr("webhook retry").unwrap(), "\"webhook\" AND \"retry\"*");
        assert_eq!(build_match_expr("   ").is_none(), true);
    }

    #[test]
    fn match_expr_neutralizes_fts_operators() {
        // `AND` is quoted into literal text; the bare `(` is dropped as
        // unindexable rather than quoted into a zero-match term.
        let expr = build_match_expr("budget ( AND \"x\"").unwrap();
        assert!(expr.contains("\"budget\""), "got {expr}");
        assert!(expr.contains("\"AND\""), "got {expr}");
        assert!(!expr.contains("\"(\""), "bare paren should be dropped: {expr}");
        assert!(expr.contains("\"\"\"x\"\"\""), "got {expr}");
    }

    #[test]
    fn match_expr_is_none_for_punctuation_only_queries() {
        assert!(build_match_expr("!!! ??").is_none());
    }

    #[test]
    fn search_finds_by_title_body_and_project() {
        let conn = test_conn();
        seed(&conn, "fix the webhook retry", Some("backoff on 429"), Some("cxventures"));
        seed(&conn, "master the bridge", None, Some("chrisx"));

        assert_eq!(search(&conn, "webhook", 10).unwrap().len(), 1);
        assert_eq!(search(&conn, "backoff", 10).unwrap().len(), 1);
        assert_eq!(search(&conn, "chrisx", 10).unwrap().len(), 1);
        assert_eq!(search(&conn, "nothingmatches", 10).unwrap().len(), 0);
    }

    #[test]
    fn search_survives_operator_soup_instead_of_erroring() {
        let conn = test_conn();
        seed(&conn, "budget review", None, None);
        // Would be an FTS syntax error if interpolated raw.
        let hits = search(&conn, "budget (", 10).unwrap();
        assert_eq!(hits.len(), 1, "unbalanced paren must not lose the search");
        assert!(search(&conn, "AND OR NOT", 10).is_ok());
    }

    #[test]
    fn empty_query_returns_nothing_not_everything() {
        let conn = test_conn();
        seed(&conn, "a", None, None);
        seed(&conn, "b", None, None);
        assert!(search(&conn, "   ", 10).unwrap().is_empty());
    }

    #[test]
    fn verify_or_rebuild_repairs_drift() {
        let conn = test_conn();
        seed(&conn, "orphaned index row", None, None);
        // Simulate drift by clearing the index behind the triggers' back.
        conn.execute("DELETE FROM tasks_fts", []).unwrap();
        assert!(search(&conn, "orphaned", 10).unwrap().is_empty());

        verify_or_rebuild(&conn);
        assert_eq!(search(&conn, "orphaned", 10).unwrap().len(), 1);
    }

    // the filter bar

    fn seed_full(
        conn: &Connection,
        title: &str,
        project: Option<&str>,
        status: Option<&str>,
        priority: Option<i64>,
        due_at: Option<&str>,
    ) -> String {
        let t = create(
            conn,
            &NewTask {
                title: title.into(),
                project: project.map(str::to_string),
                status: status.map(str::to_string),
                priority,
                due_at: due_at.map(str::to_string),
                ..Default::default()
            },
        )
        .unwrap();
        t.id
    }

    // the one-builder fold (invariant 21)

    /// Parity test: `db::tasks::list` must return what `filtered` does for every view, or a dropped
    /// predicate goes unnoticed.
    #[test]
    fn list_is_the_filtered_adapter_for_every_view() {
        use crate::db::tasks::{list, ListFilters, View};
        let conn = test_conn();
        for t in ["alpha", "beta", "gamma", "delta"] {
            seed(&conn, t, None, Some("proj"));
        }
        let rows = list(&conn, &ListFilters { view: Some(View::All), ..Default::default() }).unwrap();
        crate::db::tasks::update(
            &conn,
            &rows[0].id,
            &crate::db::tasks::TaskPatch { status: Some("done".into()), ..Default::default() },
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET defer_until = '2099-01-01T00:00:00.000Z' WHERE id = ?1",
            [&rows[1].id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET tripwire = 'script:x', tripwire_state = 'armed' WHERE id = ?1",
            [&rows[2].id],
        )
        .unwrap();
        crate::db::tasks::trash(&conn, &rows[3].id).unwrap();

        for view in [
            View::Inbox, View::Today, View::Waiting, View::Open,
            View::All, View::InReview, View::Done, View::Trash, View::Archive,
            View::Monitors,
        ] {
            let via_list = list(&conn, &ListFilters { view: Some(view), ..Default::default() }).unwrap();
            let spec = FilterSpec {
                view: Some(view),
                exclude_statuses: (!crate::db::tasks::view_owns_status(view))
                    .then(|| vec!["done".to_string()]),
                exclude_closed: Some(false),
                ..Default::default()
            };
            let via_filtered = filtered(&conn, &spec).unwrap();
            assert_eq!(
                via_list.iter().map(|t| &t.id).collect::<Vec<_>>(),
                via_filtered.iter().map(|t| &t.id).collect::<Vec<_>>(),
                "{view:?} disagrees between the adapter and the builder"
            );
        }
    }

    /// A view is a query on its own — the empty-spec guard is for the
    /// view-LESS search scope, where an empty spec really is a caller bug.
    #[test]
    fn a_view_alone_is_a_query_but_an_empty_spec_is_still_nothing() {
        use crate::db::tasks::View;
        let conn = test_conn();
        seed(&conn, "something", None, None);
        assert_eq!(
            filtered(&conn, &FilterSpec { view: Some(View::All), ..Default::default() })
                .unwrap()
                .len(),
            1
        );
        assert!(filtered(&conn, &FilterSpec::default()).unwrap().is_empty());
    }

    /// Closure is the CALLER's to state once a view is set, or the "not Done"
    /// chip could never be taken off: the search-side default would silently
    /// re-apply what the user just removed.
    #[test]
    fn a_view_query_owns_its_own_closure_rule() {
        use crate::db::tasks::View;
        let conn = test_conn();
        seed(&conn, "open one", None, None);
        seed(&conn, "closed one", None, None);
        let all = filtered(&conn, &FilterSpec { view: Some(View::All), ..Default::default() }).unwrap();
        let done = all.iter().find(|t| t.title == "closed one").unwrap();
        crate::db::tasks::update(
            &conn,
            &done.id,
            &crate::db::tasks::TaskPatch { status: Some("done".into()), ..Default::default() },
        )
        .unwrap();

        // No exclusion asked for, view set → finished work is present.
        let bare = FilterSpec { view: Some(View::All), exclude_closed: Some(false), ..Default::default() };
        assert_eq!(titles(&filtered(&conn, &bare).unwrap()).len(), 2);
        // The chip the app sends by default.
        let chipped = FilterSpec {
            exclude_statuses: Some(vec!["done".into()]),
            ..bare.clone()
        };
        assert_eq!(titles(&filtered(&conn, &chipped).unwrap()), vec!["open one"]);
        // A VIEW-LESS caller (MCP search_tasks) keeps the old default-true.
        let mcp = FilterSpec { query: Some("one".into()), ..Default::default() };
        assert_eq!(titles(&filtered(&conn, &mcp).unwrap()), vec!["open one"]);
    }

    /// `count` takes the SAME spec as the list, so a badge can't read "8" over "Nothing here".
    #[test]
    fn count_is_the_length_of_the_filtered_list_under_the_nodes_own_chips() {
        use crate::db::tasks::View;
        let conn = test_conn();
        crate::db::projects::create(&conn, "pocketbuddy", crate::db::projects::ProjectKind::Area, None)
            .unwrap();
        seed(&conn, "ready", None, Some("pocketbuddy"));
        seed(&conn, "deferred", None, Some("pocketbuddy"));
        seed(&conn, "armed", None, Some("pocketbuddy"));
        seed(&conn, "finished", None, Some("pocketbuddy"));
        seed(&conn, "elsewhere", None, Some("cxmail"));
        let all = filtered(
            &conn,
            &FilterSpec { view: Some(View::All), exclude_closed: Some(false), ..Default::default() },
        )
        .unwrap();
        let id = |title: &str| all.iter().find(|t| t.title == title).unwrap().id.clone();
        conn.execute(
            "UPDATE tasks SET defer_until = '2099-01-01T00:00:00.000Z' WHERE id = ?1",
            [id("deferred")],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET tripwire = 'script:x', tripwire_state = 'armed' WHERE id = ?1",
            [id("armed")],
        )
        .unwrap();
        crate::db::tasks::complete(&conn, &id("finished")).unwrap();
        // A subtask of the ready one: nested in the detail pane, never a row.
        crate::db::tasks::create(
            &conn,
            &crate::db::tasks::NewTask {
                title: "a step".into(),
                project: Some("pocketbuddy".into()),
                parent_id: Some(id("ready")),
                ..Default::default()
            },
        )
        .unwrap();

        // What the sidebar sends for the node: its view, the node, its chips.
        let spec = FilterSpec {
            view: Some(View::All),
            project: Some("pocketbuddy".into()),
            exclude_closed: Some(false),
            exclude_statuses: Some(vec!["done".into()]),
            exclude_waiting: Some(vec!["tripwire".into(), "deferred".into(), "blocked".into()]),
            ..Default::default()
        };
        let rows = filtered(&conn, &spec).unwrap();
        assert_eq!(titles(&rows), vec!["ready"]);
        assert_eq!(count(&conn, &spec).unwrap(), rows.len() as i64);
        // The old badge would have said 3 (open, top-level). It must not.
        assert_eq!(count(&conn, &spec).unwrap(), 1);

        // Without the waiting chip the held rows come back, and so does the count.
        let baseline = FilterSpec { exclude_waiting: None, ..spec.clone() };
        assert_eq!(count(&conn, &baseline).unwrap(), filtered(&conn, &baseline).unwrap().len() as i64);
        assert_eq!(count(&conn, &baseline).unwrap(), 3);

        // Several nodes in one call, in order; a node matching nothing is 0.
        let none = FilterSpec { project: Some("nowhere".into()), ..spec.clone() };
        assert_eq!(count_many(&conn, &[spec.clone(), baseline, none]).unwrap(), vec![1, 3, 0]);

        // An empty spec matches nothing rather than everything, like `filtered`.
        assert_eq!(count(&conn, &FilterSpec::default()).unwrap(), 0);
    }

    /// Negative facets must keep NULL rows: these fail against naive `NOT IN` and pass with
    /// COALESCE/NOT EXISTS.
    #[test]
    fn every_negative_facet_is_null_safe() {
        use crate::db::tasks::View;
        let conn = test_conn();
        // No project, no tags, no tripwire, no person: the row a naive
        // negation loses.
        seed(&conn, "bare", None, None);
        seed(&conn, "filed", None, Some("acme"));
        let all = filtered(
            &conn,
            &FilterSpec { view: Some(View::All), exclude_closed: Some(false), ..Default::default() },
        )
        .unwrap();
        let filed = all.iter().find(|t| t.title == "filed").unwrap();
        crate::db::tags::attach(&conn, &filed.id, "billable").unwrap();
        crate::db::tags::attach(&conn, &filed.id, "@dana").unwrap();
        conn.execute(
            "UPDATE tasks SET tripwire = 'script:x', tripwire_state = 'armed' WHERE id = ?1",
            [&filed.id],
        )
        .unwrap();

        let base = FilterSpec { view: Some(View::All), exclude_closed: Some(false), ..Default::default() };
        let cases: Vec<(&str, FilterSpec)> = vec![
            ("project", FilterSpec { exclude_projects: Some(vec!["acme".into()]), ..base.clone() }),
            ("tag", FilterSpec { exclude_tags: Some(vec!["billable".into()]), ..base.clone() }),
            ("person", FilterSpec { exclude_people: Some(vec!["@dana".into()]), ..base.clone() }),
            ("person *", FilterSpec { exclude_people: Some(vec!["*".into()]), ..base.clone() }),
            ("tripwire", FilterSpec { exclude_waiting: Some(vec!["tripwire".into()]), ..base.clone() }),
            ("waiting *", FilterSpec { exclude_waiting: Some(vec!["*".into()]), ..base.clone() }),
        ];
        for (label, spec) in cases {
            assert_eq!(
                titles(&filtered(&conn, &spec).unwrap()),
                vec!["bare"],
                "exclude_{label} lost the row that has no {label} at all"
            );
        }
    }

    /// A tag taken off the label list is hidden, not lost: typing it still
    /// finds its tasks, whether or not their text says the word.
    #[test]
    fn typing_a_hidden_tags_name_finds_its_tasks() {
        let conn = test_conn();
        seed(&conn, "ask about the filing", None, None);
        let id: String = conn.query_row("SELECT id FROM tasks", [], |r| r.get(0)).unwrap();
        crate::db::tags::attach(&conn, &id, "cpa").unwrap();
        for q in ["cpa", "#CPA"] {
            let spec = FilterSpec { query: Some(q.into()), ..Default::default() };
            assert_eq!(titles(&filtered(&conn, &spec).unwrap()), ["ask about the filing"], "{q}");
        }
    }

    /// "Not tagged A, B" means neither, so exclusion is ANY — ALL-negation
    /// would return a task tagged only A, which nobody reads that phrase as.
    #[test]
    fn excluding_tags_means_none_of_them_not_all_of_them() {
        use crate::db::tasks::View;
        let conn = test_conn();
        seed(&conn, "just a", None, None);
        seed(&conn, "neither", None, None);
        let base = FilterSpec { view: Some(View::All), exclude_closed: Some(false), ..Default::default() };
        let rows = filtered(&conn, &base).unwrap();
        let a = rows.iter().find(|t| t.title == "just a").unwrap();
        crate::db::tags::attach(&conn, &a.id, "a").unwrap();

        let spec = FilterSpec {
            exclude_tags: Some(vec!["a".into(), "b".into()]),
            ..base.clone()
        };
        assert_eq!(titles(&filtered(&conn, &spec).unwrap()), vec!["neither"]);
    }

    /// An undated task never leads a list ordered by date — in EITHER
    /// direction. Flipping the direction naively would put every undated row
    /// at the head of "due, descending".
    #[test]
    fn sorting_by_due_keeps_undated_rows_last_both_ways() {
        use crate::db::tasks::View;
        let conn = test_conn();
        seed(&conn, "undated", None, None);
        seed(&conn, "early", None, None);
        seed(&conn, "late", None, None);
        let base = FilterSpec { view: Some(View::All), exclude_closed: Some(false), ..Default::default() };
        let rows = filtered(&conn, &base).unwrap();
        for (title, due) in [("early", "2030-01-01T00:00:00.000Z"), ("late", "2031-01-01T00:00:00.000Z")] {
            let t = rows.iter().find(|r| r.title == title).unwrap();
            conn.execute("UPDATE tasks SET due_at = ?2 WHERE id = ?1", rusqlite::params![t.id, due])
                .unwrap();
        }
        let by_due = |dir| FilterSpec {
            sort: Some(Sort { key: SortKey::Due, dir }),
            ..base.clone()
        };
        assert_eq!(
            titles(&filtered(&conn, &by_due(SortDir::Asc)).unwrap()),
            vec!["early", "late", "undated"]
        );
        assert_eq!(
            titles(&filtered(&conn, &by_due(SortDir::Desc)).unwrap()),
            vec!["late", "early", "undated"],
            "reversing the direction must not float undated rows to the top"
        );
    }

    /// The sink sits UNDER the section keys and OVER the sort keys: a held
    /// row falls to the bottom of its own section, not out of it, and it stays
    /// down whichever column you sort by.
    #[test]
    fn the_sink_sits_under_the_sections_and_over_the_sort() {
        use crate::db::tasks::{View, PRIORITY_HIGHEST};
        let conn = test_conn();
        let section = crate::db::projects::create_section(&conn, Some("proj"), "phase 1").unwrap();
        for t in ["held", "ready"] {
            seed(&conn, t, None, Some("proj"));
        }
        seed(&conn, "loose", None, Some("proj"));
        let base = FilterSpec { view: Some(View::All), exclude_closed: Some(false), ..Default::default() };
        let rows = filtered(&conn, &base).unwrap();
        for title in ["held", "ready"] {
            let t = rows.iter().find(|r| r.title == title).unwrap();
            conn.execute(
                "UPDATE tasks SET section_id = ?2 WHERE id = ?1",
                rusqlite::params![t.id, section.id],
            )
            .unwrap();
        }
        let held = rows.iter().find(|r| r.title == "held").unwrap();
        // Deferred AND top priority — so priority alone would put it first.
        conn.execute(
            "UPDATE tasks SET defer_until = '2099-01-01T00:00:00.000Z', priority = ?2 WHERE id = ?1",
            rusqlite::params![held.id, PRIORITY_HIGHEST],
        )
        .unwrap();

        assert_eq!(
            titles(&filtered(&conn, &base).unwrap()),
            vec!["ready", "held", "loose"],
            "the held row sinks WITHIN its section, never out of it"
        );
        let by_priority = FilterSpec {
            sort: Some(Sort { key: SortKey::Priority, dir: SortDir::Asc }),
            ..base.clone()
        };
        assert_eq!(
            titles(&filtered(&conn, &by_priority).unwrap()).last(),
            Some(&"held"),
            "a P0 that is deferred still sorts below every open row"
        );
    }

    /// Trash and Archive route through the same builder and must keep their
    /// own scope, their own batch-root rule and their own newest-first order.
    #[test]
    fn hidden_views_keep_their_scope_and_order_through_the_builder() {
        use crate::db::tasks::{list, ListFilters, View};
        let conn = test_conn();
        seed(&conn, "first", None, None);
        seed(&conn, "second", None, None);
        let rows = list(&conn, &ListFilters { view: Some(View::All), ..Default::default() }).unwrap();
        for r in &rows {
            crate::db::tasks::trash(&conn, &r.id).unwrap();
        }
        let trashed = filtered(
            &conn,
            &FilterSpec { view: Some(View::Trash), exclude_closed: Some(false), ..Default::default() },
        )
        .unwrap();
        assert_eq!(trashed.len(), 2, "the Trash sees past LIVE");
        assert!(
            filtered(
                &conn,
                &FilterSpec { view: Some(View::All), exclude_closed: Some(false), ..Default::default() }
            )
            .unwrap()
            .is_empty(),
            "and every other view still does not"
        );
    }

    fn titles(tasks: &[Task]) -> Vec<&str> {
        tasks.iter().map(|t| t.title.as_str()).collect()
    }

    /// Finished work stays out unless asked for, since filtered queries have no view to exclude it.
    #[test]
    fn a_filter_leaves_finished_work_out_by_default() {
        let conn = test_conn();
        seed(&conn, "open one", None, Some("Acme"));
        seed(&conn, "closed one", None, Some("Acme"));
        let all = filtered(
            &conn,
            &FilterSpec { projects: Some(vec!["Acme".into()]), ..Default::default() },
        )
        .unwrap();
        assert_eq!(all.len(), 2, "both are open to start with");

        let done = all.iter().find(|t| t.title == "closed one").unwrap().id.clone();
        crate::db::tasks::complete(&conn, &done).unwrap();

        let after = filtered(
            &conn,
            &FilterSpec { projects: Some(vec!["Acme".into()]), ..Default::default() },
        )
        .unwrap();
        assert_eq!(
            after.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            vec!["open one"],
            "the completed task must not come back"
        );
    }

    /// `status is done` must not be swallowed by the default exclusion.
    #[test]
    fn naming_done_explicitly_beats_the_default_exclusion() {
        let conn = test_conn();
        seed(&conn, "closed one", None, Some("Acme"));
        let id = filtered(
            &conn,
            &FilterSpec { projects: Some(vec!["Acme".into()]), ..Default::default() },
        )
        .unwrap()[0]
            .id
            .clone();
        crate::db::tasks::complete(&conn, &id).unwrap();

        let found = filtered(
            &conn,
            &FilterSpec {
                statuses: Some(vec!["done".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(found.len(), 1, "asking for done must return done");
    }

    /// The flag is the other way back in, for a caller that wants closed work
    /// without narrowing to it.
    #[test]
    fn exclude_closed_false_brings_finished_work_back() {
        let conn = test_conn();
        seed(&conn, "closed one", None, Some("Acme"));
        let id = filtered(
            &conn,
            &FilterSpec { projects: Some(vec!["Acme".into()]), ..Default::default() },
        )
        .unwrap()[0]
            .id
            .clone();
        crate::db::tasks::complete(&conn, &id).unwrap();

        let spec = FilterSpec {
            projects: Some(vec!["Acme".into()]),
            exclude_closed: Some(false),
            ..Default::default()
        };
        assert_eq!(filtered(&conn, &spec).unwrap().len(), 1);
    }

    #[test]
    fn an_empty_spec_returns_nothing_not_everything() {
        let conn = test_conn();
        seed(&conn, "a", None, None);
        assert!(filtered(&conn, &FilterSpec::default()).unwrap().is_empty());
        // Whitespace text is still empty — same rule as `search`.
        let spec = FilterSpec { query: Some("   ".into()), ..Default::default() };
        assert!(filtered(&conn, &spec).unwrap().is_empty());
    }

    /// Values within a facet OR; separate facets AND. The Meta-tool convention
    /// the chips implement, pinned so neither half quietly becomes the other.
    #[test]
    fn values_within_a_facet_or_while_facets_and() {
        let conn = test_conn();
        seed_full(&conn, "acme deck", Some("acme"), Some("todo"), None, None);
        // `in_progress`, not `done`: closed fixtures would change counts and test the exclusion
        // too.
        seed_full(&conn, "acme deploy", Some("acme"), Some("in_progress"), None, None);
        seed_full(&conn, "initech crm", Some("initech"), Some("todo"), None, None);
        seed_full(&conn, "globex audit", Some("globex"), Some("todo"), None, None);

        // Two projects OR together.
        let spec = FilterSpec {
            projects: Some(vec!["acme".into(), "initech".into()]),
            ..Default::default()
        };
        assert_eq!(filtered(&conn, &spec).unwrap().len(), 3);

        // …and a status ANDs against them.
        let spec = FilterSpec {
            projects: Some(vec!["acme".into(), "initech".into()]),
            statuses: Some(vec!["todo".into()]),
            ..Default::default()
        };
        let hits = filtered(&conn, &spec).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(titles(&hits).contains(&"acme deck"));
        assert!(titles(&hits).contains(&"initech crm"));
    }

    /// `status is done` is the chip that must work from anywhere — the whole
    /// reason the filter scope ignores the sidebar view.
    #[test]
    fn a_done_chip_finds_closed_work() {
        let conn = test_conn();
        let id = seed_full(&conn, "shipped thing", None, Some("todo"), None, None);
        crate::recurrence::complete_with_recurrence(&conn, &id, None).unwrap();

        let spec = FilterSpec { statuses: Some(vec!["done".into()]), ..Default::default() };
        assert_eq!(titles(&filtered(&conn, &spec).unwrap()), vec!["shipped thing"]);
    }

    #[test]
    fn unknown_status_and_bad_priority_are_loud_errors() {
        let conn = test_conn();
        seed(&conn, "a", None, None);
        let spec = FilterSpec { statuses: Some(vec!["cancelled".into()]), ..Default::default() };
        assert!(filtered(&conn, &spec).is_err(), "v12 removed 'cancelled'; refuse it");
        let spec = FilterSpec { priorities: Some(vec![7]), ..Default::default() };
        assert!(filtered(&conn, &spec).is_err());
    }

    /// An unparseable date must be an error, not an empty result. `datetime()`
    /// of garbage is NULL, NULL comparisons match nothing, and "no tasks due
    /// before then" is exactly what a typo must not read as.
    #[test]
    fn an_unparseable_date_is_an_error_not_an_empty_result() {
        let conn = test_conn();
        seed(&conn, "a", None, None);
        let spec = FilterSpec { due_before: Some("next tuesday".into()), ..Default::default() };
        assert!(filtered(&conn, &spec).is_err());
    }

    /// Boundary semantics: `before d` and `after d` both EXCLUDE day `d`
    /// itself. Fixtures straddle today by whole days so the local/UTC gap
    /// (invariant 1's territory) can't fake a pass in either direction.
    #[test]
    fn due_bounds_exclude_the_named_day() {
        let conn = test_conn();
        let day = |offset: &str| -> String {
            conn.query_row(
                &format!("SELECT date('now','localtime','{offset}')"),
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        // Stored as UTC instants well inside the local day (noon local), so
        // the localtime round-trip in the query can't shift them across a
        // boundary.
        let noon_utc = |offset: &str| -> String {
            conn.query_row(
                &format!(
                    "SELECT strftime('%Y-%m-%dT%H:%M:%S', datetime(date('now','localtime','{offset}') || ' 12:00:00', 'utc')) || '.000Z'"
                ),
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        seed_full(&conn, "yesterday", None, None, None, Some(&noon_utc("-1 day")));
        seed_full(&conn, "today", None, None, None, Some(&noon_utc("+0 day")));
        seed_full(&conn, "tomorrow", None, None, None, Some(&noon_utc("+1 day")));
        seed_full(&conn, "undated", None, None, None, None);

        let today = day("+0 day");
        let before = FilterSpec { due_before: Some(today.clone()), ..Default::default() };
        assert_eq!(
            titles(&filtered(&conn, &before).unwrap()),
            vec!["yesterday"],
            "'before today' is strictly earlier days — today itself excluded, undated excluded"
        );
        let after = FilterSpec { due_after: Some(today), ..Default::default() };
        assert_eq!(
            titles(&filtered(&conn, &after).unwrap()),
            vec!["tomorrow"],
            "'after today' is strictly later days"
        );
    }

    /// `created after <today>` must not match a task created this instant —
    /// the bound excludes the named day, and every fixture here was created
    /// today. The inverse bound holds everything.
    #[test]
    fn created_bounds_use_the_same_day_semantics() {
        let conn = test_conn();
        seed(&conn, "made just now", None, None);
        let today: String = conn
            .query_row("SELECT date('now','localtime')", [], |r| r.get(0))
            .unwrap();
        let tomorrow: String = conn
            .query_row("SELECT date('now','localtime','+1 day')", [], |r| r.get(0))
            .unwrap();

        let after = FilterSpec { created_after: Some(today), ..Default::default() };
        assert!(filtered(&conn, &after).unwrap().is_empty());
        let before = FilterSpec { created_before: Some(tomorrow), ..Default::default() };
        assert_eq!(filtered(&conn, &before).unwrap().len(), 1);
    }

    /// Text + facet compose: the query narrows to FTS matches, the facet
    /// narrows those. And the scope stays search's, not list's: archived
    /// matches, trashed never.
    #[test]
    fn text_composes_with_facets_over_the_search_scope() {
        let conn = test_conn();
        seed_full(&conn, "webhook retry", Some("acme"), None, None, None);
        seed_full(&conn, "webhook docs", Some("initech"), None, None, None);
        let archived = seed_full(&conn, "webhook archive", Some("acme"), None, None, None);
        crate::db::tasks::archive(&conn, &archived).unwrap();
        let trashed = seed_full(&conn, "webhook trash", Some("acme"), None, None, None);
        crate::db::tasks::trash(&conn, &trashed).unwrap();

        let spec = FilterSpec {
            query: Some("webhook".into()),
            projects: Some(vec!["acme".into()]),
            ..Default::default()
        };
        let hits = filtered(&conn, &spec).unwrap();
        let got = titles(&hits);
        assert!(got.contains(&"webhook retry"));
        assert!(got.contains(&"webhook archive"), "archived tasks are in scope, like search");
        assert!(!got.contains(&"webhook docs"), "wrong project");
        assert!(!got.contains(&"webhook trash"), "trashed tasks never surface");
    }

    /// Tags are ALL (narrow), matching the sidebar filter and `list_tasks`.
    #[test]
    fn tag_values_narrow_instead_of_or() {
        let conn = test_conn();
        let both = seed_full(&conn, "both", None, None, None, None);
        let one = seed_full(&conn, "one", None, None, None, None);
        crate::db::tags::attach(&conn, &both, "billable").unwrap();
        crate::db::tags::attach(&conn, &both, "quick-win").unwrap();
        crate::db::tags::attach(&conn, &one, "billable").unwrap();

        let spec = FilterSpec {
            tags: Some(vec!["billable".into(), "quick-win".into()]),
            ..Default::default()
        };
        assert_eq!(titles(&filtered(&conn, &spec).unwrap()), vec!["both"]);
    }

    #[test]
    fn priority_facet_uses_the_inverted_scale() {
        let conn = test_conn();
        seed_full(&conn, "urgent", None, None, Some(0), None);
        seed_full(&conn, "whenever", None, None, Some(3), None);

        // P0 means highest (invariant 9) — a filter for 0 must find "urgent".
        let spec = FilterSpec { priorities: Some(vec![0]), ..Default::default() };
        assert_eq!(titles(&filtered(&conn, &spec).unwrap()), vec!["urgent"]);
    }
}

//! Tags — shared labels, many-to-many with tasks.
//!
//! Distinct from `tasks.project`, which is one free-text field per task and
//! answers "where does this live". A tag answers "what kind of thing is this"
//! and crosses projects: `#waiting-on-someone`, `#quick-win`, `#billable` are
//! all orthogonal to which repo the work is in.
//!
//! Names are compared case-insensitively (`COLLATE NOCASE` + a UNIQUE index), so
//! `Billable` and `billable` are the same tag. Without that you end up with
//! three spellings of the same label and filtering silently misses rows.
//!
//! # A label is curated; the list is short
//!
//! Until v32 a tag existed because someone put it on a task, and the result was
//! 128 tags for about 500 tasks, 59 of them on exactly one. Guards against
//! near-duplicates slowed that down and never made the list worth reading. So a
//! label now has to be LISTED (`tags.listed`, set only by `set_tag_listed`,
//! which only the Mac app calls) before anything shows or offers it.
//!
//! * [`VISIBLE`] is the one rule for what a caller sees: listed labels, people
//!   (`@sam`) and [`SYSTEM_TAGS`]. [`list_with_counts`], [`for_task`] and
//!   [`by_task`] all apply it, so no client needs a copy.
//! * An unlisted tag is hidden, never stripped. It stays on its tasks, text
//!   search still finds them by it, and listing the name again brings it all
//!   back. [`set_for_task`] therefore replaces only the VISIBLE set: its caller
//!   was never shown the rest and cannot mean to remove it.
//! * [`attach`] stays permissive, because sync replays old intents through it
//!   and one refusal stops the whole queue. The refusal for agents is in the
//!   MCP, through [`is_usable`].
//!
//! [`gc`] deletes an UNLISTED tag that no task carries. It keys on having no
//! `task_tags` rows, never on [`TagWithCount::open_count`]: a tag on three
//! finished tasks counts 0 open while still labelling your archive.

use crate::error::AppError;
use rusqlite::{params, params_from_iter, Connection};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tag {
    pub id: String,
    pub name: String,
    pub color: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagWithCount {
    pub id: String,
    pub name: String,
    pub color: Option<String>,
    /// The sidebar icon (`db::appearance`). Only on THIS struct: the per-task
    /// [`Tag`] rides every task listing, and an inline image has no business
    /// there.
    pub icon: Option<String>,
    /// Open tasks carrying this tag that its list shows as rows
    /// ([`crate::db::tasks::own_row_sql`]) — the sidebar badge.
    pub open_count: i64,
}

/// Normalize a tag name: trimmed, no leading `#`, collapsed inner whitespace.
/// `#Quick Win ` and `quick  win` both become `quick win`.
pub fn normalize(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('#')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// A PERSON is a tag whose name starts with `@` — `@sam`, `@dana`. A
/// convention on the existing table, not a column and not a contacts book
/// (invariant 29): the question it answers is "which of my open work involves
/// this person", and a tag already answers "which tasks carry this label"
/// with a facet, a chip, a sidebar row and sync, all for free. The `@` is the
/// whole convention; everything else is ordinary tag machinery.
pub const PERSON_PREFIX: char = '@';

pub fn is_person(name: &str) -> bool {
    name.starts_with(PERSON_PREFIX) && name.len() > 1
}

/// The tag a person's name resolves to: `sam`, `@Sam` and `@sam` all
/// become `@sam`. Empty when there is no name.
pub fn person_tag(raw: &str) -> String {
    let inner = normalize(raw.trim().trim_start_matches(PERSON_PREFIX));
    if inner.is_empty() {
        String::new()
    } else {
        format!("{PERSON_PREFIX}{inner}")
    }
}

/// Tags code attaches for their behaviour, not as labels.
pub const SYSTEM_TAGS: &[&str] = &[
    crate::db::tasks::DECISION_TAG,
    crate::db::tasks::STICKY_TAG,
    "agent-filed",
];

/// Row-side predicate over `tags g`: what any caller is shown. The system names
/// are [`SYSTEM_TAGS`]; `visible_covers_every_system_tag` keeps them in step.
const VISIBLE: &str =
    "(g.listed = 1 OR g.name LIKE '@_%' OR g.name IN ('decision', 'sticky', 'agent-filed'))";

/// May an agent put this tag on a task? Listed labels, people and system tags.
pub fn is_usable(conn: &Connection, raw_name: &str) -> Result<bool, AppError> {
    let name = normalize(raw_name);
    if name.is_empty() || is_person(&name) || SYSTEM_TAGS.contains(&name.as_str()) {
        return Ok(true);
    }
    Ok(listed(conn)?.contains(&name))
}

/// The label list, alphabetical.
pub fn listed(conn: &Connection) -> Result<Vec<String>, AppError> {
    let mut stmt = conn.prepare("SELECT name FROM tags WHERE listed = 1 ORDER BY name ASC")?;
    let names = stmt.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    Ok(names)
}

/// Put a label on the list, creating it if needed, or take it off. Taking it
/// off touches no task: the tag is hidden and can be listed again.
pub fn set_listed(conn: &Connection, raw_name: &str, listed: bool) -> Result<(), AppError> {
    let name = normalize(raw_name);
    if is_person(&name) || SYSTEM_TAGS.contains(&name.as_str()) {
        return Err(AppError::Validation(format!("'{name}' is not a label, so it has no place on the list")));
    }
    if listed {
        upsert(conn, &name, None)?;
    }
    let n = conn.execute(
        "UPDATE tags SET listed = ?1 WHERE name = ?2 COLLATE NOCASE",
        params![listed, name],
    )?;
    if n == 0 {
        return Err(AppError::NotFound(format!("tag '{name}' not found")));
    }
    Ok(())
}

/// Find or create a tag by name. Returns the tag.
pub fn upsert(conn: &Connection, raw_name: &str, color: Option<&str>) -> Result<Tag, AppError> {
    let name = normalize(raw_name);
    if name.is_empty() {
        return Err(AppError::Validation("tag name must not be empty".into()));
    }
    if name.len() == 1 && name.starts_with(PERSON_PREFIX) {
        return Err(AppError::Validation("a person tag needs a name after the @".into()));
    }

    if let Some(existing) = get_by_name(conn, &name)? {
        // Only overwrite the colour when one was explicitly supplied, so
        // tagging a task doesn't wipe a colour set earlier.
        if let Some(c) = color {
            conn.execute(
                "UPDATE tags SET color = ?1 WHERE id = ?2",
                params![c, existing.id],
            )?;
            return Ok(Tag {
                color: Some(c.to_string()),
                ..existing
            });
        }
        return Ok(existing);
    }

    let id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO tags (id, name, color) VALUES (?1, ?2, ?3)",
        params![id, name, color],
    )?;
    Ok(Tag {
        id,
        name,
        color: color.map(str::to_string),
    })
}

pub fn get_by_name(conn: &Connection, raw_name: &str) -> Result<Option<Tag>, AppError> {
    let name = normalize(raw_name);
    let mut stmt = conn.prepare("SELECT id, name, color FROM tags WHERE name = ?1 COLLATE NOCASE")?;
    let mut rows = stmt.query_map(params![name], |r| {
        Ok(Tag {
            id: r.get(0)?,
            name: r.get(1)?,
            color: r.get(2)?,
        })
    })?;
    match rows.next() {
        Some(t) => Ok(Some(t?)),
        None => Ok(None),
    }
}

/// Every [`VISIBLE`] tag with its open-task count, for the sidebar.
pub fn list_with_counts(conn: &Connection) -> Result<Vec<TagWithCount>, AppError> {
    let closed = crate::db::tasks::CLOSED_STATUSES
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT g.id, g.name, g.color,
                COALESCE(SUM(CASE WHEN t.status IS NOT NULL
                                   AND t.status NOT IN ({closed})
                                   AND t.deleted_at IS NULL
                                   AND t.archived_at IS NULL
                                   AND {own_row} THEN 1 ELSE 0 END), 0),
                g.icon
           FROM tags g
           LEFT JOIN task_tags tt ON tt.tag_id = g.id
           LEFT JOIN tasks t      ON t.id = tt.task_id
          WHERE {VISIBLE}
          GROUP BY g.id
          ORDER BY 4 DESC, g.name ASC",
        own_row = crate::db::tasks::own_row_sql("t"),
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([], |r| {
            Ok(TagWithCount {
                id: r.get(0)?,
                name: r.get(1)?,
                color: r.get(2)?,
                open_count: r.get(3)?,
                icon: r.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn for_task(conn: &Connection, task_id: &str) -> Result<Vec<Tag>, AppError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT g.id, g.name, g.color
           FROM task_tags tt JOIN tags g ON g.id = tt.tag_id
          WHERE tt.task_id = ?1 AND {VISIBLE}
          ORDER BY g.name ASC"
    ))?;
    let rows = stmt
        .query_map(params![task_id], |r| {
            Ok(Tag {
                id: r.get(0)?,
                name: r.get(1)?,
                color: r.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Attach a tag to a task, creating the tag if it's new. Idempotent.
pub fn attach(conn: &Connection, task_id: &str, raw_name: &str) -> Result<Tag, AppError> {
    if crate::db::tasks::get(conn, task_id)?.is_none() {
        return Err(AppError::NotFound(format!("task {task_id} not found")));
    }
    let tag = upsert(conn, raw_name, None)?;
    conn.execute(
        "INSERT OR IGNORE INTO task_tags (task_id, tag_id) VALUES (?1, ?2)",
        params![task_id, tag.id],
    )?;
    Ok(tag)
}

pub fn detach(conn: &Connection, task_id: &str, raw_name: &str) -> Result<(), AppError> {
    let Some(tag) = get_by_name(conn, raw_name)? else {
        return Ok(());
    };
    conn.execute(
        "DELETE FROM task_tags WHERE task_id = ?1 AND tag_id = ?2",
        params![task_id, tag.id],
    )?;
    // Taking a tag off its last task is the commonest way one becomes garbage.
    gc(conn)?;
    Ok(())
}

/// Replace a task's [`VISIBLE`] tags with `names`. Hidden ones stay on it.
pub fn set_for_task(conn: &Connection, task_id: &str, names: &[String]) -> Result<(), AppError> {
    conn.execute(
        &format!(
            "DELETE FROM task_tags WHERE task_id = ?1
                AND tag_id IN (SELECT g.id FROM tags g WHERE {VISIBLE})"
        ),
        params![task_id],
    )?;
    for name in names {
        if !normalize(name).is_empty() {
            attach(conn, task_id, name)?;
        }
    }
    // AFTER the re-attach, never before: this clears the task's tags first, so
    // collecting in between would delete a tag that is about to be put straight
    // back — surviving only because `upsert` would recreate it, but churning the
    // row's id for anything holding one.
    gc(conn)?;
    Ok(())
}

/// Task ids carrying ALL of `names` (AND semantics — narrowing, which is what
/// you want when combining filters).
pub fn task_ids_with_all(conn: &Connection, names: &[String]) -> Result<Vec<String>, AppError> {
    let normalized: Vec<String> = names
        .iter()
        .map(|n| normalize(n))
        .filter(|n| !n.is_empty())
        .collect();
    if normalized.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; normalized.len()].join(", ");
    let sql = format!(
        "SELECT tt.task_id
           FROM task_tags tt JOIN tags g ON g.id = tt.tag_id
          WHERE g.name IN ({placeholders}) COLLATE NOCASE
          GROUP BY tt.task_id
         HAVING COUNT(DISTINCT g.id) = {}",
        normalized.len()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(normalized.iter()), |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Does the task carry this tag? The name is normalized like everywhere else.
pub fn has(conn: &Connection, task_id: &str, raw_name: &str) -> Result<bool, AppError> {
    let name = normalize(raw_name);
    if name.is_empty() {
        return Ok(false);
    }
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM task_tags tt JOIN tags g ON g.id = tt.tag_id
          WHERE tt.task_id = ?1 AND g.name = ?2 COLLATE NOCASE",
        rusqlite::params![task_id, name],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// Ids of tasks involving ANY of these people — `sam`, `@sam` and `@Sam`
/// all mean the tag `@sam`. An empty list, or a `*`, means "any person at
/// all", which is what the October check asks: of the quarter's closed work,
/// how much had a person on it. OR rather than AND, unlike [`task_ids_with_all`]:
/// "Sam or Dana" is the natural question and "Sam and Dana" is rare.
pub fn task_ids_with_any_person(
    conn: &Connection,
    people: &[String],
) -> Result<Vec<String>, AppError> {
    let names: Vec<String> = people
        .iter()
        .map(|p| p.trim())
        .filter(|p| *p != "*" && *p != "any")
        .map(person_tag)
        .filter(|n| !n.is_empty())
        .collect();
    let sql = if names.is_empty() {
        "SELECT DISTINCT tt.task_id FROM task_tags tt JOIN tags g ON g.id = tt.tag_id
          WHERE g.name LIKE '@_%'"
            .to_string()
    } else {
        let placeholders = vec!["?"; names.len()].join(", ");
        format!(
            "SELECT DISTINCT tt.task_id FROM task_tags tt JOIN tags g ON g.id = tt.tag_id
              WHERE g.name IN ({placeholders}) COLLATE NOCASE"
        )
    };
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(names.iter()), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Drop every unlisted tag that is no longer on any task. Returns how many went.
///
/// See the module header for why this is deletion rather than hiding: a tag
/// only ever exists because something attached it, so one with no pairings left
/// is spent. Callers don't opt in — this is wired into the write paths that can
/// orphan a tag ([`detach`], [`set_for_task`], and hard task deletion), so it
/// runs for the app, the MCP and the runner alike without any of them knowing.
///
/// **Hooked into the writes rather than run as a sweep at startup** on purpose.
/// A startup sweep would leave a tag sitting in the sidebar for the rest of the
/// session after you strip it off the last task, which is precisely the
/// staleness this exists to remove — you'd watch a `0` linger until relaunch.
///
/// Safe under the binary skew this DB always has: a leftover older binary
/// simply doesn't collect, so a stale tag survives until the next write that
/// does. That is the old behaviour, not a broken one — there is nothing to
/// backfill and no way for the two to disagree about a tag that still has rows.
pub fn gc(conn: &Connection) -> Result<usize, AppError> {
    let n = conn.execute(
        "DELETE FROM tags
          WHERE listed = 0
            AND NOT EXISTS (SELECT 1 FROM task_tags WHERE tag_id = tags.id)",
        [],
    )?;
    Ok(n)
}

/// How many tasks carry this tag, closed and hidden ones included.
///
/// Deliberately NOT [`TagWithCount::open_count`]: this is what the delete
/// confirm quotes, and it has to describe everything the delete would actually
/// strip. Quoting the open count would promise "this affects 1 task" while
/// silently unlabelling nine finished ones.
pub fn usage_count(conn: &Connection, raw_name: &str) -> Result<i64, AppError> {
    let name = normalize(raw_name);
    Ok(conn.query_row(
        "SELECT COUNT(*)
           FROM task_tags tt JOIN tags g ON g.id = tt.tag_id
          WHERE g.name = ?1 COLLATE NOCASE",
        params![name],
        |r| r.get(0),
    )?)
}

/// Every task's tag names, keyed by task id — one query for the whole board.
///
/// The list renders tags per row, and asking per row is N+1. This is the same
/// shape `deps::blocked_task_ids` already uses for the blocked badge: one
/// derived lookup fetched alongside the tasks, not a field on [`Task`].
///
/// Not filtered to live tasks, so the Trash and the Archive keep their labels.
pub fn by_task(conn: &Connection) -> Result<HashMap<String, Vec<String>>, AppError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT tt.task_id, g.name
           FROM task_tags tt JOIN tags g ON g.id = tt.tag_id
          WHERE {VISIBLE}
          ORDER BY g.name ASC"
    ))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for (task_id, name) in rows {
        map.entry(task_id).or_default().push(name);
    }
    Ok(map)
}

/// Delete a tag everywhere. The `task_tags` rows cascade.
///
/// For the case [`gc`] can't reach: a tag that IS still on tasks, which you
/// want gone from all of them at once. Destructive by design — it unlabels
/// every task carrying it — so the caller is expected to have confirmed against
/// [`usage_count`] first.
pub fn delete(conn: &Connection, raw_name: &str) -> Result<(), AppError> {
    let name = normalize(raw_name);
    conn.execute("DELETE FROM tags WHERE name = ?1 COLLATE NOCASE", params![name])?;
    Ok(())
}

pub fn rename(conn: &Connection, from: &str, to: &str) -> Result<Tag, AppError> {
    let old = normalize(from);
    let new = normalize(to);
    if new.is_empty() {
        return Err(AppError::Validation("tag name must not be empty".into()));
    }
    let Some(tag) = get_by_name(conn, &old)? else {
        return Err(AppError::NotFound(format!("tag '{old}' not found")));
    };
    // Renaming onto an existing tag would violate UNIQUE; merge instead, which
    // is what the user means by "rename A to B" when B already exists.
    if let Some(target) = get_by_name(conn, &new)? {
        if target.id != tag.id {
            conn.execute(
                "UPDATE OR IGNORE task_tags SET tag_id = ?1 WHERE tag_id = ?2",
                params![target.id, tag.id],
            )?;
            // Renaming a listed label onto a hidden one must not hide the result.
            conn.execute(
                "UPDATE tags SET listed = 1
                  WHERE id = ?1 AND EXISTS (SELECT 1 FROM tags WHERE id = ?2 AND listed = 1)",
                params![target.id, tag.id],
            )?;
            conn.execute("DELETE FROM tags WHERE id = ?1", params![tag.id])?;
            return Ok(target);
        }
    }
    conn.execute("UPDATE tags SET name = ?1 WHERE id = ?2", params![new, tag.id])?;
    Ok(Tag { name: new, ..tag })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::test_conn;
    use crate::db::tasks::{self, NewTask};

    fn task(conn: &Connection, title: &str) -> String {
        tasks::create(
            conn,
            &NewTask {
                title: title.into(),
                ..Default::default()
            },
        )
        .unwrap()
        .id
    }

    /// List every tag, for the tests about pairings rather than visibility.
    fn reveal(conn: &Connection) -> &Connection {
        conn.execute("UPDATE tags SET listed = 1", []).unwrap();
        conn
    }

    #[test]
    fn normalize_strips_hash_case_and_extra_space() {
        assert_eq!(normalize("  #Quick Win "), "quick win");
        assert_eq!(normalize("quick   win"), "quick win");
        assert_eq!(normalize("#"), "");
        assert_eq!(normalize("   "), "");
    }

    #[test]
    fn tags_are_shared_not_duplicated() {
        let conn = test_conn();
        let a = task(&conn, "a");
        let b = task(&conn, "b");
        attach(&conn, &a, "billable").unwrap();
        attach(&conn, &b, "Billable").unwrap(); // different case

        let all = list_with_counts(reveal(&conn)).unwrap();
        assert_eq!(all.len(), 1, "case variants must be the same tag: {all:?}");
        assert_eq!(all[0].open_count, 2);
    }

    #[test]
    fn attach_is_idempotent() {
        let conn = test_conn();
        let a = task(&conn, "a");
        attach(&conn, &a, "x").unwrap();
        attach(&conn, &a, "x").unwrap();
        assert_eq!(for_task(reveal(&conn), &a).unwrap().len(), 1);
    }

    #[test]
    fn detach_removes_only_that_pairing() {
        let conn = test_conn();
        let a = task(&conn, "a");
        let b = task(&conn, "b");
        attach(&conn, &a, "shared").unwrap();
        attach(&conn, &b, "shared").unwrap();
        detach(&conn, &a, "shared").unwrap();
        assert!(for_task(reveal(&conn), &a).unwrap().is_empty());
        assert_eq!(for_task(reveal(&conn), &b).unwrap().len(), 1, "the tag itself survives");
    }

    #[test]
    fn set_for_task_replaces_wholesale() {
        let conn = test_conn();
        let a = task(&conn, "a");
        attach(&conn, &a, "old").unwrap();
        set_for_task(reveal(&conn), &a, &["new".into(), "newer".into()]).unwrap();
        let names: Vec<_> = for_task(reveal(&conn), &a).unwrap().into_iter().map(|t| t.name).collect();
        assert_eq!(names, vec!["new", "newer"]);
    }

    #[test]
    fn filtering_by_tags_is_AND_not_OR() {
        let conn = test_conn();
        let both = task(&conn, "both");
        let one = task(&conn, "one");
        attach(&conn, &both, "billable").unwrap();
        attach(&conn, &both, "urgent").unwrap();
        attach(&conn, &one, "billable").unwrap();

        let ids = task_ids_with_all(&conn, &["billable".into(), "urgent".into()]).unwrap();
        assert_eq!(ids, vec![both], "must narrow, not widen");

        let ids = task_ids_with_all(&conn, &["billable".into()]).unwrap();
        assert_eq!(ids.len(), 2);
    }

    #[test]
    fn open_count_ignores_closed_tasks() {
        let conn = test_conn();
        let a = task(&conn, "a");
        let b = task(&conn, "b");
        attach(&conn, &a, "x").unwrap();
        attach(&conn, &b, "x").unwrap();
        tasks::complete(&conn, &b).unwrap();
        assert_eq!(list_with_counts(reveal(&conn)).unwrap()[0].open_count, 1);
    }

    /// The inverse of the old `a_tag_with_no_tasks_still_lists_at_zero`. A tag
    /// exists only because something attached it (see the module header), so
    /// once nothing carries it there is nothing to keep — it is collected, not
    /// listed at zero.
    #[test]
    fn a_tag_with_no_tasks_left_is_collected_not_listed() {
        let conn = test_conn();
        let a = task(&conn, "a");
        attach(&conn, &a, "spent").unwrap();
        detach(&conn, &a, "spent").unwrap();
        assert!(
            list_with_counts(reveal(&conn)).unwrap().is_empty(),
            "an unreferenced tag must not survive its last task"
        );
    }

    /// The boundary GC must not cross. `open_count` is 0 here, but the tag is
    /// still on a task — collecting it would strip the label off the archive and
    /// silently break filtering over closed work.
    #[test]
    fn a_tag_whose_tasks_are_all_closed_survives_at_zero() {
        let conn = test_conn();
        let a = task(&conn, "a");
        attach(&conn, &a, "shipped").unwrap();
        tasks::complete(&conn, &a).unwrap();
        // Force a collection pass; the tag still has a pairing, so it stays.
        gc(&conn).unwrap();
        let all = list_with_counts(reveal(&conn)).unwrap();
        assert_eq!(all.len(), 1, "still in use — only its OPEN count is 0: {all:?}");
        assert_eq!(all[0].open_count, 0);
        assert_eq!(usage_count(&conn, "shipped").unwrap(), 1);
    }

    #[test]
    fn deleting_a_task_collects_the_tags_it_was_the_last_holder_of() {
        let conn = test_conn();
        let a = task(&conn, "a");
        let b = task(&conn, "b");
        attach(&conn, &a, "solo").unwrap();
        attach(&conn, &a, "shared").unwrap();
        attach(&conn, &b, "shared").unwrap();

        tasks::delete(&conn, &a).unwrap();
        let names: Vec<_> = list_with_counts(reveal(&conn))
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, vec!["shared"], "only the orphan goes");
    }

    /// A trashed task keeps its pairings, so its tags must survive — restoring
    /// it has to bring the labels back with it.
    #[test]
    fn trashing_a_task_does_not_collect_its_tags() {
        let conn = test_conn();
        let a = task(&conn, "a");
        attach(&conn, &a, "later").unwrap();
        tasks::trash(&conn, &a).unwrap();

        let all = list_with_counts(reveal(&conn)).unwrap();
        assert_eq!(all.len(), 1, "a soft delete must not destroy the label");
        assert_eq!(all[0].open_count, 0, "but it is not open work either");

        tasks::restore(&conn, &a).unwrap();
        assert_eq!(for_task(reveal(&conn), &a).unwrap().len(), 1, "restore brings it back");
    }

    /// Re-tagging clears a task's tags before re-attaching them. Collecting
    /// between the two halves would delete a tag that is about to come back.
    #[test]
    fn re_tagging_a_task_keeps_the_tags_it_still_has() {
        let conn = test_conn();
        let a = task(&conn, "a");
        set_for_task(&conn, &a, &["keep".into(), "drop".into()]).unwrap();
        let kept_id = get_by_name(&conn, "keep").unwrap().unwrap().id;

        set_for_task(reveal(&conn), &a, &["keep".into(), "added".into()]).unwrap();
        assert_eq!(names(for_task(reveal(&conn), &a).unwrap()), ["added", "keep"]);
        assert_eq!(
            get_by_name(&conn, "keep").unwrap().unwrap().id,
            kept_id,
            "a surviving tag must keep its identity, not be destroyed and recreated"
        );
    }

    /// GC handles the empty case; this is the one it deliberately cannot reach.
    #[test]
    fn delete_removes_a_tag_that_is_still_in_use() {
        let conn = test_conn();
        let a = task(&conn, "a");
        let b = task(&conn, "b");
        attach(&conn, &a, "urgnet").unwrap();
        attach(&conn, &b, "urgnet").unwrap();
        assert_eq!(usage_count(&conn, "urgnet").unwrap(), 2);

        delete(&conn, "urgnet").unwrap();
        assert!(list_with_counts(reveal(&conn)).unwrap().is_empty());
        assert!(for_task(reveal(&conn), &a).unwrap().is_empty(), "and it leaves the tasks");
        assert!(for_task(reveal(&conn), &b).unwrap().is_empty());
    }

    #[test]
    fn by_task_groups_every_tag_under_its_task() {
        let conn = test_conn();
        let a = task(&conn, "a");
        let b = task(&conn, "b");
        attach(&conn, &a, "one").unwrap();
        attach(&conn, &a, "two").unwrap();
        attach(&conn, &b, "two").unwrap();

        let map = by_task(reveal(&conn)).unwrap();
        assert_eq!(map[&a], vec!["one", "two"]);
        assert_eq!(map[&b], vec!["two"]);
        assert_eq!(map.len(), 2, "a task with no tags has no entry");
    }

    #[test]
    fn rename_onto_an_existing_tag_merges_instead_of_failing() {
        let conn = test_conn();
        let a = task(&conn, "a");
        let b = task(&conn, "b");
        attach(&conn, &a, "wip").unwrap();
        attach(&conn, &b, "in-progress").unwrap();

        rename(&conn, "wip", "in-progress").unwrap();
        let all = list_with_counts(reveal(&conn)).unwrap();
        assert_eq!(all.len(), 1, "should have merged: {all:?}");
        assert_eq!(all[0].name, "in-progress");
        assert_eq!(all[0].open_count, 2);
    }

    #[test]
    fn empty_names_are_rejected_and_skipped() {
        let conn = test_conn();
        let a = task(&conn, "a");
        assert!(upsert(&conn, "  #  ", None).is_err());
        set_for_task(&conn, &a, &["".into(), "real".into()]).unwrap();
        assert_eq!(for_task(reveal(&conn), &a).unwrap().len(), 1);
    }

    #[test]
    fn visible_covers_every_system_tag() {
        for name in SYSTEM_TAGS {
            assert!(VISIBLE.contains(&format!("'{name}'")), "{name} is missing from VISIBLE");
        }
    }

    fn names(tags: Vec<Tag>) -> Vec<String> {
        tags.into_iter().map(|t| t.name).collect()
    }

    /// The data-loss case: a client sends back the tags it was SHOWN, and the
    /// ones it was not shown must survive that.
    #[test]
    fn an_unlisted_tag_is_hidden_everywhere_and_survives_a_retag() {
        let conn = test_conn();
        let a = task(&conn, "a");
        for t in ["legal", "cpa", "@sam", "decision", "sticky", "agent-filed"] {
            attach(&conn, &a, t).unwrap();
        }
        set_listed(&conn, "legal", true).unwrap();

        let shown = ["@sam", "agent-filed", "decision", "legal", "sticky"];
        assert_eq!(names(for_task(&conn, &a).unwrap()), shown);
        assert_eq!(by_task(&conn).unwrap()[&a], shown);
        assert!(list_with_counts(&conn).unwrap().iter().all(|t| t.name != "cpa"));

        set_for_task(&conn, &a, &["legal".into()]).unwrap();
        assert_eq!(names(for_task(&conn, &a).unwrap()), ["legal"]);
        assert!(has(&conn, &a, "cpa").unwrap(), "a tag the client never saw must stay");

        set_listed(&conn, "cpa", true).unwrap();
        assert_eq!(names(for_task(&conn, &a).unwrap()), ["cpa", "legal"], "listing it brings it back");
    }

    #[test]
    fn a_listed_label_outlives_its_last_task_and_an_unlisted_one_does_not() {
        let conn = test_conn();
        set_listed(&conn, "Billable", true).unwrap();
        gc(&conn).unwrap();
        assert_eq!(listed(&conn).unwrap(), ["billable"]);
        assert!(is_usable(&conn, "#Billable").unwrap());
        assert!(is_usable(&conn, "@sam").unwrap() && is_usable(&conn, "sticky").unwrap());
        assert!(!is_usable(&conn, "roth").unwrap());

        set_listed(&conn, "billable", false).unwrap();
        gc(&conn).unwrap();
        assert!(get_by_name(&conn, "billable").unwrap().is_none());
        assert!(set_listed(&conn, "@sam", true).is_err());
    }

    #[test]
    fn renaming_a_listed_label_onto_a_hidden_tag_keeps_it_listed() {
        let conn = test_conn();
        let a = task(&conn, "a");
        attach(&conn, &a, "taxes").unwrap();
        set_listed(&conn, "tax", true).unwrap();
        rename(&conn, "tax", "taxes").unwrap();
        assert_eq!(listed(&conn).unwrap(), ["taxes"]);
    }
}

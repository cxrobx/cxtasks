//! Writing post-images. **Never `INSERT OR REPLACE`**: it deletes the row, and `ON DELETE CASCADE`
//! takes its comments, tags, deps, attachments and runs. Use `ON CONFLICT(pk) DO UPDATE`.
//! The update has a WHERE difference test because a pull applies the whole database, and bumping
//! `updated_at` discards in-progress edits (gotcha #24).

use rusqlite::{types::Value as SqlValue, Connection};
use serde_json::Value;

use crate::error::AppError;
use crate::sync::snapshot::{Snapshot, TableSnapshot};
use crate::sync::tables;

/// What an apply actually did. Zero `changed` means nothing on screen should
/// move.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ApplyStats {
    pub inserted_or_updated: usize,
    pub deleted: usize,
}

impl ApplyStats {
    pub fn changed(&self) -> bool {
        self.inserted_or_updated > 0 || self.deleted > 0
    }
}

/// A table's primary key columns, in key order.
///
/// Read from the database rather than hard-coded, so a migration that changes a
/// key does not leave a stale list here writing rows to the wrong place.
fn primary_key(conn: &Connection, table: &str) -> Result<Vec<String>, AppError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut cols: Vec<(i64, String)> = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(5)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|(pk, _)| *pk > 0)
        .collect();
    cols.sort_by_key(|(pk, _)| *pk);
    if cols.is_empty() {
        return Err(AppError::General(format!(
            "{table} has no primary key, so a post-image has no identity to be written to"
        )));
    }
    Ok(cols.into_iter().map(|(_, name)| name).collect())
}

fn to_sql(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Number(n) => n
            .as_i64()
            .map(SqlValue::Integer)
            .or_else(|| n.as_f64().map(SqlValue::Real))
            .unwrap_or(SqlValue::Null),
        Value::String(s) => SqlValue::Text(s.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}

/// Defers foreign keys to COMMIT, because rows arrive unordered within a table
/// (`projects.parent_id` self-references). Constraints are still checked; applies only inside a
/// transaction.
fn defer_foreign_keys(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch("PRAGMA defer_foreign_keys = ON")?;
    Ok(())
}

/// When a row last changed, for tables that can say; others only have arrival order. Operands need
/// `datetime()` (two formats, invariant 1) and `COALESCE` (`MAX` with NULL is NULL).
fn changed_at_sql(table: &str, alias: &str) -> Option<String> {
    let stamp = |column: &str| format!("COALESCE(datetime({alias}.{column}), '')");
    match table {
        "tasks" | "hosts" | "tripwire_runtime" => Some(stamp("updated_at")),
        "task_runs" => Some(format!(
            "MAX({}, {}, {}, {})",
            stamp("started_at"),
            stamp("heartbeat_at"),
            stamp("finished_at"),
            stamp("cancel_requested_at"),
        )),
        "task_comments" => Some(format!("MAX({}, {})", stamp("created_at"), stamp("edited_at"))),
        _ => None,
    }
}

/// Applies pushed post-images on the hub in one transaction. **The newer whole row wins, not the
/// last to arrive** (invariant 32): replicas re-send pulled rows, and a stale one could re-queue a
/// finished task. Ties go to the arrival.
pub fn upsert_pushed(
    conn: &mut Connection,
    table: &str,
    data: &TableSnapshot,
) -> Result<usize, AppError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    defer_foreign_keys(&tx)?;
    let n = write_rows(&tx, table, data, true)?;
    tx.commit()?;
    Ok(n)
}

/// Write post-images into `table`, updating only rows that actually differ.
///
/// This is the pull: the hub is the source of truth, so what it says stands
/// whatever its timestamps. Pushes go through [`upsert_pushed`].
pub fn upsert(conn: &Connection, table: &str, data: &TableSnapshot) -> Result<usize, AppError> {
    write_rows(conn, table, data, false)
}

fn write_rows(
    conn: &Connection,
    table: &str,
    data: &TableSnapshot,
    newer_only: bool,
) -> Result<usize, AppError> {
    if data.rows.is_empty() {
        return Ok(0);
    }
    if tables::class_of(table) != Some(tables::TableClass::Synced) {
        return Err(AppError::Validation(format!(
            "'{table}' is not a synced table — refusing to write post-images into it"
        )));
    }
    let pk = primary_key(conn, table)?;
    let cols = &data.columns;
    let placeholders = (1..=cols.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ");
    let quoted = cols.join(", ");

    // Non-key columns get assigned; key columns are what we matched on.
    let assignments = cols
        .iter()
        .filter(|c| !pk.contains(c))
        .map(|c| format!("{c} = excluded.{c}"))
        .collect::<Vec<_>>()
        .join(", ");
    // `IS NOT`, not `<>`: NULL <> NULL is NULL, so a `<>` test would treat every
    // nullable column as "unchanged" and silently skip real updates.
    let differs = cols
        .iter()
        .filter(|c| !pk.contains(c))
        .map(|c| format!("{table}.{c} IS NOT excluded.{c}"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let not_older = match (changed_at_sql(table, "excluded"), changed_at_sql(table, table)) {
        (Some(incoming), Some(held)) if newer_only => format!(" AND {incoming} >= {held}"),
        _ => String::new(),
    };

    let sql = if assignments.is_empty() {
        // A table that is nothing but its key — `task_tags`. There is no update
        // to make; presence IS the fact.
        format!("INSERT INTO {table} ({quoted}) VALUES ({placeholders}) ON CONFLICT DO NOTHING")
    } else {
        format!(
            "INSERT INTO {table} ({quoted}) VALUES ({placeholders})
             ON CONFLICT({keys}) DO UPDATE SET {assignments} WHERE ({differs}){not_older}",
            keys = pk.join(", ")
        )
    };

    let mut stmt = conn.prepare(&sql)?;
    let mut changed = 0usize;
    for row in &data.rows {
        if row.len() != cols.len() {
            return Err(AppError::Validation(format!(
                "{table}: a row has {} values for {} columns",
                row.len(),
                cols.len()
            )));
        }
        let values: Vec<SqlValue> = row.iter().map(to_sql).collect();
        changed += stmt.execute(rusqlite::params_from_iter(values.iter()))?;
    }
    Ok(changed)
}

/// Make this database match `snap`. Upserts run parents-first and deletes children-first, keeping
/// foreign keys satisfied at every step.
pub fn apply_snapshot(conn: &mut Connection, snap: &Snapshot) -> Result<ApplyStats, AppError> {
    if snap.schema_version != crate::db::schema::CURRENT_VERSION {
        return Err(AppError::Validation(format!(
            "snapshot is schema v{} and this build is v{} — refusing to apply it. \
             Columns would silently not travel, which whole-row sync cannot detect on its own.",
            snap.schema_version,
            crate::db::schema::CURRENT_VERSION
        )));
    }
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let stats = apply_snapshot_in_tx(&tx, snap)?;
    tx.commit()?;
    Ok(stats)
}

/// Apply `snap` inside a `BEGIN IMMEDIATE` transaction the caller already owns.
///
/// Used by [`crate::sync::reconcile::reconcile`] so the concurrency check
/// (`PRAGMA data_version` / synced-table fingerprint), the apply, and
/// `sweep::adopt_digests` all commit under one write lock.
pub(crate) fn apply_snapshot_in_tx(
    tx: &Connection,
    snap: &Snapshot,
) -> Result<ApplyStats, AppError> {
    if snap.schema_version != crate::db::schema::CURRENT_VERSION {
        return Err(AppError::Validation(format!(
            "snapshot is schema v{} and this build is v{} — refusing to apply it. \
             Columns would silently not travel, which whole-row sync cannot detect on its own.",
            snap.schema_version,
            crate::db::schema::CURRENT_VERSION
        )));
    }
    let mut stats = ApplyStats::default();
    defer_foreign_keys(tx)?;

    let order: Vec<&str> = tables::synced_tables().collect();
    for table in &order {
        if let Some(data) = snap.tables.get(*table) {
            stats.inserted_or_updated += upsert(tx, table, data)?;
        }
    }
    for table in order.iter().rev() {
        if let Some(data) = snap.tables.get(*table) {
            stats.deleted += delete_absent(tx, table, data)?;
        }
    }

    // The allowlist, applied last so a settings change lands after the rows it
    // might describe.
    for (key, value) in &snap.meta {
        if tables::meta_key_travels(key) {
            crate::db::meta::set(tx, key, value)?;
        }
    }

    Ok(stats)
}

/// Removes local rows the snapshot lacks, so a pull converges. A PARTIAL snapshot must never reach
/// here: absence reads as deletion.
fn delete_absent(conn: &Connection, table: &str, data: &TableSnapshot) -> Result<usize, AppError> {
    let pk = primary_key(conn, table)?;
    let idx: Vec<usize> = pk
        .iter()
        .map(|k| {
            data.columns.iter().position(|c| c == k).ok_or_else(|| {
                AppError::Validation(format!("{table}: snapshot omits key column '{k}'"))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let incoming: std::collections::HashSet<String> = data
        .rows
        .iter()
        .map(|r| idx.iter().map(|i| r[*i].to_string()).collect::<Vec<_>>().join("\u{1f}"))
        .collect();

    let select = format!("SELECT {} FROM {table}", pk.join(", "));
    let mut stmt = conn.prepare(&select)?;
    let local: Vec<Vec<Value>> = stmt
        .query_map([], |row| {
            (0..pk.len())
                .map(|i| {
                    Ok(match row.get_ref(i)? {
                        rusqlite::types::ValueRef::Null => Value::Null,
                        rusqlite::types::ValueRef::Integer(n) => Value::from(n),
                        rusqlite::types::ValueRef::Real(f) => Value::from(f),
                        rusqlite::types::ValueRef::Text(t) => {
                            Value::from(String::from_utf8_lossy(t).to_string())
                        }
                        rusqlite::types::ValueRef::Blob(_) => Value::Null,
                    })
                })
                .collect::<rusqlite::Result<Vec<Value>>>()
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let where_pk = pk.iter().enumerate().map(|(i, k)| format!("{k} = ?{}", i + 1)).collect::<Vec<_>>().join(" AND ");
    let mut del = conn.prepare(&format!("DELETE FROM {table} WHERE {where_pk}"))?;
    let mut removed = 0usize;
    for key in local {
        let joined = key.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\u{1f}");
        if !incoming.contains(&joined) {
            let values: Vec<SqlValue> = key.iter().map(to_sql).collect();
            removed += del.execute(rusqlite::params_from_iter(values.iter()))?;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::test_conn;
    use crate::db::tasks::{self, NewTask};
    use crate::sync::snapshot;

    fn seeded() -> Connection {
        let conn = test_conn();
        let t = tasks::create(&conn, &NewTask { title: "one".into(), ..Default::default() }).unwrap();
        crate::db::tags::attach(&conn, &t.id, "urgent").unwrap();
        crate::db::comments::add(&conn, &t.id, "me", "a note").unwrap();
        conn
    }

    fn task_row(conn: &Connection, id: &str) -> TableSnapshot {
        crate::sync::snapshot::read_table_where(conn, "tasks", Some("id = ?1"), &[&id]).unwrap()
    }

    fn task_state(conn: &Connection, id: &str) -> (String, String) {
        conn.query_row("SELECT status, updated_at FROM tasks WHERE id = ?1", [id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap()
    }

    /// **T350, as it happened.** A replica's copy says `queued`; another machine
    /// has since finished the task, and then the replica re-sends what it has.
    #[test]
    fn a_pushed_row_older_than_the_hubs_cannot_undo_a_finished_task() {
        let mut hub = seeded();
        let id: String = hub.query_row("SELECT id FROM tasks", [], |r| r.get(0)).unwrap();
        hub.execute(
            "UPDATE tasks SET status = 'queued', updated_at = '2026-11-02 07:16:50'",
            [],
        )
        .unwrap();
        let stale = task_row(&hub, &id);
        hub.execute(
            "UPDATE tasks SET status = 'in_review', updated_at = '2026-11-02 07:17:21'",
            [],
        )
        .unwrap();

        assert_eq!(upsert_pushed(&mut hub, "tasks", &stale).unwrap(), 0);
        assert_eq!(task_state(&hub, &id).0, "in_review");

        // The pull has no such rule: the hub's word stands on a replica even
        // when the replica's own stamp is later.
        let hubs = task_row(&hub, &id);
        hub.execute("UPDATE tasks SET status = 'queued', updated_at = '2026-11-02 08:00:00'", [])
            .unwrap();
        assert_eq!(upsert(&hub, "tasks", &hubs).unwrap(), 1);
        assert_eq!(task_state(&hub, &id).0, "in_review");
    }

    #[test]
    fn a_newer_or_same_second_push_still_lands_whatever_format_it_is_in() {
        let mut hub = seeded();
        let id: String = hub.query_row("SELECT id FROM tasks", [], |r| r.get(0)).unwrap();
        hub.execute("UPDATE tasks SET status = 'queued', updated_at = '2026-11-02 07:17:21'", [])
            .unwrap();
        hub.execute("UPDATE tasks SET status = 'done', updated_at = '2026-11-02T07:17:22.000Z'", [])
            .unwrap();
        let newer = task_row(&hub, &id);
        hub.execute("UPDATE tasks SET status = 'queued', updated_at = '2026-11-02 07:17:21'", [])
            .unwrap();
        assert_eq!(upsert_pushed(&mut hub, "tasks", &newer).unwrap(), 1);
        assert_eq!(task_state(&hub, &id).0, "done");

        hub.execute("UPDATE tasks SET status = 'queued', updated_at = '2026-11-02 07:17:22'", [])
            .unwrap();
        assert_eq!(upsert_pushed(&mut hub, "tasks", &newer).unwrap(), 1);
        assert_eq!(task_state(&hub, &id).0, "done", "the same second goes to the arrival");
    }

    #[test]
    fn a_pushed_run_row_cannot_unfinish_a_run() {
        let mut hub = seeded();
        let task: String = hub.query_row("SELECT id FROM tasks", [], |r| r.get(0)).unwrap();
        let run = crate::db::runs::start(
            &hub,
            &task,
            "background",
            None,
            crate::executor::BackgroundExecutor::Claude,
            crate::intent::BackgroundIntent::Work,
            None,
        )
        .unwrap();
        hub.execute(
            "UPDATE task_runs SET status = 'running', started_at = '2026-11-02 07:17:05',
                    heartbeat_at = '2026-11-02 07:17:10', finished_at = NULL",
            [],
        )
        .unwrap();
        let stale = crate::sync::snapshot::read_table_where(
            &hub, "task_runs", Some("id = ?1"), &[&run.id],
        )
        .unwrap();
        hub.execute(
            "UPDATE task_runs SET status = 'ready_for_review', finished_at = '2026-11-02 07:17:21'",
            [],
        )
        .unwrap();

        assert_eq!(upsert_pushed(&mut hub, "task_runs", &stale).unwrap(), 0);
        let status: String =
            hub.query_row("SELECT status FROM task_runs", [], |r| r.get(0)).unwrap();
        assert_eq!(status, "ready_for_review");
    }

    /// A session request round trip: the target's `dispatched` must win over a stale re-send of the
    /// hub's `requested`. Each transition moves a stamp.
    #[test]
    fn a_claimed_session_request_wins_at_the_hub_and_a_stale_copy_cannot_reopen_it() {
        let mut hub = seeded();
        let task: String = hub.query_row("SELECT id FROM tasks", [], |r| r.get(0)).unwrap();
        let run = crate::db::runs::request_session(
            &hub, &task, "mini", crate::intent::BackgroundIntent::Work, None,
        )
        .unwrap();
        hub.execute("UPDATE task_runs SET started_at = '2026-11-02 07:00:00'", []).unwrap();
        let requested = crate::sync::snapshot::read_table_where(
            &hub, "task_runs", Some("id = ?1"), &[&run.id],
        )
        .unwrap();

        // What the mini pushes after its claim, a minute and a half later.
        hub.execute(
            "UPDATE task_runs SET status = 'dispatched', started_at = '2026-11-02 07:01:30',
                    finished_at = '2026-11-02 07:01:30'",
            [],
        )
        .unwrap();
        let claimed = crate::sync::snapshot::read_table_where(
            &hub, "task_runs", Some("id = ?1"), &[&run.id],
        )
        .unwrap();
        hub.execute(
            "UPDATE task_runs SET status = 'requested', started_at = '2026-11-02 07:00:00',
                    finished_at = NULL",
            [],
        )
        .unwrap();

        assert_eq!(upsert_pushed(&mut hub, "task_runs", &claimed).unwrap(), 1);
        let status = |hub: &Connection| -> String {
            hub.query_row("SELECT status FROM task_runs", [], |r| r.get(0)).unwrap()
        };
        assert_eq!(status(&hub), "dispatched");
        assert_eq!(upsert_pushed(&mut hub, "task_runs", &requested).unwrap(), 0);
        assert_eq!(status(&hub), "dispatched", "an older re-send can't put it back to requested");

        // A launch failure recorded in a later second travels the same way.
        hub.execute(
            "UPDATE task_runs SET status = 'failed', result_text = 'Herdr is not running',
                    finished_at = '2026-11-02 07:01:33'",
            [],
        )
        .unwrap();
        let failed = crate::sync::snapshot::read_table_where(
            &hub, "task_runs", Some("id = ?1"), &[&run.id],
        )
        .unwrap();
        assert_eq!(upsert_pushed(&mut hub, "task_runs", &claimed).unwrap(), 0);
        assert_eq!(status(&hub), "failed");

        // And onto a hub still holding the claim, the failure wins.
        hub.execute(
            "UPDATE task_runs SET status = 'dispatched', result_text = NULL,
                    finished_at = '2026-11-02 07:01:30'",
            [],
        )
        .unwrap();
        assert_eq!(upsert_pushed(&mut hub, "task_runs", &failed).unwrap(), 1);
        assert_eq!(status(&hub), "failed");
    }

    ///  *The cascade hazard**: writing a task's post-image must not touch its comments or tags,
    /// *which `INSERT OR REPLACE` would delete.
    #[test]
    fn upserting_a_task_does_not_cascade_away_its_children() {
        let conn = seeded();
        let comments_before: i64 = conn
            .query_row("SELECT COUNT(*) FROM task_comments", [], |r| r.get(0))
            .unwrap();
        let tags_before: i64 = conn
            .query_row("SELECT COUNT(*) FROM task_tags", [], |r| r.get(0))
            .unwrap();
        assert!(comments_before > 0 && tags_before > 0, "the fixture must have children");

        let snap = snapshot::take(&conn).unwrap();
        upsert(&conn, "tasks", &snap.tables["tasks"]).unwrap();

        assert_eq!(
            conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM task_comments", [], |r| r.get(0)).unwrap(),
            comments_before,
            "the comment was cascade-deleted — this is INSERT OR REPLACE behaviour"
        );
        assert_eq!(
            conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM task_tags", [], |r| r.get(0)).unwrap(),
            tags_before
        );
    }

    ///  *A nested project may arrive before its area**, violating `projects.parent_id` part-way
    /// *through the batch.
    #[test]
    fn a_child_row_may_arrive_before_its_parent() {
        let source = test_conn();
        crate::db::projects::create(&source, "Area", crate::db::projects::ProjectKind::Area, None).unwrap();
        crate::db::projects::create(&source, "Nested", crate::db::projects::ProjectKind::Project, Some("Area")).unwrap();
        let snap = snapshot::take(&source).unwrap();

        // Reverse the rows, so the child is written first.
        let mut reversed = snap.clone();
        reversed.tables.get_mut("projects").unwrap().rows.reverse();

        let mut target = test_conn();
        apply_snapshot(&mut target, &reversed).expect("a child before its parent must still apply");

        let n: i64 = target
            .query_row("SELECT COUNT(*) FROM projects WHERE parent_id IS NOT NULL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "the nesting must survive");
    }

    ///  *An identical post-image changes nothing** (gotcha #24), or each pull would discard text
    /// *being typed.
    #[test]
    fn re_applying_the_same_snapshot_reports_no_change() {
        let mut conn = seeded();
        let snap = snapshot::take(&conn).unwrap();

        let first = apply_snapshot(&mut conn, &snap).unwrap();
        assert!(!first.changed(), "applying a snapshot to its own source changed {first:?}");

        let again = apply_snapshot(&mut conn, &snap).unwrap();
        assert!(!again.changed());
    }

    /// A real difference IS reported and applied.
    #[test]
    fn a_changed_row_is_written_and_counted() {
        let mut conn = seeded();
        let mut snap = snapshot::take(&conn).unwrap();

        let cols = &snap.tables["tasks"].columns;
        let title = cols.iter().position(|c| c == "title").unwrap();
        snap.tables.get_mut("tasks").unwrap().rows[0][title] = Value::from("renamed elsewhere");

        let stats = apply_snapshot(&mut conn, &snap).unwrap();
        assert_eq!(stats.inserted_or_updated, 1);
        let got: String = conn
            .query_row("SELECT title FROM tasks LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(got, "renamed elsewhere");
    }

    /// A row the snapshot no longer has is removed, which is what makes a pull
    /// converge instead of only ever growing.
    #[test]
    fn a_row_absent_from_the_snapshot_is_deleted_locally() {
        let mut conn = seeded();
        let snap = snapshot::take(&conn).unwrap();

        tasks::create(&conn, &NewTask { title: "only here".into(), ..Default::default() }).unwrap();
        assert_eq!(conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM tasks", [], |r| r.get(0)).unwrap(), 2);

        let stats = apply_snapshot(&mut conn, &snap).unwrap();
        assert_eq!(stats.deleted, 1);
        assert_eq!(conn.query_row::<i64, _, _>("SELECT COUNT(*) FROM tasks", [], |r| r.get(0)).unwrap(), 1);
    }

    /// `reminded_at` is not in a snapshot, so applying one must leave this
    /// host's value alone rather than clearing it.
    #[test]
    fn applying_a_snapshot_does_not_disturb_reminded_at() {
        let mut conn = seeded();
        conn.execute("UPDATE tasks SET reminded_at = '2026-01-01 00:00:00'", []).unwrap();
        let snap = snapshot::take(&conn).unwrap();
        conn.execute("UPDATE tasks SET title = 'local edit'", []).unwrap();

        apply_snapshot(&mut conn, &snap).unwrap();

        let kept: Option<String> = conn
            .query_row("SELECT reminded_at FROM tasks LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            kept.as_deref(),
            Some("2026-01-01 00:00:00"),
            "a pull must not re-arm or disarm this machine's reminder"
        );
    }

    /// A snapshot from a different schema is refused rather than applied.
    #[test]
    fn a_snapshot_from_another_schema_version_is_refused() {
        let mut conn = seeded();
        let mut snap = snapshot::take(&conn).unwrap();
        snap.schema_version = crate::db::schema::CURRENT_VERSION - 1;

        let err = apply_snapshot(&mut conn, &snap).unwrap_err().to_string();
        assert!(err.contains("refusing to apply"), "{err}");
    }

    /// Post-images may only be written into tables that actually sync.
    #[test]
    fn writing_post_images_into_an_unsynced_table_is_refused() {
        let conn = seeded();
        let data = TableSnapshot { columns: vec!["key".into(), "value".into()], rows: vec![vec![Value::from("x"), Value::from("y")]] };
        let err = upsert(&conn, "app_meta", &data).unwrap_err().to_string();
        assert!(err.contains("not a synced table"), "{err}");
    }
}

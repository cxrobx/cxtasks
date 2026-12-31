//! Catches writes that bypass `api::dispatch` (`cxtasks-mcp`, `cxtasks-runner`, raw SQL in
//! `dispatch`). Load-bearing: unswept changes are reverted by the next pull.
//! It cannot cover **hard deletes**, so `destroy_task`, `empty_trash` and `purge_expired` go
//! through the verb table or run only on the canonical node.

use rusqlite::Connection;
use serde_json::json;

use crate::error::AppError;
use crate::sync::{outbox, snapshot, tables};

/// How far the sweep has already looked.
pub const KEY_SWEPT_THROUGH: &str = "sync_swept_through";

/// How a table reports "this row changed".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Watermark {
    /// Last-touched stamp, compared as a STRING: fixed-width `datetime('now')` sorts
    /// chronologically.
    Column(&'static str),
    /// No timestamp, so the whole table travels. Only for tiny tables (see
    /// [`tests::only_small_tables_are_swept_wholesale`]).
    Whole,
}

/// Every synced table and how it is swept; [`tests::every_synced_table_is_swept`] enforces it.
pub const SWEEP: &[(&str, Watermark)] = &[
    // A heartbeat is a write that moves this watermark on a timer, hence once a MINUTE, not every
    // 3 seconds.
    ("hosts", Watermark::Column("updated_at")),
    ("tasks", Watermark::Column("updated_at")),
    // Every write path here bumps `updated_at` — the claim, the record, the
    // request, the reset — so the attempt bookkeeping travels as it happens.
    ("tripwire_runtime", Watermark::Column("updated_at")),
    // These five are EDITED IN PLACE with no `updated_at`, so a `created_at` watermark loses edits
    // (the next pull reverts them). Tiny, so they travel whole, gated by digest.
    ("projects", Watermark::Whole),
    ("sections", Watermark::Whole),
    ("project_repos", Watermark::Whole),
    ("project_updates", Watermark::Whole),
    ("tags", Watermark::Whole),
    ("task_deps", Watermark::Column("created_at")),
    ("task_relations", Watermark::Column("created_at")),
    // Edited in place, so `created_at` alone never saw an edit (schema v28).
    ("task_comments", Watermark::Column("MAX(created_at, COALESCE(edited_at, ''))")),
    ("task_attachments", Watermark::Column("created_at")),
    // Max of started, heartbeat and finished stamps; `started_at` alone would push a run only
    // once, at the start.
    (
        "task_runs",
        Watermark::Column(
            "MAX(started_at, COALESCE(heartbeat_at,''), COALESCE(finished_at,''), \
             COALESCE(cancel_requested_at,''))",
        ),
    ),
    // No timestamp column at all, and `tags::attach` does not bump the task it
    // tags — so a tag added by the MCP is invisible to every other watermark
    // here. ~100 rows.
    ("task_tags", Watermark::Whole),
];

fn watermark_for(table: &str) -> Option<Watermark> {
    SWEEP.iter().find(|(t, _)| *t == table).map(|(_, w)| *w)
}

/// Appends rows changed since the last sweep as `sync_upsert` intents; returns the count. Runs in
/// the caller's transaction so sweep and watermark commit together.
pub fn run(conn: &Connection) -> Result<usize, AppError> {
    let since = crate::db::meta::get(conn, KEY_SWEPT_THROUGH)?.unwrap_or_default();
    let host = crate::host::host_id();
    let mut appended = 0usize;

    // Read the clock BEFORE rows, so nothing falls in the gap. Re-sweeping is safe because the hub
    // refuses older rows (invariant 32).
    let now: String = conn.query_row("SELECT datetime('now')", [], |r| r.get(0))?;

    // Emit in `synced_tables()` order, parents first: a `tasks` intent ahead of its `sections` row
    // fails a foreign key and stops the push.
    for table in tables::synced_tables() {
        let Some(mark) = watermark_for(table) else { continue };
        let mark = &mark;
        let changed = match mark {
            Watermark::Whole => {
                // No timestamp, so hash and remember: re-send only when something changed.
                let data = snapshot::read_table_where(conn, table, None, &[])?;
                let digest = digest_of(&data);
                let key = format!("sync_digest_{table}");
                if crate::db::meta::get(conn, &key)?.as_deref() == Some(digest.as_str()) {
                    continue;
                }
                crate::db::meta::set(conn, &key, &digest)?;
                data
            }
            Watermark::Column(expr) => {
                if since.is_empty() {
                    // First sweep on a freshly paired host: everything counts,
                    // because nothing has ever been pushed.
                    snapshot::read_table_where(conn, table, None, &[])?
                } else {
                    // `>=`, NOT `>`: stamps are second-resolution, so a strict cursor would
                    // permanently skip same-second rows. Re-sweeping is idempotent.
                    snapshot::read_table_where(
                        conn,
                        table,
                        Some(&format!("{expr} >= ?1")),
                        &[&since],
                    )?
                }
            }
        };
        if changed.rows.is_empty() {
            continue;
        }
        outbox::append(
            conn,
            SYNC_UPSERT,
            &json!({ "table": table, "columns": changed.columns, "rows": changed.rows }),
            &host,
        )?;
        appended += 1;
    }

    crate::db::meta::set(conn, KEY_SWEPT_THROUGH, &now)?;
    Ok(appended)
}

/// Re-baselines wholesale tables right after a pull, or the next sweep pushes pulled rows back and
/// could revert the phone's edit.
pub fn adopt_digests(conn: &Connection) -> Result<(), AppError> {
    for (table, mark) in SWEEP {
        if *mark != Watermark::Whole {
            continue;
        }
        let data = snapshot::read_table_where(conn, table, None, &[])?;
        crate::db::meta::set(conn, &format!("sync_digest_{table}"), &digest_of(&data))?;
    }
    Ok(())
}

/// `DefaultHasher` suffices: it compares a table with its own previous state on one machine.
fn digest_of(data: &snapshot::TableSnapshot) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    data.columns.hash(&mut h);
    // Rows in the order SQLite yields them. A reordering would produce a
    // different digest and cost one redundant push, which is the harmless
    // direction.
    for row in &data.rows {
        for value in row {
            value.to_string().hash(&mut h);
        }
    }
    format!("{:016x}", h.finish())
}

/// The sweep's synthetic verb, deliberately not in the verb table: `api::dispatch` must go on
/// refusing it. The push endpoint handles it.
pub const SYNC_UPSERT: &str = "sync_upsert";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::test_conn;
    use crate::db::tasks::{self, NewTask};

    /// **Every synced table is swept**, or out-of-band writes are reverted by the next pull.
    #[test]
    fn every_synced_table_is_swept() {
        let missing: Vec<&str> = tables::synced_tables()
            .filter(|t| watermark_for(t).is_none())
            .collect();
        assert!(
            missing.is_empty(),
            "these tables sync but are never swept, so a write that bypasses the verb \
             table would be silently lost: {missing:?}"
        );
    }

    /// And nothing here names a table that does not sync.
    #[test]
    fn the_sweep_does_not_name_an_unsynced_table() {
        let synced: Vec<&str> = tables::synced_tables().collect();
        let stray: Vec<&str> = SWEEP
            .iter()
            .map(|(t, _)| *t)
            .filter(|t| !synced.contains(t))
            .collect();
        assert!(stray.is_empty(), "swept but not synced: {stray:?}");
    }

    /// Wholesale sweeping is only affordable for small tables.
    #[test]
    fn only_small_tables_are_swept_wholesale() {
        let whole: Vec<&str> = SWEEP
            .iter()
            .filter(|(_, w)| *w == Watermark::Whole)
            .map(|(t, _)| *t)
            .collect();
        assert_eq!(
            whole,
            vec!["projects", "sections", "project_repos", "project_updates", "tags", "task_tags"],
            "a table added here travels IN FULL on every sweep — make sure it is tiny, \
             and say why in the comment"
        );
    }

    /// **Intents come out parents-first**, or a foreign key failure stops the whole push.
    #[test]
    fn intents_are_emitted_in_the_appliers_declared_order() {
        let conn = test_conn();
        crate::db::projects::create(&conn, "P", crate::db::projects::ProjectKind::Area, None).unwrap();
        let section = crate::db::projects::create_section(&conn, Some("P"), "S").unwrap();
        let t = tasks::create(&conn, &NewTask { title: "x".into(), project: Some("P".into()), ..Default::default() }).unwrap();
        crate::db::projects::move_task_to_section(&conn, &t.id, Some(&section.id)).unwrap();
        crate::db::tags::attach(&conn, &t.id, "tag").unwrap();

        run(&conn).unwrap();

        let emitted: Vec<String> = outbox::pending(&conn, 100)
            .unwrap()
            .iter()
            .map(|i| i.args["table"].as_str().unwrap_or_default().to_string())
            .collect();
        let declared: Vec<&str> = tables::synced_tables().collect();

        let position = |t: &str| emitted.iter().position(|e| e == t);
        for (a, b) in [("sections", "tasks"), ("projects", "sections"), ("tasks", "task_tags"), ("tags", "task_tags")] {
            if let (Some(i), Some(j)) = (position(a), position(b)) {
                assert!(i < j, "{a} must be pushed before {b}: got {emitted:?}");
            }
        }
        // And the emitted order is a subsequence of the declared one, so the
        // two cannot drift.
        let mut it = declared.iter();
        assert!(
            emitted.iter().all(|e| it.any(|d| d == e)),
            "emitted {emitted:?} is not in declared order {declared:?}"
        );
    }

    /// **The MCP's bypass, caught.**
    ///
    /// A write that never touches `api::dispatch` still ends up in the outbox.
    #[test]
    fn a_write_that_bypassed_the_verb_table_is_swept_up() {
        let conn = test_conn();
        crate::db::meta::set(&conn, KEY_SWEPT_THROUGH, "2999-01-01 00:00:00").unwrap();

        // Exactly what `cxtasks-mcp` does: straight to the db layer.
        tasks::create(&conn, &NewTask { title: "filed by the mcp".into(), ..Default::default() }).unwrap();
        assert_eq!(outbox::count(&conn).unwrap(), 0, "nothing recorded it, which is the problem");

        // The watermark is in the future, so nothing is "changed" yet...
        run(&conn).unwrap();
        let after_future_watermark = outbox::count(&conn).unwrap();

        // ...but with an honest watermark the row is picked up.
        crate::db::meta::set(&conn, KEY_SWEPT_THROUGH, "2000-01-01 00:00:00").unwrap();
        run(&conn).unwrap();

        let intents = outbox::pending(&conn, 50).unwrap();
        let tasks_intent = intents
            .iter()
            .find(|i| i.cmd == SYNC_UPSERT && i.args["table"] == "tasks")
            .expect("the bypassed write must be swept into an intent");
        let titles: Vec<String> = tasks_intent.args["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r[1].as_str().unwrap_or_default().to_string())
            .collect();
        assert!(titles.contains(&"filed by the mcp".to_string()));
        let _ = after_future_watermark;
    }

    /// A tag attached out of band is swept even though nothing timestamps it.
    #[test]
    fn a_tag_attached_out_of_band_still_travels() {
        let conn = test_conn();
        let t = tasks::create(&conn, &NewTask { title: "x".into(), ..Default::default() }).unwrap();
        crate::db::tags::attach(&conn, &t.id, "urgent").unwrap();

        run(&conn).unwrap();

        let intents = outbox::pending(&conn, 50).unwrap();
        assert!(
            intents.iter().any(|i| i.args["table"] == "task_tags"
                && !i.args["rows"].as_array().unwrap().is_empty()),
            "task_tags has no timestamp, so it must travel wholesale"
        );
    }

    ///  *A run that FINISHES after the last sweep still travels**, or the peer shows it `running`
    /// *forever.
    #[test]
    fn a_run_that_finished_since_the_last_sweep_is_swept() {
        let conn = test_conn();
        let task = tasks::create(&conn, &NewTask { title: "t".into(), ..Default::default() }).unwrap();
        let run = crate::db::runs::start(
            &conn, &task.id, "background", None,
            crate::executor::BackgroundExecutor::Claude,
            crate::intent::BackgroundIntent::Work, None,
        )
        .unwrap();

        // Everything so far has been swept and pushed.
        super::run(&conn).unwrap();
        let seqs: Vec<i64> = outbox::pending(&conn, 100).unwrap().iter().map(|i| i.local_seq).collect();
        outbox::clear(&conn, &seqs).unwrap();

        // Backdate the START so it is strictly older than the watermark; only
        // the FINISH is new. Without `MAX(...)` in the watermark, this row is
        // invisible from here on.
        conn.execute(
            "UPDATE task_runs SET started_at = '2000-01-01 00:00:00',
                                  finished_at = datetime('now'),
                                  status = 'succeeded'
              WHERE id = ?1",
            rusqlite::params![run.id],
        )
        .unwrap();

        super::run(&conn).unwrap();

        let intents = outbox::pending(&conn, 100).unwrap();
        let runs = intents
            .iter()
            .find(|i| i.args["table"] == "task_runs")
            .expect("a finished run must be swept, or the peer never learns it ended");
        assert!(
            !runs.args["rows"].as_array().unwrap().is_empty(),
            "the finished run row must be in the intent"
        );
    }

    /// **Re-sweeping is idempotent, not silent**: the deliberate cost of `>=`.
    #[test]
    fn a_repeat_sweep_re_covers_the_boundary_second_harmlessly() {
        let conn = test_conn();
        tasks::create(&conn, &NewTask { title: "x".into(), ..Default::default() }).unwrap();

        run(&conn).unwrap();
        let first: Vec<_> = outbox::pending(&conn, 100).unwrap();
        let seqs: Vec<i64> = first.iter().map(|i| i.local_seq).collect();
        outbox::clear(&conn, &seqs).unwrap();

        run(&conn).unwrap();
        let second = outbox::pending(&conn, 100).unwrap();

        let rows_of = |v: &[outbox::Intent], table: &str| {
            v.iter().find(|i| i.args["table"] == table).map(|i| i.args["rows"].clone())
        };
        assert_eq!(
            rows_of(&second, "tasks"),
            rows_of(&first, "tasks"),
            "a repeat sweep must carry the same post-images, so applying it twice is a no-op"
        );
    }

    /// With the watermark ahead of every row, a sweep is quiet. Set forward rather than sleeping.
    #[test]
    fn a_sweep_whose_watermark_is_ahead_of_everything_appends_nothing() {
        let conn = test_conn();
        tasks::create(&conn, &NewTask { title: "x".into(), ..Default::default() }).unwrap();
        crate::db::meta::set(&conn, KEY_SWEPT_THROUGH, "2999-01-01 00:00:00").unwrap();

        let appended = run(&conn).unwrap();

        assert_eq!(appended, 0, "nothing is newer than the watermark, so nothing should queue");
        assert_eq!(outbox::count(&conn).unwrap(), 0);
    }
}

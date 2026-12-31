//! `cxtasks-runner` drains queued background tasks, normally as LaunchAgent
//! `com.cxtasks.app.runner`. Flags: --once (one tick), --status, --health (exit 0/1), --dry-run (no
//! spawn), --sync-now (reconcile and exit; `sync_now` is `HOST_LOCAL`), --prose-audit (`script:`
//! tripwire exit contract, scoring in `cxtasks_core::prose`).
//! Kill switch, no binary needed:
//!   touch ~/Library/Application\ Support/com.cxtasks.app/STOP_BACKGROUND

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cxtasks_core::{db, paths, runner};

/// `script:` tripwire exit codes: 0 tripped (stdout is evidence), 1 not yet, 2 error. Failures must
/// exit 2 explicitly, since `main`'s exit 1 would read as "not yet".
fn prose_audit_once(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    const WINDOW_DAYS: i64 = 7;
    let audit = match cxtasks_core::prose::audit(conn, WINDOW_DAYS) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("prose audit failed: {e}");
            std::process::exit(2);
        }
    };
    println!("{}", audit.evidence());
    std::process::exit(if audit.tripped() { 0 } else { 1 });
}

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // Set the platform notifier, or runs drain but silently stop notifying. A helper binary may
    // NOT call UNUserNotificationCenter (it terminates the process, gotcha #34), so
    // `HelperNotifier` spawns `cxtasks --notify`.
    cxtasks_core::notify::set_notifier(Box::new(cxtasks_core::notify_helper::HelperNotifier));
    #[cfg(target_os = "macos")]
    cxtasks_core::platform::set_drain_probe(Box::new(cxtasks_core::launchd::is_installed));

    let args: Vec<String> = std::env::args().skip(1).collect();
    let once = args.iter().any(|a| a == "--once");
    let status_only = args.iter().any(|a| a == "--status");
    let health_only = args.iter().any(|a| a == "--health");
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let sync_now = args.iter().any(|a| a == "--sync-now");
    let prose_audit = args.iter().any(|a| a == "--prose-audit");

    // **An unknown flag must not fall through to the drain loop.** Every mode
    // above is opt-in, so anything unrecognised — a typo, or a flag a NEWER
    // caller passed to an OLDER binary — used to mean "ignore it and start
    // draining unattended agents", forever, in the foreground. That is the
    // loudest possible wrong answer to a misspelling, and it is reachable by
    // exactly the skew this repo always has: three binaries, not upgraded in
    // lockstep.
    const FLAGS: &[&str] = &[
        "--once",
        "--status",
        "--health",
        "--dry-run",
        "--sync-now",
        "--prose-audit",
    ];
    // `--attach-thread T42 <thread id>`: the only mode with arguments, so it is
    // recognised by its shape before the flag check. Called by a prompt hook,
    // which ignores the exit code.
    if let [flag, task, thread] = args.as_slice() {
        if flag == "--attach-thread" {
            let conn = runner::open_db()?;
            let added = cxtasks_core::session::attach_here(&conn, task, thread)?;
            println!("{}", if added { "attached" } else { "already linked" });
            return Ok(());
        }
    }
    if let Some(unknown) = args.iter().find(|a| !FLAGS.contains(&a.as_str())) {
        eprintln!("cxtasks-runner: unknown argument {unknown}");
        eprintln!("  known flags: {}", FLAGS.join(" "));
        eprintln!("  (no flags at all = run the drain loop)");
        std::process::exit(2);
    }

    // The runner may be the first process to touch the DB after an upgrade.
    let conn = runner::open_db()?;
    if let Err(e) = db::schema::initialize(&conn) {
        log::warn!("schema migration on runner startup failed: {e}");
    }

    // Before the sweep: an audit only reads, and a tripwire runs it from
    // inside a live runner's tick, so it must not reclaim anything on the way.
    if prose_audit {
        return prose_audit_once(&conn);
    }

    // A `running` run left by a crash holds a slot forever, so sweep before consulting the gate
    // (again after migrations, so `--status` is accurate). Ongoing recovery is in `runner::tick`.
    let settings = db::meta::budget_settings(&conn);
    match db::runs::sweep_abandoned(&conn) {
        Ok(0) => {}
        Ok(n) => log::info!("reclaimed {n} abandoned run(s) from a previous process"),
        Err(e) => log::warn!("could not reclaim abandoned runs: {e}"),
    }

    // Before `--status`, because a healthcheck must be the cheapest thing this
    // binary can do and must not depend on anything `--status` prints.
    if health_only {
        return health(&conn);
    }

    if dry_run {
        return dry_run_once(&conn);
    }

    if sync_now {
        return reconcile_once(conn);
    }

    if status_only {
        let running = db::runs::count_running_background(&conn)?;
        let today = db::runs::count_background_runs_today(&conn)?;
        let tokens = db::runs::total_tokens_today(&conn)?;
        let cap = db::hosts::local(
            &conn,
            &cxtasks_core::routing::HostCapability::declared_for_this_host(),
        )?;
        let gate = runner::gate(
            paths::background_paused(),
            &settings,
            &cap,
            running,
            today,
            tokens,
        );
        println!("host:          {} ({})", cap.label, cap.id);
        println!(
            "capability:    {} · {} · {}",
            cap.max_tier.as_str(),
            cap.workspaces
                .iter()
                .map(|w| w.as_str())
                .collect::<Vec<_>>()
                .join("+"),
            if cap.enabled { "enabled" } else { "DISABLED" }
        );
        println!("paused:        {}", paths::background_paused());
        println!("kill switch:   {}", paths::kill_switch_path().display());
        println!("settings:      {settings:?}");
        println!("running now:   {running}");
        println!("runs today:    {today}");
        println!("tokens today:  {tokens} / {} cap", settings.daily_token_cap);
        // The agent-check slice of that total, against its own sub-cap — the
        // number to read when the day's budget went somewhere and no task ran.
        match db::runs::tripwire_tokens_today(&conn) {
            Ok(n) => println!(
                "check tokens:  {n} / {} sub-cap (agent tripwires; included in the total above)",
                settings.tripwire_daily_token_cap
            ),
            Err(e) => println!("check tokens:  unreadable ({e})"),
        }
        println!("gate:          {gate:?}");
        // Tripwire counts, printed even when the gate is closed, since a closed budget gate
        // doesn't stop scripts.
        match db::tripwires::counts(&conn) {
            Ok(c) => println!(
                "tripwires:     {} armed · {} due now ({} held elsewhere) · {} leased{}",
                c.armed,
                c.due_now,
                runner::tripwire::due_elsewhere(&conn, &paths::tripwires_dir()).unwrap_or(0),
                c.leased,
                if gate.is_switched_off() { " (switched off — nothing will run)" } else { "" }
            ),
            Err(e) => println!("tripwires:     unreadable ({e})"),
        }
        // Sessions another device asked THIS machine to open in Herdr. Not
        // budget-gated, so only the switches matter here.
        match db::runs::pending_session_requests(&conn, &cap.id) {
            Ok(r) => println!(
                "sessions:      {} requested for this machine{}",
                r.len(),
                if gate.is_switched_off() { " (switched off — they will be refused)" } else { "" }
            ),
            Err(e) => println!("sessions:      unreadable ({e})"),
        }

        // Which agents THIS binary can reach: the LaunchAgent lacks the login PATH, so working in
        // the app proves nothing (gotcha #19). Run after installing and before enabling the first
        // Codex task.
        println!("executors:");
        for executor in cxtasks_core::executor::BackgroundExecutor::ALL {
            let provider = runner::Provider::for_executor(executor);
            let cli = provider
                .find_cli()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "not found".into());
            let state = match provider.preflight() {
                Ok(()) => "ready".to_string(),
                Err(e) => format!("UNAVAILABLE — {e}"),
            };
            println!("  {:<8} {state}\n           cli: {cli}", executor.as_str());
        }
        return Ok(());
    }
    drop(conn);

    let in_flight = Arc::new(AtomicUsize::new(0));
    log::info!(
        "cxtasks-runner starting (tick {}s, kill switch {})",
        runner::TICK_SECONDS,
        paths::kill_switch_path().display()
    );

    // The control loop has its own connection and thread so Stop isn't delayed by a tick
    // mid-spawn. Not started for `--once`.
    if !once {
        std::thread::spawn(|| {
            let conn = match runner::open_db() {
                Ok(c) => c,
                Err(e) => {
                    // Fatal only to the control loop: draining works, but prompt cancellation and
                    // host heartbeat are lost.
                    log::error!("control loop could not open the database ({e}); \
                                 cancels and heartbeats are OFF for this process");
                    return;
                }
            };
            let mut since_beat = runner::HEARTBEAT_SECONDS;
            loop {
                let beat = since_beat >= runner::HEARTBEAT_SECONDS;
                match runner::control_pass(&conn, beat) {
                    Ok(true) => since_beat = 0,
                    Ok(false) => {}
                    Err(e) => log::warn!("control pass failed: {e}"),
                }
                if beat {
                    if let Err(e) = runner::mirror_pass(&conn) {
                        log::warn!("mirror pass failed: {e}");
                    }
                }
                std::thread::sleep(Duration::from_secs(runner::CONTROL_TICK_SECONDS));
                since_beat += runner::CONTROL_TICK_SECONDS;
            }
        });
    }

    // On its own thread and connection for the control loop's reason: a
    // reconcile can take minutes, and neither a Stop nor a tick waits for one.
    // Off for `--once` for the same reason, too.
    if !once {
        std::thread::spawn(|| loop {
            match runner::open_db().and_then(|conn| runner::session::pass_here(&conn)) {
                Ok(_) => {}
                Err(e) => log::warn!("interactive session pass failed: {e}"),
            }
            std::thread::sleep(Duration::from_secs(3));
        });
        // Check every 3 s, reconciling fully only for a reason (`auto::quick_pass`), so phone
        // requests start in seconds.
        std::thread::spawn(|| loop {
            std::thread::sleep(Duration::from_secs(cxtasks_core::sync::auto::QUICK_TICK_SECONDS));
            let mut conn = match runner::open_db() {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("sync backstop could not open the database: {e}");
                    continue;
                }
            };
            match cxtasks_core::sync::auto::quick_pass(&mut conn) {
                Ok(Some((why, _))) => log::info!("sync: reconciled with the hub ({why:?})"),
                Ok(None) => {}
                // Recorded by `auto` for Settings and `sync-control.sh status`.
                Err(e) => log::warn!("sync: quick reconcile failed: {e}"),
            }
        });
    }

    loop {
        match runner::tick(&in_flight) {
            Ok(0) => {}
            Ok(n) => log::info!("started {n} background run(s)"),
            Err(e) => log::error!("tick failed: {e}"),
        }

        if once {
            // Let the spawned run threads finish before exiting, so --once is
            // actually usable as a synchronous "do one batch" command.
            while in_flight.load(Ordering::SeqCst) > 0 {
                std::thread::sleep(Duration::from_millis(500));
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(runner::TICK_SECONDS));
    }
}

/// Reconcile once and exit, using the same `sync::auto::now` as the app, so shell debugging
/// exercises the real path.
fn reconcile_once(mut conn: rusqlite::Connection) -> anyhow::Result<()> {
    let report = cxtasks_core::sync::auto::now(&mut conn)?;
    println!(
        "swept {} · pushed {} · failed {} · pulled {} in, {} out · images {} up, {} down",
        report.swept,
        report.pushed,
        report.failed.len(),
        report.pulled.inserted_or_updated,
        report.pulled.deleted,
        report.blobs.uploaded,
        report.blobs.downloaded,
    );
    for failure in &report.failed {
        eprintln!("  refused #{}: {}", failure.local_seq, failure.err);
    }
    if report.held_back {
        // Not an error, and it must not read as one: staying behind is the
        // ordering rule working. Said out loud because the next line somebody
        // would otherwise write is "why did nothing come down".
        println!("  the pull was HELD BACK — something is still un-pushed, so nothing was pulled.");
    }
    if let Some(lease) = report.lease_renewed {
        println!("  lease renewed: T{}–T{}", lease.lo, lease.hi);
    }
    Ok(())
}

/// Container healthcheck: db, usable executor, and this `$HOME` must carry no `permissions.allow`
/// rules. `--allowedTools` is ADDITIVE over `~/.claude/settings.json` (invariant 7), so a mounted
/// real home would run unattended agents with a shell.
/// On the Mac the same rules are only a note (`home_rules_verdict`); split by OS, not env var, so a
/// container can't lose it.
fn health(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    let mut problems: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    let cap = match db::hosts::local(
        conn,
        &cxtasks_core::routing::HostCapability::declared_for_this_host(),
    ) {
        Ok(c) => Some(c),
        Err(e) => {
            problems.push(format!("registry unreadable: {e}"));
            None
        }
    };

    if let Some(cap) = &cap {
        let ready: Vec<_> = cap
            .executors
            .iter()
            .filter(|e| runner::Provider::for_executor(**e).preflight().is_ok())
            .collect();
        if ready.is_empty() {
            problems.push(format!(
                "no declared executor is usable ({})",
                cap.executors
                    .iter()
                    .map(|e| e.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }

    if let Some(rules) = inherited_permission_rules() {
        match home_rules_verdict(rules, cfg!(target_os = "macos")) {
            Err(problem) => problems.push(problem),
            Ok(note) => notes.push(note),
        }
    }

    if problems.is_empty() {
        println!(
            "ok · host {} · {}",
            cap.as_ref().map(|c| c.label.as_str()).unwrap_or("?"),
            cap.as_ref().map(|c| c.max_tier.as_str()).unwrap_or("?")
        );
        for n in &notes {
            println!("note: {n}");
        }
        Ok(())
    } else {
        for p in &problems {
            eprintln!("unhealthy: {p}");
        }
        std::process::exit(1);
    }
}

/// Inherited permission rules: a FAILURE on a host whose `$HOME` must be empty
/// (every non-Mac host — the container), a NOTE on the Mac, whose home is
/// Chris's own on purpose. See `health`.
fn home_rules_verdict(rules: usize, is_mac: bool) -> Result<String, String> {
    if is_mac {
        Ok(format!(
            "$HOME grants {rules} permission rule(s) — expected on the Mac, where \
             the tiers hold by --disallowedTools; only a container must be empty"
        ))
    } else {
        Err(format!(
            "this process's $HOME grants {rules} permission rule(s) to every agent it \
             spawns; a runner host must have an empty settings file (invariant 7)"
        ))
    }
}

/// Count of `permissions.allow`/`deny` rules this `$HOME` would hand an agent, None if none.
/// Meaningful only where it should be empty, so only `--health` checks it.
fn inherited_permission_rules() -> Option<usize> {
    if std::env::var_os("CXTASKS_ALLOW_INHERITED_PERMISSIONS").is_some() {
        return None;
    }
    let path = dirs::home_dir()?.join(".claude/settings.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let count = ["allow", "deny"]
        .iter()
        .filter_map(|k| parsed.get("permissions")?.get(k)?.as_array())
        .map(|a| a.len())
        .sum::<usize>();
    (count > 0).then_some(count)
}

/// Dry run validates a host without spending a token (not `--once` plus stop, which already costs
/// money). The claim is rolled back.
fn dry_run_once(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    let cap = db::hosts::local(
        conn,
        &cxtasks_core::routing::HostCapability::declared_for_this_host(),
    )?;
    println!("host       {} ({})", cap.label, cap.id);
    println!("capability {} · {}", cap.max_tier.as_str(), cap.workspaces
        .iter().map(|w| w.as_str()).collect::<Vec<_>>().join("+"));
    println!("drain sql  {}", cxtasks_core::routing::queue_sql(&cap));

    let queued = db::tasks::list_queued_for_background(conn, &cap, 1)?;
    let Some(task) = queued.into_iter().next() else {
        println!("\nnothing queued that this host may claim — that IS the answer");
        return Ok(());
    };
    println!(
        "\ntask       {} {}",
        task.short_id.map(|n| format!("T{n}")).unwrap_or_default(),
        task.title
    );

    match runner::preflight(&task) {
        Ok(repo) => println!("workspace  {}", repo.display()),
        Err(e) => {
            println!("REFUSED    {e}");
            return Ok(());
        }
    }
    let provider = runner::Provider::for_task(&task);
    match provider.find_cli() {
        Some(cli) => println!("cli        {}", cli.display()),
        None => println!("cli        NOT FOUND — this host could not spawn {}", provider.executor()),
    }

    // The tool surface is the only bound on a detached run and can differ per host; `preflight`
    // doesn't check it, so print it here.
    let granted = task.bg_mcp_servers.as_deref().unwrap_or_default();
    match cxtasks_core::mcp_registry::resolve_all(granted) {
        Ok((ready, missing)) => {
            if granted.trim().is_empty() {
                println!("mcp        write-back only (no servers granted)");
            } else {
                for r in &ready {
                    println!("mcp        {} -> {}", r.name, r.program);
                }
                for m in &missing {
                    println!("mcp        {m} NOT AVAILABLE on this host — the run would be refused");
                }
            }
        }
        Err(e) => println!("mcp        REFUSED  {e}"),
    }

    // Print the REAL prompt via the same builder, so context, history replay and tool grant can be
    // read before an agent acts.
    let repo = runner::preflight(&task).unwrap_or_default();
    let prompt = cxtasks_core::dispatch::build_prompt(
        &task,
        &repo,
        cxtasks_core::dispatch::PromptTarget::Background(provider.executor()),
    );
    println!("\n─── prompt ───\n{prompt}\n─── end ───");
    println!("\nnothing was claimed, nothing was spawned.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::home_rules_verdict;

    /// The container's check must stay a failure — it is the only thing that
    /// catches a real home mounted over the empty one.
    #[test]
    fn inherited_rules_fail_off_the_mac() {
        let e = home_rules_verdict(293, false).unwrap_err();
        assert!(e.contains("293") && e.contains("invariant 7"), "{e}");
    }

    /// On the Mac they are expected, so they must not make `--health` exit 1.
    #[test]
    fn inherited_rules_are_a_note_on_the_mac() {
        let n = home_rules_verdict(293, true).unwrap();
        assert!(n.contains("293") && n.contains("expected on the Mac"), "{n}");
    }
}

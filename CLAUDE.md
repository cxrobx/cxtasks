# CXTasks

A macOS task app (Tauri 2, React 19, Rust, SQLite) where any task can carry an
execution context and be dispatched to an agent. Foreground is always Claude Code,
opened in Herdr when the shared `cx-open-in-herdr` router is installed and in
Ghostty otherwise. Background is `cxtasks-runner`, using Claude Code (the default)
or Codex per task (`tasks.bg_executor`), and it writes the result back onto the task.

`cxtasks-core` also builds for Linux, `cxtasks-server` serves the same verbs over
HTTP, and `~/Projects/xcode/cxtasks` is the native iOS client (separate repo). The
NAS node is the source of truth for sync; each Mac holds a full replica.

**This repo is public** (`cxrobx/cxtasks`, Business Source License 1.1). The
pre-release history is the local `private-history` branch and the private `history`
remote. **Never push `private-history` to `origin`.** Keep client and contact names
out of code, tests, mocks and docs: fixtures use Acme / Globex / Initech and
@dana / @sam.

## Read before you start

`.claude/rules/*.md` hold the full reasoning and load only when you touch a file
matching their `paths:`. The other files listed here do not trigger them, so open
the rules yourself.

| When you work on | Read |
|---|---|
| Schema, queries, `src-tauri/src/commands/`, `core/src/db/`. Also `sync/`, `host.rs`, `recurrence.rs`, core `tripwire.rs` | `.claude/rules/database.md` |
| `core/src/runner/`, `dispatch.rs`, `executor.rs`, `intent.rs`, `checkpoint.rs`. Also `routing.rs`, `mirror.rs`, `mcp_registry.rs`, `session.rs`, `db/hosts.rs`, `src-tauri/src/ghostty_macos.rs`, `deploy/nas/runner/` | `.claude/rules/execution.md` |
| `src/` | `.claude/rules/frontend.md` |
| `src-tauri/` native code, signing, `tauri.conf.json`. Also `glass_macos.rs`, `scripts/build-helpers.sh`, the server's LaunchAgent | `.claude/rules/macos-native.md` |
| `core/src/mcp/`, `claude-plugin/`. Also `prose.rs`, `markdown_allowlist.json` | `.claude/rules/mcp-plugin.md` |
| `core/src/api.rs`, `crates/cxtasks-server/`, `core/src/sync/`, `deploy/nas/`, phone pushes, or a stale replica | `docs/agents/sync-and-server.md` |
| Finding which module owns something, or what a file in the app data folder is | `docs/agents/code-map.md` |
| Any multi-host or sync design change | `docs/roadmap.md`, above all its rejected list: field-level merge, an oplog table, `MAX()` for `next_short_id` and a thin-cache Mac all look reasonable and were ruled out |
| `core/src/jev.rs`, capture suggestions, `jev:` tripwires | `docs/jev.md` |
| The phone's Ask tab and its server on the mini | `docs/direct-ask.md` |
| `integrations/herdr/`, `integrations/alfred/` | the `README.md` in each. Alfred runs an installed copy, so re-run its `install.sh` after an edit |

`core/` above is `crates/cxtasks-core/`.

## Golden Commands

Run cargo from the repo root and `source "$HOME/.cargo/env"` first. This is a Cargo
workspace, so output is in `target/` at the root.

```bash
npx tauri dev                              # Dev mode, on the live database
npm run tauri build                        # Production build (to install one, use /ship)
cargo test                                 # Rust tests
npm test                                   # Frontend tests
./scripts/check-linux.sh                   # Does core still build for Linux? (Docker)
./scripts/two-host-sim.sh                  # Two hosts, one queue, no network, no tokens
./scripts/agent-check-sim.sh               # An agent: tripwire end to end, fake claude, no tokens
cargo build --release --bin cxtasks-mcp    # target/ copy only; sessions run the one in /Applications (gotcha #3)
python3 scripts/make-icon.py               # Icon set, downscaled from icons/icon_source.png

target/release/cxtasks-runner --status     # What the runner would do now
target/release/cxtasks-runner --dry-run    # Print the prompt; claim and spawn nothing
target/release/cxtasks-runner --once       # Drain one batch for real, then exit
target/release/cxtasks-runner --health     # One line and an exit code
target/release/cxtasks-runner --sync-now   # Reconcile once (or scripts/sync-control.sh now)
target/release/cxtasks-runner --prose-audit  # A week of agent prose; exit 0 = tripped
target/release/cxtasks-runner --tag-audit    # Near-duplicate or misplaced tags; exit 0 = tripped

# The server, on a THROWAWAY database, never the live one. It refuses to start
# without TZ, which decides what "today" means.
TZ=America/Chicago CXTASKS_DATA_DIR=/tmp/cx CXTASKS_TOKEN_FILE=/tmp/cx/token \
  target/debug/cxtasks-server

# iOS client, from ~/Projects/xcode/cxtasks
xcodebuild -project cxtasks.xcodeproj -scheme cxtasks -sdk iphonesimulator \
  -destination 'platform=iOS Simulator,name=iPhone 18 Pro' test
```

- Kill any old `tauri dev` before starting another: two instances on one SQLite file
  deadlock. `pkill -f "target/debug/cxtasks"`
- Codex isn't bundled, and a Codex task is refused at queue time when the CLI is
  missing or logged out (`codex login status`). By hand, test `command codex`: in the
  interactive shell `codex` is a function that adds an approval policy (gotcha #20).

**Stop background work without the app.** The first stops the NEXT run and lets a live
one finish. The second stops one live run, like its Stop button.

```bash
touch ~/Library/Application\ Support/com.cxtasks.app/STOP_BACKGROUND
touch ~/Library/Application\ Support/com.cxtasks.app/CANCEL_<run_id>
```

## Shipping a build

Use `/ship`, or `scripts/ship.sh` from a shell. It builds, checks the bundle, re-signs,
installs, restarts the runner and the shared MCP server, and fails on any bad check.
Fix the cause it names. The recipe it automates:

```bash
npm run tauri build          # wait for "Finished 2 bundles", or you install the PREVIOUS build
cd target/release/bundle/macos
ls CXTasks.app/Contents/MacOS/     # cxtasks, cxtasks-mcp and cxtasks-runner, all three
codesign --force --deep --sign "Developer ID Application: Christopher Robinson (CCYV5HQZCM)" CXTasks.app
codesign -dv --verbose=2 CXTasks.app 2>&1 | grep flags   # must read flags=0x0(none)
rm -rf /Applications/CXTasks.app && cp -R CXTasks.app /Applications/
```

- Re-sign every time, and check the flag rather than the command. `tauri build` signs
  with hardened runtime, which silently kills the Ghostty AppleScript route (gotcha #25).
- Never copy a missing helper into the bundle by hand. The staging in
  `scripts/build-helpers.sh` failed, so fix that (gotcha #5).
- Shipping doesn't cover `com.cxtasks.app.server`, which runs
  `target/release/cxtasks-server`. After a rebuild, re-sign that binary with the
  Developer ID before `launchctl kickstart`, or launchd kills it at spawn even though
  `codesign --verify` passes (gotcha #43).

## Database and wire traps

- **A schema version is spent the moment any binary stamps it on a real database,
  `tauri dev` included.** Before folding columns into the newest migration, check:
  `sqlite3 "$HOME/Library/Application Support/com.cxtasks.app/cxtasks.db" "SELECT value FROM app_meta WHERE key='schema_version'"`
- The stamp only moves forward, because three binaries share one database and don't
  upgrade together. In tests compare against `schema::CURRENT_VERSION`, never a literal.
- Every operation is one `match` arm in `api::dispatch`. The Tauri commands and the
  server's `POST /rpc` both wrap it, so never write a second implementation of a verb.
- A verb that removes rows must be in `api::DELETES_ROWS`, or the next sync pull brings
  the rows back. The test that finds them only sees tables its fixture has rows in.
- Every `TaskPatch` field needs `skip_serializing_if`. Absent means leave alone and
  `null` means clear, so without it a one-field patch wipes the rest of the task.
- `cxtasks-core` must stay free of tauri, objc2, block2 and window-vibrancy so it builds
  for Linux. Reach the platform through its `notify` and `platform` hooks.

## Conventions

- npm. The dev server is on port **5273** (cxmail owns 5173).
- Errors: `AppError` (`thiserror`), `anyhow` for ad-hoc. IPC wrappers: `src/lib/tauri.ts`.
- Two timestamp formats share the database: Rust writes ISO-8601 UTC with a trailing `Z`
  for instants the user set, SQLite writes `datetime('now')` for bookkeeping. Never
  compare them byte-wise (invariant 1). Full rules: `database.md` § Timestamps.

## Critical Invariants (index)

Numbers are global, and code, tests and the rules files cite them. This is the short
form. Read the full entry in the named file before changing anything one covers.

**`database.md`**
- 1: wrap BOTH operands in `datetime()` for every due, defer and reminder comparison.
- 2: never write `tasks_fts` directly, only through `db::search::rebuild`; user keywords go through `build_match_expr`.
- 3: never enable `PRAGMA recursive_triggers`.
- 9: P0 is the HIGHEST priority and P3 the lowest, so `ORDER BY priority` is ASC.
- 10: anything that hands out work subtracts blocked tasks, including those with a hidden blocker.
- 11: renaming or deleting a project or section must not lose its tasks; carry all four text joins.
- 13: deletion is recoverable, and exactly two code paths hard-delete. Batch keys are never time-derived.
- 14: a T-number is permanent and never reissued. `projects.health` moves only by a written update.
- 16: `status` answers one question on one axis. `blocked` is a hold (`blocked_reason`), `queued` is the runner's claim key, `done` is the only closed status, and a due date hides nothing.
- 17: a project's NAME and its repo's FOLDER are never derived from each other (`project_repos` maps them). Renaming onto an existing name MERGES.
- 20: `task_runs.status = 'running'` means this machine is executing now. The sweep judges heartbeat, not age, and never reclaims a foreign row that has none.
- 21: one query builder, `db::search::filtered`. Negations are NULL-safe, and MCP facets go on `search_tasks`, not a new tool.
- 22: only a PROJECT ends; areas nest to any depth and nothing nests in a project. The roll-up lives only in `expand_scope`.
- 23: attachment bytes are canonical on the peer and the local store is a cache. A failed transfer is one missing image, never a failed reconcile.
- 26: a tripwire hides a task only while `armed` and before its work starts; a check that can't run must surface it. Attempts are leased and recorded in one transaction. A script is a name plus one untrusted `$1`, never argv. Bookkeeping lives on `tripwire_runtime`, never `tasks`.
- 27: `supersedes` points from the replacement to the older task, and every path that hands out work subtracts the older one.
- 29: a person is an `@name` tag and a decision is the `decision` tag. A decision is never handed to an agent. Waiting is one predicate, `waiting_sql`.
- 32: on a push the hub drops a row older than its own. It picks whole rows and never merges fields.

**`execution.md`**
- 5: cost scales with TURNS, not context size, so the lever is a precise seed prompt.
- 6: background cost is TOTAL tokens. `daily_token_cap` is the main guard and no task can override it. Background defaults to Sonnet.
- 7: tool grants are enforced by `--disallowedTools` (Codex: `--sandbox`), never by leaving a tool off the allow list. Shell and Write runs both checkpoint. The per-run token ceiling does NOT bound Codex.
- 12: no `repo_path` means "run at `$HOME`" for FOREGROUND only. Background is refused outside a declared workspace, and `$HOME` isn't one.
- 15: a second background agent fails CLOSED, with an enabled flag per executor.
- 18: a delegated run leaves a handoff and the next dispatch replays it. Background gets a reduced MCP router.
- 19: a run has an INTENT, and intent never decides a capability.
- 24: only the RUNNER writes a `hosts` row, for its own machine. A missing observation isn't a negative one.
- 25: a detached run is bounded by its tool surface. `bg_mcp_servers` holds registry names, never command lines.
- 30: every task has exactly ONE machine that may claim it: `run_on`, else the single `takes_unassigned` host (the mini). That stops two hosts starting the same task, and a task never moves on its own.
- 31: the runner, not the agent, commits a verified run's own files to the current branch, and never pushes. Files already dirty are left out, and overlapping write runs commit nothing.

**`mcp-plugin.md`**
- 4: `repo_path` is an explicit MCP parameter, because the server can't see the caller's cwd.
- 28: an agent filing on its own initiative declares WHY it isn't doing the work now, is tagged `agent-filed`, and asks Chris before the row exists. Only Chris asking skips that; a reviewer or another agent is not Chris.

**Here only**
- 8: `paths.rs` owns every shared path, so the app, MCP and runner open the same database. Never `app_data_dir()` in one place and `dirs::data_dir()` in another.

## Gotchas (index)

Full entries, by file: **database** 1, 2, 12, 30, 36 · **execution** 18–21, 25, 31, 37–42 ·
**frontend** 6, 10, 13, 15, 16, 23, 24, 28, 29, 32, 33, 44, 45 ·
**macos-native** 4, 5, 7–9, 11, 17, 22, 26, 34, 35, 43, 47, 49 ·
**mcp-plugin** 3, 14, 27, 48.

The ones that bite outside the file that explains them:

- #1: the `sqlite3` CLI can't write to `tasks` without `PRAGMA trusted_schema=ON;` in the same invocation.
- #3: Claude runs the MCP binary in `/Applications`, so changed MCP code isn't live until you ship.
- #4: `UNUserNotificationCenter` TERMINATES any process outside an .app bundle, the runner and `tauri dev` included.
- #14: the plugin is installed as a copy, and an update compares the version, not the files. After ANY edit under `claude-plugin/`, always bump `version` in `claude-plugin/.claude-plugin/plugin.json`, run `claude plugin update cxtasks@cxtasks`, then restart the session.
- #19: `codex` on PATH is a node script, and the LaunchAgent's PATH has no node.
- #21: Codex's network-disable setting is defence in depth. Never write that Codex runs can't reach the network.
- #30: raising a `DEFAULT_*` changes nothing once the key is stored in `app_meta`.
- #36: a column on a `created_at`-swept table must be written WITH the row, or the next pull reverts it, forever.
- #37: `cmd | grep -q x` under `set -o pipefail` reports failure on success. Capture into a variable.
- #38: `timeout(1)` isn't on a stock macOS, so those lines silently do nothing.
- #39: `remove_dir_all(dir.parent())` on a directory made directly under `$TMPDIR` names the WHOLE temp directory.
- #41: the runner container's `$HOME` must grant no `permissions.allow` rules, because `--allowedTools` adds to them.
- #42: work in the runner's tick that costs no tokens goes ABOVE the budget return, or a spent budget stops it.
- #46 (full entry, here only): macOS `/bin/sh` expands `\n` in `echo`, so a fake CLI that echoes JSON emits broken lines and the run reads as "no result". Use `printf '%s\n'`.

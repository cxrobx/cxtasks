# Code map

Read this when you need to find which module owns something, or what a file in the app
data folder is. Rules files are in `.claude/rules/`.

## Crates

`crates/cxtasks-core` holds everything that must also run on Linux, the runner and the MCP
included. It has no tauri, objc2, block2 or window-vibrancy in its dependency graph, so a
macOS-only call added there is a compile error during an ordinary `cargo test`. When core
needs the platform it asks through a hook: `notify` for banners, `platform` for host facts.
`src-tauri/` keeps only what needs macOS. `crates/cxtasks-server` is the HTTP server.

`cxtasks_lib` (`src-tauri`) re-exports the core modules under their original paths, so
`crate::db::…`, `crate::runner::…` and `crate::paths::…` resolve from the Tauri side.

## `crates/cxtasks-core/src/`

| Path | Owns | Rules |
|---|---|---|
| `db/schema.rs` | Migrations | database |
| `db/search.rs` | FTS and `FilterSpec`, the one query builder | database |
| `db/relations.rs` | `supersedes` and `relates_to` (`deps.rs` holds blockers) | database |
| `db/retrospective.rs` | Cited, read-only recall | database |
| `db/projects.rs` | `ProjectKind`, `expand_scope`, the board's derived `ActivityState` | database |
| `db/tripwires.rs` | The leased attempt: `list_due` → `claim` → `record` | database |
| `db/hosts.rs` | The host registry. Declared policy survives a restart; observed is refreshed by the heartbeat | execution |
| `tripwire.rs` | The tripwire vocabulary, pure: the `script:` / `jev:` / `agent:` grammar, cadence floors and backoff, `script_path`, the check and interpretation bounds, `OnTrip` policies, `parse_verdict` | database |
| `runner/tripwire.rs` | The process half: the free lane for scripts and `jev:`, and the budgeted agent lane | execution |
| `runner/` | Drain loop, budget gates, tiers, `providers/{claude,codex}`, salvage | execution |
| `runner/completion.rs` | Parses the `CXTASKS_RESULT:` report that ends a work run. Exit 0 is not "done" | execution |
| `session.rs`, `runner/session.rs` | Herdr sessions, and `request_session` ("Open on Mac mini" from the phone) | execution |
| `routing.rs` | `RunRequirement` × `HostCapability` → `satisfies`; `queue_sql` builds each host's drain predicate | execution |
| `mirror.rs` | A working tree moved as a checkpoint commit; `MIRROR_CONTEXT` tells the agent what differs | execution |
| `mcp_registry.rs` | What a detached run may reach, as names | execution |
| `dispatch.rs` | The shared prompt and scratch-dir builder, and repo resolution | execution |
| `executor.rs`, `intent.rs` | `BackgroundExecutor` and `BackgroundIntent`. Read them as a pair | execution |
| `checkpoint.rs` | Snapshots onto `refs/cxtasks/`, and `commit_run` | execution |
| `launchd.rs` | LaunchAgent install and uninstall | execution |
| `bin/mcp.rs`, `bin/runner.rs` | Thin `main`s for `cxtasks-mcp` and `cxtasks-runner` | execution |
| `mcp/server.rs`, `mcp/bridge.rs` | The MCP tools (`file_followup` is background-only); the live-refresh Unix socket | mcp-plugin |
| `prose.rs`, `markdown_allowlist.json` | The render check on every MCP write reply, and the weekly `--prose-audit`. The JSON is the one tag and attribute list; `src/lib/markdownSchema.ts` imports it too | mcp-plugin |
| `api.rs`, `sync/` | The verb table; whole-row replication | `docs/agents/sync-and-server.md` |
| `host.rs` | This machine's identity, kept as a FILE and never in `app_meta`, which travels with a copied database | database |
| `paths.rs` | Every shared on-disk path (invariant 8). `CXTASKS_DATA_DIR` moves the whole root | |
| `recurrence.rs` | RRULE-lite (`daily` · `weekly:MO,TH` · `monthly:15` · `quarterly:1`) and `complete_with_recurrence` | |
| `jev.rs` | The optional TypeSafe/Jev client and the OpenAI Decisions capture engine | `docs/jev.md` |

## `src-tauri/` and the rest

| Path | Owns | Rules |
|---|---|---|
| `src-tauri/src/commands/` | Tauri IPC handlers over `api::dispatch` | database |
| `src-tauri/src/ghostty_macos.rs` | `find_ghostty_app`, `open_in_running_ghostty`; foreground dispatch only | execution |
| `src-tauri/src/links.rs` | `cxtasks://task/<T-number or id>` → the reveal latch (`RunEvent::Opened` in `lib.rs`) | |
| `src-tauri/src/{notify,appearance,glass,vibrancy}_macos.rs` | Notifications and the bundle guard, the dark-appearance pin, the CGS desktop blur, and the `NSVisualEffectView` it falls back to | macos-native |
| `src-tauri/Info.plist` | Added plist keys (`NSAppleEventsUsageDescription`, the `cxtasks://` scheme). Real builds only, never `tauri dev` | macos-native |
| `src/` | The React frontend; component map in the rules file | frontend |
| `src/mocks/` | Design-exploration pages, `?mock` only, lazy-loaded | frontend |
| `claude-plugin/` | The `/cxtasks:*` slash commands | mcp-plugin |
| `integrations/alfred/` | The Alfred `t` workflow: read-only hybrid search | its `README.md` |
| `integrations/herdr/` | The shared `cx-open-in-herdr` router | its `README.md` |

## App data

Everything is under `~/Library/Application Support/com.cxtasks.app/` unless
`CXTASKS_DATA_DIR` moves it.

| Path | Contents |
|---|---|
| `cxtasks.db` | SQLite, with the `tasks_fts` index |
| `ipc.sock` | Live-refresh socket |
| `STOP_BACKGROUND` | Background kill switch. Present means paused |
| `CANCEL_<run_id>` | Cancel request for one in-flight run |
| `attachments/` | Managed image copies, a cache on a synced host (invariant 23). `.incoming/` holds transfers in flight |
| `claude-sessions/` | Per-task dispatch scratch dirs. `prompt.txt` is the work; `check-prompt.txt` beside it is for an agent tripwire check and never overwrites it |
| `tripwires/` | **Trusted** executables that a `script:<name>` tripwire names. Exit 0 = tripped (stdout is the evidence), 1 = not yet, anything else = error. `$1` is the one argument and is untrusted data. Symlinks are refused, and only the runner runs them |

Runner logs are `~/Library/Logs/CXTasks/runner.log` and `runner.err.log`.

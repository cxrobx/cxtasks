# The verb table, the server and sync

Read this before changing `crates/cxtasks-core/src/api.rs`,
`crates/cxtasks-core/src/sync/`, `crates/cxtasks-server/` or `deploy/nas/`, or when a
replica looks stale. Invariants 23 and 32 and gotcha #36 (`.claude/rules/database.md`)
and invariant 30 (`.claude/rules/execution.md`) apply here too.
`docs/roadmap.md` § Phase 2 records where the shipped design departs from its plan and
which alternatives were rejected.

## One verb table

Every operation the app can perform lives in `cxtasks_core::api::dispatch`, one `match`
keyed by the names the frontend invokes. The Tauri commands in `src-tauri/src/commands/`
wrap it, and so does `cxtasks-server`'s `POST /rpc`. A second implementation of "complete
a task" would soon forget that completion creates the next recurrence instance, or that a
`project` change prefills `repo_path`.

- **Arguments are snake_case.** Tauri converts camelCase from JavaScript before it
  reaches core, so the wire format matches the database.
- **`api::HOST_LOCAL`** names the verbs a server must refuse: foreground dispatch, the
  launchd registration, anything resolving a local path. The refusal says which kind it
  is, because "only runs on the host that owns the files" is actionable and "unknown
  command" sends you hunting a typo. The two attachment ADD verbs are in it because they
  take source paths on local disk, which is why uploading bytes has its own HTTP route.
- **`api::DELETES_ROWS`** is found by a test, not just declared. A verb that removes rows
  and isn't in it never reaches the peer, and the next pull resurrects what it removed.
  The test is only as good as its fixture: `delete_task_attachment` was missed while the
  fixture had no attachment row to delete.
- **A rename is replayed only when it merged** (`api::MAY_DELETE_ROWS`, 2027-01-01). Until
  then a project merge came back undone, and a tag renamed onto a free name was replayed
  too: the hub answered "not found", and every later sync from that Mac waited behind it.
- **A patch round-trips through JSON**, so `TaskPatch` carries `skip_serializing_if` on
  every field. Without it an untouched field encodes as `null`, the server reads "clear
  this column", and a patch setting one thing wipes the rest of the task.
- **`NewTask.id` is optional and `create` is idempotent on it.** That makes an offline
  capture safe: a retry after a lost response returns the existing row.

## How sync behaves

- The NAS is the source of truth and the Macs are replicas of it, paired over the tailnet
  (`sync_peer_url` in `app_meta`).
- State travels as whole-row post-images. Only deletions replay as verbs.
- While the app is open it reconciles every five minutes, on its own thread in
  `src-tauri/src/lib.rs` (`cxtasks_core::sync::auto`).
- The runner's sync thread runs `auto::quick_pass` every 3 seconds
  (`QUICK_TICK_SECONDS`), and it covers three cases. A task filed here goes up on the next
  tick, so its T-number opens on the phone straight away (once a minute while the hub can't
  take it). With the app closed it steps in once the
  last attempt is over six minutes old, so a tripwire result reaches the hub either way. It
  also reconciles at once when a run here starts or finishes, each minute while one is in
  flight, and when the hub holds queued work or a session request this replica hasn't
  pulled. It asks with small reads, not a snapshot. That is what lets a phone request start
  in seconds.
- `cx-reconcile` is separate: it moves git commits between the two Macs, unpushed ones too.

**Diagnosing a stale replica.** Settings and `scripts/sync-control.sh status` show the last
**attempt** beside the last pull. A stale pull alone can't tell "nothing is trying" from
"every attempt is refused".

**Controls.** Pause and unpair are in Settings or `scripts/sync-control.sh`.
`scripts/sync-control.sh now` (or `cxtasks-runner --sync-now`) reconciles once.
`scripts/sync-dress-rehearsal.sh` runs the whole pairing on a `.backup` copy with the
cutover's five gates.

## The server

`cxtasks-server` is axum over `api::dispatch`: `/health`, `/rpc`, `/sync/*` and
`/attachments/*`, with two-scope bearer auth (board and full). It builds for Linux.
`deploy/nas/deploy.sh` ships the canonical node to the NAS.

The NAS also has an executor, `cxtasks-runner`, with `takes_unassigned = 0` and
`restart: "no"`. `deploy/nas/runner/deploy.sh` loads the image and `--start` brings it up.
Its rules are in `.claude/rules/execution.md`.

## Pushes to phones

`crates/cxtasks-server/src/push.rs` sends due reminders and tripwire trips over APNs.

- The team key (`J66WN2FHV4`) is installed by `deploy/nas/deploy.sh`.
- Devices and the once-per-due-date and once-per-trip ledgers (`sent`, `trips_sent`) live in
  `push.db` beside the main database, never in it, so a device token can't sync.
- A 20-second loop covers open tasks due within the last 15 minutes and tasks tripped within
  the last 6 hours. The trip window is wider because a trip syncs in from the Mac that ran
  the check.
- A trip push reads `T655 · <title>`, then what the check found and `Next: <action>`, from
  the trip's `In short` comment (`tripwire::Brief`, written by the runner that tripped it).
  A trip with no brief yet is held up to `BRIEF_WAIT` (4 minutes) from when it tripped, then
  goes out with the first finding instead. Only a brief written after this trip counts.
- `register_push_device` is intercepted in `rpc.rs`. It isn't a verb.
- While `/health` says `push:true`, the phone drops its local due reminders.
- To check the key: `docker exec cxtasks-server cxtasks-server --push-check development`.
  `400 BadDeviceToken` means the key is good.

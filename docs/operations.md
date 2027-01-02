# Running and maintaining Macrun

[English overview](../README.md) · [中文概览](../README.zh-CN.md) · [Agent installation](agent-install.md)

Examples use a server at `$HOME/.local/share/macrun-server`, a worker at `$HOME/.local/share/macrun-worker`, and binaries in `$HOME/.local/bin`. Each home belongs to the user **on that machine**. Adapt paths to your deployment. Never recreate identity files as a routine restart step.

## Operational logs

Both server and worker write one JSON line to **stderr** per handled operation, with a UTC timestamp (`time`), component, operation, request ID, outcome and elapsed milliseconds. This is enabled by default; stdout remains reserved for CLI/MCP responses. Heartbeats and individual transfer chunks are not logged.

```json
{"time":"2026-10-03T08:30:00.125Z","component":"worker","event":"operation","operation":"exec.start","request_id":"…","task_id":"…","status":"succeeded","task_status":"accepted","duration_ms":2}
{"time":"2026-10-03T08:30:02.540Z","component":"worker","event":"task_finished","operation":"exec.start","task_id":"…","status":"succeeded","duration_ms":2417,"exit_code":0}
```

`status=succeeded` on an operation means the API request succeeded. It does **not** mean an asynchronous task finished: inspect `task_status`, or find `task_finished` by `task_id`. Every explicit poll is an operation and therefore produces a line; polling less often reduces log volume. Forwarded requests share `request_id` across server and worker. Sync uses `job_id` on the server and that ID as the worker's `request_id`.

Connection, reconnection, persistence failures and interrupted-task recovery are also logged. Command text, environment values, file contents, screenshots and MCP argument/result payloads are omitted. MCP server/tool names are included. Use `task.get` for full task output and error details. A malformed sync job ID returns `invalid_argument` rather than closing the request with a UUID parser error.

Use `journalctl -u macrun-server -f` on Linux, and `tail -f` on the worker plist's `StandardErrorPath` on macOS (examples below). These logs require rebuilding and restarting both binaries after upgrading. Service-manager stderr retention is configured independently from Macrun's managed log rotation.

## Linux server: systemd

Use [deploy/macrun-server.service](../deploy/macrun-server.service) as a template. Before installing, replace `REPLACE_USER` and all paths. Its original binary path is `/usr/local/bin/macrun` and socket is `/tmp/macrun.sock`; change them if using the README's user-local installation and data-directory socket. Choose the intended listen interface. Make sure the service user owns the data directory.

From your rendered unit's directory, on Linux:

```bash
sudo systemd-analyze verify ./macrun-server.service
sudo install -m 644 ./macrun-server.service /etc/systemd/system/macrun-server.service
sudo systemctl daemon-reload
sudo systemctl enable --now macrun-server
systemctl status macrun-server --no-pager
```

If replacing an already running unit, explicitly `sudo systemctl restart macrun-server` after daemon-reload. Stop any foreground server using the same port/socket first.

Choose the needed operation, not the entire block:

```bash
sudo systemctl restart macrun-server
sudo systemctl stop macrun-server
sudo systemctl start macrun-server
systemctl is-enabled macrun-server
sudo journalctl -u macrun-server -n 100 --no-pager
sudo journalctl -u macrun-server -f
```

A private-network bind may require that network service to be ready; include the appropriate dependency in your own unit. Do not infer that opening a TCP port enables QUIC: the runtime uses UDP.

## macOS worker: LaunchAgent

Use [deploy/dev.macrun.worker.plist](../deploy/dev.macrun.worker.plist) as a template. Render every `REPLACE_USER`/`REPLACE_SERVER_IP`, use absolute executable/data/config paths, and ensure log directories exist. The file's `--config` assumes a valid backend configuration: remove both that argument and its following path if no backend is required.

As the logged-in GUI user, from your rendered plist directory:

```bash
mkdir -p "$HOME/Library/LaunchAgents" "$HOME/.local/share/macrun-worker"
plutil -lint ./dev.macrun.worker.plist
# Preserve an existing customized plist before replacing it.
cp ./dev.macrun.worker.plist "$HOME/Library/LaunchAgents/dev.macrun.worker.plist"
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/dev.macrun.worker.plist"
launchctl print "gui/$(id -u)/dev.macrun.worker"
```

If the service is already loaded, unload it before loading a changed plist. Stop a foreground test worker first. The template's `RunAtLoad` and `KeepAlive` start at graphical login and restart unexpected exits; this is not a pre-login system daemon.

```bash
# Restart a loaded worker (running tasks may become unknown):
launchctl kickstart -k "gui/$(id -u)/dev.macrun.worker"
# Stop/unload for this login:
launchctl bootout "gui/$(id -u)/dev.macrun.worker"
# Start again after unloading:
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/dev.macrun.worker.plist"
# Inspect the configured stderr log:
tail -n 100 "$HOME/.local/share/macrun-worker/stderr.log"
```

`bootout` does not remove the plist; it can load again at the next login. Do not use ordinary process termination as a stop mechanism with KeepAlive enabled. When the plist changes, bootout/bootstrap reloads it; kickstart alone does not reread a modified plist.

If automation receives `Bootstrap failed: 5`, inspect the plist, paths, existing job and GUI domain. In a restricted automation environment, the same validated command may need to be run by the user in normal Terminal. Do not bypass execution restrictions or claim success from copying a plist.

## Computer-use backend

Backend lifecycle and permissions belong to the selected tool. For an installed CuaDriver app, inspect its current help and status. These commands were used with CuaDriver 0.26.0:

```bash
/Applications/CuaDriver.app/Contents/MacOS/cua-driver status
/Applications/CuaDriver.app/Contents/MacOS/cua-driver permissions status --json
open -g -a CuaDriver --args serve
```

If permissions are missing, the app's `permissions grant` command can guide the user through macOS authorization. Verify live capture afterward. Stop/restarting a shared daemon can affect other clients; do that only when needed for the requested work. After a backend restart, rediscover tools/session and obtain fresh UI state.

## Checks after installation or restart

On the agent host, use the actual socket:

```bash
export MACRUN_SOCKET="$HOME/.local/share/macrun-server/control.sock"
"$HOME/.local/bin/macrun" status
"$HOME/.local/bin/macrun" exec 'hostname; uname -m; echo macrun-ok'
"$HOME/.local/bin/macrun" task TASK_UUID
```

Check `connected`, terminal task state, worker identity, and exit code. For a backend, separately verify discovery and real image return. For sync, use a known scratch file and observe it remotely. A successful shell command does not establish GUI permissions.

To test autostart, schedule an authorized login/reboot test and repeat these checks afterward. Until then describe startup as configured, not reboot-tested.

## Troubleshooting

| Symptom | Check |
| --- | --- |
| Missing Unix socket | Server process and exact `--socket`/`MACRUN_SOCKET`; default `/tmp/macrun.sock` may differ from deployment |
| Worker offline | Worker log, target IP/interface, UDP path, private-network state, matching cert/token and protocol |
| Wrong architecture / loader error | `uname -m`, selected distribution and Linux runtime libraries; build natively when needed |
| MCP entry exists but remote work fails | Client config only starts the frontend; inspect `device_status` and actual task state |
| `backend exited; session lost` | Worker stderr, backend executable/args/env/cwd, daemon, app permissions; rediscover after recovery |
| Screenshot fails despite permission flags | Perform real capture under the backend's app identity and active graphical session |
| Click acknowledged but no effect | Fresh screenshot/tree and grounded target; do not equate event delivery with UI outcome |
| `unknown` task | Inspect actual effects; do not automatically repeat side effects with a new UUID |
| Source not updating | Watch process lifecycle, workspace/config/exclusions, last successful sync and source changes during scanning |
| `download` fails `path_denied` | Server work directory from `macrun status`; use `macrun scratch`, omit `LOCAL`, or pass a path inside that directory |
| Temporary server folders in `$HOME` | Agent shell created them outside Macrun; use `macrun scratch` and remove old folders manually after inspection |
| Old behavior after build | Distribution file may differ from installed executable; check service arguments and restart matching binaries |

Network reconnect retains worker tasks and backend sessions, but worker restart does not promise process continuation. Completed results remain in the worker data directory until the automatic storage policy expires them (see below). Service stdout/stderr logs still require external rotation.

## Automatic task storage cleanup

Each worker profile cleans its own `tasks/` directory at startup, hourly, and after task completion (completion sweeps are coalesced to once per minute). Desktop **Settings → Records** offers the same cleanup immediately and shows sampled task/snapshot bytes, the last check, reclaimed bytes, partial failures and remaining capacity pressure.

Defaults and controls in the private local `safety` policy:

| Setting | Default | Accepted values |
| --- | --- | --- |
| `retention_days` (task output, screenshots, results) | 30 days | 7, 30, 90 |
| `snapshot_retention_days` (task-owned `workspace/` copies) | 1 day | 1, 7, 30 |
| `storage_limit_gb` (logical task file bytes per server profile) | 10 GiB | 1, 5, 10, 20, 50, 100 |

Existing `safety.json` files pick up these defaults. Local settings apply to all configured profiles, with a separate budget per profile. The usage display sums all profiles. Cleanup stages expired execution snapshots, then the oldest snapshots when over budget, then eligible task directories. A task whose snapshot has been reclaimed remains queryable and carries `workspace_expired: true`. Full expiry writes a durable deduplication record before moving task data to trash. Request IDs remain protected across restarts while their records are retained. See the [tombstone policy](#storage-lifecycle).

This is a soft budget. Active tasks, data in use by commands or downloads, unresolved process recovery journals, and results from the past hour are protected. Cleanup retries on later sweeps. Usage and reclaimed bytes in the task cleanup summary are logical file sizes sampled during the sweep. Physical capacity depends on when trash is purged. Malformed or mismatched records are left intact and reported as errors. Symlinked task directories are skipped.

Only real UUID-named directories under the worker's `tasks/` with matching terminal records and their tracked snapshots are eligible. Original command working directories, synchronized project roots, mirror metadata, credentials, application/service logs and unrelated files are outside this policy. Keep build-cache and log rotation policies for those locations. Resumable upload staging files keep their existing 24-hour inactivity cutoff and destination lease protection; their task ownership journal remains until cleanup can safely handle the staging files. Sync incoming staging files are checked on subsequent sync, and server sync-job records retain their separate 30-day cleanup. Server-host scratch folders follow the separate policy below.

## Server work directory

The agent-host side also keeps its temporary files in a configured work directory. `macrun serve` defaults to `<data>/work` (for example `$HOME/.local/share/macrun-server/work`); pass `--work-directory /absolute/path` to use a different folder. The directory is created at startup, and `macrun status` / `device_status` reports it as the top-level `work_directory`.

Run temporary shell steps on the server host in managed scratch. The same CLI works when called through SSH.

```bash
macrun scratch --run 'unzip /absolute/input/source.zip && make test'
REVIEW=$(macrun scratch --keep --name review)
macrun download /Users/YOU/macrun-work/project/report.txt "$REVIEW/report.txt"
macrun scratch --in "$REVIEW" --run 'cat report.txt'
macrun scratch --remove "$REVIEW"
```

`scratch --run` sets the shell's working directory and `MACRUN_WORKSPACE` to the scratch path. It gives the process a private `HOME`, `TMPDIR`, `TMP`, `TEMP` and XDG defaults below that directory. For example:

```sh
ssh build-server 'macrun scratch --run "tar -xf /srv/inputs/source.tar && make test"'
macrun scratch --run 'probe=$(mktemp "$TMPDIR/probe.XXXXXXXX") && test -f "$probe"'
```

Use an explicit template inside `$TMPDIR` when calling `mktemp`. On macOS, the default and `-t` forms can select the system-managed temporary directory. A new folder is removed when its command succeeds. `--keep` leaves it available to collect later. On failure the command prints the retained path. `--in` uses an existing scratch folder and leaves it available.

Omit `LOCAL` in `macrun download REMOTE` to create scratch and print the downloaded file's absolute path. Relative destinations resolve under the server work directory, and absolute paths must be inside it. `--resume` requires an explicit destination. Upload sources may be anywhere the CLI has access. Omit `REMOTE` in `macrun upload LOCAL` to allocate a worker workspace and print the absolute uploaded path. For either operation, `--keep` uses the retained workspace policy. Take delivery of important artifacts before expiry.

Scratch lives under `<work_directory>/.macrun/scratch/`. Inventory maintenance moves unheld scratch to trash after 24 idle hours under normal disk conditions. Held scratch follows the [keep expiry policy](#storage-lifecycle). Uploads, downloads, sync sources and `scratch --run` protect their scratch folders while they use them. Cleanup checks ownership, leases and directory locks. Collect and verify artifacts, then release your scratch promptly.

## Macrun work directory

The worker creates and uses `~/macrun-work` automatically. Macrun Desktop shows
its path under **Macrun work folder**. A standalone worker can be started with
`--work-directory /full/path/to/folder` to use a different fixed folder.

Set each project's `remote_root` in `macrun.toml` to a relative subfolder such
as `project/mirror`. One-shot sync without `remote_root` allocates a worker workspace. `sync --workspace-root PATH` overrides the configured destination. `sync --watch` requires a fixed destination. Wait for sync to succeed and pass its `workspace_root` and `generation` to the build.

A command without `cwd` or `workspace_root` starts in a new managed worker workspace. The accepted response and task record report it as `managed_workspace.path`. Commands with `workspace_root` start there by default. Explicit relative paths (including `--cwd .` for the shared work root) resolve under `worker.work_directory`. Within the shell, `MACRUN_WORKSPACE` points to the actual execution directory, including on a snapshot. Use relative paths for build outputs and extractions. Managed commands and private snapshots use an isolated child `HOME` and temporary directory within the workspace. Explicit Worker `env.XDG_CACHE_HOME` or tool-specific cache flags can select a shared cache under the allowed work root. Use explicit persistent project directories for tools that rely on the original home environment. A missing working directory fails the command. Route SSH-launched Worker builds through `macrun exec` to use the same workspaces.

When uploads, sync and builds need a path in advance, run `macrun scratch --worker --keep`. Pass its path to upload, `sync --workspace-root`, and `exec --workspace-root`. Collect artifacts and then run `macrun scratch --worker --remove PATH`. For automatic command workspaces, `--output` or `--keep-workspace` applies the keep expiry policy. A one-shot sync can request `--keep-workspace` as well. MCP clients needing self-cleanup create scratch in advance with `workspace_scratch` and use [`storage_clean`](#agent-storage-tools) to release it.

Worker inventory maintenance applies the same scratch policy as the server. Active commands, syncs, transfers and unresolved process recovery protect their workspaces. Failed or cancelled jobs can leave partial outputs for inspection. Managed mirrors store their sync state alongside their files, so the state expires with the workspace. Explicit persistent projects and shared caches have their own lifecycle.

Use matched CLI, Server and Worker builds. Check `worker.capabilities` for `managed_workspace_v1` in `macrun status` or `device_status`.

On macOS, commands can write to the work directory
and the account's macOS-managed temporary folder when required by system frameworks. Commands in persistent directories default `TMPDIR` to their working directory. Managed folders use short path components to leave space for tool-generated temporary names. Point writable caches and build outputs into the
work directory. Private snapshots run under `.macrun/snapshots/` within it and
follow task retention.

Swift Package Manager uses its own sandbox by default. When running it through
Macrun on macOS, pass `--disable-sandbox` so the build uses Macrun's existing
write restrictions, and store its writable caches and state in the project.

```sh
swift build --disable-sandbox --cache-path .build/macrun-cache \
  --config-path .build/macrun-config --security-path .build/macrun-security
```

## Command descendants and stalled tests

Each command has a private process group and an inherited `MACRUN_PROCESS_OWNER`
nonce. The worker also records descendants' OS birth identities while the command
runs. Cleanup covers the original group and attributed descendants that create new
process groups or sessions, including Swift test helpers. It checks birth identity
before signalling a PID, so an executable change does not lose ownership and a
stale PID record cannot by itself authorize a kill. On Linux, identity includes the
boot ID; on macOS it includes the microsecond process start timestamp.

Normal command completion, timeout and cancellation all clean up owned descendants.
Cleanup allows one second for TERM, then one second for KILL, with up to one second
to reap the directly spawned process. Output readers have a two-second drain limit
and are explicitly aborted and joined when that expires. The log writer has a
separate two-second flush limit. These are bounded cleanup allowances after the
command deadline, not additional execution time. Worker SIGTERM and Ctrl-C both
request graceful task cancellation.

A truncated log or incomplete cleanup returns `recovery_required` rather than
silently reporting command success. An unresolved `process.json` stays with the
task. On restart the worker rechecks retained records, including tasks already
marked `unknown`, and terminates identifiable orphans without replaying commands.
A recovery pass that signals a process retains its journal until a later restart
confirms exit. Older journals remain readable; an ambiguous leaderless group is
retained for inspection rather than killed based solely on its numeric group ID.

This is lifecycle management, not an OS sandbox: descendants that clear the nonce
(or whose environment macOS hides), detach and lose observable ancestry between
scans may not be attributable. Programs started by an unrelated service such as
LaunchServices are also outside this guarantee. Do not strip the nonce when
launching test helpers. Previously orphaned processes with no ownership record are
not globally killed by name. If one remains, inspect its executable, test bundle,
PID and start time before targeting it; do not use `killall swiftpm-testing-helper`.

## Updates and rollback

1. Record the currently deployed commit, binary/config locations and important running tasks.
2. Build matching server and worker binaries from the intended revision; run relevant checks.
3. Retain old binaries and configuration separately. Preserve identity and task state; do not commit credentials/logs to Git.
4. Install replacements and restart only the affected services. Verify both transport and the requested business operation independently.
5. If rollback is required, restore a compatible pair of binaries/configurations and re-verify. There is no automatic rollback or guarantee that old versions can read future state formats.

Before upgrading, pause new Worker jobs and let clients collect their outputs. Existing downloads and read-only file operations remain available while paused. Check `active_transfers` in `macrun status` and the Desktop active count before replacing either binary. Idle-only Desktop shutdown includes artifact downloads. On a forced Worker shutdown, existing binary downloads have up to 15 seconds to finish before cancellation. The Server drains active syncs and transfers for up to 30 seconds on SIGTERM or Ctrl-C. An artifact download refreshes its task's one-hour collection window so an interrupted client can retry across a restart.

0.1 → 0.2 changes the wire protocol and removes build/test/run/shot/ui-specific commands. Update both ends, migrate project config to sync-only fields, use generic worker backend `--config`, and use fresh state directories for that migration. Existing app processes are not automatically adopted or stopped.

## Continuous sync is a separate process

```bash
macrun --workspace /absolute/source/project sync --watch --interval-ms 1000
```

Keep it in a terminal, stop with Ctrl-C, or configure its own service if requested. A running server does not start watchers. Avoid duplicate watchers for one mirror. Wait for complete sync before executing against changed source; bind commands to the returned workspace generation, and coordinate external writers if immutable input is required. New peers coordinate commands, writes and sync through workspace leases. See [performance, limits and transfer recovery](performance.md) for event-based watch, strict hashing, stream negotiation and resumable uploads.

## Storage lifecycle

`macrun storage report` reads the latest inventory. It aggregates the server and
connected workers by default. Use `--limit 0` for root summaries, or
`--root /absolute/root --offset N --limit N` to page through entries in one
root. `macrun storage scan` requests an asynchronous, bounded refresh. Reports
include index age and scan status. Scans skip symlink targets and report gaps
from active paths, permission errors and mount boundaries.

### Storage history

While the server is running it polls the existing indexes on startup, after
connection changes and roughly once a minute. It never requests a scan for
history. Each server and connected worker has one latest physical-byte
observation per UTC day, keyed by server or persistent worker ID. Repeated
reads of the same index do not create another point. Missing indexes and
failed reports leave gaps. Incomplete measurements carry an indicator.

The server atomically replaces its private `storage-trends.json` in the data
directory. Only IDs, observation and index timestamps, used bytes and the
incomplete flag are stored. Reads exclude points aged 30 × 24 hours or more.
Sampling also removes them from disk, including for disconnected workers.
The chart shows today and 29 preceding UTC dates. The file is bounded to
256 identities and 2 MiB. A capacity or I/O failure marks the trend unavailable
without blocking inventory. If the cache is invalid, protect the original and
repair or restore it before the next poll. The sampler retries automatically.

Desktop uses the same authenticated worker connection (QUIC or TCP/TLS).
The `storage_fleet_v1` capability allows paired clients to see the server's
index and connected workers' reports, including paths and project names visible
to this server. Pair only devices trusted with that information. The private
worker operation `storage.fleet` takes a connection ID and a report query or
rescan flag. It cannot forward arbitrary operations. Older servers lack this
capability. An accessible server socket remains available under Advanced.
Older workers can lack recoverable estimates. Separate server groups may
contain the same worker, so their numbers are not added together. Offline rows
use the last report in the current view. Local Desktop samples stay separate.

`macrun storage report --limit 0` returns a machine `summary` and per-root
`recoverable` bytes for completed indexes. A server report without a root
filter also returns `trend` and `trend_error`. A trend timestamp is the server
observation time, while the current index timestamp comes from the source.
Estimates use the same profile, policy and protection checks as the inventory.

### Lifecycle commands

Lifecycle commands address the server by default. Pass the global `--client ID`
to address a worker through the server. For the worker's private control
interface, use `--socket PATH` and pass `--local` to the storage subcommand.
Policy changes require the relevant machine's control socket.

Use the absolute entry path from the inventory. For a worker scratch workspace,
this is the directory containing `.macrun-scratch.json`, one level above its
`work` payload.

```bash
macrun storage clean "$entry"                           # Preview
macrun storage clean "$entry" --confirm "$preview_id"   # Move into the trash
macrun storage trash                                    # List recoverable entries
macrun storage restore "$trash_id"
macrun storage trash purge "$trash_id"                   # Preview permanent purge
macrun storage trash purge "$trash_id" --confirm "$trash_id"
macrun storage audit --limit 25
```

Copy the `confirm` value from the clean preview for an eligible entry. A
protected row has a reason and cannot be confirmed. An occupied restore
destination keeps the trashed copy recoverable.
Each storage root keeps a same-filesystem `.macrun-trash`. A move into it
reduces active-store usage. Purging trash allows the filesystem to reclaim space.
Audit records distinguish moved bytes from estimated reclaimed bytes. A pending
audit record after interruption means the operation's outcome needs inspection.

`storage adopt PATH` gives a top-level directory in a work or watch root, or an
archive in the desktop `recovered/` directory, a validated ownership marker.
`storage release PATH` removes adoption or clears a scratch workspace's keep flag.
`storage pin PATH` protects a managed directory, and `storage pin PATH --unpin`
clears that protection. Unmarked archives require explicit adoption. GUL-130
remains excluded from automatic cleanup even after adoption.

`macrun storage policy` returns configured and effective values.
Use `macrun storage policy --set '{"keep_notice_days":7,"keep_expiry_days":14}'`
to update selected keys. Initial values come from `[storage.policy]` in the server
or worker TOML. Add extra read-only inventory roots in the same TOML. Paths are
absolute or start with `~/` on the scanning host.

```toml
[storage]
watch_roots = ["/absolute/path/to/extra-root"]
```

Unmanaged directories are discovery-only. Explicit adoption of an eligible
entry brings it into the lifecycle policy. By default, retained scratch
workspaces become pending after seven idle days and enter trash after fourteen.
Adopted projects and archives use fourteen days, verified orphan mirror state
uses thirty days, and trash uses seven days. Set a configurable day threshold to
zero to disable that rule. Mirror states without a verified source record remain
protected.

The disk guard reports low space below 15% or 20 GiB by default. It stages
eligible managed entries in oldest-idle order, limited by the per-filesystem
space deficit and bytes already staged. It preserves the trash recovery window
and reports unmanaged candidates for review. A restored or recently used entry
has at least one hour of protection from pressure-based staging.

The worker stores compacted tombstones in `dedup/records.sqlite3` and reads legacy
JSON tombstones during migration. Tombstones remain permanent until
`allow_request_replay=true` is configured. With that opt-in, the default
`tombstone_days` is 90. A value of zero means permanent retention. **After a
tombstone expires, replaying the same request ID may execute the request again.**
Before downgrading to a binary that only reads JSON tombstones, preserve and
export the compacted records into that binary's supported layout to retain
deduplication across the rollback.

Macrun rotates its managed `server.log` and `worker.log` at 64 MiB with three
backups by default. The bundled worker writes its managed log in the desktop
data root. macOS Desktop sends startup errors to `worker.stderr.log`. External
service-manager stderr sinks follow their own retention configuration.

### Agent storage tools

`storage_report` reads the same index as the CLI. It accepts `client_id`,
`root`, `offset` and `limit`. With multiple workers, select the worker by
`client_id` for scratch operations. For server scratch, omit `client_id`.

1. Create a temporary workspace with `workspace_scratch` using `action: "create"`
   and `host: "server"` or `host: "worker"`. Use the returned path consistently
   for the task, then retrieve and verify its outputs before expiry.
2. Call `storage_clean` with the same host, worker target if applicable, and
   the returned `path`. By default the result is a dry run with a `confirm`
   value. An operator can pin a directory, and workspaces in use, unowned or
   outside managed scratch are refused.
3. After explicit approval, call `storage_clean` again with the preview's
   `confirm` value. The service checks ownership, protections and the preview
   again under a lock and moves the workspace into recoverable trash. Use
   `storage trash`, `storage restore` and `storage audit` on the owning host
   to inspect or recover an item.

Ownership is tied to the MCP stdio process that created the scratch. A worker
restart preserves that ownership while the MCP process stays open. A new MCP
process, CLI-created scratch and automatically allocated exec, sync and
transfer workspaces are outside this self-cleanup path. Operators can still
manage those workspaces through the CLI and the retention policy. Use matched
MCP frontend, server and worker versions. The MCP `workspace_scratch` tool
supports create and list. Its former `remove` action now directs callers to
the preview and confirmation flow.

Run the loopback regression with `cargo build --locked` followed by
`python3 scripts/storage-regression.py`. It starts isolated local services,
simulates pressure by adjusting their thresholds, and cleans up the fixture
and child processes on exit. Allow up to two storage maintenance intervals for
the pressure and recovery checks.

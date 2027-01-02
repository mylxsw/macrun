---
name: macrun
description: Use Macrun to run commands, synchronize source files, retrieve results and screenshots, and call computer-use tools on a remote Mac or Linux worker from an agent host. Use when the user asks to work through Macrun or an already configured Macrun connection.
---

# Macrun

Macrun connects agent hosts to remote workers, including many-to-many connections. Prefer the configured Macrun MCP tools; use the CLI on the server host when MCP is unavailable or for upload/download and continuous sync. This skill guides use of an existing connection; it does not authorize installing services, changing other MCP entries, or replacing the user's chosen computer-use backend.

## Establish where work happens

- **Agent/server host:** source checkout, `macrun.toml`, CLI, MCP frontend and server socket.
- **Worker:** remote shell commands, command `cwd`, file tool paths, GUI apps and local MCP backends.
- Read the project's instructions and existing configuration. Discover the actual socket, source directory, remote directory and backend names; do not assume example addresses or personal deployment paths.
- Call `device_status` before remote work. `connected: true` confirms the worker link, not GUI permissions or successful compilation. If offline, report the observed connection error; inspect logs/configuration within scope instead of silently switching machines or redeploying.
- On versions supporting many-to-many connections, `device_status.workers` lists online clients with stable `client_id` values and host names. When more than one is online, choose the user's intended client and pass the same `client_id` on every operation, including task queries and file transfers. If the intended device is unclear, ask before executing. Never choose an arbitrary device or broadcast a command. A single online client remains the default.
- Macrun 0.2 has no dedicated `build`, `test`, `run`, `shot` or `ui` commands. Compose generic capabilities for the requested task.

Read [references/cli.md](references/cli.md) only when using the CLI, diagnosing connection setup, or transferring files without MCP.

## Choose the operation

| Need | MCP tool / approach |
| --- | --- |
| Check worker | `device_status` |
| Inspect indexed storage | `storage_report` |
| Create and release temporary workspaces | `workspace_scratch`, then `storage_clean` |
| Synchronize source once | `sync_start`, then `sync_get` |
| Start a remote shell command | `exec_start`, then `task_get` |
| Inspect/cancel a task | `task_get`, `task_cancel` |
| Read/write worker files | `file_list`, `file_read`, `file_write`, `file_move` |
| View an existing worker PNG/JPEG | `file_image` |
| Discover worker MCP backends | `mcp_servers`, then `mcp_tools` |
| Call a discovered backend tool | `mcp_call`, then `task_get` |

Use the live tool schema as the authority for arguments; agent hosts may prefix tool names.

## Synchronize before executing changed source

1. Inspect the source project's `macrun.toml`. `remote_root` names a directory on the worker, not the server. If no mapping exists, use a user-specified destination or ask for the missing destination before syncing into an existing worktree.
2. Call `sync_start` with an explicit server-side `workspace` when it differs from the MCP frontend's working directory. Save its `job_id` and poll `sync_get` until `status` is `succeeded`. Do not query a sync job with `task_get`.
3. Start the requested build/test/command using `exec_start` with the worker-side `cwd`. Choose commands from the project itself; Macrun does not choose an Xcode scheme or build system.

The worker uses `~/macrun-work` by default. One-shot sync without a configured `remote_root` returns an isolated `workspace_root`. Pass that and its `generation` to `exec_start`. Standalone commands with no `cwd` or `workspace_root` have their own `managed_workspace.path`. Use relative output paths or `$MACRUN_WORKSPACE` in commands. Use explicit locations for persistent projects and shared caches.

Use managed scratch for all temporary work. For a sequence of uploads, sync
and builds, create a Worker folder first with `workspace_scratch` (host
`worker`, action `create`, `keep: true`) or `macrun scratch --worker --keep`.
Use the returned path for uploads, `sync_start.workspace_root` and the build.
Take delivery of important artifacts and verify them before expiry, then
release your workspace immediately. Apply the same rule after failure or
cancellation, once the task has stopped and diagnostic artifacts are collected.
Unheld scratch normally expires after 24 idle hours. Retained scratch
(`keep`, `keep_workspace` or a new command workspace with declared
`outputs`) is marked pending after seven idle days and enters trash after
fourteen by default.

On the server host, use `macrun scratch --run 'COMMAND'` for extraction, reviews and local builds, including when launching over SSH. It sets the working directory and `MACRUN_WORKSPACE` and isolates the process home and temporary paths inside scratch. For a temporary file use `mktemp "$TMPDIR/probe.XXXXXXXX"`, which selects the private directory on macOS and Linux. Use `--keep` to retain the new folder or `--in PATH` to operate in a previously created one. `macrun download --keep REMOTE` prints a held server-host file path. Use the matching scratch removal command on each host after verifying the artifact. See [the CLI reference](references/cli.md).

Use `storage_report` or `macrun storage report` to check indexed usage. Use
`storage_clean` in the same MCP connection with the `path` returned by
`workspace_scratch` and the `host` passed when creating it. First omit
`confirm` to preview. After explicit approval,
repeat with the preview's `confirm` value to move the workspace to recoverable
trash. Worker targets must match the original `client_id` when multiple
workers are online. Use `macrun storage clean PATH` to preview eligible
inventory entries through the operator CLI. See [storage commands](references/cli.md#storage).

For SwiftPM commands on macOS, use `swift build --disable-sandbox --cache-path .build/macrun-cache --config-path .build/macrun-config --security-path .build/macrun-security` or the equivalent `swift test` command. macOS already applies Macrun's write restrictions to these processes.

There is no implicit synchronization before commands. Uncommitted source files are included. Deletions of previously managed files propagate; unrelated worker-generated files are retained. Use separate remote roots for distinct source projects. Default exclusions include `.git`, `.build`, `DerivedData`, `.macrun`, `target`; configure other caches and local environment files explicitly.

`sync --watch` is a separate foreground CLI process, not a server feature automatically enabled by deployment. New endpoints use filesystem notifications with interval-based coalescing and strict ten-minute reconciliation; watcher setup failure falls back to polling. It retries after failures and does not trigger builds. `sync --strict` / `sync_start(strict: true)` bypass hash caches. For stable input, pass the returned `workspace_root` and `generation` to `exec_start` (CLI: `--workspace-root` / `--generation`). Macrun operations lease overlapping paths through command completion; external editors are not covered. A conflicting operation returns `busy`. A failed sync can leave partial changes; wait for a successful sync before treating the mirror as current.

## Handle async tasks and uncertain delivery

- Generate a UUID `request_id` before each new `exec_start` or `mcp_call`. Record it with the arguments before sending. Use the returned `task_id` for subsequent queries; connections to additional servers namespace the original UUID to prevent collisions. After uncertain delivery, the original UUID remains queryable on that same client and server.
- For short tasks, `exec_start`/`mcp_call` may use `wait_ms` up to 1000. `task_get` supports a bounded wait up to 25000 ms and `include_result: false` for status-only queries; fetch the result when finished. The initial `accepted`/`running`/`awaiting_approval` response is not completion. Poll `task_get`; for long jobs use a reasonable interval (for example 1–3 seconds initially, then longer), bounded by the task deadline and user intent. Give progress updates rather than busy polling indefinitely.
- Logs combine stdout/stderr. Use returned `output.next_offset` for incremental reads; offsets count **bytes**, not characters. Each read is bounded, so continue until the available output is consumed.
- Inspect task `status`, command `result.exit_code`, and backend errors. A successful tool transport or CLI query is not proof the underlying job succeeded.
- After a lost submission response, query the original UUID. If delivery must be retried, reuse that UUID and identical arguments. A new UUID can duplicate a click, command or other effect. Conflicting parameters with the same UUID are rejected.
- Terminal task states include `succeeded`, `failed`, `cancelled`, `timed_out`, `unknown`, `denied`. Awaiting approval expires after 60 seconds. A denied task's `error.code` is `approval_rejected` when the local user refused it (do not resubmit without a new user instruction) or `approval_expired` when nobody answered in time (the user may be away; retry later or ask them, never loop). A desktop call refused before it starts returns `desktop_denied` when the user disabled that tool tier. `approved_by_rule` on a task means a temporary rule granted by the user let it skip the prompt. On `unknown`, inspect the actual files/process/UI before deciding whether a new operation is appropriate; do not automatically replay.
- Network loss does not cancel worker tasks or reset backend sessions. Worker restart marks unfinished tasks `unknown`; backend restart, cancellation or timeout can invalidate its session. Poll after reconnect rather than claiming the operation stopped.
- `task_cancel` requests cancellation; query again to confirm state. Command process groups are terminated. Shell stdin is closed, and child processes are cleaned up when the command finishes: do not use `command &` as a persistent-service installation method.

## Capture web pages on macOS

For single web-page screenshots in a managed macOS Worker, use the bundled [nonpersistent WebKit helper](scripts/webkit-shot.swift). For CDP batches or Chrome-specific rendering, use the [isolated Chrome launcher](scripts/chrome-shot.sh) directly on an authorized, trusted Mac. Follow the [screenshot guide](references/screenshots.md) for both paths.

## Use computer-use backends

1. Call `mcp_servers`, select the configured backend that fits the user's task, then `mcp_tools`. Follow pagination if returned and save the backend `session`.
2. Read the discovered tool schema. Call `mcp_call` with `server`, that `session`, exact `tool`, original `arguments`, and a new UUID `request_id`. Poll `task_get` to completion.
3. For a UI action, first obtain a current window state/screenshot and target identifiers. Use the backend's snapshot/element handles as required. The backend session is **not** a Cua window snapshot ID or Cua public session label.
4. After an action, obtain a fresh observation and verify the requested effect. “AXPress succeeded” or “input sent” alone is not an outcome. Do not blindly reuse stale elements after a new snapshot.
5. On a stale or invalid backend session, automatically call `mcp_tools` again and re-observe the UI before continuing. This is reconnecting the backend, not evidence that macOS permissions were revoked; do not ask the user to grant permissions unless the backend reports they are missing. Preserve existing windows and user work; do not kill unrelated apps to recover a session. Never automatically repeat an action whose outcome is unknown.

When using CuaDriver, choose the application or window from the user's task and the current app/window list; do not ask the user to assign it again when the target is clear. Current CuaDriver supports an implicit session, so a separate `start_session` and persistent capture-scope assignment are normally unnecessary. Use fresh window state to select the target for each action. If the target is ambiguous or macOS itself reports missing authorization, ask for the specific missing information or permission.

If a CuaDriver session has expired, Macrun can reconnect automatically for session creation and read-only observation. Read the `session` returned in the completed task's result and use it on subsequent calls. Input actions and screenshot-bound operations are not automatically replayed; rediscover and observe again when they report a stale session.

Backend calls execute serially per backend; desktop tool calls from different server connections also serialize on the same physical client. Macrun forwards original results rather than translating every backend into Cua-specific methods. Completed image blocks are surfaced by `task_get` to the agent; inspect those images when visual verification matters.

## Files and result delivery

- `file_*` paths refer to the worker. A worker `result_path` is not a local file on the agent host; use file tools or CLI download to read it. On the agent host, keep CLI downloads and temporary artifacts in the server work directory using `macrun scratch` or a downloaded scratch folder rather than `$HOME` or `/tmp`.
- `file_read` and `file_write` support up to 512 KiB per chunk. For binary data use base64; for downloads track offsets and version, and reject a mixed-version result. CLI upload/download negotiates checksummed binary streams with new peers (one task per transfer) and falls back to chunks with old peers. On an interrupted new-protocol upload, reuse the reported `--transfer-id` with the same source and destination to resume; never use a different ID to retry an uncertain command/UI action.
- `file_write` at offset zero truncates by default. For chunked uploads use a temporary destination and explicit offsets, then `file_move` after completion; moving replaces the destination.
- `file_image` reads an existing PNG/JPEG up to 8 MiB. It does not capture the screen. Capture through the backend first; prefer the returned MCP image over copying a base64 blob into prose.
- New task images are stored as separate task-scoped artifacts. The updated frontend fetches and caches their bytes, while returning normal MCP image content. A cached image is not a fresh observation. Raw `task.get` remains inline by default; `include_result: false` omits results and `artifact_refs: true` opts into references. Preserve task IDs; the saved result JSON may contain references rather than inline image data.

Report which host ran the work, the task/sync result, relevant exit codes and artifact locations, and what was actually observed. Distinguish build/test success from GUI success; do not claim screenshots, app behavior, reboot recovery or an end-to-end flow that was not checked.

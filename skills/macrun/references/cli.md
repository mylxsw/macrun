# CLI fallback and configuration

Run these commands on the host running `macrun serve`, not automatically on the worker or the agent's unrelated local machine. If the server is reached through SSH, use the user's configured alias. Do not embed private hostnames or credentials in this skill.

## Connection and workspace

`macrun --help` and `macrun <command> --help` describe the installed version. The default socket is `/tmp/macrun.sock`; use the deployment's actual socket via `--socket` or `MACRUN_SOCKET`. Global `--workspace` defaults to the current directory, which must exist.

```bash
# Replace example paths with the existing deployment configuration.
export MACRUN_SOCKET=/path/to/control.sock
macrun status
macrun --workspace /path/to/source sync
```

The server host work directory is `work_directory` in `macrun status`; the worker's separate directory is `worker.work_directory`. For a temporary build that spans multiple steps:

```bash
WORK=$(macrun scratch --worker --keep --name build)
macrun --workspace /absolute/source sync --workspace-root "$WORK"
macrun exec --workspace-root "$WORK" 'mkdir -p out && make'
# Poll macrun task TASK_ID and verify the build before downloading.
REPORT=$(macrun download --keep "$WORK/out/report.txt")
macrun scratch --in "$(dirname "$REPORT")" --run 'cat report.txt'
macrun scratch --worker --remove "$WORK"
macrun scratch --remove "$(dirname "$REPORT")"
```

Use `macrun scratch` for temporary work and release your workspace as soon as
the task stops and you verify the artifacts, including after failure or
cancellation. One-shot sync without `remote_root` returns its managed
`workspace_root`. `sync --watch` needs a fixed destination. A standalone
`exec` returns `managed_workspace.path`. `--output` or `--keep-workspace`
retains a newly allocated command workspace under the keep expiry policy.

`macrun scratch --run 'COMMAND'` runs in fresh server scratch and releases it
on success unless `--keep` was set. Failures print the retained path. Use
`mktemp "$TMPDIR/probe.XXXXXXXX"` to keep temporary files in the private
scratch tree. Use `scratch --list` and `scratch --worker --list` to inspect
either host. Unheld folders normally expire after 24 idle hours. By default,
held folders become pending after seven idle days and move to trash after
fourteen. Retrieve important artifacts before expiry.

## Storage

```bash
macrun storage report --limit 0
macrun --client WORKER_ID storage report --root /absolute/root --offset 0 --limit 50
macrun storage scan
macrun storage clean /absolute/entry/path
macrun storage clean /absolute/entry/path --confirm PREVIEW_VALUE
macrun storage trash
macrun storage restore TRASH_ID
macrun storage audit --limit 25
```

`report` reads the latest index and `scan` queues a refresh. Lifecycle
commands default to the server. For a worker, pass `--client WORKER_ID`
before `storage`. Use an absolute path from the report. A worker scratch
entry in the report is the marker directory one level above `work`. Use the
preview's `confirm` for an eligible entry after explicit approval.

For cleanup through MCP, create scratch with `workspace_scratch` and use the
same connection, host, path and worker target in `storage_clean`. Omit
`confirm` for a dry run. After approval, pass the returned `confirm` to
move that workspace into recoverable trash. CLI-created and automatically
allocated workspaces follow the CLI and retention workflow.

## Commands, files and backend discovery

```bash
# Generate a UUID, record it, then substitute it below.
macrun exec --request-id UUID --cwd project --timeout 3600 'pwd; uname -m'
macrun task UUID
macrun task UUID --offset 65536
macrun cancel UUID

macrun call file.read --args '{"path":"/Users/YOU/macrun-work/project/report.txt","offset":0,"length":65536,"text":true}'
macrun upload ./local-input.zip /Users/YOU/macrun-work/project/input.zip
macrun download /Users/YOU/macrun-work/project/report.txt ./local-report.txt
macrun download /Users/YOU/macrun-work/project/report.txt  # saved in a new managed scratch folder; prints its path

macrun call mcp.servers
macrun call mcp.tools --args '{"server":"BACKEND_NAME"}'
```

Upload sources are server-host paths read as given; remote paths belong to the worker. Download destinations are server-host paths confined to the server work directory: relative `LOCAL` paths resolve under that directory, absolute paths must already be inside it, and omitting `LOCAL` creates a managed scratch folder. Absolute destinations outside the server work directory are rejected (`path_denied`). Use `macrun scratch` for temporary extracted or review folders and remove them when the task is finished. CLI raw backend output is JSON and may contain base64. Prefer the MCP frontend for displaying images to a multimodal agent.

A backend call, after discovering its session and schema:

```bash
macrun call mcp.call --args '{"request_id":"UUID","server":"BACKEND_NAME","session":"DISCOVERED_SESSION","tool":"DISCOVERED_TOOL","arguments":{}}'
macrun task UUID
```

CLI generic operations use dotted names (`exec.start`, `task.get`, `mcp.tools`); MCP tool names use underscores (`exec_start`, `task_get`, `mcp_tools`). For sync and status prefer the named CLI commands rather than guessing a dotted operation from the MCP name.

## MCP registration shape

A stdio entry should execute the installed binary directly, with the actual socket. Include `--workspace /path/to/source` when the host does not start the MCP process in the intended project. Do not invoke a build command as the MCP entrypoint: build output would pollute the protocol stream.

```json
{
  "mcpServers": {
    "macrun": {
      "command": "/absolute/path/to/macrun",
      "args": ["--socket", "/path/to/control.sock", "--workspace", "/path/to/source", "mcp"]
    }
  }
}
```

This is an entry example, not a file to overwrite existing user configuration. Skill installation and MCP registration are separate: loading the skill does not install or start macrun. If tools are unavailable, check the installed binary, frontend configuration, socket and worker status before changing deployment.

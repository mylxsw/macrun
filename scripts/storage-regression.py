#!/usr/bin/env python3
"""Exercise storage lifecycle against disposable, loopback-only Macrun processes."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import tempfile
import time
import uuid


def until(label, check, timeout=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.2)
    raise AssertionError(f"timed out waiting for {label}")


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=12)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


class Mcp:
    def __init__(self, process):
        self.process = process
        self.sequence = 0
        assert "result" in self.rpc("initialize", protocolVersion="2025-03-26", capabilities={})

    def rpc(self, method, **params):
        self.sequence += 1
        request = dict(jsonrpc="2.0", id=self.sequence, method=method, params=params)
        self.process.stdin.write(json.dumps(request) + "\n")
        self.process.stdin.flush()
        ready, _, _ = select.select([self.process.stdout], [], [], 35)
        assert ready, f"no MCP reply to {method}"
        response = json.loads(self.process.stdout.readline())
        assert response["id"] == request["id"], response
        return response

    def tool(self, name, denied=None, **arguments):
        response = self.rpc("tools/call", name=name, arguments=arguments)
        if "error" in response:
            error = response["error"]["message"]
        else:
            result = response["result"]
            message = result["content"][0]["text"]
            if not result["isError"]:
                assert denied is None, f"{name} unexpectedly succeeded"
                return json.loads(message)
            error = message
        assert denied is not None and denied in error, f"{name}: {error}"


class Fixture:
    def __init__(self, binary, root, stack):
        self.binary = binary
        self.root = root
        self.stack = stack
        for directory in ("home", "tmp", "work", "external"):
            (root / directory).mkdir()
        self.env = {
            "PATH": os.environ.get("PATH", os.defpath),
            "HOME": str(root / "home"),
            "TMPDIR": str(root / "tmp"),
        }
        policy = '\n[storage.policy]\npressure_percent = 0\npressure_gib = 0\n'
        (root / "config.toml").write_text(
            f"[storage]\nwatch_roots = [{json.dumps(str(root / 'external'))}]\n" + policy
        )
        self.run("init", "--data", "sd")
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
            probe.bind(("127.0.0.1", 0))
            self.address = f"127.0.0.1:{probe.getsockname()[1]}"
        self.server = self.spawn(
            "server", "--socket", "s", "serve", "--listen", self.address,
            "--data", "sd", "--config", "config.toml",
        )
        until("server socket", lambda: (root / "s").exists())
        self.worker = self.start_worker()
        self.client = self.wait_for_worker()["client_id"]

    def run(self, *args):
        result = subprocess.run(
            [self.binary, *args], cwd=self.root, env=self.env,
            capture_output=True, text=True, timeout=35,
        )
        assert result.returncode == 0, f"{args[0]} exited {result.returncode}: {result.stderr}"
        return result.stdout

    def cli(self, *args, local=False):
        if local:
            return json.loads(self.run("--socket", "control/w", "storage", *args, "--local"))
        return json.loads(self.run("--socket", "s", *args))

    def spawn(self, label, *args, mcp=False):
        log = self.stack.enter_context((self.root / f"{label}.stderr").open("w"))
        process = self.stack.enter_context(subprocess.Popen(
            [self.binary, *args], cwd=self.root, env=self.env, text=True,
            stdin=subprocess.PIPE if mcp else subprocess.DEVNULL,
            stdout=subprocess.PIPE if mcp else subprocess.DEVNULL, stderr=log,
        ))
        self.stack.callback(stop, process)
        return process

    def start_worker(self):
        return self.spawn(
            "worker", "worker", "--server", self.address, "--cert", "sd/cert.der",
            "--token-file", "sd/token", "--data", "wd", "--work-directory",
            str(self.root / "work"), "--control-socket", "control/w", "--config", "config.toml",
        )

    def wait_for_worker(self):
        def registered():
            assert self.worker.poll() is None, (self.root / "worker.stderr").read_text()
            if (self.root / "control/w").exists():
                return next(iter(self.cli("status")["workers"]), None)

        return until("loopback worker registration and control socket", registered)

    def mcp(self, label):
        return Mcp(self.spawn(label, "--socket", "s", "--client", self.client, "mcp", mcp=True))

    def scan(self, root, expected_path):
        next_trigger = 0

        def listed():
            nonlocal next_trigger
            now = time.monotonic()
            if now >= next_trigger:
                self.cli("scan", local=True)
                next_trigger = now + 1
            report = self.cli("report", "--root", str(root), "--limit", "100", local=True)
            return any(
                entry["path"] == str(expected_path)
                for machine in report["machines"]
                for indexed in machine["roots"]
                for group in indexed["groups"]
                for entry in group["entries"]
            )

        until("workspace visible in worker inventory", listed)


def verify_cleanup(fixture, agent):
    tools = {tool["name"]: tool for tool in agent.rpc("tools/list")["result"]["tools"]}
    assert tools["storage_report"]["annotations"]["readOnlyHint"]
    assert tools["storage_clean"]["annotations"]["destructiveHint"]
    report = agent.tool("storage_report", limit=0)
    assert any(machine.get("client_id") == fixture.client for machine in report["machines"])
    for host in ("server", "worker"):
        workspace = Path(agent.tool("workspace_scratch", host=host, action="create", keep=True)["path"])
        sentinel = workspace / "output"
        sentinel.write_text("retain me until collected")
        preview = agent.tool("storage_clean", host=host, path=str(workspace))
        assert preview["dry_run"] and sentinel.exists()
        agent.tool("storage_clean", host=host, path=str(workspace), confirm="wrong",
                   denied="changed since the preview")
        assert sentinel.exists()
        moved = agent.tool("storage_clean", host=host, path=str(workspace), confirm=preview["confirm"])
        assert not moved["dry_run"] and not workspace.exists()
        trash_id = moved["item"]["id"]
        local = host == "worker"
        prefix = () if local else ("storage",)
        assert any(item["id"] == trash_id for item in fixture.cli(*prefix, "trash", local=local)["items"])
        assert fixture.cli(*prefix, "restore", trash_id, local=local)["result"] == "restored"
        assert sentinel.read_text() == "retain me until collected"
        preview = agent.tool("storage_clean", host=host, path=str(workspace))
        agent.tool("storage_clean", host=host, path=str(workspace), confirm=preview["confirm"])
        audit = fixture.cli(*prefix, "audit", local=local)["entries"]
        events = [row for row in audit if row["path"] == moved["item"]["path"]]
        assert [row["action"] for row in events] == ["trash", "restore", "trash"]
        assert events[0]["actor"] == "mcp" and events[0]["rule"] == "agent_scratch"
        print(f"success and restore [{host}]: dry-run, trash, content restored, audit trash/restore/trash",
              flush=True)


def verify_denials(fixture, agent, other):
    root = fixture.root
    owned = Path(agent.tool("workspace_scratch", host="worker", action="create")["path"])
    foreign = Path(other.tool("workspace_scratch", host="worker", action="create")["path"])
    unowned = Path(fixture.run("--socket", "s", "scratch", "--worker", "--name", "operator").strip())
    unmanaged = root / "work" / "unmanaged"
    unmanaged.mkdir()
    external = root / "external"
    criteria = dict(host="worker", path=str(owned))
    preview = agent.tool("storage_clean", **criteria)
    foreign_marker = foreign.parent / ".macrun-scratch.json"
    original_marker = foreign_marker.read_text()
    copied = json.loads((owned.parent / ".macrun-scratch.json").read_text())
    copied["id"] = foreign.parent.name
    foreign_marker.write_text(json.dumps(copied))
    agent.tool("storage_clean", host="worker", path=str(foreign), denied="not created by this MCP session")
    foreign_marker.write_text(original_marker)
    for denied_path in (foreign, unowned):
        agent.tool("storage_clean", host="worker", path=str(denied_path), confirm=preview["confirm"],
                   denied="not created by this MCP session")
    for denied_path in (external, unmanaged, owned / "nested"):
        agent.tool("storage_clean", host="worker", path=str(denied_path),
                   denied="outside managed scratch storage")
    other.tool("storage_clean", **criteria, denied="not created by this MCP session")
    agent.tool("storage_clean", **criteria, scratch_owner=str(uuid.uuid4()), denied="invalid scratch")
    agent.tool("workspace_scratch", host="worker", action="remove", path=str(foreign),
               denied="use storage_clean")
    fixture.cli("pin", str(owned.parent), local=True)
    agent.tool("storage_clean", **criteria, confirm=preview["confirm"], denied="pinned")
    fixture.cli("pin", str(owned.parent), "--unpin", local=True)
    changed = owned / "changed"
    changed.touch()
    future = time.time() + 1
    os.utime(changed, (future, future))
    agent.tool("storage_clean", **criteria, confirm=preview["confirm"], denied="changed since the preview")
    assert all(path.exists() for path in (owned, foreign, unowned, external, unmanaged))
    print("failure: foreign session, copied marker, operator scratch, unmanaged, external, nested, "
          "owner override, legacy MCP removal, pinned and stale preview refused", flush=True)
    return owned


def verify_cancel_and_restart(fixture, agent, owned):
    def exec_start(command):
        return agent.tool("exec_start", command=command, workspace_root=str(owned),
                          request_id=str(uuid.uuid4()), timeout_seconds=120)["task_id"]

    def status(task, expected):
        result = fixture.cli("task", task)
        return result if result["status"] == expected else None

    failed = exec_start("exit 7")
    failed_result = until("command failure", lambda: status(failed, "failed"))
    assert failed_result["result"]["exit_code"] == 7
    task = exec_start("touch running; while :; do sleep 1; done")
    until("running task's scratch file", lambda: (owned / "running").exists())
    criteria = dict(host="worker", path=str(owned))
    agent.tool("storage_clean", **criteria, denied="in use")
    original = (owned.parent / ".macrun-scratch.json").read_text()
    agent.tool("task_cancel", task_id=task)
    until("task cancellation", lambda: status(task, "cancelled"))
    assert (owned / "running").exists()
    assert (owned.parent / ".macrun-scratch.json").read_text() == original
    print("cancel: active workspace protected, cancelled task and ownership marker verified", flush=True)

    fixture.scan(fixture.root / "work", owned.parent)
    stop(fixture.worker)
    until("worker deregistration", lambda: not fixture.cli("status")["workers"])
    fixture.worker = fixture.start_worker()
    assert fixture.wait_for_worker()["client_id"] == fixture.client
    fixture.scan(fixture.root / "work", owned.parent)
    assert status(task, "cancelled") and status(failed, "failed")
    assert (owned.parent / ".macrun-scratch.json").read_text() == original
    preview = agent.tool("storage_clean", **criteria)
    agent.tool("storage_clean", **criteria, confirm=preview["confirm"])
    assert not owned.exists()
    print("restart: same worker identity, indexed workspace, terminal tasks and MCP ownership verified",
          flush=True)


def verify_pressure(fixture):
    candidate = Path(fixture.run("--socket", "s", "scratch", "--worker").strip()).parent
    marker = candidate / ".macrun-scratch.json"
    metadata = json.loads(marker.read_text())
    old = time.time() - 7200
    metadata["created_at"] = int(old * 1000)
    marker.write_text(json.dumps(metadata))
    (candidate / "work" / "blocks").write_bytes(b"storage pressure fixture" * 1024)
    for path in [*candidate.rglob("*"), candidate]:
        os.utime(path, (old, old))
    fixture.scan(fixture.root / "work", candidate)
    fixture.cli("policy", "--set", '{"pressure_gib":1000000}', local=True)
    log = fixture.root / "wd" / "worker.log"

    def pressure_event(active):
        if log.exists():
            for line in log.read_text().splitlines():
                if '"storage_disk_pressure"' in line and f'"active":{str(active).lower()}' in line:
                    return True
        return False

    until("disk pressure staging", lambda: not candidate.exists(), timeout=75)
    fixture.cli("policy", "--set", '{"pressure_gib":0}', local=True)
    items = fixture.cli("trash", local=True)["items"]
    assert any(item["path"] == str(candidate) and item["rule"] == "disk_pressure" for item in items)
    assert pressure_event(True)
    assert (fixture.root / "work" / "unmanaged").exists()
    print("anomaly: simulated pressure staged managed scratch and preserved unmanaged data", flush=True)
    until("disk pressure recovery event", lambda: pressure_event(False), timeout=75)
    print("recovery: next maintenance logged pressure inactive after thresholds were cleared", flush=True)


def main():
    repo = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=repo / "target/debug/macrun")
    parser.add_argument("--work-dir", type=Path, default=repo,
                        help="existing parent directory for the disposable fixture")
    args = parser.parse_args()
    binary = args.bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix=".storage-e2e-", dir=args.work_dir.resolve()) as tmp:
        root = Path(tmp).resolve()
        print(f"isolated fixture: {root}", flush=True)
        with ExitStack() as stack:
            fixture = Fixture(binary, root, stack)
            agent, other = fixture.mcp("agent"), fixture.mcp("other")
            verify_cleanup(fixture, agent)
            owned = verify_denials(fixture, agent, other)
            verify_cancel_and_restart(fixture, agent, owned)
            verify_pressure(fixture)
    assert not root.exists()
    print("storage regression passed; isolated processes and directory removed")


if __name__ == "__main__":
    main()

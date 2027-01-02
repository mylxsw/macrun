use serde_json::{Value, json};
use std::{
    fs,
    net::UdpSocket,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
};

fn command(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_macrun"));
    cmd.current_dir(root)
        .env_remove("MACRUN_CLIENT")
        .env_remove("MACRUN_SOCKET")
        .args(args)
        .kill_on_drop(true);
    cmd
}

async fn call(root: &Path, args: &[&str]) -> Value {
    let output = command(root, args).output().await.unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn until<T, F, Fut>(phase: &str, timeout: Duration, mut claim: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    tokio::time::timeout(timeout, async {
        loop {
            if let Some(value) = claim().await {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {phase}"))
}

fn find_root<'a>(report: &'a Value, role: &str) -> &'a Value {
    report["machines"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["roots"].as_array().unwrap())
        .find(|r| r["role"] == role)
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reports_use_index_over_server_worker_local_cli_and_mcp() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let task_count: u64 =
        std::env::var("MACRUN_STORAGE_TEST_TASKS").map_or(1_200, |value| value.parse().unwrap());
    fs::create_dir_all(root.join("worker/tasks")).unwrap();
    fs::create_dir_all(root.join("desktop/recovered/old")).unwrap();
    fs::create_dir_all(root.join("work/busy-project")).unwrap();
    fs::create_dir_all(root.join("work/concurrent-project")).unwrap();
    fs::create_dir(root.join("external")).unwrap();
    fs::write(root.join("external/file"), "public metadata only").unwrap();
    fs::write(root.join("desktop/recovered/old/file"), "archived").unwrap();
    let config = format!(
        "[storage]\nwatch_roots = [{}]\n",
        json!(root.join("external"))
    );
    fs::write(root.join("server.toml"), &config).unwrap();
    fs::write(root.join("worker.toml"), &config).unwrap();
    for i in 0..task_count {
        let id = uuid::Uuid::from_u128(u128::from(i) + 1).to_string();
        let path = root.join("worker/tasks").join(&id);
        fs::create_dir(&path).unwrap();
        fs::write(
            path.join("result.json"),
            json!({
                "task_id":id,"kind":"exec.start","status":"succeeded",
                "started_at":macrun::model::now(),"ended_at":macrun::model::now()
            })
            .to_string(),
        )
        .unwrap();
    }
    let output = command(&root, &["init", "--data", "server"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let port = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut server = command(
        &root,
        &[
            "--socket",
            "s",
            "serve",
            "--listen",
            &port.to_string(),
            "--data",
            "server",
            "--config",
            "server.toml",
        ],
    )
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
    until("server socket", Duration::from_secs(10), || async {
        root.join("s").exists().then_some(())
    })
    .await;
    let mut worker = command(
        &root,
        &[
            "worker",
            "--server",
            &port.to_string(),
            "--cert",
            "server/cert.der",
            "--token-file",
            "server/token",
            "--data",
            "worker",
            "--work-directory",
            root.join("work").to_str().unwrap(),
            "--control-socket",
            "control/s",
            "--desktop-data",
            "desktop",
            "--config",
            "worker.toml",
        ],
    )
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
    let startup = Instant::now();
    let status = until("worker registration", Duration::from_secs(120), || async {
        let status = call(&root, &["--socket", "s", "status"]).await;
        (status["connected"] == true).then_some(status)
    })
    .await;
    eprintln!(
        "isolated worker registration_ms={}",
        startup.elapsed().as_millis()
    );
    let client = status["workers"][0]["client_id"].as_str().unwrap();
    let report = until("initial index", Duration::from_secs(120), || async {
        let report = call(&root, &["--socket", "s", "storage", "report"]).await;
        let all_indexed = report["machines"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["index"]["indexed_at"].is_number() && r["scan"]["running"] == false);
        (report["machines"].as_array().unwrap().len() == 2 && all_indexed).then_some(report)
    })
    .await;
    let worker_count = find_root(&report, "worker_data")["entry_count"]
        .as_u64()
        .unwrap();
    assert!((task_count..=task_count + 20).contains(&worker_count));
    assert_eq!(
        find_root(&report, "desktop_data")["categories"]["managed"]["file_count"],
        1
    );
    assert_eq!(
        find_root(&report, "external")["categories"]["external"]["file_count"],
        1
    );
    let local = call(
        &root,
        &["--socket", "control/s", "storage", "report", "--local"],
    )
    .await;
    assert_eq!(
        find_root(&local, "worker_data")["usage"],
        find_root(&report, "worker_data")["usage"]
    );
    let entries = find_root(&report, "worker_work")["groups"]
        .as_array()
        .unwrap();
    let unmanaged = entries
        .iter()
        .flat_map(|group| group["entries"].as_array().unwrap())
        .find(|entry| entry["project"] == "busy-project")
        .unwrap();
    assert_eq!(unmanaged["state"], "unmanaged");
    assert_eq!(unmanaged["cleanable"], false);
    assert_eq!(unmanaged["reason"], "unmanaged_project");

    let mut timings = Vec::new();
    for _ in 0..8 {
        let start = Instant::now();
        let result = call(&root, &["--socket", "s", "storage", "report"]).await;
        timings.push(start.elapsed().as_micros());
        assert_eq!(
            result["machines"][1]["index"]["indexed_at"],
            report["machines"][1]["index"]["indexed_at"]
        );
    }

    let task = call(
        &root,
        &[
            "--socket",
            "s",
            "exec",
            "--cwd",
            "busy-project",
            "--timeout",
            "120",
            "touch started; while [ -e started ] && [ ! -e release ]; do sleep .05; done; echo done",
        ],
    )
    .await;
    until("running command", Duration::from_secs(10), || async {
        root.join("work/busy-project/started")
            .exists()
            .then_some(())
    })
    .await;
    let start = Instant::now();
    let queued = call(
        &root,
        &["--socket", "s", "--client", client, "storage", "scan"],
    )
    .await;
    let trigger = start.elapsed();
    assert!(
        queued["machines"][0]["scan_requested"] == true
            || queued["machines"][0]["scan"]["running"] == true
    );
    let live = call(
        &root,
        &["--socket", "control/s", "storage", "report", "--local"],
    )
    .await;
    assert_eq!(live["machines"][0]["scan"]["running"], true);
    let concurrent_start = Instant::now();
    let other = call(
        &root,
        &[
            "--socket",
            "s",
            "exec",
            "--cwd",
            "concurrent-project",
            "touch completed",
        ],
    )
    .await;
    until(
        "concurrent command execution",
        Duration::from_secs(10),
        || async {
            root.join("work/concurrent-project/completed")
                .exists()
                .then_some(())
        },
    )
    .await;
    let concurrent_elapsed = concurrent_start.elapsed();
    let still_scanning = call(
        &root,
        &["--socket", "control/s", "storage", "report", "--local"],
    )
    .await;
    assert_eq!(still_scanning["machines"][0]["scan"]["running"], true);
    let scanned = until("refreshed index", Duration::from_secs(120), || async {
        let result = call(
            &root,
            &["--socket", "control/s", "storage", "report", "--local"],
        )
        .await;
        let node = &result["machines"][0];
        (node["scan"]["running"] == false
            && node["index"]["indexed_at"].as_u64()
                > local["machines"][0]["index"]["indexed_at"].as_u64())
        .then_some(result)
    })
    .await;
    assert!(
        find_root(&scanned, "worker_work")["skipped_active"]
            .as_u64()
            .unwrap()
            > 0
    );
    fs::write(root.join("work/busy-project/release"), "").unwrap();
    let wait_for_task = |task: Value| {
        let root = &root;
        async move {
            until("command completion", Duration::from_secs(45), || async {
                let args = json!({"task_id":task["task_id"],"wait_ms":1000}).to_string();
                let result = call(
                    root,
                    &["--socket", "s", "call", "task.wait", "--args", &args],
                )
                .await;
                (!macrun::history::active(&result)).then_some(result)
            })
            .await
        }
    };
    let finished = wait_for_task(task).await;
    let concurrent = wait_for_task(other).await;
    assert_eq!(finished["status"], "succeeded");
    assert_eq!(concurrent["status"], "succeeded");
    eprintln!(
        "tasks={task_count} report_us={timings:?} scan_trigger_us={} concurrent_execution_us={} active_task={} concurrent_task={}",
        trigger.as_micros(),
        concurrent_elapsed.as_micros(),
        finished["status"],
        concurrent["status"]
    );
    if task_count == 22_180 {
        assert!(timings.iter().all(|time| *time < 200_000));
    }

    let mut mcp = command(&root, &["--socket", "s", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut stdout = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"storage_report","arguments":{"limit":0}}}),
    ];
    let mut responses = Vec::<Value>::new();
    for request in requests {
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let line = tokio::time::timeout(Duration::from_secs(10), stdout.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("MCP response before EOF");
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], request["id"]);
        assert!(reply.get("error").is_none(), "{reply}");
        responses.push(reply);
    }
    drop(stdin);
    assert!(mcp.wait().await.unwrap().success());
    let tool = responses[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "storage_report")
        .unwrap();
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    let result = &responses[2]["result"];
    assert_ne!(result["isError"], true);
    let payload: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(find_root(&payload, "worker_data")["usage"]["physical_bytes"].is_number());
    worker.kill().await.unwrap();
    server.kill().await.unwrap();
}

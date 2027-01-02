//! Private, same-user worker control. No control mutations are exposed over QUIC.
use crate::{engine::Engine, model::now, wire};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::watch,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectionState {
    #[serde(skip)]
    pub(crate) fleet: Option<FleetReader>,
    pub state: String,
    pub server: String,
    pub since: u64,
    pub rtt_ms: Option<u64>,
    pub error: Option<String>,
    pub checks: Value,
}
impl ConnectionState {
    pub fn initial(server: String) -> Self {
        Self {
            fleet: None,
            state: "connecting".into(),
            server,
            since: now(),
            rtt_ms: None,
            error: None,
            checks: json!({"transport":false,"certificate":false,"authentication":false,"protocol":false}),
        }
    }
}
pub async fn request(socket: &Path, action: &str, args: Value) -> Result<Value> {
    let timeout = if action == "shutdown" { 30 } else { 15 };
    tokio::time::timeout(Duration::from_secs(timeout), async {
        let mut stream = UnixStream::connect(socket).await?;
        wire::send(&mut stream, &json!({"action":action,"args":args})).await?;
        let v: Value = wire::recv(&mut stream).await?;
        // Control failures use an error string; task records have a structured
        // error describing their completed execution, which is valid detail data.
        if let Some(error) = v.get("error").and_then(Value::as_str) {
            bail!("{error}");
        }
        Ok(v)
    })
    .await?
}
#[derive(Clone)]
pub struct LocalConnection {
    pub id: String,
    pub name: String,
    pub engine: Arc<Engine>,
    pub connection: watch::Receiver<ConnectionState>,
}
pub async fn serve(
    socket: PathBuf,
    engine: Arc<Engine>,
    connection: watch::Receiver<ConnectionState>,
    shutdown: CancellationToken,
) -> Result<()> {
    let name = connection.borrow().server.clone();
    serve_connections(
        socket,
        vec![LocalConnection {
            id: "primary".into(),
            name,
            engine,
            connection: connection.clone(),
        }],
        shutdown,
    )
    .await
}
pub async fn serve_connections(
    socket: PathBuf,
    connections: Vec<LocalConnection>,
    shutdown: CancellationToken,
) -> Result<()> {
    serve_connections_with_inventory(socket, connections, shutdown, None).await
}

pub(crate) async fn serve_connections_with_inventory(
    socket: PathBuf,
    connections: Vec<LocalConnection>,
    shutdown: CancellationToken,
    inventory: Option<Arc<crate::storage::Inventory>>,
) -> Result<()> {
    anyhow::ensure!(!connections.is_empty(), "no connections");
    let connections = Arc::new(connections);
    let parent = socket
        .parent()
        .ok_or_else(|| anyhow::anyhow!("socket needs parent directory"))?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let meta = std::fs::symlink_metadata(parent)?;
    if meta.file_type().is_symlink() {
        bail!("control directory cannot be a symlink");
    }
    if meta.uid() != unsafe { libc::geteuid() } || meta.permissions().mode() & 0o077 != 0 {
        bail!("control socket requires a dedicated, user-owned 0700 directory");
    }
    let _socket_lock = wire::lock(parent)?;
    if let Ok(meta) = std::fs::symlink_metadata(&socket) {
        if !meta.file_type().is_socket() {
            bail!("control path exists and is not a socket");
        }
        if UnixStream::connect(&socket).await.is_ok() {
            bail!("control socket is already in use");
        }
        std::fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    loop {
        tokio::select! {
            _=shutdown.cancelled()=>break,
            accepted=listener.accept()=>{
                let (stream,_) = accepted?;
                if stream.peer_cred()?.uid() != unsafe { libc::geteuid() } { continue; }
                let c=connections.clone(); let s=shutdown.clone(); let inventory=inventory.clone();
                tokio::spawn(async move { let _=handle(stream,c,s,inventory).await; });
            }
        }
    }
    let _ = std::fs::remove_file(socket);
    Ok(())
}
async fn snapshot(connections: &[LocalConnection]) -> Result<Value> {
    let mut all = Vec::new();
    for c in connections {
        let mut v = c.engine.local_snapshot().await?;
        v["connection"] = json!(c.connection.borrow().clone());
        all.push(v);
    }
    let mut value = all[0].clone();
    value["connections"]=json!(connections.iter().zip(&all).map(|(c,v)|json!({"id":c.id,"name":c.name,"connection":v["connection"],"policy":v["policy"]})).collect::<Vec<_>>());
    if connections.len() == 1 {
        return Ok(value);
    }
    for field in ["tasks", "backends", "workspaces", "allow_rules"] {
        let mut rows = Vec::new();
        for (c, v) in connections.iter().zip(&all) {
            for row in v[field].as_array().into_iter().flatten() {
                let mut row = row.clone();
                row["connection_id"] = json!(c.id);
                row["connection_name"] = json!(c.name);
                if field == "backends" {
                    row["backend_name"] = row["name"].clone();
                    row["display_name"] = json!(format!(
                        "{} · {}",
                        row["name"].as_str().unwrap_or(""),
                        c.name
                    ));
                    row["name"] =
                        json!(format!("{}::{}", c.id, row["name"].as_str().unwrap_or("")));
                }
                if field == "allow_rules" {
                    row["id"] = json!(format!("{}::{}", c.id, row["id"].as_str().unwrap_or("")));
                }
                rows.push(row);
            }
        }
        if field == "tasks" {
            sort_tasks(&mut rows);
            rows = rows
                .into_iter()
                .enumerate()
                .filter(|(i, row)| *i < 200 || crate::history::active(row))
                .map(|(_, row)| row)
                .collect();
        }
        value[field] = json!(rows);
    }
    let mut storage = json!({});
    for field in [
        "task_bytes",
        "workspace_bytes",
        "limit_bytes",
        "reclaimed_bytes",
        "errors",
        "removed",
        "workspaces_removed",
    ] {
        storage[field] = json!(
            all.iter()
                .map(|v| v["storage"][field].as_u64().unwrap_or(0))
                .sum::<u64>()
        );
    }
    storage["scanned_at"] = json!(
        all.iter()
            .filter_map(|v| v["storage"]["scanned_at"].as_u64())
            .min()
    );
    storage["over_limit"] = json!(all.iter().any(|v| v["storage"]["over_limit"] == true));
    value["storage"] = storage;
    for field in ["total_tasks", "active_count"] {
        value[field] = json!(
            all.iter()
                .map(|v| v[field].as_u64().unwrap_or(0))
                .sum::<u64>()
        );
    }
    let mut summary = serde_json::Map::new();
    for v in &all {
        if let Some(counts) = v["today_summary"].as_object() {
            for (k, n) in counts {
                let count =
                    summary.get(k).and_then(Value::as_u64).unwrap_or(0) + n.as_u64().unwrap_or(0);
                summary.insert(k.clone(), json!(count));
            }
        }
    }
    value["today_summary"] = json!(summary);
    value["policy"]["paused"] = json!(all.iter().all(|v| v["policy"]["paused"] == true));
    value["policy"]["desktop_enabled"] =
        json!(all.iter().all(|v| v["policy"]["desktop_enabled"] == true));
    let connected = all
        .iter()
        .filter(|v| v["connection"]["state"] == "connected")
        .count();
    value["connection"] = all
        .iter()
        .find(|v| v["connection"]["state"] == "connected")
        .unwrap_or(&all[0])["connection"]
        .clone();
    value["connection"]["server"] = json!(format!("{connected}/{} 台服务器在线", all.len()));
    Ok(value)
}
fn sort_tasks(rows: &mut [Value]) {
    rows.sort_by(|a, b| {
        (
            b["started_at"].as_u64().unwrap_or(0),
            b["task_id"].as_str().unwrap_or(""),
        )
            .cmp(&(
                a["started_at"].as_u64().unwrap_or(0),
                a["task_id"].as_str().unwrap_or(""),
            ))
    });
}
async fn task_page(connections: &[LocalConnection], mut args: Value) -> Result<Value> {
    let filter = args
        .as_object_mut()
        .and_then(|v| v.remove("connection_id"))
        .and_then(|v| v.as_str().map(str::to_owned));
    let limit = args["limit"].as_u64().unwrap_or(50).clamp(1, 100) as usize;
    let mut rows = Vec::new();
    let mut total = 0;
    let mut filtered = 0;
    let mut more = false;
    let mut counts = serde_json::Map::new();
    let mut matched = false;
    for c in connections {
        if filter.as_ref().is_some_and(|id| id != &c.id) {
            continue;
        }
        matched = true;
        let page = c.engine.local_task_list(args.clone()).await?;
        total += page["total"].as_u64().unwrap_or(0);
        filtered += page["filtered_total"].as_u64().unwrap_or(0);
        more |= !page["next_cursor"].is_null();
        if let Some(values) = page["counts"].as_object() {
            for (k, v) in values {
                let n =
                    counts.get(k).and_then(Value::as_u64).unwrap_or(0) + v.as_u64().unwrap_or(0);
                counts.insert(k.clone(), json!(n));
            }
        }
        for row in page["tasks"].as_array().into_iter().flatten() {
            let mut row = row.clone();
            row["connection_id"] = json!(c.id);
            row["connection_name"] = json!(c.name);
            rows.push(row);
        }
    }
    anyhow::ensure!(matched, "unknown connection");
    sort_tasks(&mut rows);
    more |= rows.len() > limit;
    rows.truncate(limit);
    let cursor = if more {
        rows.last()
            .map(|t| json!({"started_at":t["started_at"],"task_id":t["task_id"]}))
    } else {
        None
    };
    Ok(
        json!({"tasks":rows,"total":total,"filtered_total":filtered,"counts":counts,"next_cursor":cursor}),
    )
}
async fn handle(
    mut stream: UnixStream,
    connections: Arc<Vec<LocalConnection>>,
    shutdown: CancellationToken,
    inventory: Option<Arc<crate::storage::Inventory>>,
) -> Result<()> {
    let req: Value =
        tokio::time::timeout(Duration::from_secs(5), wire::recv(&mut stream)).await??;

    if req["action"] == "subscribe" {
        let mut changes = connections[0].engine.subscribe();
        let mut connection = connections[0].connection.clone();
        let mut tick = tokio::time::interval(Duration::from_millis(750));
        loop {
            tokio::select! {
                _=shutdown.cancelled()=>break,
                _=tick.tick()=>{},
                r=changes.changed()=>{r?;},
                r=connection.changed()=>{r?;},
            }
            let v = snapshot(&connections).await?;
            tokio::time::timeout(Duration::from_secs(3), wire::send(&mut stream, &v)).await??;
        }
        return Ok(());
    }
    let action = req["action"].as_str().unwrap_or("");
    let r = if action == "storage.fleet" {
        fleet_report(&connections, &req["args"]).await
    } else if matches!(action, "storage.report" | "storage.scan") {
        match inventory {
            Some(inventory) => inventory.reply(action, req["args"].clone(), None),
            None => Err(anyhow::anyhow!("storage inventory unavailable")),
        }
    } else if crate::storage::lifecycle::supported(action) {
        match inventory {
            Some(inventory) => {
                let engines: Vec<_> = connections.iter().map(|c| c.engine.clone()).collect();
                crate::worker::storage_operation(
                    inventory,
                    &engines,
                    action,
                    req["args"].clone(),
                    None,
                )
                .await
            }
            None => Err(anyhow::anyhow!("storage inventory unavailable")),
        }
    } else {
        dispatch(&connections, action, req["args"].clone(), &shutdown).await
    };
    let reply = r.unwrap_or_else(|e| json!({"error":e.to_string()}));
    wire::send(&mut stream, &reply).await?;
    Ok(())
}

#[derive(Clone)]
pub(crate) struct FleetReader(pub crate::transport::Connection);

impl std::fmt::Debug for FleetReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FleetReader")
    }
}

async fn fleet_report(connections: &[LocalConnection], args: &Value) -> Result<Value> {
    let id = crate::files::string(args, "connection_id")?;
    let connection = connections
        .iter()
        .find(|c| c.id == id)
        .ok_or_else(|| anyhow::anyhow!("server_offline"))?;
    let state = connection.connection.borrow().clone();
    anyhow::ensure!(state.state == "connected", "server_offline");
    let reader = state
        .fleet
        .ok_or_else(|| anyhow::anyhow!("fleet_unsupported"))?;
    let read: crate::storage::fleet::Read = serde_json::from_value(args["read"].clone())?;
    tokio::time::timeout(Duration::from_secs(9), async {
        let (mut out, mut input) = reader.0.open_bi().await?;
        wire::send(&mut out, &read).await?;
        out.finish()?;
        wire::recv(&mut input).await
    })
    .await?
}

async fn dispatch(
    connections: &[LocalConnection],
    action: &str,
    mut args: Value,
    shutdown: &CancellationToken,
) -> Result<Value> {
    if action == "snapshot" {
        return snapshot(connections).await;
    }
    if action == "task_list" {
        return task_page(connections, args).await;
    }
    if action.starts_with("metrics_") {
        return crate::metrics::query(
            connections
                .iter()
                .map(|c| crate::metrics::Profile {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    data: c.engine.metrics_data(),
                })
                .collect(),
            action,
            args,
        )
        .await;
    }
    let mut selected = args
        .as_object_mut()
        .and_then(|v| v.remove("connection_id"))
        .and_then(|v| v.as_str().map(str::to_owned));
    let field = if action == "revoke_rule" {
        "rule_id"
    } else {
        "server"
    };
    if let Some(value) = args[field].as_str()
        && let Some((id, name)) = value.split_once("::")
        && connections.iter().any(|c| c.id == id)
    {
        selected = Some(id.to_owned());
        args[field] = json!(name);
    }
    if selected.is_none()
        && let Some(task) = args["task_id"].as_str()
    {
        selected = connections
            .iter()
            .find(|c| c.engine.owns_task(task))
            .map(|c| c.id.clone());
        anyhow::ensure!(selected.is_some(), "task not found");
    }
    let global = matches!(
        action,
        "pause" | "desktop" | "stop_all" | "safety" | "yield" | "shutdown" | "prune"
    );
    let targets: Vec<_> = connections
        .iter()
        .filter(|c| {
            selected
                .as_ref()
                .map_or(global || c.id == connections[0].id, |id| id == &c.id)
        })
        .collect();
    anyhow::ensure!(!targets.is_empty(), "unknown connection");
    if action == "shutdown" && args["only_if_idle"] == true {
        // Reserve every profile before changing any policy. A busy profile releases
        // the earlier reservations without stopping tasks or changing their settings.
        let mut guards = Vec::new();
        for c in &targets {
            guards.push(c.engine.reserve_idle_shutdown().await?);
        }
        for guard in &guards {
            guard.commit().await;
        }
        drop(guards);
    }
    if action == "shutdown" {
        for connection in &targets {
            connection.engine.stop_admission().await;
        }
        let results =
            futures_util::future::join_all(targets.iter().map(|c| c.engine.shutdown())).await;
        shutdown.cancel();
        for result in results {
            result?;
        }
        return Ok(json!({"stopped":true}));
    }
    let mut result = json!({});
    let mut errors = Vec::new();
    let mut prune_results = Vec::new();
    for c in targets {
        match dispatch_one(&c.engine, action, &args).await {
            Ok(value) => {
                result = value;
                result["connection_id"] = json!(c.id);
                result["connection_name"] = json!(c.name);
                if action == "prune" {
                    prune_results.push(result.clone());
                }
            }
            Err(e) => errors.push(format!("{}: {e}", c.name)),
        }
    }
    anyhow::ensure!(errors.is_empty(), "{}", errors.join("; "));
    if action == "prune" {
        for field in [
            "removed",
            "workspaces_removed",
            "reclaimed_bytes",
            "transfers_removed",
            "metrics_attempts_removed",
        ] {
            result[field] = json!(
                prune_results
                    .iter()
                    .map(|v| v[field].as_u64().unwrap_or(0))
                    .sum::<u64>()
            );
        }
        result["profiles"] = json!(prune_results);
    }
    Ok(result)
}
async fn dispatch_one(engine: &Arc<Engine>, action: &str, a: &Value) -> Result<Value> {
    match action {
        "self_test" => engine.self_test().await,
        "prune" => engine.prune_history().await,
        "observe" => engine.observe_locally(a.clone()).await,
        "safety" => engine.set_safety(serde_json::from_value(a.clone())?).await,
        "approve" => {
            engine
                .approve_scoped(
                    crate::files::string(a, "task_id")?,
                    a["allow"]
                        .as_bool()
                        .ok_or_else(|| anyhow::anyhow!("allow required"))?,
                    a["scope"].as_str().unwrap_or("once"),
                )
                .await
        }
        "revoke_rule" => {
            engine
                .revoke_rule(crate::files::string(a, "rule_id")?)
                .await
        }
        "yield" => engine.yield_desktop().await,
        "restart_backend" => {
            engine
                .restart_backend(crate::files::string(a, "server")?)
                .await
        }
        "task_detail" => engine.handle("task.get", a.clone()).await,
        "task_storage" => {
            engine
                .local_task_storage(crate::files::string(a, "task_id")?, false)
                .await
        }
        "task_delete" => {
            engine
                .local_task_storage(crate::files::string(a, "task_id")?, true)
                .await
        }
        "pause" => {
            engine
                .set_policy(
                    Some(
                        a["paused"]
                            .as_bool()
                            .ok_or_else(|| anyhow::anyhow!("paused must be boolean"))?,
                    ),
                    None,
                    false,
                )
                .await
        }
        "desktop" => {
            engine
                .set_policy(
                    None,
                    Some(
                        a["enabled"]
                            .as_bool()
                            .ok_or_else(|| anyhow::anyhow!("enabled must be boolean"))?,
                    ),
                    false,
                )
                .await
        }
        "stop_all" => engine.set_policy(None, None, true).await,
        "cancel" => engine.handle("task.cancel", a.clone()).await,
        "tools" => engine.handle("mcp.tools", a.clone()).await,
        _ => bail!("unsupported local action"),
    }
}

#[cfg(test)]
mod multi_tests {
    use super::*;
    #[tokio::test]
    async fn cleanup_and_usage_aggregate_all_profiles() {
        let root = tempfile::tempdir().unwrap();
        let mut connections = Vec::new();
        for source in ["primary", "secondary"] {
            let data = root.path().join(source);
            let engine =
                Engine::open(data.clone(), crate::config::WorkerConfig::default()).unwrap();
            let ident = crate::model::id();
            let dir = data.join("tasks").join(&ident);
            crate::wire::atomic_json(
                &dir.join("result.json"),
                &json!({"task_id":ident,"kind":"exec.start","status":"succeeded","ended_at":1}),
            )
            .unwrap();
            std::fs::write(dir.join("output.log"), "old output").unwrap();
            let (_, rx) = watch::channel(ConnectionState::initial(source.into()));
            connections.push(LocalConnection {
                id: source.into(),
                name: source.into(),
                engine,
                connection: rx,
            });
        }
        let result = dispatch(&connections, "prune", json!({}), &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result["removed"], 2);
        assert_eq!(result["profiles"].as_array().unwrap().len(), 2);
        assert!(result["reclaimed_bytes"].as_u64().unwrap() > 20);
        let snapshot = snapshot(&connections).await.unwrap();
        assert_eq!(snapshot["storage"]["removed"], 2);
        assert_eq!(snapshot["storage"]["task_bytes"], 0);
        assert_eq!(snapshot["storage"]["limit_bytes"], 20 * 1024_u64.pow(3));
        assert_eq!(snapshot["total_tasks"], 0);
    }
    #[tokio::test]
    async fn idle_shutdown_checks_every_profile_and_does_not_interrupt_busy_tasks() {
        let root = tempfile::tempdir().unwrap();
        let mut connections = Vec::new();
        for id in ["primary", "secondary"] {
            let engine =
                Engine::open(root.path().join(id), crate::config::WorkerConfig::default()).unwrap();
            let (_, rx) = watch::channel(ConnectionState::initial(id.into()));
            connections.push(LocalConnection {
                id: id.into(),
                name: id.into(),
                engine,
                connection: rx,
            });
        }
        let (task, cancel) = connections[1]
            .engine
            .begin_external("sync", json!({"remote_root":root.path().join("workspace")}))
            .await
            .unwrap();
        let stop = CancellationToken::new();
        assert!(
            dispatch(
                &connections,
                "shutdown",
                json!({"only_if_idle":true}),
                &stop
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("仍有任务运行")
        );
        assert!(!cancel.is_cancelled());
        assert!(!stop.is_cancelled());
        assert!(!connections[0].engine.policy().await.paused);
        assert!(!connections[1].engine.policy().await.paused);
        connections[1]
            .engine
            .finish_external(&task, None, None)
            .await
            .unwrap();
        dispatch(
            &connections,
            "shutdown",
            json!({"only_if_idle":true}),
            &stop,
        )
        .await
        .unwrap();
        assert!(stop.is_cancelled());
        for c in connections {
            assert!(
                c.engine
                    .begin_external("sync", json!({"remote_root":root.path().join("workspace")}))
                    .await
                    .is_err()
            );
        }
    }
    #[tokio::test]
    async fn paused_worker_keeps_artifact_downloads_available_and_drains_them_on_exit() {
        use tokio::io::AsyncReadExt;
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::open(
            root.path().to_path_buf(),
            crate::config::WorkerConfig::default(),
        )
        .unwrap();
        let task_id = crate::model::id();
        let data = vec![42u8; 128 * 1024];
        let artifact_id = blake3::hash(&data).to_hex().to_string();
        let task_dir = engine.directory(&task_id).unwrap();
        let path = crate::artifact::path(&task_dir, &artifact_id).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &data).unwrap();
        let old = crate::model::now() - 45 * 86_400_000;
        std::fs::File::open(path.parent().unwrap())
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(old))
            .unwrap();
        wire::atomic_json(&task_dir.join("result.json"), &json!({
            "task_id":task_id,"kind":"mcp.call","status":"succeeded","started_at":old,"ended_at":old,
        })).unwrap();
        engine.set_policy(Some(true), None, false).await.unwrap();
        assert!(
            engine
                .handle("exec.start", json!({"cwd":root.path(),"command":"true"}))
                .await
                .is_err()
        );

        // Backpressure keeps this transfer live during cleanup and idle-only exit.
        let (mut reader, mut writer) = tokio::io::duplex(512);
        let download_engine = engine.clone();
        let args = json!({"task_id":task_id,"artifact_id":artifact_id});
        let transfer = tokio::spawn(async move {
            crate::transfer::serve(
                "artifact.download",
                &args,
                &mut tokio::io::empty(),
                &mut writer,
                &download_engine,
            )
            .await
        });
        assert_eq!(
            crate::transfer::response(&mut reader).await.unwrap()["size"],
            data.len()
        );
        assert_eq!(engine.active_count().await, 1);
        assert!(engine.reserve_idle_shutdown().await.is_err());
        engine.prune_history().await.unwrap();
        assert!(path.exists());
        assert!(engine.local_task_storage(&task_id, true).await.is_err());

        let shutdown_engine = engine.clone();
        let shutdown = tokio::spawn(async move { shutdown_engine.shutdown().await });
        tokio::task::yield_now().await;
        assert!(!shutdown.is_finished());
        let mut received = vec![0; data.len()];
        reader.read_exact(&mut received).await.unwrap();
        assert_eq!(received, data);
        assert_eq!(
            crate::transfer::response(&mut reader).await.unwrap()["hash"],
            artifact_id
        );
        assert!(transfer.await.unwrap().unwrap());
        shutdown.await.unwrap().unwrap();
        engine.prune_history().await.unwrap();
        assert!(
            path.exists(),
            "recently offered artifact must survive the retry window"
        );
        assert!(engine.begin_download("artifact.download").await.is_err());
    }

    #[tokio::test]
    async fn merged_history_paginates_equal_timestamps_without_gaps_and_filters_sources() {
        let root = tempfile::tempdir().unwrap();
        let mut connections = Vec::new();
        for source in ["primary", "secondary"] {
            let data = root.path().join(source);
            let engine =
                Engine::open(data.clone(), crate::config::WorkerConfig::default()).unwrap();
            for _ in 0..65 {
                let id = crate::model::id();
                crate::wire::atomic_json(&data.join("tasks").join(&id).join("result.json"),&json!({"task_id":id,"kind":"exec.start","status":"succeeded","started_at":100,"ended_at":101,"arguments":{"command":format!("echo {source}")}})).unwrap();
            }
            let (_, rx) = watch::channel(ConnectionState::initial(source.into()));
            connections.push(LocalConnection {
                id: source.into(),
                name: source.into(),
                engine,
                connection: rx,
            });
        }
        let mut cursor = Value::Null;
        let mut ids = std::collections::BTreeSet::new();
        loop {
            let page = task_page(&connections, json!({"limit":50,"cursor":cursor}))
                .await
                .unwrap();
            assert_eq!(page["total"], 130);
            for row in page["tasks"].as_array().unwrap() {
                assert!(ids.insert(row["task_id"].as_str().unwrap().to_owned()));
            }
            cursor = page["next_cursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        assert_eq!(ids.len(), 130);
        let selected = task_page(
            &connections,
            json!({"limit":100,"connection_id":"secondary"}),
        )
        .await
        .unwrap();
        assert_eq!(selected["total"], 65);
        assert!(
            selected["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t["connection_id"] == "secondary")
        );
        assert!(
            task_page(&connections, json!({"connection_id":"missing"}))
                .await
                .is_err()
        );
    }
}

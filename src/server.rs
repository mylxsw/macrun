use crate::{
    config::Project,
    model::*,
    storage::fleet::{self, Fleet},
    sync::{self, Entry},
    wire,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    sync::{Mutex, broadcast},
};
#[derive(Clone)]
struct Peer {
    connection: crate::transport::Connection,
    instance: String,
    status: Value,
    seen: u64,
}
#[derive(Clone)]
struct Active {
    client_id: String,
    key: String,
    job_id: String,
    directory: PathBuf,
    journal: PathBuf,
    source: Option<Arc<crate::server_work::ScratchUse>>,
    reply: broadcast::Sender<Reply>,
}
struct State {
    fleet: Option<Arc<Fleet>>,
    inventory: Arc<crate::storage::Inventory>,
    refresh_fleet: Arc<tokio::sync::Notify>,
    peers: BTreeMap<String, Peer>,
    active: BTreeMap<String, Active>,
    transfers: BTreeMap<String, Value>,
    draining: bool,
    last: Option<Value>,
}
type Shared = Arc<Mutex<State>>;
pub async fn serve(listen: std::net::SocketAddr, socket: PathBuf, data: PathBuf) -> Result<()> {
    serve_with_tcp(listen, socket, data, None).await
}
pub async fn serve_with_tcp(
    listen: std::net::SocketAddr,
    socket: PathBuf,
    data: PathBuf,
    tcp: Option<std::net::SocketAddr>,
) -> Result<()> {
    serve_with_options(listen, socket, data, tcp, None).await
}
pub async fn serve_with_options(
    listen: std::net::SocketAddr,
    socket: PathBuf,
    data: PathBuf,
    tcp: Option<std::net::SocketAddr>,
    work_directory: Option<PathBuf>,
) -> Result<()> {
    serve_with_storage(
        listen,
        socket,
        data,
        tcp,
        work_directory,
        Default::default(),
    )
    .await
}

pub async fn serve_with_storage(
    listen: std::net::SocketAddr,
    socket: PathBuf,
    data: PathBuf,
    tcp: Option<std::net::SocketAddr>,
    work_directory: Option<PathBuf>,
    config: crate::storage::Config,
) -> Result<()> {
    use crate::storage::{Inventory, Role, Root};
    let mut roots = config.roots(None)?;
    let _lock = wire::lock(&data)?;
    let data = std::fs::canonicalize(data)?;
    let work_directory = match work_directory {
        Some(path) => {
            anyhow::ensure!(path.is_absolute(), "server work directory must be absolute");
            std::fs::create_dir_all(&path)?;
            let path = std::fs::canonicalize(&path)?;
            crate::server_work::Scratch::server(&path).prepare()?;
            Some(path)
        }
        None => None,
    };
    let token = std::fs::read_to_string(data.join("token"))?
        .trim()
        .to_string();
    if token.is_empty() {
        anyhow::bail!("empty connection token");
    }
    let mut journals = vec![data.join("active.json")];
    if data.join("active").exists() {
        for entry in std::fs::read_dir(data.join("active"))? {
            journals.push(entry?.path());
        }
    }
    for journal in journals {
        if !journal.is_file() {
            continue;
        }
        let mut v: Value = serde_json::from_slice(&std::fs::read(&journal)?)?;
        if let Some(p) = v["directory"].as_str().map(PathBuf::from) {
            finish(
                &mut v,
                Some(Fault::new(
                    "server_restarted",
                    "server restarted during job",
                )),
            );
            wire::persist(&p.join("result.json"), &v).await?;
        }
        std::fs::remove_file(journal)?;
    }
    if socket.exists() {
        std::fs::remove_file(&socket)?;
    }
    if let Some(p) = socket.parent() {
        std::fs::create_dir_all(p)?;
    }
    let local = UnixListener::bind(&socket)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    let endpoint = wire::server(listen, &data)?;
    let tcp = if let Some(address) = tcp {
        Some((
            tokio::net::TcpListener::bind(address).await?,
            crate::transport::acceptor(&data)?,
        ))
    } else {
        None
    };

    roots.push(Root::builtin(data.clone(), Role::ServerData, None)?);
    if let Some(work) = &work_directory {
        roots.push(Root::builtin(work.clone(), Role::ServerWork, None)?);
    }
    let inventory = Inventory::with_policy(data.clone(), roots, "server", config.policy)?;
    let state = Arc::new(Mutex::new(State {
        inventory: inventory.clone(),
        fleet: None,
        refresh_fleet: Default::default(),
        peers: Default::default(),
        active: Default::default(),
        transfers: Default::default(),
        draining: false,
        last: None,
    }));
    let _log = match crate::storage::logs::configure(
        "server",
        &data,
        &data,
        inventory.effective_policy()?,
        true,
    ) {
        Ok(log) => log,
        Err(error) => {
            crate::logging::event(
                "server",
                "storage_log_unavailable",
                json!({"error":error.to_string()}),
            );
            None
        }
    };
    let stop = tokio_util::sync::CancellationToken::new();
    let _inventory_guard = stop.clone().drop_guard();
    let inventory_task = {
        let inventory = inventory.clone();
        let state = state.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            inventory
                .run(stop, || async {
                    let mut paths = crate::workspace::active_paths();
                    paths.extend(
                        state
                            .lock()
                            .await
                            .active
                            .values()
                            .filter_map(|job| std::path::absolute(&job.directory).ok()),
                    );
                    crate::storage::Activity {
                        paths,
                        ..Default::default()
                    }
                })
                .await;
        })
    };
    crate::logging::event(
        "server",
        "listening",
        json!({"address":endpoint.local_addr()?.to_string(),"socket":socket,"work_directory":work_directory}),
    );
    let mut cleanup = tokio::time::interval(Duration::from_secs(3600));
    let maintenance = {
        let inventory = inventory.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tick.tick() => {
                        let inventory = inventory.clone();
                        let result = wire::blocking(move || inventory.maintain(&crate::workspace::active_paths())).await;
                        if let Err(error) = result.and_then(|result| result) {
                            crate::logging::event("server", "storage_maintenance_failed", json!({"error":error.to_string()}));
                        }
                    }
                }
            }
        })
    };
    let sampler = tokio::spawn(sample_storage(
        state.clone(),
        inventory.clone(),
        data.clone(),
        stop.clone(),
    ));
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            _=cleanup.tick()=>{
                let d=data.clone();
                tokio::spawn(async move {let _=crate::wire::blocking(move||crate::retention::sync_jobs(&d,now().saturating_sub(30*86_400_000))).await;});
            },
            accepted=async{if let Some((listener,acceptor))=&tcp{let (stream,_)=listener.accept().await?;Ok::<_,anyhow::Error>((stream,acceptor.clone()))}else{std::future::pending().await}}=>{
                let (stream,acceptor)=accepted?;let s=state.clone();let t=token.clone();let d=data.clone();
                tokio::spawn(async move {let result=async{let conn=crate::transport::accept(stream,acceptor).await?;register_connection(conn,s,t,d).await}.await;if result.is_err(){crate::logging::event("server","tcp_connection_error",json!({"status":"failed"}));}});
            },
            incoming=endpoint.accept()=>{if let Some(incoming)=incoming {let s=state.clone();let t=token.clone();let d=data.clone();tokio::spawn(async move {if register(incoming,s,t,d).await.is_err() {crate::logging::event("server", "connection_error", json!({"status":"failed"}));}});}},
            accepted=local.accept()=>{let (stream,_)=accepted?;let s=state.clone();let d=data.clone();let w=work_directory.clone();let inventory=inventory.clone();tokio::spawn(async move {if handle_cli(stream,s,d,w,inventory).await.is_err(){crate::logging::event("server", "cli_error", json!({"status":"failed","reason":"request_decode_or_transport_failed"}));}});},
            _=tokio::signal::ctrl_c()=>break,
            _=terminate.recv()=>break,
        }
    }
    stop.cancel();
    inventory_task.await?;
    maintenance.await?;
    sampler.await?;
    state.lock().await.draining = true;
    let _ = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            {
                let state = state.lock().await;
                if state.transfers.is_empty() && state.active.is_empty() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    endpoint.close(0u32.into(), b"server shutdown");
    Ok(())
}
async fn sample_storage(
    state: Shared,
    inventory: Arc<crate::storage::Inventory>,
    data: PathBuf,
    stop: tokio_util::sync::CancellationToken,
) {
    let refresh = state.lock().await.refresh_fleet.clone();
    loop {
        // Coalesce bursts of reconnects and allow the initial scan to publish.
        tokio::select! {_=stop.cancelled()=>return,_=tokio::time::sleep(Duration::from_secs(1))=>{}}
        let req = Request {
            kind: "storage.report".into(),
            workspace: "/".into(),
            args: json!({"limit":0}),
        };
        let result = tokio::select! {
            _=stop.cancelled()=>return,
            result=storage_request(req,&state,&inventory,None)=>result
        };
        let mut delay = 60;
        if let Ok(report) = result {
            if report["machines"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|m| m["index"]["indexed_at"].is_null()))
            {
                delay = 5;
            }
            let cache = data.clone();
            let previous = state.lock().await.fleet.clone().unwrap_or_default();
            if let Ok(fleet) =
                wire::blocking(move || Fleet::sample(&cache, &report, &previous, now())).await
            {
                state.lock().await.fleet = Some(Arc::new(fleet));
            }
        }
        tokio::select! {
            _=stop.cancelled()=>return,
            _=refresh.notified()=>{},
            _=tokio::time::sleep(Duration::from_secs(delay))=>{}
        }
    }
}

async fn register(
    incoming: quinn::Incoming,
    state: Shared,
    token: String,
    data: PathBuf,
) -> Result<()> {
    let conn = tokio::time::timeout(Duration::from_secs(5), incoming).await??;
    register_connection(crate::transport::Connection::Quic(conn), state, token, data).await
}
async fn register_connection(
    conn: crate::transport::Connection,
    state: Shared,
    token: String,
    data: PathBuf,
) -> Result<()> {
    let (mut send, mut recv) =
        tokio::time::timeout(Duration::from_secs(5), conn.accept_bi()).await??;
    send.set_priority(10)?;
    let hello: Control =
        tokio::time::timeout(Duration::from_secs(5), wire::recv(&mut recv)).await??;
    if let Control::Pair { protocol, code } = &hello {
        let response = if *protocol != PROTOCOL {
            Control::Reject {
                error: Fault::new("protocol_mismatch", "update server and desktop"),
            }
        } else {
            match crate::pairing::redeem(&data, code) {
                Ok(token) => Control::Paired {
                    token,
                    protocol: PROTOCOL,
                },
                Err(e) => Control::Reject {
                    error: Fault::new("pairing_failed", e),
                },
            }
        };
        wire::send(&mut send, &response).await?;
        send.finish()?;
        let _ = tokio::time::timeout(Duration::from_secs(3), send.stopped()).await;
        return Ok(());
    }
    let Control::Hello {
        protocol,
        token: provided,
        instance,
        status,
    } = hello
    else {
        anyhow::bail!("expected hello");
    };
    if protocol != PROTOCOL || (provided != token && !crate::pairing::authorized(&data, &provided))
    {
        wire::send(
            &mut send,
            &Control::Reject {
                error: if protocol != PROTOCOL {
                    Fault::new("protocol_mismatch", "server and worker protocol differ")
                } else {
                    Fault::new("connection_auth_failed", "invalid worker credential")
                },
            },
        )
        .await?;
        send.finish()?;
        return Ok(());
    }
    let wants_fleet = status["capabilities"]
        .as_array()
        .is_some_and(|caps| caps.iter().any(|c| c == fleet::CAPABILITY));
    let client_id = status["client_id"].as_str().unwrap_or(&instance).to_owned();
    anyhow::ensure!(
        uuid::Uuid::parse_str(&client_id).is_ok(),
        "invalid client identity"
    );
    {
        let mut s = state.lock().await;
        if s.peers.contains_key(&client_id) {
            wire::send(
                &mut send,
                &Control::Reject {
                    error: Fault::new("busy", "this client is already connected"),
                },
            )
            .await?;
            return Ok(());
        }
        wire::send(&mut send, &Control::Welcome { protocol: PROTOCOL }).await?;
        s.refresh_fleet.notify_one();
        s.peers.insert(
            client_id.clone(),
            Peer {
                connection: conn.clone(),
                instance: instance.clone(),
                status,
                seen: now(),
            },
        );
    }
    crate::logging::event("server", "worker_connected", json!({"instance":instance}));
    let mut session_tasks = tokio::task::JoinSet::new();
    if state.lock().await.peers.get(&client_id).is_some_and(|p| {
        p.status["capabilities"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "performance_metrics_v1"))
    }) {
        let conn = conn.clone();
        let data = data.clone();
        let client = client_id.clone();
        session_tasks.spawn(async move {
            loop {
                drain_metrics(&conn, &data, &client).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }
    if wants_fleet {
        let state = state.clone();
        let conn = conn.clone();
        // One bounded stream at a time per authenticated peer. Keep heartbeats
        // independent of slow reads and worker fan-out.
        session_tasks.spawn(async move {
            while let Ok((mut out, mut input)) = conn.accept_bi().await {
                let _ = tokio::time::timeout(Duration::from_secs(8), async {
                    let read = wire::recv::<_, fleet::Read>(&mut input).await?;
                    let value = paired_storage(&state, read).await?;
                    wire::send(&mut out, &value).await?;
                    out.finish()
                })
                .await;
            }
        });
    }
    let mut control_rx = wire::read_channel::<_, Control>(recv);
    let result:Result<()>=async {
        let mut heartbeat=tokio::time::interval(Duration::from_secs(5));
        loop {tokio::select! {
            message=control_rx.recv()=>{match message.ok_or_else(||anyhow::anyhow!("control stream closed"))?? {Control::Heartbeat{status}=>{
                let mut s=state.lock().await;
                if let Some(p)=s.peers.get_mut(&client_id){p.status=status;p.seen=now();}
            },_=>anyhow::bail!("unexpected control")}},
            _=heartbeat.tick()=>{
                if state.lock().await.peers.get(&client_id).is_none_or(|p|now().saturating_sub(p.seen)>15000){anyhow::bail!("heartbeat timeout");}
                wire::send(&mut send,&Control::Heartbeat{status:json!({(fleet::CAPABILITY):wants_fleet})}).await?;
            },
            _=conn.closed()=>break,
        }}Ok(())
    }.await;
    conn.close(1u32.into(), b"control disconnected");
    session_tasks.abort_all();
    while session_tasks.join_next().await.is_some() {}
    let mut s = state.lock().await;
    if s.peers
        .get(&client_id)
        .is_some_and(|p| p.instance == instance)
    {
        s.peers.remove(&client_id);
        s.refresh_fleet.notify_one();
    }
    drop(s);
    crate::logging::event(
        "server",
        "worker_disconnected",
        json!({"instance":instance}),
    );
    result
}
async fn handle_work(kind: &str, args: &Value, work_directory: Option<&std::path::Path>) -> Reply {
    let Some(dir) = work_directory else {
        return Reply::Error {
            error: Fault::new(
                "not_configured",
                "server has no work directory; start macrun serve with --work-directory",
            ),
        };
    };
    if kind == "work.info" {
        return Reply::Status {
            value: json!({
                "work_directory": dir,
                "scratch_directory": dir.join(".macrun/scratch"),
                "scratch_retention_ms": crate::server_work::SCRATCH_RETENTION_MS,
            }),
        };
    }
    let scratch = crate::server_work::Scratch::server(dir);
    let operation = kind.strip_prefix("work.scratch.").unwrap_or("").to_owned();
    let args = args.clone();
    let result = crate::wire::blocking(move || scratch.operate(&operation, &args, &[]))
        .await
        .and_then(|result| result);
    match result {
        Ok(value) => Reply::Status { value },
        Err(error) => Reply::Error {
            error: error
                .downcast_ref::<Fault>()
                .cloned()
                .unwrap_or_else(|| Fault::new("work_failed", format!("{error:#}"))),
        },
    }
}
async fn handle_cli(
    mut socket: UnixStream,
    state: Shared,
    data: PathBuf,
    work_directory: Option<PathBuf>,
    inventory: Arc<crate::storage::Inventory>,
) -> Result<()> {
    let mut req: Request = wire::recv(&mut socket).await?;
    let target_value = req.args.as_object_mut().and_then(|a| a.remove("client_id"));
    if target_value.as_ref().is_some_and(|v| !v.is_string()) {
        wire::send(
            &mut socket,
            &Reply::Error {
                error: Fault::new("invalid_argument", "client_id must be a string"),
            },
        )
        .await?;
        return Ok(());
    }
    let target = target_value.and_then(|v| v.as_str().map(str::to_owned));
    if matches!(req.kind.as_str(), "storage.report" | "storage.scan") {
        let reply = match storage_request(req, &state, &inventory, target).await {
            Ok(value) => Reply::Status { value },
            Err(error) => Reply::Error {
                error: Fault::new("storage_error", error),
            },
        };
        wire::send(&mut socket, &reply).await?;
        return Ok(());
    }
    if crate::storage::lifecycle::supported(&req.kind) {
        let reply = match storage_lifecycle(req, &state, inventory, target).await {
            Ok(reply) => reply,
            Err(error) => Reply::Error {
                error: Fault::new("storage_error", error),
            },
        };
        wire::send(&mut socket, &reply).await?;
        return Ok(());
    }
    let request_id = id();
    let mut log = crate::logging::Operation::new("server", &req.kind, &request_id);
    log.context(&req.args);
    if req.kind.starts_with("work.") {
        let reply = handle_work(&req.kind, &req.args, work_directory.as_deref()).await;
        log.send(&mut socket, &reply).await?;
        return Ok(());
    }
    if req.kind == "status" {
        let s = state.lock().await;
        let workers: Vec<Value> = s.peers.iter().map(|(id,p)| json!({"client_id":id,"instance":p.instance,"status":p.status,"sampled_at":p.seen,"active":s.active.values().find(|a| &a.client_id==id).map(|a|json!({"job_id":a.job_id,"directory":a.directory}))})).collect();
        let selected = target.as_ref().or_else(|| {
            if s.peers.len() == 1 {
                s.peers.keys().next()
            } else {
                None
            }
        });
        let peer = selected.and_then(|id| s.peers.get(id));
        let transfers: Vec<_> = s.transfers.values().collect();
        let active = selected.and_then(|id| {
            s.active
                .values()
                .find(|a| &a.client_id == id)
                .map(|a| json!({"job_id":a.job_id,"directory":a.directory}))
                .or_else(|| {
                    transfers
                        .iter()
                        .find(|t| t["client_id"] == id.as_str())
                        .map(|t| (*t).clone())
                })
        });
        let value = json!({"server_capabilities":["binary_transfer_v1",crate::server_work::MANAGED_WORKSPACE,crate::storage::CAPABILITY],"connected":!s.peers.is_empty(),"workers":workers,"worker":peer.map(|p|&p.status),"sampled_at":peer.map(|p|p.seen),"active":active,"active_transfers":transfers,"draining":s.draining,"last":s.last,"work_directory":work_directory,"scratch_retention_ms":crate::server_work::SCRATCH_RETENTION_MS});
        drop(s);
        log.send(&mut socket, &Reply::Status { value }).await?;
        return Ok(());
    }
    if req.kind == "sync.get" {
        let ident = req.args["job_id"].as_str().unwrap_or("");
        if uuid::Uuid::parse_str(ident).is_err() {
            log.send(
                &mut socket,
                &Reply::Error {
                    error: Fault::new("invalid_argument", "job_id must be a UUID returned by sync"),
                },
            )
            .await?;
            return Ok(());
        }
        let path = data.join("sync-jobs").join(ident).join("result.json");
        let reply = match std::fs::read(path)
            .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(std::io::Error::other))
        {
            Ok(value) => Reply::Status { value },
            Err(e) => Reply::Error {
                error: Fault::new("not_found", e),
            },
        };
        log.send(&mut socket, &reply).await?;
        return Ok(());
    }
    let client_id = {
        let s = state.lock().await;
        match select_client(&s, target.as_deref()) {
            Ok(id) => id,
            Err(error) => {
                drop(s);
                log.send(&mut socket, &Reply::Error { error }).await?;
                return Ok(());
            }
        }
    };
    if crate::transfer::supported(&req.kind) {
        let mut shared = state.lock().await;
        let peer = if shared.draining {
            None
        } else {
            shared.peers.get(&client_id).cloned()
        };
        let Some(peer) = peer else {
            let error = if shared.draining {
                Fault::new("busy", "server is shutting down")
            } else {
                Fault::new("worker_offline", "worker is not connected")
            };
            drop(shared);
            log.send(&mut socket, &Reply::Error { error }).await?;
            return Ok(());
        };
        shared.transfers.insert(
            request_id.clone(),
            json!({
                "job_id":request_id,"client_id":client_id,"kind":req.kind,"started_at":now()
            }),
        );
        drop(shared);
        let result = async {
            let kind = req.kind.clone();
            let (mut send, mut recv) = peer.connection.open_bi().await?;
            send.set_priority(-1)?;
            let task = Task {
                job_id: request_id.clone(),
                request: req,
                project: Project::default(),
                manifest: None,
            };
            wire::send(&mut send, &task).await?;
            let result = tokio::time::timeout(
                Duration::from_secs(3600),
                crate::transfer::relay(&mut socket, &mut send, &mut recv, &kind),
            )
            .await;
            if !matches!(result, Ok(Ok(true))) {
                send.reset(2u32.into()).ok();
                recv.stop(2u32.into()).ok();
            }
            result?
        }
        .await;
        state.lock().await.transfers.remove(&request_id);
        log.status(if matches!(result, Ok(true)) {
            "succeeded"
        } else {
            "failed"
        });
        return Ok(());
    }
    if req.kind != "sync" {
        let peer = state.lock().await.peers.get(&client_id).cloned();
        let reply = if let Some(peer) = peer {
            if req.kind == "exec.start"
                && req.args["keep_workspace"] == true
                && !supports_managed_workspace(&peer)
            {
                log.send(
                    &mut socket,
                    &Reply::Error {
                        error: Fault::new(
                            "invalid_config",
                            "keep_workspace requires an updated worker",
                        ),
                    },
                )
                .await?;
                return Ok(());
            }
            let task_request_id = req.args.get("request_id").cloned();
            let operation = async {
                let (mut send, mut recv) = peer.connection.open_bi().await?;
                send.set_priority(5)?;
                wire::send(
                    &mut send,
                    &Task {
                        job_id: request_id.clone(),
                        request: req,
                        project: Project::default(),
                        manifest: None,
                    },
                )
                .await?;
                send.finish()?;
                wire::recv::<_, Reply>(&mut recv).await
            };
            match tokio::time::timeout(Duration::from_secs(35), operation).await {
                Ok(Ok(reply)) => reply,
                other => Reply::Error {
                    error: Fault::new(
                        "outcome_unknown",
                        format!(
                            "Connection/request interrupted: {other:?}. Query task by request_id {task_request_id:?}; do not repeat an action with a new ID."
                        ),
                    ),
                },
            }
        } else {
            Reply::Error {
                error: Fault::new("worker_offline", "worker is not connected"),
            }
        };
        log.send(&mut socket, &reply).await?;
        return Ok(());
    }
    let mut project = match Project::load(&req.workspace) {
        Ok(p) => p,
        Err(error) => {
            log.send(&mut socket, &Reply::Error { error }).await?;
            return Ok(());
        }
    };
    if let Some(root) = req.args.get("workspace_root") {
        match root.as_str().filter(|path| !path.is_empty()) {
            Some(path) => project.remote_root = path.to_owned(),
            None => {
                log.send(
                    &mut socket,
                    &Reply::Error {
                        error: Fault::new(
                            "invalid_argument",
                            "workspace_root must be a nonempty worker path",
                        ),
                    },
                )
                .await?;
                return Ok(());
            }
        }
    }
    if req.args["watch"] == true && project.remote_root.is_empty()
        || req.args["keep_workspace"] == true && !project.remote_root.is_empty()
    {
        log.send(&mut socket, &Reply::Error {
            error: Fault::new("invalid_config", "watch requires a fixed remote_root; keep_workspace requires an automatically allocated workspace"),
        }).await?;
        return Ok(());
    }
    let source_guard = match work_directory
        .as_deref()
        .map(|work| crate::server_work::Scratch::server(work).pin(&req.workspace))
        .transpose()
    {
        Ok(guard) => guard.flatten(),
        Err(error) => {
            log.send(
                &mut socket,
                &Reply::Error {
                    error: error
                        .downcast_ref::<Fault>()
                        .cloned()
                        .unwrap_or_else(|| Fault::new("work_failed", error.to_string())),
                },
            )
            .await?;
            return Ok(());
        }
    };
    if source_guard.is_some() {
        project.exclude.push(crate::server_work::MARKER.into());
    }
    let job_id = id();
    let active_key = if project.remote_root.is_empty() {
        format!("{client_id}:temporary:{job_id}")
    } else {
        format!("{client_id}:{}", project.remote_root)
    };
    let mut s = state.lock().await;
    if s.draining {
        drop(s);
        log.send(
            &mut socket,
            &Reply::Error {
                error: Fault::new("busy", "server is shutting down"),
            },
        )
        .await?;
        return Ok(());
    }
    if let Some(a) = s.active.get(&active_key) {
        log.send(
            &mut socket,
            &Reply::Error {
                error: Fault::new("busy", format!("current job: {}", a.job_id)),
            },
        )
        .await?;
        return Ok(());
    }
    let Some(peer) = s.peers.get(&client_id).cloned() else {
        log.send(
            &mut socket,
            &Reply::Error {
                error: Fault::new("worker_offline", "worker is not connected"),
            },
        )
        .await?;
        return Ok(());
    };
    if peer.status["ready"] != true {
        log.send(
            &mut socket,
            &Reply::Error {
                error: Fault::new("recovery_required", peer.status.to_string()),
            },
        )
        .await?;
        return Ok(());
    }
    if project.remote_root.is_empty()
        && (req.args[crate::server_work::MANAGED_WORKSPACE] != true
            || !supports_managed_workspace(&peer))
    {
        drop(s);
        log.send(&mut socket, &Reply::Error {
            error: Fault::new("invalid_config", "automatic sync requires updated CLI/MCP and worker builds; specify remote_root for legacy peers"),
        }).await?;
        return Ok(());
    }
    if !std::path::Path::new(&project.remote_root).is_absolute()
        && !project.remote_root.starts_with("~/")
        && !supports_workspace_paths(&peer)
    {
        drop(s);
        log.send(
            &mut socket,
            &Reply::Error {
                error: Fault::new(
                    "invalid_config",
                    "relative remote_root requires a worker with working-directory support",
                ),
            },
        )
        .await?;
        return Ok(());
    }
    let directory = data.join("sync-jobs").join(&job_id);
    std::fs::create_dir_all(&directory)?;
    let (reply, receiver) = broadcast::channel(512);
    let active = Active {
        client_id: client_id.clone(),
        key: active_key.clone(),
        job_id: job_id.clone(),
        directory: directory.clone(),
        journal: data.join("active").join(format!("{job_id}.json")),
        source: source_guard.map(Arc::new),
        reply,
    };
    let detached = req.args["detach"] == true;
    let task = Task {
        job_id,
        request: req,
        project,
        manifest: None,
    };
    let mut initial = initial_result(&task);
    initial["directory"] = json!(directory);
    initial["client_id"] = json!(client_id);
    wire::persist(&directory.join("result.json"), &initial).await?;
    wire::persist(&active.journal, &initial).await?;
    s.active.insert(active_key, active.clone());
    drop(s);
    let background = active.clone();
    tokio::spawn(async move {
        execute(task, peer, client_id, state, data, background, initial).await;
    });
    if detached {
        log.send(
            &mut socket,
            &Reply::Accepted {
                job_id: active.job_id,
                directory: active.directory,
            },
        )
        .await?;
        Ok(())
    } else {
        log.reply(&Reply::Accepted {
            job_id: active.job_id.clone(),
            directory: active.directory.clone(),
        });
        drop(log);
        follow(socket, active, receiver).await
    }
}
async fn paired_storage(state: &Shared, read: fleet::Read) -> Result<Value> {
    let inventory = state.lock().await.inventory.clone();
    let query = crate::storage::Query::parse(read.query.clone())?;
    anyhow::ensure!(!read.scan || query.root.is_none(), "scan takes no root");
    if query.root.is_some() && read.client_id.is_none() {
        return inventory.reply("storage.report", read.query, None);
    }
    let req = Request {
        kind: if read.scan {
            "storage.scan"
        } else {
            "storage.report"
        }
        .into(),
        workspace: "/".into(),
        args: read.query,
    };
    storage_request(req, state, &inventory, read.client_id).await
}

async fn storage_request(
    req: Request,
    state: &Shared,
    inventory: &crate::storage::Inventory,
    target: Option<String>,
) -> Result<Value> {
    use futures_util::{StreamExt, stream};
    let query = crate::storage::Query::parse(req.args.clone())?;
    let peers = {
        let state = state.lock().await;
        if let Some(target) = target.as_ref() {
            let id = select_client(&state, Some(target))?;
            vec![(id.clone(), state.peers[&id].clone())]
        } else {
            state
                .peers
                .iter()
                .map(|(id, peer)| (id.clone(), peer.clone()))
                .collect()
        }
    };
    let mut machines = Vec::new();
    if target.is_none() {
        if req.kind == "storage.scan" {
            inventory.trigger();
        }
        machines.push(inventory.machine(&query, None));
    }
    let mut errors = Vec::new();
    let outgoing = stream::iter(peers)
        .map(|(client_id, peer)| {
            let req = &req;
            async move {
                let supported = peer.status["capabilities"]
                    .as_array()
                    .is_some_and(|caps| caps.iter().any(|cap| cap == crate::storage::CAPABILITY));
                if !supported {
                    return (client_id, Err("inventory_unsupported"));
                }
                let result = tokio::time::timeout(Duration::from_millis(800), async {
                    let (mut out, mut input) = peer.connection.open_bi().await?;
                    let task = Task {
                        job_id: id(),
                        request: req.clone(),
                        project: Project::default(),
                        manifest: None,
                    };
                    wire::send(&mut out, &task).await?;
                    out.finish()?;
                    wire::recv::<_, Reply>(&mut input).await
                })
                .await;
                let result = match result {
                    Ok(Ok(Reply::Status { value })) => value["machines"]
                        .as_array()
                        .and_then(|machines| machines.first())
                        .filter(|row| row.is_object())
                        .cloned()
                        .ok_or("invalid_worker_report"),
                    _ => Err("worker_report_unavailable"),
                };
                (client_id, result)
            }
        })
        .buffer_unordered(16);
    tokio::pin!(outgoing);
    let mut bytes = serde_json::to_vec(&machines)?.len();
    while let Some((client_id, result)) = outgoing.next().await {
        match result {
            Ok(mut machine) => {
                machine["client_id"] = json!(client_id);
                let size = serde_json::to_vec(&machine)?.len();
                if bytes + size > wire::MAX_FRAME / 2 {
                    errors.push(json!({"client_id":client_id,"code":"report_size_limit"}));
                } else {
                    bytes += size + 1;
                    machines.push(machine);
                }
            }
            Err(code) => errors.push(json!({"client_id":client_id,"code":code})),
        }
    }
    if query.root.is_none() {
        let snapshot = state.lock().await.fleet.clone();
        for row in &mut machines {
            if let Some(fleet) = &snapshot {
                fleet.attach(row);
            } else {
                row["trend"] = json!([]);
                row["trend_error"] = json!(false);
            }
        }
    }
    machines.sort_by(|a, b| a["client_id"].as_str().cmp(&b["client_id"].as_str()));
    errors.sort_by(|a, b| a["client_id"].as_str().cmp(&b["client_id"].as_str()));
    Ok(json!({"machines":machines,"errors":errors}))
}

async fn follow(
    mut socket: UnixStream,
    active: Active,
    mut receiver: broadcast::Receiver<Reply>,
) -> Result<()> {
    wire::send(
        &mut socket,
        &Reply::Accepted {
            job_id: active.job_id,
            directory: active.directory,
        },
    )
    .await?;
    loop {
        match receiver.recv().await {
            Ok(reply) => {
                let done = matches!(reply, Reply::Done { .. });
                wire::send(&mut socket, &reply).await?;
                if done {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
                wire::send(
                    &mut socket,
                    &Reply::Log {
                        name: "run.log".into(),
                        text: "CLI fell behind; complete logs are in the task directory\n".into(),
                    },
                )
                .await?;
            }
            Err(_) => break,
        }
    }
    Ok(())
}
async fn execute(
    mut task: Task,
    peer: Peer,
    client_id: String,
    state: Shared,
    data: PathBuf,
    active: Active,
    mut result: Value,
) {
    let timeout = Duration::from_secs(task.project.sync_timeout_seconds);
    let capture = crate::metrics::Capture::new("server");
    let r = capture
        .scope(tokio::time::timeout(
            timeout,
            execute_inner(&mut task, &peer, &active, &mut result),
        ))
        .await
        .unwrap_or_else(|_| Err(Fault::new("timed_out", "sync overall deadline exceeded").into()));
    let error = r.err().map(|e| {
        e.downcast_ref::<Fault>()
            .cloned()
            .unwrap_or_else(|| Fault::new("worker_disconnected", e))
    });
    finish(&mut result, error);
    result["metrics"] = json!(capture.snapshot(true));
    if peer.status["capabilities"]
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v == "performance_metrics_v1"))
    {
        let dir = data.join("metrics-outbox").join(&client_id);
        let report = json!({"job_id":task.job_id,"metrics":result["metrics"]});
        if !crate::wire::blocking(move || -> Result<()> {
            std::fs::create_dir_all(&dir)?;
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
            let entries = std::fs::read_dir(&dir)?
                .take(1001)
                .collect::<std::io::Result<Vec<_>>>()?;
            if entries.len() >= 1000 {
                anyhow::bail!("performance outbox full");
            }
            crate::wire::atomic_json(
                &dir.join(format!("{}.json", report["job_id"].as_str().unwrap())),
                &report,
            )
        })
        .await
        .is_ok_and(|r| r.is_ok())
        {
            crate::logging::event("server", "metrics_outbox_failed", json!({}));
        }
    }
    crate::logging::event(
        "server",
        "task_finished",
        json!({"operation":"sync", "job_id":task.job_id, "status":result["status"], "duration_ms":now().saturating_sub(result["started_at"].as_u64().unwrap_or(now())), "error_code":result.pointer("/error/code")}),
    );
    {
        let mut s = state.lock().await;
        s.last = Some(result.clone());
        s.active.remove(&active.key);
        if let Some(p) = s.peers.get_mut(&client_id)
            && p.instance == peer.instance
        {
            p.status["ready"] = json!(
                result.pointer("/error/code").and_then(Value::as_str) != Some("recovery_required")
            );
            p.status["job_id"] = Value::Null;
        }
    }
    // Once a terminal result is visible, the next sync must be admissible.
    if wire::persist(&active.directory.join("result.json"), &result)
        .await
        .is_err()
    {
        crate::logging::event("server", "persist_failed", json!({"job_id":task.job_id}));
    }
    let _ = std::fs::remove_file(&active.journal);
    let _ = active.reply.send(Reply::Done {
        result,
        directory: active.directory,
    });
}
struct SyncStreams {
    send: crate::transport::SendStream,
    recv: crate::transport::RecvStream,
}
impl Drop for SyncStreams {
    fn drop(&mut self) {
        let _ = self.send.reset(2u32.into());
        let _ = self.recv.stop(2u32.into());
    }
}
fn supports_managed_workspace(peer: &Peer) -> bool {
    peer.status["capabilities"]
        .as_array()
        .is_some_and(|features| {
            features
                .iter()
                .any(|feature| feature == crate::server_work::MANAGED_WORKSPACE)
        })
}

fn supports_workspace_paths(peer: &Peer) -> bool {
    peer.status["capabilities"]
        .as_array()
        .is_some_and(|features| features.iter().any(|feature| feature == WORKSPACE_PATHS))
}
async fn execute_inner(
    task: &mut Task,
    peer: &Peer,
    active: &Active,
    result: &mut Value,
) -> Result<()> {
    let _execution = crate::metrics::phase("sync_total");
    let sync_needed = task.request.kind == "sync";
    if sync_needed {
        let root = task.request.workspace.clone();
        let exclusions = task.project.exclude.clone();
        let before = std::time::Instant::now();
        let strict = task.request.args["strict"] == true;
        let guard = active.source.clone();
        task.manifest = Some(
            crate::wire::blocking(move || {
                let _guard = guard;
                sync::scan_with(&root, &exclusions, strict)
            })
            .await??,
        );
        result["phases_ms"]["scan"] = json!(before.elapsed().as_millis());
    }
    let (send, recv) = peer.connection.open_bi().await?;
    let mut streams = SyncStreams { send, recv };
    let (mut send, mut recv) = (&mut streams.send, &mut streams.recv);
    send.set_priority(-1)?;
    let streamed = peer.status["capabilities"]
        .as_array()
        .is_some_and(|c| c.iter().any(|v| v == "sync_stream_v1"));
    task.request.args["stream_sync"] = json!(streamed);
    task.request.args[WORKSPACE_PATHS] = json!(supports_workspace_paths(peer));
    task.request.args["optimized_sync"] = json!(
        streamed
            && task.request.args["optimized_sync"] != false
            && peer.status["capabilities"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v == "sync_delta_pack_v1"))
    );
    if streamed {
        let manifest = task.manifest.take().unwrap_or_default();
        task.request.args["manifest_digest"] = json!(sync::digest(&manifest)?);
        wire::send(&mut send, task).await?;
        let matched = match wire::recv(&mut recv).await? {
            Event::ManifestMatch { matched } => matched,
            Event::Done { error: Some(error) } => return Err(error.into()),
            _ => anyhow::bail!("expected manifest negotiation"),
        };
        if !matched {
            sync::send_manifest(&mut send, &manifest).await?;
        }
        task.manifest = Some(manifest);
    } else {
        wire::send(&mut send, task).await?;
    }
    let mut needed = Vec::new();
    let mut objects = Vec::new();
    let mut offer_bytes = 0usize;
    let mut phase = "dispatch".to_string();
    let mut phase_start = std::time::Instant::now();
    loop {
        let event: Event = wire::recv(&mut recv).await?;
        match event {
            Event::NeedObjects {
                objects: page,
                last,
            } if task.request.args["optimized_sync"] == true => {
                offer_bytes += serde_json::to_vec(&page)?.len();
                anyhow::ensure!(
                    offer_bytes <= 64 * 1024 * 1024
                        && objects.len() + page.len()
                            <= task.manifest.as_ref().unwrap().entries.len(),
                    "oversized delta plan"
                );
                objects.extend(page);
                if last {
                    crate::sync_transfer::send(
                        &task.request.workspace,
                        task.manifest.as_ref().unwrap(),
                        &objects,
                        send,
                    )
                    .await?;
                    confirm_files(task, send).await?;
                }
            }
            Event::NeedPage { paths, last } if streamed => {
                anyhow::ensure!(
                    needed.len() + paths.len() <= task.manifest.as_ref().unwrap().entries.len(),
                    "invalid Need count"
                );
                needed.extend(paths);
                if last {
                    send_files(task, &peer.connection, &needed, send).await?;
                }
            }
            Event::Need { paths } => {
                let transfer = send_files(task, &peer.connection, &paths, send);
                if let Err(e) = transfer.await {
                    send.reset(2u32.into()).ok();
                    recv.stop(2u32.into()).ok();
                    return Err(e);
                }
            }
            Event::Progress { phase: new } => {
                result["phases_ms"][&phase] = json!(phase_start.elapsed().as_millis());
                phase = new;
                phase_start = std::time::Instant::now();
                result["status"] = json!(phase);
                wire::persist(&active.directory.join("result.json"), result).await?;
            }
            Event::Detail { value } => {
                if let Some(m) = value.as_object() {
                    for (k, v) in m {
                        result[k] = v.clone();
                    }
                    wire::persist(&active.directory.join("result.json"), result).await?;
                    if result["managed_workspace"] == true {
                        wire::persist(&active.journal, result).await?;
                    }
                }
            }
            Event::Done { error } => {
                result["phases_ms"][&phase] = json!(phase_start.elapsed().as_millis());
                return error.map_or(Ok(()), |e| Err(e.into()));
            }
            _ => anyhow::bail!("unexpected task message"),
        }
    }
}
/// Reports are retryable observations, never business actions. Keep control heartbeats independent.
async fn drain_metrics(conn: &crate::transport::Connection, data: &std::path::Path, client: &str) {
    let dir = data.join("metrics-outbox").join(client);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.take(1000).flatten() {
        let path = e.path();
        if e.metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .is_some_and(|t| {
                t.elapsed()
                    .is_ok_and(|a| a > Duration::from_secs(7 * 86400))
            })
        {
            let _ = tokio::fs::remove_file(path).await;
            continue;
        }
        let send_report = async {
            let args: Value = serde_json::from_slice(&tokio::fs::read(&path).await?)?;
            let (send, recv) = conn.open_bi().await?;
            let mut streams = SyncStreams { send, recv };
            streams.send.set_priority(-1)?;
            wire::send(
                &mut streams.send,
                &Task {
                    job_id: id(),
                    request: Request {
                        kind: "performance.report".into(),
                        workspace: PathBuf::new(),
                        args,
                    },
                    project: Project::default(),
                    manifest: None,
                },
            )
            .await?;
            streams.send.finish()?;
            let reply: Reply = wire::recv(&mut streams.recv).await?;
            anyhow::ensure!(
                matches!(reply,Reply::Status {value} if value["recorded"]==true),
                "performance report not acknowledged"
            );
            Ok::<_, anyhow::Error>(())
        };
        if tokio::time::timeout(Duration::from_secs(2), send_report)
            .await
            .is_ok_and(|r| r.is_ok())
        {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}
async fn send_files(
    task: &Task,
    conn: &crate::transport::Connection,
    paths: &[String],
    send: &mut crate::transport::SendStream,
) -> Result<()> {
    let _phase = crate::metrics::phase("send_payload");
    let manifest = task
        .manifest
        .as_ref()
        .ok_or_else(|| Fault::new("sync_failed", "missing manifest"))?;
    for path in paths {
        let Some(Entry::File { size, .. }) = manifest.entries.get(path) else {
            return Err(Fault::new("sync_failed", "worker requested unknown file").into());
        };
        let header = FileHeader {
            job_id: task.job_id.clone(),
            path: path.clone(),
            size: *size,
        };
        let file =
            tokio::fs::File::open(task.request.workspace.join(sync::relative(path)?)).await?;
        let copied = if task.request.args["stream_sync"] == true {
            wire::send(send, &header).await?;
            tokio::io::copy(
                &mut file.take(*size),
                &mut crate::metrics::Metered::new(&mut *send, "payload"),
            )
            .await?
        } else {
            let mut stream = conn.open_uni().await?;
            wire::send(&mut stream, &header).await?;
            let copied = tokio::io::copy(
                &mut file.take(*size),
                &mut crate::metrics::Metered::new(&mut stream, "payload"),
            )
            .await?;
            stream.finish()?;
            copied
        };
        if copied != *size {
            return Err(Fault::new("source_changed", path).into());
        }
    }
    confirm_files(task, send).await
}
async fn confirm_files(task: &Task, send: &mut crate::transport::SendStream) -> Result<()> {
    let _phase = crate::metrics::phase("confirm_source");
    let manifest = task
        .manifest
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing manifest"))?;
    let root = task.request.workspace.clone();
    let exclude = task.project.exclude.clone();
    let strict = task.request.args["strict"] == true;
    let confirmed =
        crate::wire::blocking(move || sync::scan_with(&root, &exclude, strict)).await??;
    if task.request.args["stream_sync"] == true {
        if &confirmed != manifest {
            return Err(Fault::new("source_changed", "workspace changed during sync").into());
        }
        return wire::send(
            send,
            &Event::ConfirmManifest {
                digest: sync::digest(&confirmed)?,
            },
        )
        .await;
    }
    wire::send(
        send,
        &Event::SyncCommit {
            manifest: confirmed,
        },
    )
    .await?;
    Ok(())
}

fn select_client(state: &State, target: Option<&str>) -> Outcome<String> {
    if state.draining {
        return Err(Fault::new("busy", "server is shutting down"));
    }
    if let Some(target) = target {
        return state
            .peers
            .contains_key(target)
            .then(|| target.to_owned())
            .ok_or_else(|| Fault::new("worker_offline", "selected client is not connected"));
    }
    match state.peers.len() {
        0 => Err(Fault::new("worker_offline", "worker is not connected")),
        1 => Ok(state.peers.keys().next().unwrap().clone()),
        _ => Err(Fault::new(
            "client_required",
            "multiple clients connected; select client_id from status",
        )),
    }
}

async fn storage_lifecycle(
    mut request: Request,
    state: &Shared,
    inventory: Arc<crate::storage::Inventory>,
    mut target: Option<String>,
) -> Result<Reply> {
    use crate::storage::lifecycle::{AGENT_CLEAN, CAPABILITY, Caller};
    if request.kind == AGENT_CLEAN {
        let host = request
            .args
            .as_object_mut()
            .and_then(|args| args.remove("host"));
        match host.as_ref().and_then(Value::as_str) {
            Some("server") => anyhow::ensure!(target.is_none(), "client_id requires host worker"),
            Some("worker") => {
                let state = state.lock().await;
                target = Some(select_client(&state, target.as_deref())?);
            }
            _ => anyhow::bail!("select server or worker scratch host"),
        }
    }
    match target {
        None => {
            let value = wire::blocking(move || {
                inventory.lifecycle(
                    &request.kind,
                    request.args,
                    Caller {
                        profile: None,
                        actor: "server_control",
                    },
                    &crate::workspace::active_paths(),
                )
            })
            .await??;
            Ok(Reply::Status { value })
        }
        Some(target) => {
            let peer = {
                let state = state.lock().await;
                let id = select_client(&state, Some(&target))?;
                state.peers[&id].clone()
            };
            anyhow::ensure!(
                peer.status["capabilities"]
                    .as_array()
                    .is_some_and(|caps| caps.iter().any(|cap| cap == CAPABILITY)),
                "worker does not support storage lifecycle operations"
            );
            tokio::time::timeout(Duration::from_secs(30), async {
                let (mut out, mut input) = peer.connection.open_bi().await?;
                wire::send(
                    &mut out,
                    &Task {
                        job_id: id(),
                        request,
                        project: Project::default(),
                        manifest: None,
                    },
                )
                .await?;
                out.finish()?;
                wire::recv(&mut input).await
            })
            .await?
        }
    }
}

use crate::{
    config::WorkerConfig,
    engine::Engine,
    model::*,
    sync::{self, Entry},
    wire,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    sync::{Mutex, mpsc},
};
use tokio_util::sync::CancellationToken;
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Options {
    pub server: String,
    pub cert: PathBuf,
    pub token_file: PathBuf,
    pub data: PathBuf,
    pub config: Option<PathBuf>,
}
pub async fn worker(opts: Options) -> Result<()> {
    worker_managed(opts, None, None, false, None).await
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    #[serde(flatten)]
    pub options: Options,
}
pub async fn worker_managed(
    opts: Options,
    control: Option<PathBuf>,
    injected_token: Option<String>,
    parent_pipe: bool,
    work_directory: Option<PathBuf>,
) -> Result<()> {
    worker_managed_with_desktop(
        opts,
        control,
        injected_token,
        parent_pipe,
        work_directory,
        None,
    )
    .await
}

pub async fn worker_managed_with_desktop(
    opts: Options,
    control: Option<PathBuf>,
    injected_token: Option<String>,
    parent_pipe: bool,
    work_directory: Option<PathBuf>,
    desktop_data: Option<PathBuf>,
) -> Result<()> {
    let mut tokens = std::collections::BTreeMap::new();
    if let Some(token) = injected_token {
        tokens.insert("primary".to_owned(), token);
    }
    worker_profiles_with_desktop(
        vec![Profile {
            id: "primary".into(),
            name: opts.server.to_string(),
            options: opts,
        }],
        control,
        tokens,
        parent_pipe,
        work_directory,
        desktop_data,
    )
    .await
}
pub async fn worker_profiles(
    profiles: Vec<Profile>,
    control: Option<PathBuf>,
    tokens: std::collections::BTreeMap<String, String>,
    parent_pipe: bool,
    work_directory: Option<PathBuf>,
) -> Result<()> {
    worker_profiles_with_desktop(profiles, control, tokens, parent_pipe, work_directory, None).await
}

pub async fn worker_profiles_with_desktop(
    profiles: Vec<Profile>,
    control: Option<PathBuf>,
    tokens: std::collections::BTreeMap<String, String>,
    parent_pipe: bool,
    work_directory: Option<PathBuf>,
    desktop_data: Option<PathBuf>,
) -> Result<()> {
    anyhow::ensure!(
        !profiles.is_empty() && profiles.len() <= 16,
        "one to sixteen server connections required"
    );
    let mut ids = std::collections::BTreeSet::new();
    let mut paths = std::collections::BTreeSet::new();
    let mut targets = std::collections::BTreeSet::new();
    for profile in &profiles {
        anyhow::ensure!(
            profile.id == "primary" || uuid::Uuid::parse_str(&profile.id).is_ok(),
            "invalid connection id"
        );
        anyhow::ensure!(
            ids.insert(profile.id.clone())
                && paths.insert(profile.options.data.clone())
                && targets.insert(profile.options.server.clone()),
            "duplicate connection id, data directory or server address"
        );
    }
    let work_directory = work_directory
        .or_else(|| std::env::home_dir().map(|home| home.join("macrun-work")))
        .ok_or_else(|| {
            anyhow::anyhow!("cannot find the worker's home directory; set --work-directory")
        })?;
    anyhow::ensure!(
        work_directory.is_absolute(),
        "work directory must be absolute"
    );
    std::fs::create_dir_all(&work_directory)?;
    let work_directory = std::fs::canonicalize(work_directory)?;
    let mut locks = Vec::new();
    for profile in &profiles {
        locks.push(wire::lock(&profile.options.data)?);
    }
    let identity = profiles[0].options.data.join("client-id");
    let client_id = if identity.exists() {
        std::fs::read_to_string(&identity)?.trim().to_owned()
    } else {
        let value = id();
        wire::private_write(&identity, value.as_bytes())?;
        value
    };
    anyhow::ensure!(
        uuid::Uuid::parse_str(&client_id).is_ok(),
        "invalid saved client identity"
    );
    let shutdown = CancellationToken::new();
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    if parent_pipe {
        let stop = shutdown.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 1];
            let _ = std::io::stdin().read(&mut buf);
            stop.cancel();
        });
    }
    let sync_lock = Arc::new(Mutex::new(()));
    let mut locals = Vec::new();
    let mut jobs = Vec::new();
    let mut engines = Vec::new();
    // Prepare every connection before spawning: a configuration failure cannot leave orphan jobs.
    for profile in profiles {
        let opts = &profile.options;
        let config = if let Some(path) = &opts.config {
            toml::from_str(&std::fs::read_to_string(path)?)?
        } else {
            WorkerConfig::default()
        };
        let engine = Engine::open_with_work_directory(
            opts.data.clone(),
            config,
            Some(work_directory.clone()),
        )?;
        engine.prune_history().await?;
        let endpoint = wire::client(&opts.cert)?;
        let token = tokens.get(&profile.id).cloned().unwrap_or(
            std::fs::read_to_string(&opts.token_file)
                .unwrap_or_default()
                .trim()
                .to_owned(),
        );
        anyhow::ensure!(
            !token.is_empty(),
            "missing credential for connection {}",
            profile.id
        );
        let (tx, rx) = tokio::sync::watch::channel(crate::local::ConnectionState::initial(
            opts.server.to_string(),
        ));
        locals.push(crate::local::LocalConnection {
            id: profile.id.clone(),
            name: profile.name.clone(),
            engine: engine.clone(),
            connection: rx,
        });
        engines.push(engine.clone());
        jobs.push((profile, endpoint, token, engine, tx));
    }
    use crate::storage::{Inventory, Role, Root};
    let mut work = Root::builtin(work_directory, Role::WorkerWork, None)?;
    for local in &locals {
        for namespace in local.engine.inventory_namespaces() {
            work.register_namespace(namespace, &local.id);
        }
    }
    let mut roots = vec![work];
    if let Some(desktop_data) = &desktop_data {
        roots.push(Root::builtin(
            desktop_data.clone(),
            Role::DesktopData,
            Some("primary"),
        )?);
    }
    for local in &locals {
        roots.push(Root::builtin(
            local.engine.inventory_data().to_owned(),
            Role::WorkerData,
            Some(&local.id),
        )?);
        roots.extend(local.engine.inventory_config().roots(Some(&local.id))?);
    }
    let inventory = Inventory::with_policy(
        engines[0].inventory_data().to_owned(),
        roots,
        "worker",
        engines[0].inventory_config().policy.clone(),
    )?;
    let log_root = desktop_data
        .as_deref()
        .unwrap_or_else(|| engines[0].inventory_data());
    let _log = match crate::storage::logs::configure(
        "worker",
        log_root,
        engines[0].inventory_data(),
        inventory.effective_policy()?,
        desktop_data.is_none() || !parent_pipe,
    ) {
        Ok(log) => log,
        Err(error) => {
            crate::logging::event(
                "worker",
                "storage_log_unavailable",
                json!({"error":error.to_string()}),
            );
            None
        }
    };
    let mut tasks = tokio::task::JoinSet::new();
    {
        let inventory = inventory.clone();
        let stop = shutdown.clone();
        let engines = engines.clone();
        tasks.spawn(async move {
            inventory
                .run(stop, || async {
                    let mut activity = crate::storage::Activity {
                        paths: crate::workspace::active_paths(),
                        ..Default::default()
                    };
                    for engine in &engines {
                        activity.merge(engine.inventory_activity().await);
                    }
                    activity
                })
                .await;
            Ok(())
        });
    }
    {
        let inventory = inventory.clone();
        let engines = engines.clone();
        let stop = shutdown.clone();
        tasks.spawn(async move {
            let mut clock = tokio::time::interval(Duration::from_secs(60));
            clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = clock.tick() => {
                        if let Err(error) = maintain_storage(&inventory, &engines).await {
                            crate::logging::event("worker", "storage_maintenance_failed", json!({"error":error.to_string()}));
                        }
                    }
                }
            }
            Ok(())
        });
    }
    let disconnect = CancellationToken::new();
    let wants_fleet = control.is_some();
    for (profile, endpoint, token, engine, connection) in jobs {
        let lock = sync_lock.clone();
        let stop = disconnect.clone();
        let client = client_id.clone();
        let inventory = inventory.clone();
        tasks.spawn(async move {
            run_connection(
                endpoint,
                stop,
                Session {
                    wants_fleet,
                    opts: profile.options,
                    token,
                    instance: id(),
                    client_id: client,
                    connection_id: profile.id,
                    engine,
                    sync_lock: lock,
                    connection,
                    inventory,
                },
            )
            .await
        });
    }
    if let Some(socket) = control {
        let stop = shutdown.clone();
        tasks.spawn(async move {
            let result = crate::local::serve_connections_with_inventory(
                socket,
                locals,
                stop.clone(),
                Some(inventory),
            )
            .await;
            if result.is_err() {
                stop.cancel();
            }
            result
        });
    }
    let cleanup = engines.clone();
    let stop = shutdown.clone();
    tasks.spawn(async move {loop{tokio::select!{_=stop.cancelled()=>break,_=tokio::time::sleep(Duration::from_secs(3600))=>{for engine in &cleanup{if engine.prune_history().await.is_err(){crate::logging::event("worker","storage_cleanup_failed",json!({}));}}}}}Ok(())});
    let mut outcome = tokio::select! {
        _=shutdown.cancelled()=>Ok(()),
        result=tokio::signal::ctrl_c()=>result.map_err(anyhow::Error::from),
        _=terminate.recv()=>Ok(()),
        result=tasks.join_next()=>match result {
            Some(Ok(result)) => result,
            Some(Err(error)) => Err(error.into()),
            None => Ok(()),
        }
    };
    shutdown.cancel();
    for engine in &engines {
        engine.stop_admission().await;
    }
    for result in
        futures_util::future::join_all(engines.iter().map(|engine| engine.shutdown())).await
    {
        if let Err(error) = result
            && outcome.is_ok()
        {
            outcome = Err(error);
        }
    }
    disconnect.cancel();
    while let Some(result) = tasks.join_next().await {
        let result = result.map_err(anyhow::Error::from).and_then(|r| r);
        if outcome.is_ok() {
            outcome = result;
        }
    }
    drop(locks);
    outcome
}
struct Session {
    wants_fleet: bool,
    opts: Options,
    token: String,
    instance: String,
    client_id: String,
    connection_id: String,
    engine: Arc<Engine>,
    sync_lock: Arc<Mutex<()>>,
    connection: tokio::sync::watch::Sender<crate::local::ConnectionState>,
    inventory: Arc<crate::storage::Inventory>,
}
async fn run_connection(
    endpoint: quinn::Endpoint,
    shutdown: CancellationToken,
    state: Session,
) -> Result<()> {
    let connection = &state.connection;
    let mut retry = 1;
    loop {
        let attempt = async {
            connection.send_modify(|s|{s.state="connecting".into();s.checks=json!({"transport":false,"certificate":false,"authentication":false,"protocol":false});});
            let conn =
                crate::transport::connect(&endpoint, &state.opts.server, &state.opts.cert).await?;
            connection.send_modify(|s| {
                s.checks["transport"] = json!(true);
                s.checks["certificate"] = json!(true);
            });
            session(conn, &state).await
        };
        tokio::select! {r=attempt=>{connection.send_modify(|s|{s.state="disconnected".into();s.fleet=None;s.since=now();s.rtt_ms=None;s.error=r.as_ref().err().map(ToString::to_string);});},_=shutdown.cancelled()=>break}
        tokio::select! {_=tokio::time::sleep(Duration::from_secs(retry))=>{},_=shutdown.cancelled()=>break}
        retry = (retry * 2).min(5);
    }
    endpoint.close(0u32.into(), b"worker stopped");
    Ok(())
}
async fn session(conn: crate::transport::Connection, state: &Session) -> Result<()> {
    let Session {
        wants_fleet,
        opts,
        token,
        instance,
        client_id,
        connection_id,
        engine,
        sync_lock,
        connection,
        inventory,
    } = state;
    let (mut out, mut input) = conn.open_bi().await?;
    out.set_priority(10)?;
    let mut status = json!({"ready":true,"transport":conn.name(),"platform":std::env::consts::OS,"version":env!("CARGO_PKG_VERSION"),"instance":instance,"client_id":client_id,"work_directory":engine.work_directory(),"capabilities":["sync_stream_v1", "sync_delta_pack_v1","binary_transfer_v1","artifact_refs_v1","performance_metrics_v1",WORKSPACE_PATHS,crate::server_work::MANAGED_WORKSPACE,crate::storage::CAPABILITY,crate::storage::lifecycle::CAPABILITY],"name":sysinfo::System::host_name().unwrap_or_else(||"Macrun client".into())});
    if *wants_fleet {
        status["capabilities"]
            .as_array_mut()
            .unwrap()
            .push(json!(crate::storage::fleet::CAPABILITY));
    }
    wire::send(
        &mut out,
        &Control::Hello {
            protocol: PROTOCOL,
            token: token.clone(),
            instance: instance.clone(),
            status: status.clone(),
        },
    )
    .await?;
    match wire::recv::<_, Control>(&mut input).await? {
        Control::Welcome { protocol } if protocol == PROTOCOL => {
            connection.send_modify(|s| {
                s.checks["authentication"] = json!(true);
                s.checks["protocol"] = json!(true);
            });
        }
        Control::Reject { error } => anyhow::bail!("{}", error),
        other => anyhow::bail!("registration refused: {other:?}"),
    }
    crate::logging::event(
        "worker",
        "connected",
        json!({"server":opts.server.to_string(),"instance":instance}),
    );
    connection.send_modify(|s| {
        s.state = "connected".into();
        s.since = now();
        s.rtt_ms = conn.rtt().map(|r| r.as_millis() as u64);
        s.error = None;
    });
    let mut rx = wire::read_channel::<_, Control>(input);
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    let mut last = now();
    loop {
        tokio::select! {
            m=rx.recv()=>{if let Control::Heartbeat{status}=m.ok_or_else(||anyhow::anyhow!("control closed"))?? {
                last=now();
                if *wants_fleet {
                    connection.send_modify(|s|{
                        s.fleet=(status[crate::storage::fleet::CAPABILITY]==true).then(||crate::local::FleetReader(conn.clone()));
                    });
                }
            }},
            stream=conn.accept_bi()=>{let (out,input)=stream?;let e=engine.clone();let c=conn.clone();let lock=sync_lock.clone();let source=connection_id.to_owned();let inventory=inventory.clone();tokio::spawn(async move {if handle(out,input,c,e,lock,source,inventory).await.is_err(){crate::logging::event("worker", "request_error", json!({"reason":"request_decode_or_transport_failed"}));}});},
            _=tick.tick()=>{connection.send_modify(|s|s.rtt_ms=conn.rtt().map(|r|r.as_millis() as u64));if now()-last>15000{conn.close(1u32.into(),b"heartbeat timeout");anyhow::bail!("heartbeat timeout");}wire::send(&mut out,&Control::Heartbeat{status:status.clone()}).await?;},
            _=conn.closed()=>break,
        }
    }
    Ok(())
}
async fn handle(
    mut out: crate::transport::SendStream,
    mut input: crate::transport::RecvStream,
    conn: crate::transport::Connection,
    engine: Arc<Engine>,
    lock: Arc<Mutex<()>>,
    source: String,
    inventory: Arc<crate::storage::Inventory>,
) -> Result<()> {
    let mut task: Task =
        tokio::time::timeout(Duration::from_secs(30), wire::recv(&mut input)).await??;
    out.set_priority(if crate::transfer::supported(&task.request.kind) {
        -1
    } else {
        5
    })?;
    if source != "primary" {
        if let Some(request) = task.request.args["request_id"].as_str() {
            task.request.args["request_id"] = json!(scoped_id(&source, request));
        }
        if matches!(
            task.request.kind.as_str(),
            "task.get" | "task.wait" | "task.cancel" | "artifact.download"
        ) && let Some(task_id) = task.request.args["task_id"].as_str()
            && !engine.owns_task(task_id)
        {
            task.request.args["task_id"] = json!(scoped_id(&source, task_id));
        }
    }
    if matches!(
        task.request.kind.as_str(),
        "storage.report" | "storage.scan"
    ) {
        let reply = match inventory.reply(&task.request.kind, task.request.args, Some(&source)) {
            Ok(value) => Reply::Status { value },
            Err(error) => Reply::Error {
                error: Fault::new("storage_error", error),
            },
        };
        wire::send(&mut out, &reply).await?;
        out.finish()?;
        return Ok(());
    }
    if crate::storage::lifecycle::supported(&task.request.kind) {
        let result = storage_operation(
            inventory,
            std::slice::from_ref(&engine),
            &task.request.kind,
            task.request.args,
            Some(source),
        )
        .await;
        let reply = match result {
            Ok(value) => Reply::Status { value },
            Err(error) => Reply::Error {
                error: Fault::new("storage_error", error),
            },
        };
        wire::send(&mut out, &reply).await?;
        out.finish()?;
        return Ok(());
    }
    let mut log = crate::logging::Operation::new("worker", &task.request.kind, &task.job_id);
    log.context(&task.request.args);
    if crate::transfer::supported(&task.request.kind) {
        let download = match engine.begin_download(&task.request.kind).await {
            Ok(guard) => guard,
            Err(error) => {
                let error = error
                    .downcast_ref::<Fault>()
                    .cloned()
                    .unwrap_or_else(|| Fault::new("transfer_failed", error.to_string()));
                log.send(&mut out, &Reply::Error { error }).await?;
                out.finish()?;
                return Ok(());
            }
        };
        let transfer = crate::transfer::serve_observed(
            &task.request.kind,
            &task.request.args,
            &mut input,
            &mut out,
            &engine,
            Some(conn.name()),
            conn.rtt(),
        )
        .await;
        match transfer {
            Ok(succeeded) => log.status(if succeeded { "succeeded" } else { "failed" }),
            Err(error) => {
                log.send(
                    &mut out,
                    &Reply::Error {
                        error: Fault::new("transfer_failed", error),
                    },
                )
                .await?;
            }
        }
        out.finish()?;
        if download.is_some() {
            tokio::select! {
                _=engine.download_stop().cancelled()=>{},
                _=tokio::time::timeout(Duration::from_secs(5),out.stopped())=>{},
            }
        }
        return Ok(());
    }
    if task.request.kind != "sync" {
        let r = engine.handle(&task.request.kind, task.request.args).await;
        let reply = match r {
            Ok(value) => Reply::Status { value },
            Err(e) => Reply::Error {
                error: e
                    .downcast_ref::<Fault>()
                    .cloned()
                    .unwrap_or_else(|| Fault::new("operation_failed", e)),
            },
        };
        log.send(&mut out, &reply).await?;
        out.finish()?;
        return Ok(());
    }
    // Resolve on the worker before negotiating the manifest, using its current
    // directory settings rather than the server's filesystem or home directory.
    let managed = task.project.remote_root.is_empty();
    let resolved = async {
        let root = engine
            .sync_root(
                &task.project.remote_root,
                task.request.args["keep_workspace"] == true,
            )
            .await?;
        let guard = engine.pin_workspace(&root)?;
        let mirror_guard =
            crate::workspace::Lease::pin(&[engine.sync_state_for_resolved_root(&root)])?;
        Ok::<_, anyhow::Error>((root, guard, mirror_guard))
    }
    .await;
    let _workspace_guard = match resolved {
        Ok((root, guard, mirror_guard)) => {
            task.project.remote_root = root.to_string_lossy().into_owned();
            (guard, mirror_guard)
        }
        Err(error) => {
            log.status("failed");
            if task.request.args["stream_sync"] == true
                && task.request.args[WORKSPACE_PATHS] != true
            {
                // Older servers expect to finish manifest negotiation first.
                wire::send(&mut out, &Event::ManifestMatch { matched: true }).await?;
            }
            let error = error
                .downcast_ref::<Fault>()
                .cloned()
                .unwrap_or_else(|| Fault::new("invalid_config", error));
            wire::send(&mut out, &Event::Done { error: Some(error) }).await?;
            out.finish()?;
            return Ok(());
        }
    };
    let capture = engine.metrics_capture(&json!({"remote_root":task.project.remote_root}));
    capture.update(|m| {
        m.remote_job_id = Some(task.job_id.clone());
        m.transport = Some(conn.name().into());
        m.rtt_ms = conn.rtt().map(|r| r.as_secs_f64() * 1000.0);
        m.strict = Some(task.request.args["strict"] == true);
        m.optimized_sync = Some(task.request.args["optimized_sync"] == true);
    });
    let negotiation = capture
        .scope(async {
            let _phase = crate::metrics::phase("manifest_receive");
            if task.request.args["stream_sync"] == true {
                let root = task.project.root();
                let state = engine
                    .sync_state_for_resolved_root(&root)
                    .join("manifest.json");
                let cached = crate::wire::blocking(move || sync::read_manifest(&state)).await?;
                let matched = cached.as_ref().ok().is_some_and(|m| {
                    sync::digest(m).ok().as_deref() == task.request.args["manifest_digest"].as_str()
                });
                crate::metrics::set("files", "manifest_match", u64::from(matched));
                wire::send(&mut out, &Event::ManifestMatch { matched }).await?;
                task.manifest = Some(if matched {
                    cached?
                } else {
                    tokio::time::timeout(
                        Duration::from_secs(task.project.sync_timeout_seconds),
                        sync::recv_manifest(&mut input),
                    )
                    .await??
                });
            }
            Ok::<_, anyhow::Error>(())
        })
        .await;
    if let Err(error) = negotiation {
        if let Ok((ident, _)) = engine
            .begin_external(
                "sync",
                json!({"remote_root":task.project.remote_root,"job_id":task.job_id}),
            )
            .await
        {
            let _ = engine
                .finish_external_metrics(
                    &ident,
                    Some(error.to_string()),
                    Some("sync_failed"),
                    Some(capture.snapshot(true)),
                )
                .await;
        }
        return Err(error);
    }
    let legacy_guard = if task.request.args["stream_sync"] == true {
        Ok(None)
    } else {
        lock.try_lock().map(Some)
    };
    let Ok(_guard) = legacy_guard else {
        log.status("busy");
        wire::send(
            &mut out,
            &Event::Done {
                error: Some(Fault::new("busy", "another sync is active")),
            },
        )
        .await?;
        out.finish()?;
        return Ok(());
    };
    let (ident, cancel) = match engine
        .begin_external(
            "sync",
            json!({"remote_root":task.project.remote_root,"job_id":task.job_id}),
        )
        .await
    {
        Ok(v) => v,
        Err(e) => {
            let error = e
                .downcast_ref::<Fault>()
                .cloned()
                .unwrap_or_else(|| Fault::new("operation_failed", e));
            wire::send(&mut out, &Event::Done { error: Some(error) }).await?;
            out.finish()?;
            return Ok(());
        }
    };
    let (tx, mut rx) = mpsc::channel(64);
    let writing = capture.clone();
    let writer = tokio::spawn(async move {
        writing
            .scope(async move {
                while let Some(event) = rx.recv().await {
                    if wire::send(&mut out, &event).await.is_err() {
                        break;
                    }
                }
                let _ = out.finish();
            })
            .await
    });
    if managed {
        detail(
            &tx,
            json!({"workspace_root":task.project.remote_root,"managed_workspace":true}),
        )
        .await;
    }
    let r = capture
        .scope(receive_sync(
            &task, &mut input, &conn, &cancel, &tx, &engine, &ident,
        ))
        .await;
    engine
        .finish_external_metrics(
            &ident,
            r.as_ref().err().map(ToString::to_string),
            r.as_ref().err().map(|e| e.code.as_str()),
            Some(capture.snapshot(true)),
        )
        .await?;
    log.status(if r.is_ok() { "succeeded" } else { "failed" });
    let _ = tx.send(Event::Done { error: r.err() }).await;
    drop(tx);
    let _ = writer.await;
    Ok(())
}
#[allow(clippy::too_many_arguments)]
async fn receive_sync(
    task: &Task,
    input: &mut crate::transport::RecvStream,
    conn: &crate::transport::Connection,
    cancel: &CancellationToken,
    tx: &mpsc::Sender<Event>,
    engine: &Engine,
    ident: &str,
) -> Outcome<()> {
    if let Some(manifest) = task.manifest.clone() {
        progress(tx, "syncing").await;
        let root = task.project.root();
        let state = engine.sync_state_for_resolved_root(&root);
        let lease = Arc::new(
            crate::workspace::Lease::acquire(std::slice::from_ref(&root)).map_err(sync_error)?,
        );
        let streamed = task.request.args["stream_sync"] == true;
        let operation = async {
            let r = root.clone();
            let st = state.clone();
            let guard = lease.clone();
            let strict = task.request.args["strict"] == true;
            let before = std::time::Instant::now();
            let receiver = Arc::new(
                crate::wire::blocking(move || {
                    let _phase = crate::metrics::phase("prepare");
                    let _guard = guard;
                    let receiver = sync::Receiver::prepare_with(&r, &st, manifest, strict)?;
                    crate::storage::lifecycle::record_mirror_source(&st, &r).map_err(sync_error)?;
                    Ok::<_, Fault>(receiver)
                })
                .await
                .map_err(sync_error)??,
            );
            crate::metrics::set("files", "changed", receiver.needed.len() as u64);
            crate::metrics::set("bytes", "payload", 0);
            crate::metrics::set("files", "noop", u64::from(receiver.needed.is_empty()));
            let logical = receiver
                .needed
                .iter()
                .filter_map(|p| match receiver.manifest.entries.get(p) {
                    Some(crate::sync::Entry::File { size, .. }) => Some(*size),
                    _ => None,
                })
                .fold(0u64, u64::saturating_add);
            crate::metrics::set("bytes", "changed_logical", logical);
            let prepare_ms = before.elapsed().as_millis();
            let mut bytes = 0;
            let mut files = 0;
            let mut reused_bytes = 0;
            let mut packs = 0;
            if task.request.args["optimized_sync"] == true {
                let r = receiver.clone();
                let guard = lease.clone();
                let offers = crate::wire::blocking(move || {
                    let _phase = crate::metrics::phase("delta_signatures");
                    let _guard = guard;
                    crate::sync_transfer::offers(&r)
                })
                .await
                .map_err(sync_error)?
                .map_err(sync_error)?;
                crate::sync_transfer::send_offers(tx, &offers)
                    .await
                    .map_err(sync_error)?;
                let transfer = crate::metrics::phase("receive_install");
                let stats =
                    crate::sync_transfer::receive(input, receiver.clone(), &offers, lease.clone())
                        .await
                        .map_err(sync_error)?;
                drop(transfer);
                bytes = stats.bytes;
                files = stats.files;
                reused_bytes = stats.reused_bytes;
                packs = stats.packs;
            } else {
                if streamed {
                    for paths in receiver.needed.chunks(256) {
                        tx.send(Event::NeedPage {
                            paths: paths.to_vec(),
                            last: false,
                        })
                        .await
                        .map_err(disconnected)?;
                    }
                    tx.send(Event::NeedPage {
                        paths: vec![],
                        last: true,
                    })
                    .await
                    .map_err(disconnected)?;
                } else {
                    tx.send(Event::Need {
                        paths: receiver.needed.clone(),
                    })
                    .await
                    .map_err(disconnected)?;
                }

                engine
                    .external_progress(
                        ident,
                        json!({"received":0,"total":receiver.needed.len(),"bytes":0}),
                    )
                    .await
                    .map_err(sync_error)?;
                let mut remaining: std::collections::BTreeSet<_> =
                    receiver.needed.iter().cloned().collect();
                let mut progress_at = std::time::Instant::now();
                while !remaining.is_empty() {
                    let mut uni = if streamed {
                        None
                    } else {
                        Some(conn.accept_uni().await.map_err(disconnected)?)
                    };
                    let stream = if let Some(s) = uni.as_mut() {
                        s
                    } else {
                        &mut *input
                    };
                    let h: FileHeader = wire::recv(stream).await.map_err(disconnected)?;
                    if h.job_id != task.job_id || !remaining.remove(&h.path) {
                        return Err(Fault::new("sync_failed", "unexpected file stream"));
                    }
                    let Some(Entry::File { size, .. }) = receiver.manifest.entries.get(&h.path)
                    else {
                        return Err(Fault::new("sync_failed", "unexpected entry"));
                    };
                    if h.size != *size {
                        return Err(Fault::new("sync_failed", "size mismatch"));
                    }
                    let tempdir = root.join(".macrun/incoming");
                    tokio::fs::create_dir_all(&tempdir)
                        .await
                        .map_err(sync_error)?;
                    let temp = tempdir.join(id());
                    let mut f = tokio::fs::File::create(&temp).await.map_err(sync_error)?;
                    let copied = tokio::io::copy(
                        &mut tokio::io::AsyncReadExt::take(
                            crate::metrics::Metered::new(stream, "payload"),
                            if streamed { *size } else { size + 1 },
                        ),
                        &mut f,
                    )
                    .await
                    .map_err(sync_error)?;
                    f.flush().await.map_err(sync_error)?;
                    f.sync_all().await.map_err(sync_error)?;
                    drop(f);
                    if copied != *size {
                        return Err(Fault::new("sync_failed", "truncated file"));
                    }
                    let installer = receiver.clone();
                    let guard = lease.clone();
                    crate::wire::blocking(move || {
                        let _guard = guard;
                        installer.install(&h.path, &temp)
                    })
                    .await
                    .map_err(sync_error)??;
                    bytes += copied;
                    files += 1;
                    if remaining.is_empty() || progress_at.elapsed() >= Duration::from_millis(250) {
                        engine
                        .external_progress(
                            ident,
                            json!({"received":files,"total":receiver.needed.len(),"bytes":bytes}),
                        )
                        .await
                        .map_err(sync_error)?;
                        progress_at = std::time::Instant::now();
                    }
                }
            }
            engine
                .external_progress(
                    ident,
                    json!({"received":files,"total":receiver.needed.len(),"bytes":bytes}),
                )
                .await
                .map_err(sync_error)?;
            let manifest = if streamed {
                let Event::ConfirmManifest { digest } =
                    wire::recv(input).await.map_err(disconnected)?
                else {
                    return Err(Fault::new("sync_failed", "missing source confirmation"));
                };
                if sync::digest(&receiver.manifest).map_err(sync_error)? != digest {
                    return Err(Fault::new("source_changed", "source manifest differs"));
                }
                receiver.manifest.clone()
            } else {
                let Event::SyncCommit { manifest } =
                    wire::recv(input).await.map_err(disconnected)?
                else {
                    return Err(Fault::new("sync_failed", "missing source confirmation"));
                };
                manifest
            };
            let commit = receiver.clone();
            let guard = lease.clone();
            let before = std::time::Instant::now();
            crate::wire::blocking(move || {
                let _guard = guard;
                commit.commit(&manifest)
            })
            .await
            .map_err(sync_error)??;
            let generation = crate::workspace::generation(&root).map_err(sync_error)?;
            detail(tx,json!({"generation":generation,"workspace_root":root,"sync":{"files":receiver.needed.len(),"bytes":bytes,"reused_bytes":reused_bytes,"packs":packs,"skipped":receiver.manifest.skipped,"prepare_ms":prepare_ms,"commit_ms":before.elapsed().as_millis()}})).await;
            Ok(())
        };
        tokio::select! {result=operation=>result?,_=cancel.cancelled()=>return Err(Fault::new("cancelled","sync cancelled")),_=tokio::time::sleep(Duration::from_secs(task.project.sync_timeout_seconds))=>return Err(Fault::new("timed_out","sync timeout"))}
    }
    Ok(())
}
fn disconnected(e: impl ToString) -> Fault {
    Fault::new("worker_disconnected", e)
}
fn sync_error(e: impl ToString) -> Fault {
    Fault::new("sync_failed", e)
}
async fn progress(tx: &mpsc::Sender<Event>, phase: &str) {
    let _ = tx
        .send(Event::Progress {
            phase: phase.into(),
        })
        .await;
}
async fn detail(tx: &mpsc::Sender<Event>, value: Value) {
    let _ = tx.send(Event::Detail { value }).await;
}

fn scoped_id(source: &str, request: &str) -> String {
    let digest = blake3::hash(format!("macrun-request:{source}:{request}").as_bytes());
    uuid::Uuid::from_slice(&digest.as_bytes()[..16])
        .unwrap()
        .to_string()
}

async fn storage_guard(
    engines: &[Arc<Engine>],
) -> (Vec<tokio::sync::OwnedMutexGuard<()>>, Vec<PathBuf>) {
    let mut guards = Vec::with_capacity(engines.len());
    let mut roots = Vec::with_capacity(engines.len());
    for engine in engines {
        guards.push(engine.storage_admission().await);
        roots.push(engine.inventory_data().to_owned());
    }
    (guards, roots)
}

fn protections(roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut result = crate::workspace::active_paths();
    for root in roots {
        result.extend(Engine::protected_workspaces(root)?);
    }
    Ok(result)
}

async fn maintain_storage(
    inventory: &Arc<crate::storage::Inventory>,
    engines: &[Arc<Engine>],
) -> Result<()> {
    let (guard, roots) = storage_guard(engines).await;
    let service = inventory.clone();
    crate::wire::blocking(move || {
        let _guard = guard;
        let protected = protections(&roots)?;
        let policy = service.effective_policy()?;
        if policy.automatic {
            for root in &roots {
                crate::storage::dedup::maintain(root, policy.tombstone_ttl(), crate::model::now())?;
            }
        }
        service.maintain(&protected)
    })
    .await?
}

pub(crate) async fn storage_operation(
    inventory: Arc<crate::storage::Inventory>,
    engines: &[Arc<Engine>],
    kind: &str,
    args: Value,
    profile: Option<String>,
) -> Result<Value> {
    use crate::storage::lifecycle::{Caller, mutates};
    let mutating = mutates(kind, &args);
    let (guards, roots) = if mutating {
        storage_guard(engines).await
    } else {
        Default::default()
    };
    let mut active = Vec::new();
    if mutating {
        for engine in engines {
            active.extend(engine.inventory_activity().await.paths);
        }
    }
    let kind = kind.to_owned();
    let engines = engines.to_vec();
    crate::wire::blocking(move || {
        let _guards = guards;
        let actor = profile.as_deref().unwrap_or("worker_control");
        active.extend(protections(&roots)?);
        let result = inventory.lifecycle(
            &kind,
            args,
            Caller {
                profile: profile.as_deref(),
                actor,
            },
            &active,
        )?;
        if kind == "storage.clean"
            && result["dry_run"] == false
            && let Some(path) = result["item"]["path"].as_str()
        {
            for engine in &engines {
                engine.storage_task_removed(std::path::Path::new(path));
            }
        }
        Ok(result)
    })
    .await?
}

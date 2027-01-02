use base64::{Engine, engine::general_purpose::STANDARD};
use clap::{Parser, Subcommand};
use macrun::{frontend, model::id, wire};
use serde_json::json;
use std::{path::PathBuf, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[derive(Parser)]
#[command(
    version,
    about = "Generic remote commands, files, directory sync and local MCP tools"
)]
struct Cli {
    #[arg(
        long,
        global = true,
        env = "MACRUN_SOCKET",
        default_value = "/tmp/macrun.sock"
    )]
    socket: PathBuf,
    /// Target a stable client ID from status; mandatory when more than one client is online.
    #[arg(long, global = true, env = "MACRUN_CLIENT")]
    client: Option<String>,
    #[arg(long, global = true, default_value = ".")]
    workspace: PathBuf,
    #[command(subcommand)]
    command: Cmd,
}
#[derive(Subcommand)]
enum Cmd {
    /// Generate a single-use invitation, valid for ten minutes.
    Invite {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        server: String,
    },
    Init {
        #[arg(long)]
        data: PathBuf,
    },
    Serve {
        #[arg(long, default_value = "0.0.0.0:7443")]
        listen: std::net::SocketAddr,
        /// Opt-in TLS/Yamux listener for TCP-only networks.
        #[arg(long)]
        tcp_listen: Option<std::net::SocketAddr>,
        #[arg(long)]
        data: PathBuf,
        /// Server work directory for downloads and managed scratch folders. Defaults to <data>/work.
        #[arg(long)]
        work_directory: Option<PathBuf>,
        /// Server TOML configuration with an optional [storage] table.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Worker {
        #[arg(long, required_unless_present = "connections")]
        server: Option<String>,
        #[arg(long, required_unless_present = "connections")]
        cert: Option<PathBuf>,
        #[arg(long, required_unless_present = "connections")]
        token_file: Option<PathBuf>,
        /// JSON array of named server profiles. Credentials stay in files or the inherited pipe.
        #[arg(long, conflicts_with_all=["server","cert","token_file","config"])]
        connections: Option<PathBuf>,
        /// Read credentials from the inherited pipe, never from process arguments.
        #[arg(long)]
        token_stdin: bool,
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        config: Option<PathBuf>,
        /// Fixed workspace for this worker. Defaults to ~/macrun-work.
        #[arg(long)]
        work_directory: Option<PathBuf>,
        /// Private local control socket for the desktop application.
        #[arg(long)]
        control_socket: Option<PathBuf>,
        /// Desktop application data directory included in inventory.
        #[arg(long, hide = true)]
        desktop_data: Option<PathBuf>,
        /// Stop the worker and its tasks when the desktop parent closes stdin.
        #[arg(long)]
        parent_pipe: bool,
    },
    /// Expose generic tools to Claude Code using stdio MCP.
    Mcp,
    Status,
    /// Inspect indexed storage usage or request a background refresh.
    Storage {
        #[command(subcommand)]
        operation: StorageCmd,
    },
    /// Call any generic operation with JSON arguments (e.g. file.read, mcp.tools).
    Call {
        operation: String,
        #[arg(long, default_value = "{}")]
        args: String,
    },
    Exec {
        /// A worker directory. Defaults to --workspace-root or a new managed workspace.
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        workspace_root: Option<String>,
        #[arg(long)]
        generation: Option<String>,
        #[arg(long)]
        snapshot: bool,
        /// Retain the automatic workspace under the keep expiry policy.
        #[arg(long)]
        keep_workspace: bool,
        /// Measure these relative files/directories after execution (repeatable).
        #[arg(long = "output")]
        outputs: Vec<String>,
        #[arg(long, default_value_t = 0)]
        wait_ms: u64,
        #[arg(long)]
        request_id: Option<String>,
        #[arg(long, default_value_t = 3600)]
        timeout: u64,
        command: String,
    },
    Task {
        task_id: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
    },
    Cancel {
        task_id: String,
    },
    /// Synchronize once; --watch observes filesystem changes. Does not run commands.
    Sync {
        /// Override the destination configured in macrun.toml.
        #[arg(long, conflicts_with = "keep_workspace")]
        workspace_root: Option<String>,
        /// Retain an automatically allocated workspace under the keep expiry policy.
        #[arg(long, conflicts_with = "watch")]
        keep_workspace: bool,
        /// Bypass metadata hash caches on both ends.
        #[arg(long)]
        strict: bool,
        #[arg(long)]
        watch: bool,
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
    },
    /// Create, list, or remove managed temporary folders.
    Scratch {
        /// Label prefix for the temporary folder.
        #[arg(long, conflicts_with_all = ["remove", "list"])]
        name: Option<String>,
        /// Remove a managed scratch folder created by `macrun scratch`.
        #[arg(long, conflicts_with = "list")]
        remove: Option<PathBuf>,
        /// List managed scratch folders.
        #[arg(long)]
        list: bool,
        /// Operate on the selected worker's workspaces.
        #[arg(long, conflicts_with = "run")]
        worker: bool,
        /// Retain a new workspace under the keep expiry policy.
        #[arg(long, conflicts_with_all = ["remove", "list", "in_workspace"])]
        keep: bool,
        /// Run a local shell command inside a pinned server workspace.
        #[arg(long, conflicts_with_all = ["remove", "list"])]
        run: Option<String>,
        /// Run in an existing server scratch folder and leave it for collection.
        #[arg(long = "in", requires = "run", conflicts_with = "name")]
        in_workspace: Option<PathBuf>,
    },
    Download {
        /// Retain a new download workspace under the keep expiry policy.
        #[arg(long, conflicts_with = "local")]
        keep: bool,
        /// Keep a verified partial file and resume against the same remote version.
        #[arg(long)]
        resume: bool,
        remote: String,
        /// Local destination inside the server work directory; omit to create a managed scratch folder.
        local: Option<PathBuf>,
    },
    Upload {
        /// Retain a new worker upload workspace under the keep expiry policy.
        #[arg(long, conflicts_with = "remote")]
        keep: bool,
        /// Reuse this UUID to resume an interrupted binary upload.
        #[arg(long)]
        transfer_id: Option<String>,
        local: PathBuf,
        /// Worker destination; omit to use a newly allocated workspace.
        remote: Option<String>,
    },
}
#[derive(Subcommand)]
enum StorageCmd {
    /// Read the latest stored report.
    Report(StorageArgs),
    /// Queue a bounded background refresh and return the latest report.
    Scan(StorageArgs),
    /// Preview cleanup or confirm a previously previewed path.
    Clean {
        #[command(flatten)]
        target: StorageTarget,
        path: Option<PathBuf>,
        #[arg(long, requires = "path")]
        confirm: Option<String>,
        #[command(flatten)]
        page: StoragePage,
    },
    /// Adopt a directory within a configured storage root.
    Adopt {
        #[command(flatten)]
        target: StorageTarget,
        path: PathBuf,
    },
    /// Release an adopted directory or clear a retained workspace's keep flag.
    Release {
        #[command(flatten)]
        target: StorageTarget,
        path: PathBuf,
    },
    /// Protect a managed entry from cleanup.
    Pin {
        #[command(flatten)]
        target: StorageTarget,
        path: PathBuf,
        #[arg(long)]
        unpin: bool,
    },
    /// List recoverable entries or preview and purge trash.
    Trash {
        #[command(flatten)]
        target: StorageTarget,
        #[command(subcommand)]
        operation: Option<StorageTrash>,
    },
    /// Return a trashed entry to its original path.
    Restore {
        #[command(flatten)]
        target: StorageTarget,
        id: uuid::Uuid,
    },
    /// Read storage audit events.
    Audit {
        #[command(flatten)]
        target: StorageTarget,
        #[arg(long)]
        before: Option<i64>,
        #[arg(long)]
        limit: Option<usize>,
        /// Select an audit database root returned by the default query.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Show the policy or apply a JSON patch using the machine's control socket.
    Policy {
        #[command(flatten)]
        target: StorageTarget,
        #[arg(long)]
        set: Option<String>,
    },
}

#[derive(Subcommand)]
enum StorageTrash {
    List(StoragePage),
    Purge {
        id: Option<uuid::Uuid>,
        #[arg(long, requires = "id")]
        confirm: Option<String>,
        #[command(flatten)]
        page: StoragePage,
    },
}

#[derive(clap::Args, Default)]
struct StoragePage {
    #[arg(long, default_value_t = 0)]
    offset: usize,
    #[arg(long)]
    limit: Option<usize>,
}

#[derive(clap::Args)]
struct StorageTarget {
    /// Use the worker control socket given by --socket.
    #[arg(long, conflicts_with = "client")]
    local: bool,
}

impl StorageCmd {
    fn request(self) -> anyhow::Result<(&'static str, bool, serde_json::Value)> {
        let (kind, local, args) = match self {
            Self::Report(options) => (
                "storage.report",
                options.local,
                json!({"root":options.root,"offset":options.offset,"limit":options.limit}),
            ),
            Self::Scan(options) => (
                "storage.scan",
                options.local,
                json!({"root":options.root,"offset":options.offset,"limit":options.limit}),
            ),
            Self::Clean {
                target,
                path,
                confirm,
                page,
            } => (
                "storage.clean",
                target.local,
                json!({"path":path,"confirm":confirm,"offset":page.offset,"limit":page.limit}),
            ),
            Self::Adopt { target, path } => ("storage.adopt", target.local, json!({"path":path})),
            Self::Release { target, path } => {
                ("storage.release", target.local, json!({"path":path}))
            }
            Self::Pin {
                target,
                path,
                unpin,
            } => (
                "storage.pin",
                target.local,
                json!({"path":path,"pinned":!unpin}),
            ),
            Self::Trash { target, operation } => {
                match operation.unwrap_or(StorageTrash::List(StoragePage::default())) {
                    StorageTrash::List(page) => (
                        "storage.trash.list",
                        target.local,
                        json!({"offset":page.offset,"limit":page.limit}),
                    ),
                    StorageTrash::Purge { id, confirm, page } => (
                        "storage.trash.purge",
                        target.local,
                        json!({"id":id,"confirm":confirm,"offset":page.offset,"limit":page.limit}),
                    ),
                }
            }
            Self::Restore { target, id } => {
                ("storage.trash.restore", target.local, json!({"id":id}))
            }
            Self::Audit {
                target,
                before,
                limit,
                root,
            } => (
                "storage.audit",
                target.local,
                json!({"before":before,"limit":limit,"path":root}),
            ),
            Self::Policy { target, set } => {
                let policy = set
                    .map(|value| serde_json::from_str::<serde_json::Value>(&value))
                    .transpose()?;
                ("storage.policy", target.local, json!({"policy":policy}))
            }
        };
        Ok((kind, local, args))
    }
}

#[derive(clap::Args)]
struct StorageArgs {
    /// Use the worker control socket given by --socket.
    #[arg(long, conflicts_with = "client")]
    local: bool,
    /// Select an exact root from a report for a larger entry page.
    #[arg(long)]
    root: Option<String>,
    /// Start the entry page at this offset within --root.
    #[arg(long, requires = "root", default_value_t = 0)]
    offset: usize,
    /// Maximum entries per root. Zero returns summaries only.
    #[arg(long, default_value_t = 8)]
    limit: usize,
}

#[tokio::main]
async fn main() {
    macrun::logging::enable_managed_file_logs();
    if let Err(e) = entry().await {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}
async fn download_to_local(
    socket: &std::path::Path,
    root: &std::path::Path,
    client: Option<&str>,
    remote: &str,
    local: &std::path::Path,
    resume: bool,
) -> anyhow::Result<()> {
    if let Some(parent) = local.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    if resume {
        anyhow::ensure!(
            macrun::transfer::capable(socket, root, client).await?,
            "download resume requires binary-transfer peers"
        );
        macrun::transfer::download_resumable(socket, root, remote, local, client).await?;
        return Ok(());
    }
    if macrun::transfer::capable(socket, root, client).await? {
        let temp = local.with_extension(format!("{}.part", id()));
        let mut file = tokio::fs::File::create(&temp).await?;
        let result = macrun::transfer::download(
            socket,
            root,
            "file.download",
            json!({"path":remote}),
            client,
            &mut file,
        )
        .await;
        if let Err(error) = result {
            drop(file);
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(error);
        }
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(temp, local).await?;
        return Ok(());
    }
    let temp = local.with_extension(format!("{}.part", id()));
    let mut f = tokio::fs::File::create(&temp).await?;
    let mut offset = 0;
    let mut version = None;
    loop {
        let v = frontend::request_for(
            socket,
            root,
            "file.read",
            json!({"path":remote,"offset":offset}),
            client,
        )
        .await?;
        if version.as_ref().is_some_and(|old| old != &v["version"]) {
            anyhow::bail!(
                "remote file changed; partial download retained at {}",
                temp.display()
            );
        }
        version = Some(v["version"].clone());
        f.write_all(&STANDARD.decode(v["data"].as_str().unwrap_or(""))?)
            .await?;
        offset = v["next_offset"].as_u64().unwrap();
        if v["eof"] == true {
            break;
        }
    }
    f.sync_all().await?;
    drop(f);
    tokio::fs::rename(&temp, local).await?;
    Ok(())
}
async fn server_scratch(
    socket: &std::path::Path,
    root: &std::path::Path,
) -> anyhow::Result<(PathBuf, macrun::server_work::Scratch)> {
    let info = frontend::request_for(socket, root, "work.info", json!({}), None).await?;
    let work = info["work_directory"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("server work directory is unavailable"))?;
    let work = macrun::workspace::resolve(std::path::Path::new(work))?;
    let scratch = macrun::server_work::Scratch::server(&work);
    Ok((work, scratch))
}

async fn entry() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let root = std::fs::canonicalize(&cli.workspace)?;
    let (kind, args) = match cli.command {
        Cmd::Invite { data, server } => {
            println!("{}", macrun::pairing::create(&data, server)?);
            return Ok(());
        }
        Cmd::Init { data } => {
            wire::init_tls(&data)?;
            println!("Created identity: {}", data.display());
            return Ok(());
        }
        Cmd::Serve {
            listen,
            tcp_listen,
            data,
            work_directory,
            config,
        } => {
            let work_directory = match work_directory {
                Some(path) => path,
                None => std::path::absolute(data.join("work"))?,
            };
            #[derive(Default, serde::Deserialize)]
            #[serde(default, deny_unknown_fields)]
            struct ServerConfig {
                storage: macrun::storage::Config,
            }
            let config: ServerConfig = config
                .map(|path| -> anyhow::Result<_> {
                    Ok(toml::from_str(&std::fs::read_to_string(path)?)?)
                })
                .transpose()?
                .unwrap_or_default();
            return macrun::server::serve_with_storage(
                listen,
                cli.socket,
                data,
                tcp_listen,
                Some(work_directory),
                config.storage,
            )
            .await;
        }
        Cmd::Worker {
            server,
            cert,
            token_file,
            connections,
            token_stdin,
            data,
            config,
            work_directory,
            control_socket,
            desktop_data,
            parent_pipe,
        } => {
            let injected = if token_stdin {
                use std::io::Read;
                let mut header = [0u8; 4];
                std::io::stdin().read_exact(&mut header)?;
                let n = u32::from_be_bytes(header) as usize;
                anyhow::ensure!(n <= 65536, "credential frame too large");
                let mut b = vec![0; n];
                std::io::stdin().read_exact(&mut b)?;
                Some(String::from_utf8(b)?)
            } else {
                None
            };
            if let Some(path) = connections {
                let profiles: Vec<macrun::worker::Profile> =
                    serde_json::from_slice(&std::fs::read(path)?)?;
                let tokens = if let Some(frame) = injected {
                    serde_json::from_str(&frame)?
                } else {
                    Default::default()
                };
                return macrun::worker::worker_profiles_with_desktop(
                    profiles,
                    control_socket,
                    tokens,
                    parent_pipe,
                    work_directory,
                    desktop_data,
                )
                .await;
            }
            return macrun::worker::worker_managed_with_desktop(
                macrun::worker::Options {
                    server: server.expect("server required").to_string(),
                    cert: cert.expect("cert required"),
                    token_file: token_file.expect("token file required"),
                    data,
                    config,
                },
                control_socket,
                injected,
                parent_pipe,
                work_directory,
                desktop_data,
            )
            .await;
        }
        Cmd::Mcp => return frontend::mcp_for(cli.socket, root, cli.client).await,
        Cmd::Storage { operation } => {
            let (kind, local, args) = operation.request()?;
            if local {
                let result = macrun::local::request(&cli.socket, kind, args).await?;
                println!("{}", serde_json::to_string_pretty(&result)?);
                return Ok(());
            }
            (kind.into(), args)
        }
        Cmd::Status => ("status".into(), json!({})),
        Cmd::Call { operation, args } => (operation, serde_json::from_str(&args)?),
        Cmd::Exec {
            cwd,
            workspace_root,
            generation,
            snapshot,
            keep_workspace,
            outputs,
            wait_ms,
            request_id,
            timeout,
            command,
        } => {
            let mut args = json!({"cwd":cwd,"workspace_root":workspace_root,"generation":generation,"snapshot":snapshot,"outputs":outputs,"wait_ms":wait_ms,"command":command,"timeout_seconds":timeout,"request_id":request_id.unwrap_or_else(id)});
            if keep_workspace {
                args["keep_workspace"] = json!(true);
            }
            ("exec.start".into(), args)
        }
        Cmd::Task { task_id, offset } => (
            "task.get".into(),
            json!({"task_id":task_id,"offset":offset}),
        ),
        Cmd::Cancel { task_id } => ("task.cancel".into(), json!({"task_id":task_id})),
        Cmd::Sync {
            workspace_root,
            keep_workspace,
            watch,
            interval_ms,
            strict,
        } => {
            if interval_ms == 0 {
                anyhow::bail!("interval must be positive");
            }
            let mut watcher = if watch {
                anyhow::ensure!(
                    workspace_root.is_some()
                        || !macrun::config::Project::load(&root)?.remote_root.is_empty(),
                    "sync --watch requires remote_root in macrun.toml or --workspace-root"
                );
                match macrun::watch::source(&root) {
                    Ok(w) => Some(w),
                    Err(e) => {
                        eprintln!("watch unavailable; using polling: {e}");
                        None
                    }
                }
            } else {
                None
            };
            let mut verified = std::time::Instant::now();
            loop {
                if let Some((_, rx)) = &mut watcher {
                    rx.borrow_and_update();
                }
                let verify = strict || verified.elapsed() >= Duration::from_secs(600);
                if verify {
                    verified = std::time::Instant::now();
                }
                let operation = async {
                    let mut args = json!({"detach":true,"strict":verify,"watch":watch,"keep_workspace":keep_workspace});
                    if let Some(path) = &workspace_root {
                        args["workspace_root"] = json!(path);
                    }
                    let accepted = frontend::request_for(
                        &cli.socket,
                        &root,
                        "sync",
                        args,
                        cli.client.as_deref(),
                    )
                    .await?;
                    let jid = accepted["job_id"].clone();
                    loop {
                        let v = frontend::request_for(
                            &cli.socket,
                            &root,
                            "sync.get",
                            json!({"job_id":jid}),
                            cli.client.as_deref(),
                        )
                        .await?;
                        if v.get("ended_at").is_some() {
                            if v["status"] != "succeeded" {
                                anyhow::bail!("{v}");
                            }
                            println!("{}", serde_json::to_string(&v)?);
                            return Ok::<_, anyhow::Error>(());
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                };
                let r = tokio::select! {r=operation=>r,_=tokio::signal::ctrl_c()=>return Ok(())};
                if !watch {
                    return r;
                }
                let succeeded = r.is_ok();
                if let Err(e) = r {
                    eprintln!("sync retry: {e}");
                }
                if succeeded && let Some((_, rx)) = &mut watcher {
                    let remaining = Duration::from_secs(600).saturating_sub(verified.elapsed());
                    tokio::select! {_=rx.changed()=>{},_=tokio::time::sleep(remaining)=>{},_=tokio::signal::ctrl_c()=>return Ok(())}
                }
                tokio::select! {_=tokio::time::sleep(Duration::from_millis(interval_ms))=>{},_=tokio::signal::ctrl_c()=>return Ok(())}
            }
        }
        Cmd::Scratch {
            name,
            remove,
            list,
            worker,
            keep,
            run,
            in_workspace,
        } => {
            let prefix = if worker {
                "workspace.scratch"
            } else {
                "work.scratch"
            };
            let request = |action, args| {
                let kind = format!("{prefix}.{action}");
                let socket = &cli.socket;
                let root = &root;
                let client = cli.client.as_deref();
                async move { frontend::request_for(socket, root, &kind, args, client).await }
            };
            if list {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&request("list", json!({})).await?)?
                );
                return Ok(());
            }
            if let Some(path) = remove {
                let result = request("remove", json!({"path":path})).await?;
                println!("{}", macrun::files::string(&result, "path")?);
                return Ok(());
            }
            if run.is_some() {
                frontend::require_workspace_capability(&cli.socket, &root, None, false).await?;
            }
            let existing = in_workspace.is_some();
            let path = match in_workspace {
                Some(path) => macrun::workspace::resolve(&path)?,
                None => {
                    let result = request("create", json!({"name":name,"keep":keep})).await?;
                    PathBuf::from(macrun::files::string(&result, "path")?)
                }
            };
            if let Some(command) = run {
                let (_, scratch) = server_scratch(&cli.socket, &root).await?;
                anyhow::ensure!(
                    path.parent() == Some(scratch.root().as_path()),
                    "--in requires a server scratch folder"
                );
                let guard = scratch
                    .pin(&path)?
                    .ok_or_else(|| anyhow::anyhow!("expected managed scratch folder"))?;
                let mut shell = std::process::Command::new("/bin/sh");
                let environment = macrun::server_work::isolated_shell_environment(&path)?;
                shell
                    .arg("-c")
                    .arg(command)
                    .current_dir(&path)
                    .envs(environment);
                guard.inherit(&mut shell);
                let status = tokio::process::Command::from(shell).status().await;
                drop(guard);
                match status {
                    Ok(status) if status.success() && !existing && !keep => {
                        request("remove", json!({"path":path})).await?;
                    }
                    Ok(status) if status.success() => {
                        eprintln!("Scratch workspace: {}", path.display())
                    }
                    status => anyhow::bail!(
                        "scratch command ended with {status:?}; workspace retained at {}",
                        path.display()
                    ),
                }
            } else {
                println!("{}", path.display());
            }
            return Ok(());
        }
        Cmd::Download {
            remote,
            local,
            resume,
            keep,
        } => {
            if resume && local.is_none() {
                anyhow::bail!(
                    "download --resume requires an explicit local path inside the server work directory"
                );
            }
            let (work, scratch) = server_scratch(&cli.socket, &root).await?;
            let automatic = local.is_none();
            let local = match local {
                Some(path) => macrun::server_work::resolve_destination(&work, &path)?,
                None => {
                    let name = macrun::server_work::download_name(&remote);
                    let created = frontend::request_for(
                        &cli.socket,
                        &root,
                        "work.scratch.create",
                        json!({"name": name, "keep":keep}),
                        cli.client.as_deref(),
                    )
                    .await?;
                    let scratch = created["path"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("invalid scratch response"))?;
                    let scratch = macrun::workspace::resolve(std::path::Path::new(scratch))?;
                    anyhow::ensure!(scratch.starts_with(&work), "invalid scratch path");
                    scratch.join(name)
                }
            };
            let guard = scratch.pin(&local)?;
            let result = download_to_local(
                &cli.socket,
                &root,
                cli.client.as_deref(),
                &remote,
                &local,
                resume,
            )
            .await;
            drop(guard);
            if let Err(error) = result {
                if automatic && let Some(dir) = local.parent() {
                    // No result path was handed out. Keep explicit destinations for resume.
                    let _ = frontend::request_for(
                        &cli.socket,
                        &root,
                        "work.scratch.remove",
                        json!({"path":dir}),
                        None,
                    )
                    .await;
                }
                return Err(error);
            }
            println!("{}", local.display());
            return Ok(());
        }
        Cmd::Upload {
            local,
            remote,
            transfer_id,
            keep,
        } => {
            anyhow::ensure!(
                remote.is_some() || transfer_id.is_none(),
                "--transfer-id requires the original remote path"
            );
            let _source_guard = match server_scratch(&cli.socket, &root).await {
                Ok((_, scratch)) => scratch.pin(&local)?,
                Err(_) => None,
            };
            let remote = match remote {
                Some(path) => path,
                None => {
                    anyhow::ensure!(
                        tokio::fs::metadata(&local).await?.is_file(),
                        "upload source must be a file"
                    );
                    let name = macrun::server_work::download_name(&local.to_string_lossy());
                    let created = frontend::request_for(
                        &cli.socket,
                        &root,
                        "workspace.scratch.create",
                        json!({"name":name,"keep":keep}),
                        cli.client.as_deref(),
                    )
                    .await?;
                    PathBuf::from(macrun::files::string(&created, "path")?)
                        .join(name)
                        .to_string_lossy()
                        .into_owned()
                }
            };
            if macrun::transfer::capable(&cli.socket, &root, cli.client.as_deref()).await? {
                let transfer_id = transfer_id.unwrap_or_else(id);
                let upload = macrun::transfer::upload(
                    &cli.socket,
                    &root,
                    &local,
                    &remote,
                    cli.client.as_deref(),
                    &transfer_id,
                )
                .await;
                if let Err(error) = upload {
                    anyhow::bail!(
                        "{error}; resume with --transfer-id {transfer_id} and remote path {remote:?}"
                    );
                }
                println!("{remote}");
                return Ok(());
            }
            let temp = format!("{remote}.macrun-upload-{}", id());
            let mut f = tokio::fs::File::open(local).await?;
            let mut offset = 0;
            let mut b = vec![0; macrun::files::CHUNK];
            loop {
                let n = f.read(&mut b).await?;
                frontend::request_for(&cli.socket,&root,"file.write",json!({"path":temp,"offset":offset,"truncate":offset==0,"data":STANDARD.encode(&b[..n])}),cli.client.as_deref()).await?;
                offset += n as u64;
                if n == 0 {
                    break;
                }
            }
            frontend::request_for(
                &cli.socket,
                &root,
                "file.move",
                json!({"path":temp,"destination":remote}),
                cli.client.as_deref(),
            )
            .await?;
            println!("{remote}");
            return Ok(());
        }
    };
    let result =
        frontend::request_for(&cli.socket, &root, &kind, args, cli.client.as_deref()).await?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

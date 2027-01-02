//! Worker-owned tasks survive transport disconnections. Only worker restart loses execution ownership.
use crate::{
    backend::Client,
    config::{WorkerConfig, expand},
    files::string,
    model::{Event, Fault, id, now},
    process,
    server_work::{Scratch, ScratchUse},
    wire,
};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    sync::{Mutex, mpsc, watch},
};
use tokio_util::sync::CancellationToken;
type Slot = Arc<Mutex<Option<Client>>>;
pub struct Engine {
    data: PathBuf,
    work_directory: Option<PathBuf>,
    scratch: Option<Scratch>,
    history: crate::history::TaskHistory,
    metrics_store: Option<crate::metrics::Store>,
    config: WorkerConfig,
    submissions: Arc<Mutex<()>>,
    tasks: Mutex<BTreeMap<String, CancellationToken>>,
    stopping: AtomicBool,
    file_downloads: AtomicUsize,
    artifact_downloads: AtomicUsize,
    download_stop: CancellationToken,
    backends: BTreeMap<String, Slot>,
    policy: Mutex<Policy>,
    safety: Mutex<crate::safety::Safety>,
    approvals: Mutex<BTreeMap<String, Pending>>,
    rules: Mutex<Vec<crate::safety::AllowRule>>,
    backend_stop: Mutex<CancellationToken>,
    tool_counts: Mutex<BTreeMap<String, DiscoveredTools>>,
    changes: watch::Sender<u64>,
    fingerprint_key: [u8; 32],
    storage: Mutex<Option<crate::retention::TaskStorage>>,
    last_auto_prune: std::sync::Mutex<Option<std::time::Instant>>,
}
pub(crate) struct DownloadGuard<'a> {
    engine: &'a Engine,
    count: &'a AtomicUsize,
}

impl Drop for DownloadGuard<'_> {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::SeqCst);
        self.engine.changed();
    }
}

/// Holds admission closed while all profiles are checked before an idle-only shutdown.
pub(crate) struct IdleShutdownGuard<'a> {
    engine: &'a Engine,
    _admission: tokio::sync::MutexGuard<'a, ()>,
}
impl IdleShutdownGuard<'_> {
    pub(crate) async fn commit(&self) {
        self.engine.close_admission().await;
    }
}
#[derive(Default)]
struct DiscoveredTools {
    session: String,
    names: BTreeSet<String>,
    tiers: BTreeMap<String, &'static str>,
}
/// A request waiting for a local decision, kept so an approval can grant a rule.
struct Pending {
    sender: tokio::sync::oneshot::Sender<bool>,
    kind: String,
    args: Value,
    tier: Option<&'static str>,
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Policy {
    pub paused: bool,
    pub desktop_enabled: bool,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            paused: false,
            desktop_enabled: true,
        }
    }
}
fn denial_code(text: &str) -> Option<&'static str> {
    if text.starts_with("denied: approval expired") {
        Some("approval_expired")
    } else if text.starts_with("denied: approval rejected") {
        Some("approval_rejected")
    } else {
        None
    }
}
fn redact_arguments(a: &Value) -> Value {
    let mut a = a.clone();
    if let Some(env) = a.get_mut("env").and_then(Value::as_object_mut) {
        for value in env.values_mut() {
            *value = json!("••••");
        }
    }
    a
}
// Only calls that establish or observe a Cua session may cross a backend restart.
// Never replay an input action or a request tied to an old screenshot.
fn cua_reconnect_safe(a: &Value, method: &str, config: &WorkerConfig, name: &str) -> bool {
    if method != "tools/call"
        || a.get("coordinate_task_id").is_some()
        || !config.screenshots.applies(name, &config.mcp[name].command)
    {
        return false;
    }
    match a["tool"].as_str() {
        Some("start_session" | "list_apps" | "list_windows") => true,
        Some("get_desktop_state" | "get_window_state") => {
            a["arguments"]["screenshot_out_file"].is_null()
        }
        Some("check_permissions") => {
            a["arguments"]["prompt"].is_null() || a["arguments"]["prompt"] == false
        }
        _ => false,
    }
}
impl Engine {
    pub fn open(data: PathBuf, config: WorkerConfig) -> Result<Arc<Self>> {
        Self::open_with_work_directory(data, config, None)
    }

    pub(crate) fn open_with_work_directory(
        data: PathBuf,
        config: WorkerConfig,
        work_directory: Option<PathBuf>,
    ) -> Result<Arc<Self>> {
        config.screenshots.validate()?;
        anyhow::ensure!(
            config
                .screenshots
                .cua_backends
                .iter()
                .all(|name| config.mcp.contains_key(name)),
            "unknown screenshot backend"
        );
        for (backend, group) in &config.resource_groups {
            anyhow::ensure!(
                config.mcp.contains_key(backend) && !group.is_empty() && group.len() <= 128,
                "invalid backend resource group"
            );
        }
        std::fs::create_dir_all(data.join("tasks"))?;
        // Resolve the configured data directory once. Storage operations then use
        // descriptor-relative opens without following links below that boundary.
        let data = std::fs::canonicalize(data)?;
        let key_path = data.join("request-key");
        let key = if key_path.exists() {
            std::fs::read(&key_path)?
        } else {
            let mut bytes = uuid::Uuid::new_v4().as_bytes().to_vec();
            bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
            wire::private_write(&key_path, &bytes)?;
            bytes
        };
        let fingerprint_key: [u8; 32] = key
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid request key"))?;
        for entry in std::fs::read_dir(data.join("tasks"))? {
            let dir = entry?.path();
            let p = dir.join("result.json");
            if !p.exists() {
                continue;
            }
            let mut v: Value = serde_json::from_slice(&std::fs::read(&p)?)?;
            if v.get("arguments").is_some() && v.get("request_fingerprint").is_none() {
                v["request_fingerprint"] = json!(
                    blake3::keyed_hash(&fingerprint_key, &serde_json::to_vec(&v["arguments"])?)
                        .to_hex()
                        .to_string()
                );
                v["arguments"] = redact_arguments(&v["arguments"]);
                wire::atomic_json(&p, &v)?;
            }
            if v["status"] == "awaiting_approval" {
                v["status"] = json!("denied");
                v["ended_at"] = json!(now());
                v["error"] = json!({"code":"approval_interrupted","message":"Approval interrupted by restart; command was not dispatched."});
                wire::atomic_json(&p, &v)?;
            }
            let journal = dir.join("process.json");
            if journal.exists() {
                v["recovery"] = json!(process::recover(&journal).err());
                wire::atomic_json(&p, &v)?;
            }
            if ["accepted", "running"].contains(&v["status"].as_str().unwrap_or("")) {
                v["status"] = json!("unknown");
                v["ended_at"] = json!(now());
                v["error"] = json!({"code":"worker_restarted","message":"Execution interrupted; effects may have occurred. Never automatically replay."});
                wire::atomic_json(&p, &v)?;
                crate::logging::event(
                    "worker",
                    "task_recovered",
                    json!({"task_id":v["task_id"],"status":"unknown","reason":"worker_restarted"}),
                );
            }
        }
        let backends = config
            .mcp
            .keys()
            .map(|n| (n.clone(), Arc::new(Mutex::new(None))))
            .collect();
        let policy = if data.join("desktop-policy.json").exists() {
            serde_json::from_slice(&std::fs::read(data.join("desktop-policy.json"))?)?
        } else {
            Policy::default()
        };
        let mut safety = if data.join("safety.json").exists() {
            serde_json::from_slice(&std::fs::read(data.join("safety.json"))?)?
        } else {
            crate::safety::Safety::default()
        };
        if let Some(root) = &work_directory {
            safety.restrict_paths = true;
            safety.roots = vec![root.clone()];
        }
        let (changes, _) = watch::channel(0);
        Ok(Arc::new(Self {
            history: crate::history::TaskHistory::new(data.clone()),
            metrics_store: crate::metrics::Store::open(data.clone())
                .inspect_err(|_| {
                    crate::logging::event("worker", "metrics_index_failed", json!({}));
                })
                .ok(),
            data,
            scratch: work_directory.as_ref().map(|root| {
                let owner = blake3::keyed_hash(&fingerprint_key, b"macrun task workspaces");
                Scratch::worker(root, &owner.to_hex().as_str()[..16])
            }),
            work_directory,
            config,
            submissions: Arc::new(Mutex::new(())),
            tasks: Mutex::new(BTreeMap::new()),
            stopping: AtomicBool::new(false),
            file_downloads: AtomicUsize::new(0),
            artifact_downloads: AtomicUsize::new(0),
            download_stop: CancellationToken::new(),
            backends,
            policy: Mutex::new(policy),
            safety: Mutex::new(safety),
            approvals: Mutex::new(BTreeMap::new()),
            rules: Mutex::new(Vec::new()),
            backend_stop: Mutex::new(CancellationToken::new()),
            tool_counts: Mutex::new(BTreeMap::new()),
            changes,
            fingerprint_key,
            storage: Mutex::new(None),
            last_auto_prune: std::sync::Mutex::new(None),
        }))
    }
    pub(crate) fn inventory_data(&self) -> &Path {
        &self.data
    }

    pub(crate) fn inventory_config(&self) -> &crate::storage::Config {
        &self.config.storage
    }

    pub(crate) fn inventory_namespaces(&self) -> impl Iterator<Item = String> {
        let workspace = self
            .scratch
            .as_ref()
            .and_then(|scratch| scratch.root().file_name()?.to_str().map(str::to_owned));
        workspace
            .into_iter()
            .chain(std::iter::once(crate::snapshot::profile_namespace(
                &self.fingerprint_key,
            )))
    }

    pub(crate) async fn inventory_activity(&self) -> crate::storage::Activity {
        let ids: Vec<_> = self.tasks.lock().await.keys().cloned().collect();
        let data = std::path::absolute(&self.data).unwrap_or_else(|_| self.data.clone());
        let tasks = data.join("tasks");
        let mut paths: Vec<_> = ids.iter().map(|id| tasks.join(id)).collect();
        if let Some(work) = &self.work_directory {
            let profile = crate::snapshot::profile_namespace(&self.fingerprint_key);
            let snapshots = work.join(".macrun/snapshots").join(profile.as_str());
            paths.extend(ids.iter().map(|id| snapshots.join(id)));
        }
        crate::storage::Activity {
            paths,
            retention_days: [(data, self.safety.lock().await.retention_days)].into(),
        }
    }

    pub(crate) fn work_directory(&self) -> Option<&std::path::Path> {
        self.work_directory.as_deref()
    }
    fn scratch(&self) -> Result<&Scratch> {
        self.scratch
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("worker has no managed work directory"))
    }

    pub(crate) fn pin_workspace(&self, path: &Path) -> Result<Option<ScratchUse>> {
        let Some(work) = &self.work_directory else {
            return Ok(None);
        };
        let reserved = work.join(crate::server_work::WORKER_STORAGE);
        let resolved = crate::workspace::resolve(path)?;
        if !path.starts_with(&reserved) && !resolved.starts_with(&reserved) {
            return Ok(None);
        }
        self.scratch()?.pin(path)?.map(Some).ok_or_else(|| {
            Fault::new(
                "path_denied",
                "select a managed workspace owned by this worker connection",
            )
            .into()
        })
    }

    /// Locate the committed manifest for a workspace. Sync and snapshot readers
    /// use the same resolved root, including when the sync destination is new.
    pub fn sync_state(&self, root: &Path) -> Result<PathBuf> {
        let root = crate::workspace::resolve(root)?;
        Ok(self.sync_state_for_resolved_root(&root))
    }

    // The worker has already resolved and checked this root at sync admission.
    // Keep its state tied to that path throughout manifest negotiation and write.
    pub(crate) fn sync_state_for_resolved_root(&self, root: &Path) -> PathBuf {
        if self
            .scratch
            .as_ref()
            .is_some_and(|scratch| root.starts_with(scratch.root()))
        {
            return root.join(".macrun/mirror");
        }
        self.data.join("mirrors").join(
            blake3::hash(root.to_string_lossy().as_bytes())
                .to_hex()
                .as_str(),
        )
    }

    pub(crate) fn protected_workspaces(data: &Path) -> Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(data.join("tasks"))? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let result = match std::fs::read(entry.path().join("result.json")) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let result: Value = serde_json::from_slice(&result)?;
            if result["kind"] != "exec.start" {
                continue;
            }
            let running = result["ended_at"].is_null();
            let journal = match std::fs::symlink_metadata(entry.path().join("process.json")) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            };
            if running || journal {
                for field in ["workspace_root", "cwd"] {
                    if let Some(path) = result["arguments"][field].as_str().map(PathBuf::from) {
                        paths.push(path);
                    }
                }
            }
        }
        Ok(paths)
    }

    async fn scratch_operation(&self, operation: &str, args: Value) -> Result<Value> {
        let scratch = self.scratch()?.clone();
        // Serialize deletion with admission so an interrupted dispatch and its
        // process journal cannot appear between the recovery scan and cleanup.
        let admission = if matches!(operation, "remove" | "sweep") {
            Some(self.submissions.clone().lock_owned().await)
        } else {
            None
        };
        let data = self.data.clone();
        let operation = operation.to_owned();
        wire::blocking(move || {
            let _admission = admission;
            let protected = if _admission.is_some() {
                Self::protected_workspaces(&data)?
            } else {
                Vec::new()
            };
            if operation == "sweep" {
                scratch.sweep(now(), &protected)
            } else {
                scratch.operate(&operation, &args, &protected)
            }
        })
        .await?
    }

    fn fingerprint(&self, a: &Value) -> Result<String> {
        Ok(
            blake3::keyed_hash(&self.fingerprint_key, &serde_json::to_vec(a)?)
                .to_hex()
                .to_string(),
        )
    }
    pub fn changed(&self) {
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
    }
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
    pub async fn policy(&self) -> Policy {
        self.policy.lock().await.clone()
    }
    async fn check_admission(&self, kind: &str) -> Result<()> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(Fault::new("busy", "worker is shutting down").into());
        }
        let p = self.policy.lock().await;
        if p.paused
            && !matches!(
                kind,
                "file.download" | "artifact.download" | "file.read" | "file.list" | "file.image"
            )
        {
            return Err(crate::model::Fault::new("busy", "worker paused by local user").into());
        }
        if matches!(kind, "mcp.call" | "desktop.sequence") && !p.desktop_enabled {
            return Err(crate::model::Fault::new(
                "desktop_disabled",
                "desktop control disabled by local user",
            )
            .into());
        }
        drop(p);
        if matches!(kind, "mcp.call" | "desktop.sequence")
            && self.safety.lock().await.yield_until > now()
        {
            return Err(crate::model::Fault::new(
                "busy",
                "desktop temporarily yielded to local input",
            )
            .into());
        }
        Ok(())
    }
    /// Only the local control endpoint can change policy. Admission and stopping are serialized.
    pub async fn set_policy(
        &self,
        paused: Option<bool>,
        desktop: Option<bool>,
        stop: bool,
    ) -> Result<Value> {
        let _admission = self.submissions.lock().await;
        let mut p = self.policy.lock().await;
        let mut next = p.clone();
        if let Some(v) = paused {
            next.paused = v;
        }
        if let Some(v) = desktop {
            next.desktop_enabled = v;
        }
        if stop {
            next.paused = true;
            next.desktop_enabled = false;
        }
        // Fail closed in memory even if persisting an emergency stop fails.
        if stop {
            let mut backend_stop = self.backend_stop.lock().await;
            backend_stop.cancel();
            *backend_stop = CancellationToken::new();
            *p = next.clone();
            for cancel in self.tasks.lock().await.values() {
                cancel.cancel();
            }
            self.changed();
        }
        wire::persist(&self.data.join("desktop-policy.json"), &next).await?;
        *p = next;
        self.changed();
        Ok(json!({"policy":*p,"cancel_requested":stop}))
    }
    pub async fn set_safety(&self, mut safety: crate::safety::Safety) -> Result<Value> {
        let _guard = self.submissions.lock().await;
        if let Some(root) = &self.work_directory {
            safety.restrict_paths = true;
            safety.roots = vec![root.clone()];
        }
        safety.validate()?;
        wire::persist(&self.data.join("safety.json"), &safety).await?;
        let mut current = self.safety.lock().await;
        crate::logging::event(
            "worker",
            "safety_updated",
            json!({
                "previous_restrict_paths": current.restrict_paths,
                "previous_root_count": current.roots.len(),
                "restrict_paths": safety.restrict_paths,
                "root_count": safety.roots.len(),
                "source": "local_control"
            }),
        );
        *current = safety.clone();
        drop(current);
        self.changed();
        Ok(json!(safety))
    }
    pub async fn approve(&self, ident: &str, allow: bool) -> Result<Value> {
        self.approve_scoped(ident, allow, "once").await
    }
    /// `scope` is "once", or "similar"/"session" to also grant a temporary rule.
    pub async fn approve_scoped(&self, ident: &str, allow: bool, scope: &str) -> Result<Value> {
        anyhow::ensure!(
            ["once", "similar", "session"].contains(&scope),
            "invalid approval scope"
        );
        let mut approvals = self.approvals.lock().await;
        let pending = approvals
            .get(ident)
            .ok_or_else(|| anyhow::anyhow!("approval expired or already handled"))?;
        let rule = if allow && scope != "once" {
            Some(crate::safety::AllowRule::from_request(
                &pending.kind,
                scope,
                &pending.args,
                pending.tier,
                now(),
            )?)
        } else {
            None
        };
        let pending = approvals.remove(ident).expect("checked above");
        drop(approvals);
        pending
            .sender
            .send(allow)
            .map_err(|_| anyhow::anyhow!("approval no longer active"))?;
        let rule_id = rule.as_ref().map(|r| r.id.clone());
        if let Some(rule) = rule {
            self.rules.lock().await.push(rule);
            self.changed();
        }
        Ok(json!({"handled":true,"rule_id":rule_id}))
    }
    pub async fn revoke_rule(&self, ident: &str) -> Result<Value> {
        let mut rules = self.rules.lock().await;
        let before = rules.len();
        rules.retain(|r| r.id != ident);
        let removed = before != rules.len();
        drop(rules);
        self.changed();
        Ok(json!({"removed":removed}))
    }
    pub async fn allow_rules(&self) -> Vec<crate::safety::AllowRule> {
        let now = now();
        let mut rules = self.rules.lock().await;
        rules.retain(|r| r.active(now));
        rules.clone()
    }
    async fn tool_tier(&self, server: &str, tool: &str) -> &'static str {
        self.tool_counts
            .lock()
            .await
            .get(server)
            .and_then(|known| known.tiers.get(tool).copied())
            .unwrap_or("control")
    }
    pub async fn yield_desktop(&self) -> Result<Value> {
        let mut s = self.safety.lock().await;
        s.yield_until = now() + 30_000;
        self.changed();
        Ok(json!({"until":s.yield_until}))
    }
    async fn check_paths(&self, kind: &str, args: &Value) -> Result<()> {
        let safety = self.safety.lock().await;
        for field in match kind {
            "exec.start" => vec!["cwd"],
            "sync" => vec!["remote_root"],
            "file.move" => vec!["path", "destination"],
            k if k.starts_with("file.") => vec!["path"],
            _ => vec![],
        } {
            safety.check(&expand(string(args, field)?))?;
        }
        Ok(())
    }
    pub(crate) async fn sync_root(&self, path: &str, keep: bool) -> Result<PathBuf> {
        self.check_admission("sync").await?;
        if path.is_empty() {
            let scratch = self.scratch()?.clone();
            let created =
                wire::blocking(move || scratch.create(Some("sync"), now(), keep)).await??;
            return Ok(PathBuf::from(string(&created, "path")?));
        }
        let safety = self.safety.lock().await;
        let root = safety.work_path(Some(path))?;
        anyhow::ensure!(
            root.is_absolute(),
            Fault::new(
                "path_denied",
                "relative sync destinations require a configured working directory"
            )
        );
        crate::workspace::resolve(&root)
    }
    pub async fn restart_backend(&self, name: &str) -> Result<Value> {
        let slot = self
            .backends
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("unknown backend"))?;
        let mut c = tokio::time::timeout(Duration::from_secs(2), slot.lock())
            .await
            .map_err(|_| anyhow::anyhow!("backend busy; stop active calls first"))?;
        if let Some(client) = c.as_mut() {
            client.stop().await;
        }
        *c = None;
        self.tool_counts.lock().await.remove(name);
        self.changed();
        Ok(json!({"session_invalidated":true}))
    }
    pub async fn begin_external(
        &self,
        kind: &str,
        args: Value,
    ) -> Result<(String, CancellationToken)> {
        let _guard = self.submissions.lock().await;
        self.check_admission(kind).await?;
        self.check_paths(kind, &args).await?;
        if self.tasks.lock().await.len() >= 128 {
            return Err(crate::model::Fault::new("busy", "task capacity reached").into());
        }
        let ident = id();
        let cancel = CancellationToken::new();
        let args = if kind.starts_with("file.") {
            // Never record upload bytes or arbitrary file contents.
            json!({"path":args["path"],"destination":args["destination"]})
        } else {
            args
        };
        wire::persist(
            &self.directory(&ident)?.join("result.json"),
            &json!({"task_id":ident,"kind":kind,"arguments":args,"status":"running","started_at":now()}),
        ).await?;
        self.tasks
            .lock()
            .await
            .insert(ident.clone(), cancel.clone());
        self.changed();
        Ok((ident, cancel))
    }
    pub async fn external_progress(&self, ident: &str, progress: Value) -> Result<()> {
        let p = self.directory(ident)?.join("result.json");
        let mut v: Value = serde_json::from_slice(&tokio::fs::read(&p).await?)?;
        v["progress"] = progress;
        wire::persist(&p, &v).await?;
        self.changed();
        Ok(())
    }
    pub async fn finish_external(
        &self,
        ident: &str,
        error: Option<String>,
        code: Option<&str>,
    ) -> Result<()> {
        self.finish_external_metrics(ident, error, code, None).await
    }
    pub async fn finish_external_metrics(
        &self,
        ident: &str,
        error: Option<String>,
        code: Option<&str>,
        metrics: Option<crate::metrics::Metrics>,
    ) -> Result<()> {
        let p = self.directory(ident)?.join("result.json");
        let mut v: Value = serde_json::from_slice(&tokio::fs::read(&p).await?)?;
        let cancelled = self
            .tasks
            .lock()
            .await
            .get(ident)
            .is_some_and(|c| c.is_cancelled());
        v["status"] = json!(if cancelled {
            "cancelled"
        } else if code == Some("timed_out") {
            "timed_out"
        } else if error.is_some() {
            "failed"
        } else {
            "succeeded"
        });
        v["ended_at"] = json!(now());
        if let Some(metrics) = metrics {
            v["metrics"] = json!(metrics);
            v["metrics_version"] = json!(env!("CARGO_PKG_VERSION"));
        }
        if let Some(message) = error {
            v["error"] = json!({"message":message});
        }
        if v["kind"] == "sync" {
            let index = self.data.join("workspaces.json");
            let mut workspaces: BTreeMap<String, Value> = std::fs::read(&index)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            if let Some(root) = v["arguments"]["remote_root"].as_str() {
                workspaces.insert(root.into(),json!({"root":root,"time":v["started_at"],"status":v["status"],"error":v["error"]}));
                if wire::persist(&index, &workspaces).await.is_err() {
                    crate::logging::event(
                        "worker",
                        "workspace_index_failed",
                        json!({"task_id":ident}),
                    );
                }
            }
        }
        let result = wire::persist(&p, &v).await;
        if result.is_ok() {
            self.prune_after_task(ident).await;
        }
        self.tasks.lock().await.remove(ident);
        self.changed();
        result
    }
    pub(crate) async fn begin_download(&self, kind: &str) -> Result<Option<DownloadGuard<'_>>> {
        if kind == "file.upload" {
            return Ok(None);
        }
        let _admission = self.submissions.lock().await;
        self.check_admission(kind).await?;
        let count = if kind == "artifact.download" {
            &self.artifact_downloads
        } else {
            &self.file_downloads
        };
        count.fetch_add(1, Ordering::SeqCst);
        self.changed();
        Ok(Some(DownloadGuard {
            engine: self,
            count,
        }))
    }

    pub(crate) fn download_stop(&self) -> &CancellationToken {
        &self.download_stop
    }

    fn downloads_active(&self) -> bool {
        self.file_downloads.load(Ordering::SeqCst) > 0
            || self.artifact_downloads.load(Ordering::SeqCst) > 0
    }

    pub async fn active_count(&self) -> usize {
        self.tasks.lock().await.len() + self.artifact_downloads.load(Ordering::SeqCst)
    }

    pub(crate) async fn reserve_idle_shutdown(&self) -> Result<IdleShutdownGuard<'_>> {
        let admission = self.submissions.lock().await;
        anyhow::ensure!(
            !self.downloads_active() && self.tasks.lock().await.is_empty(),
            "仍有任务运行，请等待任务结束后再添加服务器"
        );
        Ok(IdleShutdownGuard {
            engine: self,
            _admission: admission,
        })
    }

    async fn close_admission(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.policy.lock().await.paused = true;
        self.changed();
    }

    pub(crate) async fn stop_admission(&self) {
        let _admission = self.submissions.lock().await;
        self.close_admission().await;
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.stop_admission().await;
        self.backend_stop.lock().await.cancel();
        // An idle-only caller already reserved admission. For a forced stop,
        // leave the transport open briefly so existing downloads can finish.
        let mut changes = self.subscribe();
        let _ = tokio::time::timeout(Duration::from_secs(15), async {
            while self.downloads_active() && changes.changed().await.is_ok() {}
        })
        .await;
        self.download_stop.cancel();
        for cancel in self.tasks.lock().await.values() {
            cancel.cancel();
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.active_count().await > 0 || self.downloads_active() {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("tasks did not stop in time"))?;
        for slot in self.backends.values() {
            let mut client = slot.lock().await;
            if let Some(c) = client.as_mut() {
                c.stop().await;
            }
            *client = None;
        }
        self.history.checkpoint().await?;
        Ok(())
    }
    pub async fn self_test(self: &Arc<Self>) -> Result<Value> {
        let root = self
            .safety
            .lock()
            .await
            .roots
            .first()
            .cloned()
            .unwrap_or_else(|| self.data.join("self-test"));
        std::fs::create_dir_all(&root)?;
        self.handle(
            "exec.start",
            json!({"command":"printf macrun-self-test","cwd":root,"timeout_seconds":10}),
        )
        .await
    }
    /// Completion sweeps are coalesced to at most once a minute. The finishing task
    /// stays registered until the sweep ends, so shutdown waits for its filesystem work.
    async fn prune_after_task(&self, completed: &str) {
        {
            let mut last = self.last_auto_prune.lock().unwrap();
            if last.is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
                return;
            }
            *last = Some(std::time::Instant::now());
        }
        if self.prune_history_inner(Some(completed)).await.is_err() {
            crate::logging::event("worker", "storage_cleanup_failed", json!({}));
        }
    }
    pub async fn prune_history(&self) -> Result<Value> {
        self.prune_history_inner(None).await
    }

    pub(crate) async fn storage_admission(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.submissions.clone().lock_owned().await
    }
    async fn prune_history_inner(&self, completed: Option<&str>) -> Result<Value> {
        let admission = self.submissions.clone().lock_owned().await;
        let safety = self.safety.lock().await.clone();
        let cutoff = now().saturating_sub(u64::from(safety.retention_days) * 86_400_000);
        let mut active: BTreeSet<String> = self.tasks.lock().await.keys().cloned().collect();
        if let Some(completed) = completed {
            active.remove(completed);
        }
        let data = self.data.clone();
        // A dropped caller must not reopen admission while blocking deletion continues.
        let (_guard, storage) = wire::blocking(move || {
            let result = crate::retention::task_storage(&data, &safety, &active, now());
            (admission, result)
        })
        .await?;
        let storage = storage?;
        for ident in &storage.removed_ids {
            self.history.removed(ident);
            if let Some(store) = &self.metrics_store {
                let _ = store.remove(ident);
            }
        }
        crate::logging::event(
            "worker",
            "storage_cleanup",
            json!({"removed":storage.removed,"workspaces_removed":storage.workspaces_removed,"reclaimed_bytes":storage.reclaimed_bytes,"errors":storage.errors,"over_limit":storage.over_limit}),
        );
        *self.storage.lock().await = Some(storage.clone());
        let attempts = self.data.join("metrics-attempts");
        let store = self.metrics_store.clone();
        let attempts_removed = wire::blocking(move || -> Result<usize> {
            let mut removed = 0;
            if !attempts.exists() {
                return Ok(0);
            }
            for entry in std::fs::read_dir(attempts)? {
                let entry = entry?;
                let path = entry.path();
                if !entry.file_type()?.is_file() || path.extension().is_none_or(|x| x != "json") {
                    continue;
                }
                let Some(mut record) = std::fs::read(&path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                else {
                    continue;
                };
                if record["ended_at"].as_u64().is_some_and(|at| at < cutoff) {
                    std::fs::remove_file(path)?;
                    if let (Some(store), Some(id)) = (&store, record["task_id"].as_str()) {
                        store.remove(id)?;
                    }
                    removed += 1;
                } else if crate::metrics::prune_samples(
                    &mut record,
                    now().saturating_sub(7 * 86_400_000),
                ) {
                    crate::wire::atomic_json(&path, &record)?;
                }
            }
            Ok(removed)
        })
        .await??;
        self.changed();
        Ok(
            json!({"removed":storage.removed,"workspaces_removed":storage.workspaces_removed,"reclaimed_bytes":storage.reclaimed_bytes,"storage":storage,"transfers_removed":storage.transfers_removed,"metrics_attempts_removed":attempts_removed,"dedup_preserved":true}),
        )
    }
    pub async fn local_snapshot(&self) -> Result<Value> {
        let tasks = self.history.shared_records().await?;
        let total = tasks.len();
        let mut task_counts: BTreeMap<String, usize> = BTreeMap::new();
        for task in tasks.iter() {
            *task_counts
                .entry(task["status"].as_str().unwrap_or("unknown").into())
                .or_default() += 1;
        }
        let day = |ms: u64| {
            let t = (ms / 1000) as libc::time_t;
            let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
            unsafe {
                libc::localtime_r(&t, tm.as_mut_ptr());
                let tm = tm.assume_init();
                (tm.tm_year, tm.tm_yday)
            }
        };
        let today = day(now());
        let mut summary: BTreeMap<String, u64> = BTreeMap::from([("total".into(), 0)]);
        for t in tasks.iter() {
            if day(t["started_at"].as_u64().unwrap_or(0)) == today {
                *summary.entry("total".into()).or_default() += 1;
                *summary
                    .entry(t["status"].as_str().unwrap_or("unknown").into())
                    .or_default() += 1;
                if crate::history::exited_nonzero(t) {
                    *summary.entry("exited".into()).or_default() += 1;
                }
            }
        }

        let mut workspaces: BTreeMap<String, Value> =
            std::fs::read(self.data.join("workspaces.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
        for t in tasks.iter() {
            if t["kind"] == "sync"
                && let Some(root) = t["arguments"]["remote_root"].as_str()
            {
                workspaces.entry(root.to_owned()).or_insert(json!({"root":root,"time":t["started_at"],"status":t["status"],"error":t["error"]}));
            }
        }
        // Include all active tasks even when more than 200 newer tasks exist.
        let mut tasks: Vec<Value> = tasks
            .iter()
            .enumerate()
            .filter(|(i, v)| *i < 200 || crate::history::active(v))
            .map(|(_, v)| v.clone())
            .collect();
        for v in &mut tasks {
            // Historical output is loaded with task_detail on demand. Only live
            // activity cards need output in the frequent subscription snapshot.
            if !crate::history::active(v) {
                continue;
            }
            let ident = v["task_id"].as_str().unwrap_or("");
            let p = self.directory(ident)?.join("output.log");
            if let Ok(meta) = tokio::fs::metadata(&p).await {
                let offset = meta.len().saturating_sub(8192);
                if let Ok(out) = crate::files::handle(
                    "file.read",
                    &json!({"path":p,"offset":offset,"length":8192,"text":true}),
                )
                .await
                {
                    v["output_tail"] = out["text"].clone();
                }
            }
        }
        let mut backends = Vec::new();
        for (name, slot) in &self.backends {
            let (state, session) = match slot.try_lock() {
                Ok(c) => (
                    if c.is_some() { "ready" } else { "not_started" },
                    c.as_ref().map(|c| c.generation.clone()),
                ),
                Err(_) => ("busy", None),
            };
            let tool_count = self
                .tool_counts
                .lock()
                .await
                .get(name)
                .filter(|known| {
                    state == "busy" || session.as_deref() == Some(known.session.as_str())
                })
                .map(|known| known.names.len());
            let tiers = self
                .tool_counts
                .lock()
                .await
                .get(name)
                .filter(|known| tool_count.is_some() && !known.tiers.is_empty())
                .map(|known| known.tiers.clone());
            backends.push(json!({"name":name,"state":state,"session":session,"command":self.config.mcp[name].command,"tool_count":tool_count,"tiers":tiers}));
        }
        Ok(
            json!({"today_summary":summary,"task_counts":task_counts,"workspaces":workspaces.values().collect::<Vec<_>>(),"work_directory":self.work_directory(),"storage":self.storage.lock().await.clone(),"safety":self.safety.lock().await.clone(),"policy":self.policy().await,"tasks":tasks,"total_tasks":total,"active_count":self.active_count().await,"backends":backends,"allow_rules":self.allow_rules().await,"version":env!("CARGO_PKG_VERSION"),"protocol":crate::model::PROTOCOL}),
        )
    }
    pub async fn local_task_list(&self, args: Value) -> Result<Value> {
        self.history.page(args).await
    }
    pub(crate) fn storage_task_removed(&self, path: &Path) {
        if std::path::absolute(&self.data)
            .ok()
            .is_some_and(|data| path.parent() == Some(data.join("tasks").as_path()))
            && let Some(id) = path.file_name().and_then(|name| name.to_str())
        {
            self.history.removed(id);
            if let Some(store) = &self.metrics_store {
                let _ = store.remove(id);
            }
            self.changed();
        }
    }

    pub async fn local_task_storage(&self, ident: &str, delete: bool) -> Result<Value> {
        let admission = self.submissions.clone().lock_owned().await;
        let active = self.tasks.lock().await.contains_key(ident);
        let data = self.data.clone();
        let id = ident.to_owned();
        let (guard, result) = wire::blocking(move || {
            let result = if delete {
                crate::retention::delete_task(&data, &id, active).map(|()| json!({"deleted":true}))
            } else {
                crate::retention::task_info(&data, &id, active)
            };
            (admission, result)
        })
        .await?;
        let result = result?;
        if delete {
            self.history.removed(ident);
            if let Some(store) = &self.metrics_store {
                let _ = store.remove(ident);
            }
            self.changed();
        }
        drop(guard);
        Ok(result)
    }
    pub fn metrics_data(&self) -> PathBuf {
        self.data.clone()
    }
    pub async fn record_metrics_attempt(
        &self,
        kind: &str,
        metrics: crate::metrics::Metrics,
        succeeded: bool,
    ) -> Result<()> {
        let ident = id();
        let value = json!({"task_id":ident,"kind":kind,"status":if succeeded {"succeeded"} else {"failed"},"started_at":now().saturating_sub(metrics.wall_ms as u64),"ended_at":now(),"metrics":metrics,"metrics_version":env!("CARGO_PKG_VERSION")});
        let dir = self.data.join("metrics-attempts");
        tokio::fs::create_dir_all(&dir).await?;
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).await?;
        wire::persist(&dir.join(format!("{ident}.json")), &value).await?;
        if let Some(store) = self.metrics_store.clone()
            && wire::blocking(move || store.record(&value)).await?.is_err()
        {
            crate::logging::event("worker", "metrics_index_failed", json!({}));
        }
        Ok(())
    }
    pub fn metrics_capture(&self, a: &Value) -> crate::metrics::Capture {
        let capture = crate::metrics::Capture::new("worker");
        capture.update(|m| {
            for key in ["server", "tool", "resource_group", "desktop_tier"] {
                if let Some(value) = a[key].as_str() {
                    m.dimensions.insert(
                        key.into(),
                        value.chars().filter(|c| !c.is_control()).take(80).collect(),
                    );
                }
            }
            if let Some(value) = a["snapshot"].as_bool() {
                m.dimensions.insert("snapshot".into(), value.to_string());
            }
        });
        if let Some(root) = a["workspace_root"]
            .as_str()
            .or(a["remote_root"].as_str())
            .or(a["cwd"].as_str())
        {
            capture.project(&expand(root), &self.fingerprint_key);
        }
        capture
    }
    pub(crate) fn directory(&self, id: &str) -> Result<PathBuf> {
        uuid::Uuid::parse_str(id)?;
        Ok(self.data.join("tasks").join(id))
    }
    pub fn owns_task(&self, ident: &str) -> bool {
        uuid::Uuid::parse_str(ident).is_ok()
            && (self
                .data
                .join("tasks")
                .join(ident)
                .join("result.json")
                .is_file()
                || crate::storage::dedup::lookup(&self.data, ident)
                    .is_ok_and(|record| record.is_some()))
    }
    pub async fn handle(self: &Arc<Self>, kind: &str, a: Value) -> Result<Value> {
        match kind {
            "exec.start" | "mcp.call" | "desktop.sequence" => {
                let wait = a["wait_ms"].as_u64().unwrap_or(0).min(1000);
                let refs = a["artifact_refs"] == true;
                let mut args = a;
                if let Some(object) = args.as_object_mut() {
                    object.remove("wait_ms");
                    object.remove("artifact_refs");
                }
                let value = self.submit(kind, args, false, None).await?;
                if wait == 0 {
                    return Ok(value);
                }
                self.wait_task(
                    json!({"task_id":value["task_id"],"wait_ms":wait,"artifact_refs":refs}),
                )
                .await
            }
            "task.wait" => self.wait_task(a).await,
            "task.get" => {
                // Keep the record and its output alive for the whole read while
                // retention cleanup moves completed tasks into dedup records.
                let _guard = self.submissions.lock().await;
                let dir = self.directory(string(&a, "task_id")?)?;
                let result_path = dir.join("result.json");
                let mut v: Value = match tokio::fs::read(result_path).await {
                    Ok(bytes) => serde_json::from_slice(&bytes)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        crate::storage::dedup::required(&self.data, string(&a, "task_id")?)?
                    }
                    Err(error) => return Err(error.into()),
                };
                let log = dir.join("output.log");
                if log.exists() {
                    let tail = a["tail_bytes"].as_u64().map(|n| n.clamp(1, 65536));
                    let offset = if let Some(length) = tail {
                        tokio::fs::metadata(&log)
                            .await?
                            .len()
                            .saturating_sub(length)
                    } else {
                        a["offset"].as_u64().unwrap_or(0)
                    };
                    let args = json!({"path":log,"offset":offset,"length":tail.unwrap_or(65536),"text":true});
                    let mut output = crate::files::handle("file.read", &args).await?;
                    output.as_object_mut().unwrap().remove("data");
                    v["output"] = output;
                }
                if a["include_result"] == false {
                    v.as_object_mut().unwrap().remove("result");
                } else if a["artifact_refs"] != true {
                    v = crate::wire::blocking(move || {
                        crate::artifact::hydrate(&dir, &mut v)?;
                        Ok::<_, anyhow::Error>(v)
                    })
                    .await??;
                }
                Ok(v)
            }
            "task.cancel" => {
                let _guard = self.submissions.lock().await;
                let id = string(&a, "task_id")?;
                let p = self.directory(id)?.join("result.json");
                if let Some(c) = self.tasks.lock().await.get(id) {
                    c.cancel();
                    return Ok(json!({"task_id":id,"cancel_requested":true}));
                }
                let v: Value = match tokio::fs::read(p).await {
                    Ok(bytes) => serde_json::from_slice(&bytes)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        crate::storage::dedup::required(&self.data, id)?
                    }
                    Err(error) => return Err(error.into()),
                };
                Ok(json!({"task_id":id,"cancel_requested":false,"status":v["status"]}))
            }
            "mcp.servers" => Ok(json!({"servers":self.config.mcp.keys().collect::<Vec<_>>()})),
            "mcp.tools" => {
                let v = self
                    .backend_request(&a, "tools/list", &CancellationToken::new(), None, None)
                    .await?;
                self.changed();
                Ok(v)
            }
            "performance.report" => {
                let job = string(&a, "job_id")?;
                uuid::Uuid::parse_str(job)?;
                let metrics: crate::metrics::Metrics =
                    serde_json::from_value(a["metrics"].clone())?;
                crate::metrics::validate_report(&metrics)?;
                let _guard = self.submissions.lock().await;
                let task = self
                    .history
                    .records()
                    .await?
                    .into_iter()
                    .find(|r| r["arguments"]["job_id"] == job)
                    .ok_or_else(|| anyhow::anyhow!("unknown performance operation"))?;
                let p = self
                    .directory(string(&task, "task_id")?)?
                    .join("result.json");
                let mut record: Value = serde_json::from_slice(&tokio::fs::read(&p).await?)?;
                anyhow::ensure!(
                    record["ended_at"].as_u64().is_some(),
                    "performance operation still running; retry later"
                );
                record["server_metrics"] = json!(metrics);
                wire::persist(&p, &record).await?;
                Ok(json!({"recorded":true}))
            }
            _ if kind.starts_with("workspace.scratch.") => {
                let operation = kind.trim_start_matches("workspace.scratch.");
                anyhow::ensure!(
                    matches!(operation, "create" | "create_owned" | "remove" | "list"),
                    "unknown scratch operation"
                );
                if matches!(operation, "create" | "create_owned") {
                    self.check_admission("file.write").await?;
                }
                self.scratch_operation(operation, a).await
            }
            _ if kind.starts_with("file.") => {
                let (ident, cancel) = self.begin_external(kind, a.clone()).await?;
                let lease = (|| {
                    let mut paths = vec![expand(string(&a, "path")?)];
                    if kind == "file.move" {
                        paths.push(expand(string(&a, "destination")?));
                    }
                    let guards = paths
                        .iter()
                        .map(|path| self.pin_workspace(path))
                        .collect::<Result<Vec<_>>>()?;
                    let lease = if matches!(kind, "file.write" | "file.move") {
                        crate::workspace::Lease::acquire(&paths)
                    } else {
                        crate::workspace::Lease::pin(&paths)
                    }?;
                    Ok::<_, anyhow::Error>((guards, lease))
                })();
                let r = if let Err(e) = lease {
                    Err(e)
                } else {
                    let _lease = lease?;
                    tokio::select! { r=crate::files::handle(kind,&a)=>r, _=cancel.cancelled()=>Err(anyhow::anyhow!("cancelled")) }
                };

                self.finish_external(&ident, r.as_ref().err().map(ToString::to_string), None)
                    .await?;
                r
            }
            _ => bail!("unknown operation: {kind}"),
        }
    }
    async fn wait_task(self: &Arc<Self>, mut args: Value) -> Result<Value> {
        let wait = args["wait_ms"].as_u64().unwrap_or(1000).min(25_000);
        args.as_object_mut().map(|o| o.remove("wait_ms"));
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait);
        let mut changed = self.subscribe();
        loop {
            let value = Box::pin(self.handle("task.get", args.clone())).await?;
            if value.get("ended_at").is_some() || value["history_expired"] == true {
                return Ok(value);
            }
            if tokio::time::timeout_at(deadline, changed.changed())
                .await
                .is_err()
            {
                return Ok(value);
            }
        }
    }
    /// The desktop app's own observation, sent over the private control socket.
    /// Only this path may carry `local_observation`; it never waits for approval.
    pub async fn observe_locally(self: &Arc<Self>, mut a: Value) -> Result<Value> {
        a["local_observation"] = json!(true);
        self.submit("mcp.call", a, true, None).await
    }
    async fn submit(
        self: &Arc<Self>,
        kind: &str,
        mut a: Value,
        local: bool,
        reservation: Option<Arc<crate::scheduler::Reservation>>,
    ) -> Result<Value> {
        // Remote requests must not impersonate the local app: the flag skips
        // approval and hides the on-screen overlay.
        if !local && a.get("local_observation").is_some() {
            bail!("local_observation is reserved for the local desktop app");
        }
        let task_id = a["request_id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(id);
        let dir = self.directory(&task_id)?;
        a.as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("arguments must be an object"))?
            .remove("request_id");
        if kind == "exec.start" {
            string(&a, "command")?;
            for field in ["cwd", "workspace_root"] {
                if !a[field].is_null() {
                    string(&a, field)?;
                }
            }
            anyhow::ensure!(
                a.get("keep_workspace").is_none_or(Value::is_boolean),
                "keep_workspace must be a boolean"
            );
            if a["keep_workspace"] == false {
                a.as_object_mut().unwrap().remove("keep_workspace");
            }
            if let Some(outputs) = a.get("outputs") {
                let outputs: Vec<String> = serde_json::from_value(outputs.clone())?;
                anyhow::ensure!(
                    outputs.len() <= 32 && outputs.iter().all(|p| !p.is_empty() && p.len() <= 1024),
                    "outputs must contain at most 32 bounded relative paths"
                );
                if outputs.is_empty() {
                    a.as_object_mut().unwrap().remove("outputs");
                }
            }
            if let Some(env) = a.get("env") {
                let _: BTreeMap<String, String> = serde_json::from_value(env.clone())?;
            }
        } else {
            let server = string(&a, "server")?;
            if kind == "desktop.sequence" {
                let steps = a["steps"]
                    .as_array()
                    .ok_or_else(|| anyhow::anyhow!("steps required"))?;
                anyhow::ensure!(
                    !steps.is_empty() && steps.len() <= 16,
                    "one to sixteen steps required"
                );
                string(&a, "session")?;
                for step in steps {
                    string(step, "tool")?;
                    crate::screenshot::mode(step)?;
                    anyhow::ensure!(
                        step.get("arguments").is_none_or(Value::is_object),
                        "backend arguments must be an object"
                    );
                    if let Some(expect) = step.get("expect") {
                        string(expect, "pointer")?;
                        anyhow::ensure!(expect.get("equals").is_some(), "expect.equals required");
                    }
                }
            } else {
                string(&a, "tool")?;
                crate::screenshot::mode(&a)?;
                anyhow::ensure!(
                    a.get("arguments").is_none_or(Value::is_object),
                    "backend arguments must be an object"
                );
                if let Some(task) = a.get("coordinate_task_id") {
                    anyhow::ensure!(
                        task.as_str().is_some(),
                        "coordinate_task_id must be a string"
                    );
                }
            }
            if !self.backends.contains_key(server) {
                bail!("unknown MCP server");
            }
        }
        if a.get("timeout_seconds").is_some()
            && a["timeout_seconds"].as_u64().is_none_or(|v| v == 0)
        {
            bail!("timeout_seconds must be positive");
        }
        let _guard = self.submissions.lock().await;
        let request_fingerprint = self.fingerprint(&a)?;
        let path = dir.join("result.json");
        let previous: Option<Value> = match std::fs::read(&path) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                crate::storage::dedup::lookup(&self.data, &task_id)?
            }
            Err(error) => return Err(error.into()),
        };
        if let Some(v) = previous {
            if v["kind"] != kind || v["request_fingerprint"] != request_fingerprint {
                bail!("request_id already belongs to a different operation");
            }
            let mut duplicate = json!({"task_id":task_id,"status":v["status"],"duplicate":true});
            if let Some(workspace) = v.get("managed_workspace") {
                duplicate["managed_workspace"] = workspace.clone();
            }
            return Ok(duplicate);
        }
        self.check_admission(kind).await?;
        if self.tasks.lock().await.len() >= 128 {
            return Err(crate::model::Fault::new("busy", "task capacity reached").into());
        }
        let mut allocated = None;
        let mut workspace_guards = Vec::new();
        let mut cleanup_pin = None;
        if kind == "exec.start" {
            let safety = self.safety.lock().await.clone();
            let mut workspace = a["workspace_root"]
                .as_str()
                .map(|path| safety.work_path(Some(path)))
                .transpose()?;
            let automatic = workspace.is_none() && a["cwd"].is_null() && self.scratch.is_some();
            let mut cwd = match (a["cwd"].as_str(), &workspace) {
                (None, Some(root)) => root.clone(),
                (None, None) if automatic => {
                    anyhow::ensure!(
                        a["snapshot"] != true && a["generation"].is_null(),
                        "snapshot or generation requires a synchronized workspace"
                    );
                    let scratch = self.scratch()?.clone();
                    // Declared outputs are retained until the caller collects them.
                    let keep = a["keep_workspace"] == true || a.get("outputs").is_some();
                    let created =
                        wire::blocking(move || scratch.create(Some("exec"), now(), keep)).await??;
                    let path = PathBuf::from(string(&created, "path")?);
                    allocated = Some(created);
                    path
                }
                (path, _) => safety.work_path(path)?,
            };
            anyhow::ensure!(
                a["keep_workspace"] != true || automatic,
                "keep_workspace requires an automatically allocated workspace; use scratch --keep for a shared task workspace"
            );
            if let Some(guard) = self.pin_workspace(&cwd)? {
                cwd = crate::workspace::resolve(&cwd)?;
                workspace_guards.push(guard);
            }
            if let Some(root) = workspace.as_mut()
                && let Some(guard) = self.pin_workspace(root)?
            {
                *root = crate::workspace::resolve(root)?;
                workspace_guards.push(guard);
            }
            let protected: Vec<_> = std::iter::once(cwd.clone())
                .chain(workspace.iter().cloned())
                .collect();
            cleanup_pin = Some(crate::workspace::Lease::pin(&protected)?);
            a["cwd"] = json!(cwd);
            if let Some(root) = workspace {
                a["workspace_root"] = json!(root);
            }
        }
        self.check_paths(kind, &a).await?;
        let tier = if kind == "mcp.call" {
            Some(
                self.tool_tier(string(&a, "server")?, string(&a, "tool")?)
                    .await,
            )
        } else {
            None
        };
        let needs_approval = {
            let safety = self.safety.lock().await;
            match tier {
                None if kind == "desktop.sequence" => false,
                None => safety.approval_required(string(&a, "command")?),
                Some(tier) => {
                    if safety.desktop.policy(tier) == "deny" {
                        return Err(crate::model::Fault::new(
                            "desktop_denied",
                            format!("{tier} desktop tools are disabled by local user"),
                        )
                        .into());
                    }
                    // The local app's own observation is a direct user action.
                    safety.desktop.policy(tier) == "confirm" && !local
                }
            }
        };
        let rule = if needs_approval {
            let now = now();
            self.rules
                .lock()
                .await
                .iter()
                .find(|r| r.matches(kind, &a, tier, now))
                .map(|r| r.id.clone())
        } else {
            None
        };
        let needs_approval = needs_approval && rule.is_none();
        let capture = self.metrics_capture(&a);
        let mut initial = json!({"task_id":task_id,"kind":kind,"arguments":redact_arguments(&a),"request_fingerprint":request_fingerprint,"status":"accepted","started_at":now(),"result_path":path,"output_path":dir.join("output.log")});
        if let Some(workspace) = &allocated {
            initial["managed_workspace"] = workspace.clone();
        }
        if let Some(tier) = tier {
            initial["desktop_tier"] = json!(tier);
        }
        if let Some(rule) = rule {
            initial["approved_by_rule"] = json!(rule);
        }
        if let Err(error) = wire::persist(&path, &initial).await {
            drop((workspace_guards, cleanup_pin));
            if let Some(workspace) = &allocated {
                let scratch = self.scratch()?.clone();
                let path = PathBuf::from(string(workspace, "path")?);
                let _ = wire::blocking(move || scratch.remove(&path, &[])).await;
            }
            return Err(error);
        }
        let cancel = CancellationToken::new();
        let approval = if needs_approval {
            let (sender, rx) = tokio::sync::oneshot::channel();
            self.approvals.lock().await.insert(
                task_id.clone(),
                Pending {
                    sender,
                    kind: kind.to_owned(),
                    args: a.clone(),
                    tier,
                },
            );
            Some(rx)
        } else {
            None
        };
        self.tasks
            .lock()
            .await
            .insert(task_id.clone(), cancel.clone());
        self.changed();
        let engine = self.clone();
        let ident = task_id.clone();
        let kind = kind.to_owned();
        tokio::spawn(async move {
            let workspace_guards = workspace_guards;
            let cleanup_pin = cleanup_pin;
            let mut result = initial;
            if let Some(reserved) = &reservation {
                capture.update(|m| m.parent_task_id = Some(reserved.parent_task_id.clone()));
            }
            let outcome = capture.scope(async {
                if let Some(approval)=approval {
                    let _phase=crate::metrics::phase("approval_wait");
                    result["status"]=json!("awaiting_approval");result["approval_deadline"]=json!(now()+60_000);
                    wire::persist(&path,&result).await?;engine.changed();
                    let decision=tokio::select! {
                        v=tokio::time::timeout(Duration::from_secs(60),approval)=>v,
                        _=cancel.cancelled()=>{bail!("cancelled before approval");}
                    };
                    engine.approvals.lock().await.remove(&ident);
                    match decision {
                        Ok(Ok(true)) => {}
                        Ok(_) => bail!("denied: approval rejected by local user"),
                        Err(_) => bail!("denied: approval expired after 60 seconds without a local decision; the user may be away, retry later or ask them"),
                    }
                }
                engine.check_paths(&kind,&a).await?;
                result["status"] = json!("running");
                wire::persist(&path, &result).await?;
                engine.changed();
                if cancel.is_cancelled() {
                    bail!("cancelled before dispatch");
                }
                if kind == "exec.start" {
                    engine.command(&a, &dir, &cancel).await
                } else if kind=="desktop.sequence" {
                    engine.clone().run_sequence(a.clone(),ident.clone(),cancel.clone()).await
                } else {
                    engine.backend_request(&a, "tools/call", &cancel, reservation.as_ref(), Some(&ident)).await
                }
            }).await;
            match outcome {
                Ok(v) => {
                    result["status"] = json!(if v["exit_code"].as_i64().is_some_and(|n| n != 0)
                        || v.pointer("/result/isError") == Some(&json!(true))
                    {
                        "failed"
                    } else {
                        "succeeded"
                    });
                    let dir = dir.clone();
                    let stored = capture
                        .scope(crate::wire::blocking(move || {
                            let _phase = crate::metrics::phase("artifact_store");
                            let mut value = v;
                            let artifacts = crate::artifact::store(&dir, &mut value)?;
                            Ok::<_, anyhow::Error>((value, artifacts))
                        }))
                        .await;
                    match stored {
                        Ok(Ok((value, artifacts))) => {
                            result["result"] = value;
                            result["artifacts"] = json!(artifacts);
                        }
                        other => {
                            result["status"] = json!("unknown");
                            result["error"] = json!({"message":format!("could not persist result artifacts: {other:?}")});
                        }
                    }
                }
                Err(e) => {
                    let text = e.to_string();
                    result["status"] = json!(if text.starts_with("denied:") {
                        "denied"
                    } else if matches!(kind.as_str(), "mcp.call" | "desktop.sequence")
                        && !text.starts_with("stale_session")
                        && !text.starts_with("desktop_disabled")
                        && !text.starts_with("cancelled before")
                        && !text.starts_with("timed_out waiting")
                    {
                        "unknown"
                    } else if cancel.is_cancelled() {
                        "cancelled"
                    } else if text.contains("timed_out") {
                        "timed_out"
                    } else {
                        "failed"
                    });
                    result["error"] = json!({"message":text});
                    if let Some(fault) = e.downcast_ref::<crate::model::Fault>() {
                        result["error"]["code"] = json!(fault.code);
                    }
                    if let Some(code) = denial_code(&text) {
                        result["error"]["code"] = json!(code);
                    }
                }
            }
            result["ended_at"] = json!(now());
            if let Some(artifacts) = result["artifacts"].as_array() {
                capture.add("files", "artifacts", artifacts.len() as u64);
                for a in artifacts {
                    capture.add("bytes", "artifacts", a["bytes"].as_u64().unwrap_or(0));
                }
            }
            result["metrics"] = json!(capture.snapshot(true));
            result["metrics_version"] = json!(env!("CARGO_PKG_VERSION"));
            if wire::persist(&path, &result).await.is_err() {
                crate::logging::event("worker", "persist_failed", json!({"task_id":ident}));
            }
            crate::logging::event(
                "worker",
                "task_finished",
                json!({
                    "operation":kind,"task_id":ident,"status":result["status"],
                    "duration_ms":now().saturating_sub(result["started_at"].as_u64().unwrap_or(now())),
                    "exit_code":result.pointer("/result/exit_code")
                }),
            );
            drop((workspace_guards, cleanup_pin));
            engine.prune_after_task(&ident).await;
            engine.approvals.lock().await.remove(&ident);
            engine.tasks.lock().await.remove(&ident);
            engine.changed();
        });
        let mut accepted = json!({"task_id":task_id,"status":"accepted","result_path":self.directory(&task_id)?.join("result.json")});
        if let Some(workspace) = allocated {
            accepted["managed_workspace"] = workspace;
        }
        Ok(accepted)
    }
    async fn command(
        &self,
        a: &Value,
        dir: &std::path::Path,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        static EXEC_SLOTS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> =
            std::sync::OnceLock::new();
        let deadline = tokio::time::Instant::now()
            + Duration::from_secs(a["timeout_seconds"].as_u64().unwrap_or(3600));
        let queue = crate::metrics::phase("exec_slot_wait");
        let _slot = tokio::select! {
            slot=tokio::time::timeout_at(deadline,EXEC_SLOTS.get_or_init(||Arc::new(tokio::sync::Semaphore::new(4))).clone().acquire_owned())=>slot.map_err(|_|anyhow::anyhow!("timed_out waiting for command capacity"))??,
            _=cancel.cancelled()=>bail!("cancelled before command dispatch"),
        };
        drop(queue);
        let cwd = expand(string(a, "cwd")?);
        let root = a["workspace_root"]
            .as_str()
            .map(expand)
            .unwrap_or_else(|| cwd.clone());
        let safety = self.safety.lock().await.clone();
        safety.check(&root)?;
        safety.check(&cwd)?;
        anyhow::ensure!(
            crate::workspace::resolve(&cwd)?.starts_with(crate::workspace::resolve(&root)?),
            "cwd is outside workspace_root"
        );
        let mut lease = Some(Arc::new(crate::workspace::Lease::acquire(
            std::slice::from_ref(&root),
        )?));
        if let Some(expected) = a["generation"].as_str() {
            anyhow::ensure!(
                crate::workspace::generation(&root).ok().as_deref() == Some(expected),
                "stale_workspace: synchronize and use the returned generation"
            );
        }
        let mut run_cwd = cwd.clone();
        if a["snapshot"] == true {
            let _phase = crate::metrics::phase("snapshot_copy");
            let generation = crate::workspace::generation(&root)?;
            let state = self.sync_state(&root)?;
            let mirror_guard = crate::workspace::Lease::pin(std::slice::from_ref(&state))?;
            let source = root.clone();
            let destination = match &self.work_directory {
                Some(work) => {
                    crate::snapshot::prepare_task_workspace(work, dir, &self.fingerprint_key)?
                }
                None => dir.join("workspace"),
            };
            safety.check(&destination)?;
            let output = destination.clone();
            let guard = lease.as_ref().unwrap().clone();
            let relative = crate::workspace::resolve(&cwd)?
                .strip_prefix(crate::workspace::resolve(&root)?)?
                .to_path_buf();
            crate::wire::blocking(move || {
                let _guard = (guard, mirror_guard);
                crate::snapshot::create(&source, &state, &destination, &generation)
            })
            .await??;
            lease.take();
            run_cwd = output.join(relative);
            lease = Some(Arc::new(crate::workspace::Lease::acquire(
                std::slice::from_ref(&output),
            )?));
        }
        let _lease = lease;
        let mut env: BTreeMap<String, String> =
            serde_json::from_value(a.get("env").cloned().unwrap_or(json!({})))?;
        let actual_cwd = std::fs::canonicalize(&run_cwd)?;
        let isolated = a["snapshot"] == true
            || self
                .scratch
                .as_ref()
                .is_some_and(|scratch| actual_cwd.starts_with(scratch.root()));
        if isolated {
            for (key, value) in crate::server_work::isolated_shell_environment(&actual_cwd)? {
                let value = value.to_string_lossy().into_owned();
                if key.starts_with("XDG_") {
                    env.entry(key.into()).or_insert(value);
                } else {
                    env.insert(key.into(), value);
                }
            }
        } else {
            if safety.restrict_paths {
                env.entry("TMPDIR".into())
                    .or_insert_with(|| actual_cwd.to_string_lossy().into_owned());
            }
            env.insert(
                "MACRUN_WORKSPACE".into(),
                actual_cwd.to_string_lossy().into_owned(),
            );
        }
        let (program, args) = process::shell_command(
            string(a, "command")?,
            safety.restrict_paths.then_some(safety.roots.as_slice()),
        )?;
        let (tx, mut rx) = mpsc::channel(64);
        let p = dir.join("output.log");
        let mut writer = tokio::task::JoinSet::new();
        writer.spawn(async move {
            let mut f = tokio::fs::File::create(p).await?;
            while let Some(e) = rx.recv().await {
                if let Event::Log { text, .. } = e {
                    f.write_all(text.as_bytes()).await?;
                }
            }
            f.sync_all().await?;
            Ok::<_, anyhow::Error>(())
        });
        let execution = crate::metrics::phase("process_run");
        let r = process::run_command_until(
            program,
            &args,
            &actual_cwd,
            &env,
            deadline,
            cancel,
            &tx,
            "output.log",
            &dir.join("process.json"),
        )
        .await;
        drop(execution);
        drop(tx);
        let drain = crate::metrics::phase("log_drain");
        let written = tokio::time::timeout(Duration::from_secs(2), writer.join_next()).await;
        writer.shutdown().await;
        written
            .map_err(|_| {
                Fault::new(
                    "recovery_required",
                    "command log flush timed out; log may be incomplete",
                )
            })?
            .ok_or_else(|| anyhow::anyhow!("command log writer missing"))???;
        drop(drain);
        if let Ok(meta) = tokio::fs::metadata(dir.join("output.log")).await {
            crate::metrics::set("bytes", "stored_log", meta.len());
        }
        if let Some(declared) = a["outputs"].as_array() {
            let outputs = declared
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let root = run_cwd.clone();
            let measured = wire::blocking(move || {
                let _phase = crate::metrics::phase("output_measure");
                crate::metrics::measure_output_totals(&root, &outputs)
            })
            .await?;
            if let Some(c) = crate::metrics::current() {
                c.update(|m| {
                    m.outputs = measured.0;
                    if let Some(bytes) = measured.1 {
                        m.bytes.insert("declared_outputs".into(), bytes);
                        m.files.insert("declared_outputs".into(), measured.2);
                    }
                });
            }
        }
        Ok(json!({"exit_code":r?,"workspace":actual_cwd,"snapshot":a["snapshot"]==true}))
    }
    fn run_sequence(
        self: Arc<Self>,
        args: Value,
        parent: String,
        cancel: CancellationToken,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send>> {
        Box::pin(async move {
            let server = string(&args, "server")?;
            let group = self
                .config
                .resource_groups
                .get(server)
                .map(String::as_str)
                .unwrap_or("desktop");
            let deadline = tokio::time::Instant::now()
                + Duration::from_secs(args["timeout_seconds"].as_u64().unwrap_or(120).min(600));
            let waiting = crate::metrics::phase("resource_wait");
            if let Some(c) = crate::metrics::current() {
                c.update(|m| {
                    m.dimensions.insert("resource_group".into(), group.into());
                });
            }
            let guard = tokio::select! {
                r=tokio::time::timeout_at(deadline,crate::scheduler::resource(group).lock_owned())=>r.map_err(|_|anyhow::anyhow!("timed_out waiting for sequence resource"))?,
                _=cancel.cancelled()=>bail!("cancelled before sequence dispatch"),
            };
            drop(waiting);
            let reserved = Arc::new(crate::scheduler::Reservation {
                parent_task_id: parent.clone(),
                group: group.into(),
                guard,
            });
            let mut results = Vec::new();
            let mut last = json!({});
            for (index, step) in args["steps"].as_array().unwrap().iter().enumerate() {
                if cancel.is_cancelled() || tokio::time::Instant::now() >= deadline {
                    bail!("sequence cancelled or timed_out before next step")
                }
                let hash = blake3::hash(format!("sequence:{parent}:{index}").as_bytes());
                let request = uuid::Uuid::from_slice(&hash.as_bytes()[..16])?.to_string();
                let mut child_args = json!({"server":server,"session":args["session"],"tool":step["tool"],"arguments":step.get("arguments").cloned().unwrap_or(json!({})),"request_id":request,"timeout_seconds":deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs().max(1)});
                for key in ["screenshot_mode", "coordinate_task_id"] {
                    if let Some(value) = step.get(key) {
                        child_args[key] = value.clone();
                    }
                }
                let child = self
                    .submit("mcp.call", child_args, false, Some(reserved.clone()))
                    .await?;
                let task = child["task_id"].clone();
                let outcome = async {
                    loop {
                        let value = self
                            .wait_task(json!({"task_id":task,"wait_ms":25000}))
                            .await?;
                        if value.get("ended_at").is_some() {
                            return Ok::<_, anyhow::Error>(value);
                        }
                    }
                };
                let done = tokio::select! {
                    value=tokio::time::timeout_at(deadline,outcome)=>value.unwrap_or_else(|_|Err(anyhow::anyhow!("sequence timed_out"))),
                    _=cancel.cancelled()=>Err(anyhow::anyhow!("sequence cancelled")),
                };
                let done = match done {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = self.handle("task.cancel", json!({"task_id":task})).await;
                        return Err(error);
                    }
                };
                results.push(json!({"index":index,"task_id":task,"status":done["status"]}));
                self.external_progress(&parent, json!({"steps":results}))
                    .await?;
                if done["status"] == "unknown" {
                    bail!("sequence stopped: step {index} has unknown effects; task_id={task}");
                }
                if done["status"] != "succeeded" {
                    return Ok(
                        json!({"steps":results,"result":{"isError":true,"content":[{"type":"text","text":"sequence stopped after unsuccessful step"}]}}),
                    );
                }
                last = done["result"]["result"].clone();
                if let Some(expect) = step.get("expect") {
                    let pointer = string(expect, "pointer")?;
                    if last.pointer(pointer) != Some(&expect["equals"]) {
                        return Ok(
                            json!({"steps":results,"result":{"isError":true,"content":[{"type":"text","text":"sequence condition failed; remaining steps were not dispatched"}]}}),
                        );
                    }
                }
            }
            Ok(json!({"steps":results,"result":last}))
        })
    }
    async fn backend_request(
        &self,
        a: &Value,
        method: &str,
        cancel: &CancellationToken,
        reservation: Option<&Arc<crate::scheduler::Reservation>>,
        task_id: Option<&str>,
    ) -> Result<Value> {
        let stop_all = self.backend_stop.lock().await.clone();
        let name = string(a, "server")?;
        let slot = self
            .backends
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("unknown MCP server: {name}"))?;
        let timeout = Duration::from_secs(
            a["timeout_seconds"]
                .as_u64()
                .unwrap_or(if method == "tools/list" { 12 } else { 300 }),
        );
        let deadline = tokio::time::Instant::now() + timeout;
        let queued_at = std::time::Instant::now();
        let resource_wait = crate::metrics::phase("resource_wait");
        let group = self
            .config
            .resource_groups
            .get(name)
            .map(String::as_str)
            .unwrap_or("desktop");
        let resource = crate::scheduler::resource(group);
        if let Some(reserved) = reservation {
            anyhow::ensure!(reserved.group == group, "wrong reserved resource");
        }
        let _desktop = if method == "tools/call" && reservation.is_none() {
            Some(
                tokio::select! {v=tokio::time::timeout_at(deadline,resource.lock_owned())=>v.map_err(|_|anyhow::anyhow!("timed_out waiting for desktop"))?,_=cancel.cancelled()=>bail!("cancelled before desktop dispatch"),_=stop_all.cancelled()=>bail!("cancelled before desktop dispatch")},
            )
        } else {
            None
        };
        drop(resource_wait);
        let backend_wait = crate::metrics::phase("backend_lock_wait");
        // Waiting for the per-backend lock is cancellable, but never drops somebody else's client.
        let mut guard = tokio::select! {v=tokio::time::timeout_at(deadline,slot.lock())=>v.map_err(|_|anyhow::anyhow!("timed_out waiting for backend"))?,_=cancel.cancelled()=>bail!("cancelled before backend dispatch"),_=stop_all.cancelled()=>bail!("cancelled before backend dispatch")};
        drop(backend_wait);
        if let Some(expected) = a["session"].as_str() {
            if guard.as_ref().is_none_or(|c| c.generation != expected)
                && !cua_reconnect_safe(a, method, &self.config, name)
            {
                bail!(
                    "stale_session: no action was dispatched; call mcp_tools to reconnect, then observe the target again. A new macOS permission grant is not implied."
                );
            }
        } else if method == "tools/call" {
            bail!("stale_session: mcp.call requires session from mcp.tools");
        }
        if cancel.is_cancelled() || stop_all.is_cancelled() {
            bail!("cancelled before backend dispatch");
        }
        if method == "tools/call" && self.safety.lock().await.yield_until > now() {
            bail!("desktop_disabled: local input yield active");
        }
        if method == "tools/call" && !self.policy.lock().await.desktop_enabled {
            bail!("desktop_disabled before backend dispatch");
        }
        let queue_ms = queued_at.elapsed().as_millis();
        let operation = async {
            if guard.is_none() {
                let _phase = crate::metrics::phase("backend_start");
                *guard = Some(Client::connect(&self.config.mcp[name]).await?);
            }
            let c = guard.as_mut().unwrap();
            let adapter = self
                .config
                .screenshots
                .applies(name, &self.config.mcp[name].command);
            let tool = a["tool"].as_str().unwrap_or("");
            let mode = crate::screenshot::mode(a)?;
            let original_args = a.get("arguments").cloned().unwrap_or(json!({}));
            let params = if method == "tools/call" {
                let mut args = if adapter {
                    c.screenshots.arguments(
                        tool,
                        &original_args,
                        a["coordinate_task_id"].as_str(),
                    )?
                } else {
                    anyhow::ensure!(
                        a.get("coordinate_task_id").is_none(),
                        "coordinate_task_id requires the CuaDriver screenshot adapter"
                    );
                    original_args.clone()
                };
                // Let CuaDriver do the first reduction and cache its own frame.
                // Our final fit enforces both edges (long-edge alone is insufficient).
                if adapter
                    && tool == "get_window_state"
                    && mode != crate::screenshot::Mode::Original
                    && args.get("screenshot_out_file").is_none()
                {
                    let ceiling =
                        self.config
                            .screenshots
                            .max_width
                            .max(self.config.screenshots.max_height) as u64;
                    if args.get("max_dimension").is_none() {
                        args["max_dimension"] = json!(ceiling);
                    } else if let Some(n) = args["max_dimension"].as_u64() {
                        args["max_dimension"] = json!(n.min(ceiling));
                    }
                }
                json!({"name":string(a,"tool")?,"arguments":args})
            } else {
                json!({"cursor":a.get("cursor").cloned().unwrap_or(Value::Null)})
            };
            let params = if params == json!({"cursor":null}) {
                json!({})
            } else {
                params
            };
            let call = crate::metrics::phase("backend_call");
            let mut result = c.rpc(method, params).await?;
            drop(call);
            if adapter && method == "tools/call" {
                if crate::screenshot::is_capture(tool) {
                    let config = self.config.screenshots.clone();
                    let ident = task_id.unwrap_or("").to_owned();
                    let optimized = crate::wire::blocking(move || {
                        let _phase = crate::metrics::phase("screenshot_optimize");
                        crate::screenshot::optimize(result, &config, mode, &ident)
                    })
                    .await??;
                    c.screenshots
                        .record(tool, &original_args, optimized.frame)?;
                    result = optimized.result;
                } else if matches!(tool, "set_config" | "end_session") {
                    c.screenshots.clear();
                }
            }
            if adapter
                && method == "tools/list"
                && let Some(tools) = result["tools"].as_array_mut()
            {
                for tool in tools {
                    if !crate::screenshot::is_capture(tool["name"].as_str().unwrap_or("")) {
                        continue;
                    }
                    let description = tool["description"].as_str().unwrap_or("");
                    tool["description"] = json!(format!(
                        "{description}\nMacrun: window/desktop images fit {}x{} by default. Pixel actions use the latest returned image for the same session and target; Macrun maps coordinates back automatically. Optional mcp_call.coordinate_task_id rejects a superseded image. mcp_call.screenshot_mode original bypasses optimization; jpeg opts into lossy compression; default auto preserves text with PNG. zoom crops and from_zoom input are unchanged.",
                        self.config.screenshots.max_width, self.config.screenshots.max_height
                    ));
                }
            }
            if method == "tools/list" {
                // Keep counting under the backend lock so a late page cannot
                // overwrite a restarted session or a newer first-page refresh.
                let mut discovered = self.tool_counts.lock().await;
                let known = discovered.entry(name.to_owned()).or_default();
                if known.session != c.generation || a["cursor"].as_str().is_none_or(str::is_empty) {
                    known.names.clear();
                    known.tiers.clear();
                }
                known.session.clone_from(&c.generation);
                if let Some(tools) = result["tools"].as_array() {
                    for tool in tools {
                        if let Some(name) = tool["name"].as_str() {
                            known.names.insert(name.to_owned());
                            known
                                .tiers
                                .insert(name.to_owned(), crate::safety::classify_tool(tool));
                        }
                    }
                }
            }
            Ok::<Value, anyhow::Error>(
                json!({"server":name,"session":c.generation,"result":result,"queue_ms":queue_ms,"resource_group":group}),
            )
        };
        let r = tokio::select! {v=tokio::time::timeout_at(deadline,operation)=>v.unwrap_or_else(|_|Err(anyhow::anyhow!("timed_out; backend session invalidated; effect may be unknown"))),_=cancel.cancelled()=>Err(anyhow::anyhow!("cancelled; backend session invalidated; effect may be unknown")),_=stop_all.cancelled()=>Err(anyhow::anyhow!("cancelled; backend session invalidated; effect may be unknown"))};
        if r.is_err() {
            if let Some(c) = guard.as_mut() {
                c.stop().await;
            }
            *guard = None;
            self.tool_counts.lock().await.remove(name);
        }
        r
    }
}

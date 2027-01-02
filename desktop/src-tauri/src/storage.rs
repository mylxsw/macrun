use crate::{Runtime, toml_config};
use anyhow::{Context, Result, ensure};
use macrun::{frontend, local, model::now, storage::Config, wire};
use serde_json::{Value, json};
use std::sync::{Mutex, atomic::Ordering};
use std::{
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tauri::Manager;
use tokio::sync::Notify;

const ROOTS_FILE: &str = "storage-watch-roots.json";
const WORKER_CONFIG: &str = "worker-storage.toml";

pub fn worker_config(data: &Path, original: &str) -> Result<Option<PathBuf>> {
    let watch_roots = data.join(ROOTS_FILE);
    if !watch_roots.exists() {
        return Ok((!original.is_empty()).then(|| original.into()));
    }
    let mut config = if original.is_empty() {
        Default::default()
    } else {
        toml_config(original)?
    };
    config.storage.watch_roots = serde_json::from_slice(&std::fs::read(watch_roots)?)?;
    config.storage.roots(None)?;
    let path = data.join(WORKER_CONFIG);
    let contents = toml::to_string(&config)?;
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = wire::private_write(&temporary, contents.as_bytes())
        .and_then(|()| Ok(std::fs::rename(&temporary, &path)?));
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result?;
    Ok(Some(path))
}

#[tauri::command]
pub fn storage_watch_roots(
    window: tauri::WebviewWindow,
    rt: tauri::State<'_, Runtime>,
    roots: Option<Vec<String>>,
) -> Result<Option<Vec<String>>, String> {
    let run = || -> Result<_> {
        require_main(&window)?;
        let path = rt.data.join(ROOTS_FILE);
        if let Some(watch_roots) = roots {
            let _guard = rt.child.lock().unwrap();
            ensure!(
                !rt.starting.load(Ordering::SeqCst)
                    && !rt.migrating.load(Ordering::SeqCst)
                    && !rt.exiting.load(Ordering::SeqCst),
                crate::tr("执行器状态正在变化，请重试")
            );
            let config = Config {
                watch_roots,
                ..Default::default()
            };
            config.roots(None)?;
            wire::atomic_json(&path, &config.watch_roots)?;
            return Ok(Some(config.watch_roots));
        }
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let original = rt.settings.lock().unwrap().backend_config.clone();
                Ok(Some(if original.is_empty() {
                    Vec::new()
                } else {
                    toml_config(&original)?.storage.watch_roots
                }))
            }
            Err(error) => Err(error.into()),
        }
    };
    run().map_err(|error| error.to_string())
}

fn require_main(window: &tauri::WebviewWindow) -> Result<()> {
    ensure!(window.label() == "main", crate::tr("请从主窗口打开存储"));
    Ok(())
}

struct Source {
    socket: PathBuf,
    server: bool,
    profile: Option<String>,
}

impl Source {
    fn new(local_socket: &Path, server_socket: Option<PathBuf>) -> Result<Self> {
        let Some(socket) = server_socket else {
            return Ok(Self {
                socket: local_socket.into(),
                server: false,
                profile: None,
            });
        };
        if let Some(profile) = socket.to_str().and_then(|s| s.strip_prefix("paired:")) {
            ensure!(
                profile == "primary" || uuid::Uuid::parse_str(profile).is_ok(),
                "invalid profile"
            );
            return Ok(Self {
                socket: local_socket.into(),
                server: true,
                profile: Some(profile.into()),
            });
        }
        ensure!(
            socket.is_absolute() && std::fs::metadata(&socket)?.file_type().is_socket(),
            "server storage requires an absolute path to a Unix socket"
        );
        Ok(Self {
            socket,
            server: true,
            profile: None,
        })
    }

    async fn root_page(&self, query: &RootQuery, offset: u64) -> Result<RootPage> {
        let mut args = json!({"root":query.root, "offset":offset, "limit":100});
        if let Some(client_id) = &query.client_id {
            args["client_id"] = json!(client_id);
        }
        let report = self.call("storage.report", args).await?;
        let report =
            machine(&report, query.client_id.as_deref()).context(crate::tr("根目录报告不可用"))?;
        if report["index"]["indexed_at"] != query.indexed_at {
            return Err(IndexChanged.into());
        }
        let page = report["roots"]
            .as_array()
            .and_then(|roots| roots.iter().find(|root| root["path"] == query.root))
            .context(crate::tr("根目录报告不可用"))?;
        let next_offset = page["next_offset"].as_u64();
        ensure!(
            next_offset.is_none_or(|next| next > offset
                && next <= offset.saturating_add(100)
                && page["entry_count"]
                    .as_u64()
                    .is_some_and(|count| next < count)),
            crate::tr("根目录报告不可用")
        );
        Ok(RootPage {
            groups: page["groups"]
                .as_array()
                .context(crate::tr("根目录报告不可用"))?
                .clone(),
            next_offset,
        })
    }

    async fn root_batch(&self, query: RootQuery) -> Result<RootPage> {
        // Batch IPC handshakes while keeping each backend request within its
        // 100-entry page limit and each WebView reply bounded.
        const BATCH_PAGES: usize = 12;
        let mut batch = RootPage {
            groups: Vec::new(),
            next_offset: Some(query.offset),
        };
        for _ in 0..BATCH_PAGES {
            let Some(offset) = batch.next_offset else {
                break;
            };
            let page = self.root_page(&query, offset).await?;
            batch.groups.extend(page.groups);
            batch.next_offset = page.next_offset;
        }
        Ok(batch)
    }

    async fn call(&self, action: &str, args: Value) -> Result<Value> {
        if self.server {
            ensure!(
                matches!(action, "storage.report" | "storage.scan"),
                "server inventory is read-only"
            );
            if let Some(profile) = &self.profile {
                let mut query = args;
                let client_id = query.as_object_mut().and_then(|q| q.remove("client_id"));
                return local::request(
                    &self.socket,
                    "storage.fleet",
                    json!({
                        "connection_id":profile,
                        "read":{"scan":action=="storage.scan","client_id":client_id,"query":query}
                    }),
                )
                .await;
            }
            tokio::time::timeout(
                Duration::from_secs(8),
                frontend::request_for(&self.socket, Path::new("/"), action, args, None),
            )
            .await?
        } else {
            ensure!(
                matches!(
                    action,
                    "storage.report"
                        | "storage.scan"
                        | "storage.clean"
                        | "storage.adopt"
                        | "storage.release"
                        | "storage.pin"
                        | "storage.trash.list"
                        | "storage.trash.restore"
                        | "storage.trash.purge"
                        | "storage.audit"
                        | "storage.policy"
                ),
                "unsupported storage action"
            );
            local::request(&self.socket, action, args).await
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RootQuery {
    root: String,
    indexed_at: u64,
    client_id: Option<String>,
    offset: u64,
}

#[derive(serde::Serialize)]
struct RootPage {
    groups: Vec<Value>,
    next_offset: Option<u64>,
}

#[tauri::command]
pub async fn storage_request(
    window: tauri::WebviewWindow,
    rt: tauri::State<'_, Runtime>,
    action: String,
    args: Value,
    server_socket: Option<PathBuf>,
) -> Result<Value, String> {
    async {
        require_main(&window)?;
        let source = Source::new(&rt.socket, server_socket)?;
        if action == "storage.root_page" {
            let batch = source.root_batch(serde_json::from_value(args)?).await?;
            return Ok(serde_json::to_value(batch)?);
        }
        source.call(&action, args).await
    }
    .await
    .map_err(|error| error.to_string())
}

#[derive(Debug)]
struct IndexChanged;

impl std::fmt::Display for IndexChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(crate::tr("报告已更新，请重试读取。"))
    }
}

impl std::error::Error for IndexChanged {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Summary {
    pub used: u64,
    pub recoverable: u64,
    pub cleanable_entries: u64,
    pub indexed_at: u64,
}

#[derive(Default, serde::Serialize)]
pub struct Totals {
    #[serde(flatten)]
    summary: Summary,
    roots: std::collections::BTreeMap<String, u64>,
}

fn machine<'a>(report: &'a Value, client_id: Option<&str>) -> Option<&'a Value> {
    report["machines"]
        .as_array()?
        .iter()
        .find(|machine| machine["client_id"].as_str() == client_id)
}

async fn totals(source: &Source, overview: &Value, client_id: Option<&str>) -> Result<Totals> {
    let indexed_at = overview["index"]["indexed_at"]
        .as_u64()
        .context("storage index unavailable")?;
    let roots = overview["roots"]
        .as_array()
        .context("invalid storage roots")?;
    let mut totals = Totals {
        summary: Summary {
            indexed_at,
            ..Default::default()
        },
        ..Default::default()
    };
    for root in roots {
        totals.summary.used = totals
            .summary
            .used
            .saturating_add(root["usage"]["physical_bytes"].as_u64().unwrap_or(0));
        if root["entry_count"].as_u64().unwrap_or(0) == 0 {
            continue;
        }
        let query = RootQuery {
            root: root["path"]
                .as_str()
                .context(crate::tr("根目录报告不可用"))?
                .to_owned(),
            indexed_at,
            client_id: client_id.map(str::to_owned),
            offset: 0,
        };
        let mut offset = 0;
        let mut recoverable = 0u64;
        loop {
            let page = source.root_page(&query, offset).await?;
            for entry in page
                .groups
                .iter()
                .flat_map(|group| group["entries"].as_array().into_iter().flatten())
            {
                if entry["cleanable"] == true
                    && entry["category"] == "managed"
                    && entry["complete"] == true
                    && entry["pinned"] != true
                    && entry["state"] != "active"
                {
                    recoverable =
                        recoverable.saturating_add(entry["physical_bytes"].as_u64().unwrap_or(0));
                    totals.summary.cleanable_entries =
                        totals.summary.cleanable_entries.saturating_add(1);
                }
            }
            let Some(next) = page.next_offset else {
                break;
            };
            offset = next;
        }
        totals.summary.recoverable = totals.summary.recoverable.saturating_add(recoverable);
        if recoverable > 0 {
            totals.roots.insert(query.root, recoverable);
        }
    }
    Ok(totals)
}

#[derive(serde::Serialize)]
pub struct TotalsError {
    code: &'static str,
    message: String,
}

#[tauri::command]
pub async fn storage_totals(
    window: tauri::WebviewWindow,
    rt: tauri::State<'_, Runtime>,
    server_socket: Option<PathBuf>,
    client_id: Option<String>,
) -> Result<Totals, TotalsError> {
    async {
        require_main(&window)?;
        let source = Source::new(&rt.socket, server_socket)?;
        let mut args = json!({"limit":0});
        if let Some(client_id) = &client_id {
            args["client_id"] = json!(client_id);
        }
        let report = source.call("storage.report", args).await?;
        let machine =
            machine(&report, client_id.as_deref()).context("machine report unavailable")?;
        tokio::time::timeout(
            Duration::from_secs(45),
            totals(&source, machine, client_id.as_deref()),
        )
        .await?
    }
    .await
    .map_err(|error| TotalsError {
        code: if error.is::<IndexChanged>() {
            "index_changed"
        } else {
            "unavailable"
        },
        message: error.to_string(),
    })
}

#[derive(Clone, Copy)]
struct Cached {
    checked_at: u64,
    totals: Summary,
}

#[derive(Default)]
struct TraySession {
    generation: u64,
    connected: bool,
    cached: Option<Cached>,
}

impl TraySession {
    fn set_connected(&mut self, connected: bool) -> bool {
        if self.connected == connected {
            return false;
        }
        self.connected = connected;
        self.generation = self.generation.wrapping_add(1);
        self.cached = None;
        true
    }

    fn accept(&mut self, generation: u64, result: Result<Cached>) {
        if self.generation == generation
            && let Ok(cached) = result
        {
            self.cached = Some(cached);
        }
    }
}

#[derive(Default)]
pub struct TrayInventory {
    session: Mutex<TraySession>,
    changed: Notify,
}

impl TrayInventory {
    pub fn set_connected(&self, connected: bool) {
        if self.session.lock().unwrap().set_connected(connected) {
            self.changed.notify_one();
        }
    }

    pub fn summary(&self) -> Option<Summary> {
        self.session
            .lock()
            .unwrap()
            .cached
            .map(|cached| cached.totals)
    }

    pub fn decorate(&self, snapshot: &mut Value) {
        if let (Some(snapshot), Some(summary)) = (snapshot.as_object_mut(), self.summary()) {
            snapshot.insert("storage_inventory".into(), json!(summary));
        }
    }
}

pub async fn refresh_tray(app: &tauri::AppHandle) {
    let rt = app.state::<Runtime>();
    let inventory = app.state::<TrayInventory>();
    let source = Source {
        socket: rt.socket.clone(),
        server: false,
        profile: None,
    };
    while !rt.exiting.load(Ordering::SeqCst) {
        let (connected, generation, cached) = {
            let session = inventory.session.lock().unwrap();
            (session.connected, session.generation, session.cached)
        };
        if !connected {
            inventory.changed.notified().await;
            continue;
        }
        let refresh = async {
            let report = source.call("storage.report", json!({"limit":0})).await?;
            let overview = machine(&report, None).context("machine report unavailable")?;
            let indexed_at = overview["index"]["indexed_at"].as_u64();
            let current = now();
            if let Some(cached) = cached
                && indexed_at == Some(cached.totals.indexed_at)
                && current.saturating_sub(cached.checked_at) < 300_000
            {
                return Ok(cached);
            }
            let totals =
                tokio::time::timeout(Duration::from_secs(25), totals(&source, overview, None))
                    .await??;
            Ok(Cached {
                checked_at: current,
                totals: totals.summary,
            })
        };
        let result = tokio::select! {
            result = refresh => result,
            _ = inventory.changed.notified() => continue,
        };
        let delay = if result.is_ok() { 20 } else { 1 };
        inventory.session.lock().unwrap().accept(generation, result);
        tokio::select! {
            _ = inventory.changed.notified() => {},
            _ = tokio::time::sleep(Duration::from_secs(delay)) => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_retains_last_success_on_error_and_ignores_previous_sessions() {
        let mut session = TraySession::default();
        assert!(session.set_connected(true));
        let generation = session.generation;
        let summary = Summary {
            used: 100,
            recoverable: 20,
            cleanable_entries: 1,
            indexed_at: 9,
        };
        let cached = Cached {
            checked_at: 10,
            totals: summary,
        };
        session.accept(generation, Ok(cached));
        session.accept(generation, Err(IndexChanged.into()));
        assert_eq!(session.cached.unwrap().totals, summary);
        assert!(!session.set_connected(true));
        assert_eq!(session.cached.unwrap().totals, summary);
        assert!(session.set_connected(false));
        assert!(session.set_connected(true));
        session.accept(generation, Ok(cached));
        assert!(session.cached.is_none());
    }

    #[test]
    fn watch_roots_replace_only_the_storage_roots_of_an_existing_config() -> Result<()> {
        let task = tempfile::tempdir()?;
        let original = task.path().join("worker.toml");
        std::fs::write(
            &original,
            "[storage]\nwatch_roots = ['/original']\n[storage.policy]\ntrash_days = 17\n[mcp.sample]\ncommand = 'sample'\n",
        )?;
        let original_str = original.to_str().unwrap();
        assert_eq!(
            worker_config(task.path(), original_str)?,
            Some(original.clone())
        );

        wire::atomic_json(&task.path().join(ROOTS_FILE), &["/replacement"])?;
        let generated = worker_config(task.path(), original_str)?.unwrap();
        let config = toml_config(generated.to_str().unwrap())?;
        assert_eq!(config.storage.watch_roots, ["/replacement"]);
        assert_eq!(config.storage.policy.trash_days, 17);
        assert!(config.mcp.contains_key("sample"));
        assert_eq!(
            toml_config(original_str)?.storage.watch_roots,
            ["/original"]
        );

        wire::atomic_json(&task.path().join(ROOTS_FILE), &["/parent/../escape"])?;
        assert!(worker_config(task.path(), original_str).is_err());
        assert_eq!(
            toml_config(generated.to_str().unwrap())?
                .storage
                .watch_roots,
            ["/replacement"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn paired_storage_only_accepts_known_read_operations() {
        let source = Source::new(Path::new("unused"), Some("paired:primary".into())).unwrap();
        assert_eq!(source.profile.as_deref(), Some("primary"));
        for op in [
            "storage.clean",
            "storage.adopt",
            "storage.policy",
            "storage.trash.purge",
        ] {
            assert_eq!(
                source.call(op, json!({})).await.unwrap_err().to_string(),
                "server inventory is read-only"
            );
        }
        assert!(Source::new(Path::new("unused"), Some("paired:bogus".into())).is_err());
    }

    #[tokio::test]
    async fn server_socket_refuses_lifecycle_mutations_before_opening_a_connection() {
        let source = Source {
            socket: PathBuf::from("/nonexistent-test-socket"),
            server: true,
            profile: None,
        };
        let error = source.call("storage.clean", json!({})).await.unwrap_err();
        assert_eq!(error.to_string(), "server inventory is read-only");
    }
}

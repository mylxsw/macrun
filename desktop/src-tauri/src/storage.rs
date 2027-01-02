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
}

impl Source {
    fn new(local_socket: &Path, server_socket: Option<PathBuf>) -> Result<Self> {
        let Some(socket) = server_socket else {
            return Ok(Self {
                socket: local_socket.into(),
                server: false,
            });
        };
        ensure!(
            socket.is_absolute() && std::fs::metadata(&socket)?.file_type().is_socket(),
            "server storage requires an absolute path to a Unix socket"
        );
        Ok(Self {
            socket,
            server: true,
        })
    }

    async fn call(&self, action: &str, args: Value) -> Result<Value> {
        if self.server {
            ensure!(
                matches!(action, "storage.report" | "storage.scan"),
                "server inventory is read-only"
            );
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
        Source::new(&rt.socket, server_socket)?
            .call(&action, args)
            .await
    }
    .await
    .map_err(|error| error.to_string())
}

#[derive(Clone, Copy, Default, serde::Serialize)]
pub struct Totals {
    pub used: u64,
    pub recoverable: u64,
    pub pending: u64,
    pub indexed_at: u64,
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
        indexed_at,
        ..Default::default()
    };
    for root in roots {
        totals.used = totals
            .used
            .saturating_add(root["usage"]["physical_bytes"].as_u64().unwrap_or(0));
        if root["entry_count"].as_u64().unwrap_or(0) == 0 {
            continue;
        }
        let mut offset = 0;
        loop {
            let mut args = json!({"root":root["path"],"limit":100,"offset":offset});
            if let Some(client_id) = client_id {
                args["client_id"] = json!(client_id);
            }
            let report = source.call("storage.report", args).await?;
            let report = machine(&report, client_id).context("machine report unavailable")?;
            ensure!(
                report["index"]["indexed_at"] == indexed_at,
                "storage index changed; refresh the report"
            );
            let page = report["roots"].get(0).context("storage root unavailable")?;
            for entry in page["groups"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|group| group["entries"].as_array().into_iter().flatten())
            {
                if entry["cleanable"] == true
                    && entry["category"] == "managed"
                    && entry["complete"] == true
                {
                    totals.recoverable = totals
                        .recoverable
                        .saturating_add(entry["physical_bytes"].as_u64().unwrap_or(0));
                }
                totals.pending = totals
                    .pending
                    .saturating_add(u64::from(entry["state"] == "pending_reclaim"));
            }
            let Some(next) = page["next_offset"].as_u64() else {
                break;
            };
            ensure!(
                next > offset && next < 150_000,
                "invalid inventory page offset"
            );
            offset = next;
        }
    }
    Ok(totals)
}

#[tauri::command]
pub async fn storage_totals(
    window: tauri::WebviewWindow,
    rt: tauri::State<'_, Runtime>,
    server_socket: Option<PathBuf>,
    client_id: Option<String>,
) -> Result<Totals, String> {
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
    .map_err(|error| error.to_string())
}

#[derive(Clone, Copy)]
pub struct Cached {
    checked_at: u64,
    pub totals: Totals,
}

pub async fn refresh_tray(app: &tauri::AppHandle) {
    let rt = app.state::<Runtime>();
    let summary = app.state::<Mutex<Option<Cached>>>();
    let cached = *summary.lock().unwrap();
    let current = now();
    let source = Source {
        socket: rt.socket.clone(),
        server: false,
    };
    let result = async {
        let report = source.call("storage.report", json!({"limit":0})).await?;
        let overview = machine(&report, None).context("machine report unavailable")?;
        let generation = overview["index"]["indexed_at"].as_u64();
        if let Some(cached) = cached
            && generation == Some(cached.totals.indexed_at)
            && current.saturating_sub(cached.checked_at) < 300_000
        {
            return Ok(cached);
        }
        let totals = tokio::time::timeout(Duration::from_secs(25), totals(&source, overview, None))
            .await??;
        Ok::<_, anyhow::Error>(Cached {
            checked_at: current,
            totals,
        })
    }
    .await;
    *summary.lock().unwrap() = result.ok();
}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn server_socket_refuses_lifecycle_mutations_before_opening_a_connection() {
        let source = Source {
            socket: PathBuf::from("/nonexistent-test-socket"),
            server: true,
        };
        let error = source.call("storage.clean", json!({})).await.unwrap_err();
        assert_eq!(error.to_string(), "server inventory is read-only");
    }
}

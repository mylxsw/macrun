use crate::storage::{
    dedup, resolve_data_root,
    trash::{self, Event},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::path::Path;
fn entry_exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn old(path: &Path, cutoff: u64) -> bool {
    std::fs::symlink_metadata(path).ok().is_some_and(|m| {
        m.is_file()
            && m.modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .is_some_and(|d| d.as_millis() < cutoff as u128)
    })
}
pub fn transfers(task: &Path, cutoff: u64) -> Result<bool> {
    let registry = task.join("transfer.json");
    if !registry.exists() {
        return Ok(false);
    }
    ensure!(
        std::fs::symlink_metadata(&registry)?.is_file(),
        "invalid transfer registry"
    );
    let record: Value = serde_json::from_slice(&std::fs::read(&registry)?)?;
    let destination = Path::new(crate::files::string(&record, "destination")?);
    let id = crate::files::string(&record, "transfer_id")?;
    uuid::Uuid::parse_str(id)?;
    let part = destination.with_file_name(format!(
        "{}.{}.macrun-part",
        destination
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("invalid transfer path"))?
            .to_string_lossy(),
        id
    ));
    let meta = part.with_extension("macrun-meta");
    let Ok(_lease) = crate::workspace::Lease::acquire(&[destination.into()]) else {
        return Ok(false);
    };
    if !part.try_exists()? && !meta.try_exists()? {
        std::fs::remove_file(registry)?;
        return Ok(false);
    }
    if !old(&meta, cutoff) || (part.exists() && !old(&part, cutoff)) {
        return Ok(false);
    }
    let identity: Value = serde_json::from_slice(&std::fs::read(&meta)?)?;
    ensure!(
        identity["path"] == record["destination"],
        "transfer cleanup identity mismatch"
    );
    if part.exists() {
        std::fs::remove_file(part)?;
    }
    std::fs::remove_file(meta)?;
    std::fs::remove_file(registry)?;
    Ok(true)
}
pub fn sync_jobs(data: &Path, cutoff: u64) -> Result<usize> {
    let data = match resolve_data_root(data) {
        Ok(data) => data,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(0);
        }
        Err(error) => return Err(error),
    };
    let root = data.join("sync-jobs");
    if !entry_exists(&root)? {
        return Ok(0);
    }
    ensure!(
        std::fs::symlink_metadata(&root)?.is_dir(),
        "invalid sync job storage"
    );
    let mut removed = 0;
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir()
            || uuid::Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err()
        {
            continue;
        }
        let path = entry.path();
        if std::fs::symlink_metadata(path.join("result.json")).is_ok_and(|meta| meta.is_file())
            && let Ok(bytes) = std::fs::read(path.join("result.json"))
            && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
            && v["job_id"].as_str() == path.file_name().and_then(std::ffi::OsStr::to_str)
            && v["ended_at"].as_u64().is_some_and(|t| t < cutoff)
        {
            let _lease = crate::workspace::Lease::for_cleanup(std::slice::from_ref(&path))?;
            trash_task(&data, &path, "sync_job_retention", "automatic")?;
            removed += 1;
        }
        if removed >= 1000 {
            break;
        }
    }
    Ok(removed)
}
pub fn incoming(root: &Path, cutoff: u64) -> Result<()> {
    let dir = root.join(".macrun/incoming");
    for path in [root.join(".macrun"), dir.clone()] {
        if let Ok(metadata) = std::fs::symlink_metadata(path) {
            ensure!(
                metadata.is_dir(),
                "reserved sync directory is not a real directory"
            );
        }
    }
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if uuid::Uuid::parse_str(&entry.file_name().to_string_lossy()).is_ok()
            && old(&entry.path(), cutoff)
        {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Usage is logical file bytes, excludes symlink targets, and is sampled at cleanup time.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TaskStorage {
    pub scanned_at: u64,
    pub task_bytes: u64,
    pub workspace_bytes: u64,
    pub limit_bytes: u64,
    pub over_limit: bool,
    pub removed: usize,
    pub workspaces_removed: usize,
    pub transfers_removed: usize,
    pub reclaimed_bytes: u64,
    pub errors: usize,
    #[serde(skip)]
    pub removed_ids: Vec<String>,
}

fn directory_bytes(path: &Path) -> Result<u64> {
    let mut bytes = 0u64;
    for entry in walkdir::WalkDir::new(path)
        .follow_links(false)
        .same_file_system(true)
    {
        let entry = entry?;
        if entry.file_type().is_file() {
            bytes = bytes.saturating_add(entry.metadata()?.len());
        }
    }
    Ok(bytes)
}

fn workspace_bytes(path: &Path) -> Result<u64> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => directory_bytes(path),
        Ok(_) => Ok(0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}

fn task_usage(path: &Path, workspace: &Path) -> Result<(u64, u64)> {
    let bytes = if path.exists() {
        directory_bytes(path)?
    } else {
        0
    };
    let workspace_bytes = workspace_bytes(workspace)?;
    let total = if workspace.starts_with(path) {
        bytes
    } else {
        bytes.saturating_add(workspace_bytes)
    };
    Ok((total, workspace_bytes))
}

fn trash_task(data: &Path, path: &Path, rule: &str, actor: &str) -> Result<trash::Item> {
    let root = std::path::absolute(data)?;
    let path = std::path::absolute(path)?;
    trash::move_owned(
        &root,
        &root,
        &path,
        Event {
            actor,
            scope: None,
            action: "trash",
            path: Some(&path),
            rule,
            bytes: 0,
        },
        None,
    )
}

fn retire_workspace(
    data: &Path,
    task: &Path,
    workspace: &Path,
    rule: &str,
    actor: &str,
) -> Result<()> {
    ensure!(
        crate::snapshot::task_workspace(task)? == workspace,
        "task snapshot path changed"
    );
    if !std::fs::symlink_metadata(workspace).is_ok_and(|meta| meta.is_dir()) {
        return Ok(());
    }
    let cache = std::path::absolute(data)?;
    let task = std::path::absolute(task)?;
    let workspace = std::path::absolute(workspace)?;
    let root = if workspace.starts_with(&task) {
        cache.clone()
    } else {
        workspace
            .ancestors()
            .nth(5)
            .context("invalid snapshot root")?
            .to_path_buf()
    };
    trash::move_owned(
        &cache,
        &root,
        &workspace,
        Event {
            actor,
            scope: None,
            action: "trash",
            path: Some(&workspace),
            rule,
            bytes: 0,
        },
        Some(&task),
    )?;
    Ok(())
}

/// Inspect only Macrun-owned task data, never the command's working directory.
pub fn task_info(data: &Path, ident: &str, active: bool) -> Result<Value> {
    uuid::Uuid::parse_str(ident)?;
    let root = data.join("tasks");
    ensure!(
        std::fs::symlink_metadata(&root)?.is_dir(),
        "invalid task storage"
    );
    let path = root.join(ident);
    ensure!(
        std::fs::symlink_metadata(&path)?.is_dir(),
        "invalid task directory"
    );
    let record_path = path.join("result.json");
    ensure!(
        std::fs::symlink_metadata(&record_path)?.is_file(),
        "invalid task record"
    );
    let record: Value = serde_json::from_slice(&std::fs::read(record_path)?)?;
    ensure!(record["task_id"] == ident, "task identity mismatch");
    let reason = if active
        || !terminal(&record)
        || record["ended_at"]
            .as_u64()
            .is_none_or(|end| end > crate::model::now())
    {
        Some("active")
    } else if entry_exists(&path.join("process.json"))? {
        Some("process_recovery")
    } else if entry_exists(&path.join("transfer.json"))? {
        Some("transfer")
    } else {
        None
    };
    let (bytes, _) = task_usage(&path, &crate::snapshot::task_workspace(&path)?)?;
    Ok(serde_json::json!({"path":path,"bytes":bytes,"cleanable":reason.is_none(),"reason":reason}))
}

/// Explicit deletion follows the same ownership and deduplication rules as retention.
pub fn delete_task(data: &Path, ident: &str, active: bool) -> Result<()> {
    delete_task_with_actor(data, ident, active, "worker_control", None, None).map(|_| ())
}

pub(crate) fn delete_task_with_actor(
    data: &Path,
    ident: &str,
    active: bool,
    actor: &str,
    scope: Option<&str>,
    expected: Option<(u64, u64)>,
) -> Result<trash::Item> {
    let data = resolve_data_root(data)?;
    let info = task_info(&data, ident, active)?;
    ensure!(info["cleanable"] == true, "task is protected from cleanup");
    let path = data.join("tasks").join(ident);
    let workspace = crate::snapshot::task_workspace(&path)?;
    let _lease = crate::workspace::Lease::for_cleanup(&[path.clone(), workspace.clone()])?;
    let locked = trash::Locked::open(&path, true)?;
    if let Some(identity) = expected {
        locked.ensure_identity(identity)?;
    }
    let bytes = trash::verify_unpinned(&locked)?;
    let audit = trash::Audit::open(&data, true)?;
    let record: Value = serde_json::from_slice(&std::fs::read(path.join("result.json"))?)?;
    ensure!(
        record["task_id"] == ident && terminal(&record),
        "task record changed"
    );
    ensure!(
        !entry_exists(&path.join("process.json"))? && !entry_exists(&path.join("transfer.json"))?,
        "task is protected from cleanup"
    );
    let tombstone = serde_json::json!({"task_id":ident,"kind":record["kind"],"request_fingerprint":record["request_fingerprint"],"status":record["status"],"started_at":record["started_at"],"ended_at":record["ended_at"],"history_expired":true});
    dedup::persist(&data, ident, &tombstone)?;
    if !workspace.starts_with(&path) {
        retire_workspace(&data, &path, &workspace, "explicit_task_snapshot", actor)?;
    }
    trash::move_locked(
        &data,
        &path,
        &locked,
        Event {
            actor,
            scope,
            action: "trash",
            path: Some(&path),
            rule: "explicit_task",
            bytes,
        },
        &audit,
        None,
    )
}

struct StoredTask {
    path: std::path::PathBuf,
    workspace: std::path::PathBuf,
    record: Value,
    bytes: u64,
    workspace_bytes: u64,
}

pub(crate) fn terminal(record: &Value) -> bool {
    matches!(
        record["status"].as_str(),
        Some("succeeded" | "failed" | "cancelled" | "timed_out" | "denied" | "unknown")
    )
}

/// Only real, UUID-named task directories with a matching terminal record are eligible.
/// Incomplete process recovery, active operations and malformed records fail closed.
pub fn task_storage(
    data: &Path,
    safety: &crate::safety::Safety,
    active: &std::collections::BTreeSet<String>,
    timestamp: u64,
) -> Result<TaskStorage> {
    let data = resolve_data_root(data)?;
    let root = data.join("tasks");
    ensure!(
        std::fs::symlink_metadata(&root)?.is_dir(),
        "task storage must be a real directory"
    );
    let mut report = TaskStorage {
        scanned_at: timestamp,
        limit_bytes: u64::from(safety.storage_limit_gb) * 1024 * 1024 * 1024,
        ..Default::default()
    };
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(&root)? {
        let entry = entry?;
        // Never follow a top-level symlink, even if it looks like a task ID.
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        let usage = (|| -> Result<_> {
            let workspace = crate::snapshot::task_workspace(&path)?;
            let (bytes, workspace_bytes) = task_usage(&path, &workspace)?;
            Ok((workspace, bytes, workspace_bytes))
        })();
        let (workspace, bytes, workspace_bytes) = match usage {
            Ok(usage) => usage,
            Err(_) => {
                report.errors += 1;
                continue;
            }
        };
        report.task_bytes = report.task_bytes.saturating_add(bytes);
        let ident = entry.file_name().to_string_lossy().into_owned();
        report.workspace_bytes = report.workspace_bytes.saturating_add(workspace_bytes);
        if uuid::Uuid::parse_str(&ident).is_err() || active.contains(&ident) {
            continue;
        }
        let eligible = (|| -> Result<Value> {
            let record_path = path.join("result.json");
            let record: Value = match std::fs::symlink_metadata(&record_path) {
                Ok(meta) => {
                    ensure!(meta.is_file(), "invalid task record");
                    serde_json::from_slice(&std::fs::read(record_path)?)?
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    dedup::required(&data, &ident)?
                }
                Err(e) => return Err(e.into()),
            };
            ensure!(record["task_id"] == ident, "task identity mismatch");
            Ok(record)
        })();
        let record = match eligible {
            Ok(record) => record,
            Err(_) => {
                report.errors += 1;
                continue;
            }
        };
        if !terminal(&record)
            || !record["ended_at"]
                .as_u64()
                .is_some_and(|end| end <= timestamp)
            || entry_exists(&path.join("process.json"))?
        {
            continue;
        }
        // Hold cleanup access only while mutating this task, so other downloads
        // remain available while a large history is scanned.
        let Ok(_lease) = crate::workspace::Lease::for_cleanup(std::slice::from_ref(&path)) else {
            continue;
        };
        if record["kind"] == "file.upload" {
            match transfers(&path, timestamp.saturating_sub(86_400_000)) {
                Ok(removed) => report.transfers_removed += usize::from(removed),
                Err(_) => report.errors += 1,
            }
            // Keep ownership information while a resumable upload is still recent or busy.
            if entry_exists(&path.join("transfer.json"))? {
                continue;
            }
        }
        // Keep only dedup metadata in memory, never all task outputs/images.
        let record = serde_json::json!({"task_id":record["task_id"],"kind":record["kind"],"request_fingerprint":record["request_fingerprint"],"status":record["status"],"started_at":record["started_at"],"ended_at":record["ended_at"]});
        candidates.push(StoredTask {
            path,
            workspace,
            record,
            bytes,
            workspace_bytes,
        });
    }
    candidates.sort_by_key(|task| (retention_time(&task.record), task.path.clone()));
    let history_cutoff = timestamp.saturating_sub(u64::from(safety.retention_days) * 86_400_000);
    let snapshot_cutoff =
        timestamp.saturating_sub(u64::from(safety.snapshot_retention_days) * 86_400_000);
    // Preserve results and fresh snapshots for one hour so clients can collect them.
    let budget_cutoff = timestamp.saturating_sub(3_600_000);
    // Reclaim bulky execution copies before sacrificing any task history.
    for task in &mut candidates {
        let end = retention_time(&task.record);
        let expired = end < snapshot_cutoff;
        let pressure = report.task_bytes > report.limit_bytes && end < budget_cutoff;
        let workspace = &task.workspace;
        // A symlink named workspace is unlinked only with its whole expired task.
        if (expired || pressure) && std::fs::symlink_metadata(workspace).is_ok_and(|m| m.is_dir()) {
            let Ok(_lease) =
                crate::workspace::Lease::for_cleanup(&[task.path.clone(), workspace.clone()])
            else {
                continue;
            };
            let result = (|| -> Result<()> {
                let path = task.path.join("result.json");
                let mut record: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
                retire_workspace(
                    &data,
                    &task.path,
                    workspace,
                    if expired {
                        "snapshot_retention"
                    } else {
                        "task_storage_limit"
                    },
                    "automatic",
                )?;
                record["workspace_expired"] = serde_json::json!(true);
                crate::wire::atomic_json(&path, &record)?;
                Ok(())
            })();
            if result.is_err() {
                report.errors += 1;
            }
            if !workspace.exists() {
                report.workspaces_removed += 1;
            }
            update_usage(task, &mut report);
        }
    }
    for task in &mut candidates {
        let end = retention_time(&task.record);
        if end >= history_cutoff && !(report.task_bytes > report.limit_bytes && end < budget_cutoff)
        {
            continue;
        }
        let Ok(_lease) =
            crate::workspace::Lease::for_cleanup(&[task.path.clone(), task.workspace.clone()])
        else {
            continue;
        };
        // Artifact transfer renews the collection window before streaming.
        // Read under the cleanup lease so an arriving download either renews
        // the window first or waits for this sweep to finish.
        let artifact_directory = task.path.join("artifacts");
        if std::fs::symlink_metadata(artifact_directory)
            .ok()
            .filter(|meta| meta.is_dir())
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|modified| modified.as_millis() >= u128::from(budget_cutoff))
        {
            continue;
        }
        let had_workspace = std::fs::symlink_metadata(&task.workspace).is_ok_and(|m| m.is_dir());
        let result = (|| -> Result<()> {
            let record = &task.record;
            let ident = record["task_id"].as_str().unwrap();
            let tombstone = serde_json::json!({"task_id":ident,"kind":record["kind"],"request_fingerprint":record["request_fingerprint"],"status":record["status"],"started_at":record["started_at"],"ended_at":record["ended_at"],"history_expired":true});
            dedup::persist(&data, ident, &tombstone)?;
            let rule = if end < history_cutoff {
                "task_retention"
            } else {
                "task_storage_limit"
            };
            if !task.workspace.starts_with(&task.path) {
                retire_workspace(&data, &task.path, &task.workspace, rule, "automatic")?;
            }
            trash_task(&data, &task.path, rule, "automatic")?;
            Ok(())
        })();
        if result.is_err() {
            report.errors += 1;
        }
        if !task.path.exists() {
            report.workspaces_removed += usize::from(had_workspace);
            report.removed += 1;
            report
                .removed_ids
                .push(task.record["task_id"].as_str().unwrap().into());
        }
        update_usage(task, &mut report);
    }
    for task in &mut candidates {
        if retention_time(&task.record) >= timestamp.saturating_sub(7 * 86_400_000) {
            continue;
        }
        let path = task.path.join("result.json");
        if !path.exists() {
            continue;
        }
        let Ok(_lease) = crate::workspace::Lease::for_cleanup(std::slice::from_ref(&task.path))
        else {
            continue;
        };
        let result = (|| -> Result<()> {
            let mut record: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
            if crate::metrics::prune_samples(&mut record, timestamp.saturating_sub(7 * 86_400_000))
            {
                crate::wire::atomic_json(&path, &record)?;
            }
            Ok(())
        })();
        if result.is_err() {
            report.errors += 1;
        }
        update_usage(task, &mut report);
    }
    report.over_limit = report.task_bytes > report.limit_bytes;
    Ok(report)
}

fn retention_time(record: &Value) -> u64 {
    record["ended_at"]
        .as_u64()
        .unwrap_or_default()
        .max(record["storage_restored_at"].as_u64().unwrap_or_default())
}

fn update_usage(task: &mut StoredTask, report: &mut TaskStorage) {
    let measured = task_usage(&task.path, &task.workspace);
    let (bytes, workspace_bytes) = match measured {
        Ok(usage) => usage,
        Err(_) => {
            report.errors += 1;
            return;
        }
    };
    report.reclaimed_bytes = report
        .reclaimed_bytes
        .saturating_add(task.bytes.saturating_sub(bytes));
    report.task_bytes = report
        .task_bytes
        .saturating_sub(task.bytes)
        .saturating_add(bytes);
    report.workspace_bytes = report
        .workspace_bytes
        .saturating_sub(task.workspace_bytes)
        .saturating_add(workspace_bytes);
    task.workspace_bytes = workspace_bytes;
    task.bytes = bytes;
}

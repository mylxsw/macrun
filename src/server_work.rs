//! Server-host scratch folders live only under the configured server work directory.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

pub const SCRATCH_RETENTION_MS: u64 = 86_400_000;
const MARKER: &str = ".macrun-scratch.json";

fn real_dir(path: &Path, message: &'static str) -> Result<()> {
    ensure!(
        std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()),
        message
    );
    Ok(())
}

pub fn prepare(work: &Path) -> Result<()> {
    real_dir(work, "server work directory must be a real directory")?;
    let macrun = work.join(".macrun");
    let scratch = macrun.join("scratch");
    for dir in [&macrun, &scratch] {
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        ensure!(
            std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()),
            "reserved server work directory is not a real directory"
        );
    }
    Ok(())
}

fn existing_root(work: &Path) -> Result<Option<PathBuf>> {
    real_dir(work, "server work directory must be a real directory")?;
    let macrun = work.join(".macrun");
    match std::fs::symlink_metadata(&macrun) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(meta) if !meta.is_dir() => {
            anyhow::bail!("reserved server work directory is not a real directory")
        }
        Ok(_) => {}
    }
    let scratch = macrun.join("scratch");
    match std::fs::symlink_metadata(&scratch) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
        Ok(meta) if !meta.is_dir() => {
            anyhow::bail!("reserved server work directory is not a real directory")
        }
        Ok(_) => Ok(Some(scratch)),
    }
}

fn marker(dir: &Path, ident: &str) -> Result<Value> {
    let path = dir.join(MARKER);
    ensure!(
        std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()),
        "invalid scratch marker"
    );
    let value: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    ensure!(
        value["kind"] == "scratch"
            && value["id"] == ident
            && value["created_at"].as_u64().is_some(),
        "invalid scratch marker"
    );
    Ok(value)
}

fn newest_mtime(path: &Path) -> Result<u64> {
    let mut newest = 0u64;
    for entry in walkdir::WalkDir::new(path).follow_links(false) {
        let entry = entry?;
        let modified = std::fs::symlink_metadata(entry.path())?.modified()?;
        if let Ok(elapsed) = modified.duration_since(std::time::UNIX_EPOCH) {
            newest = newest.max(elapsed.as_millis() as u64);
        }
    }
    Ok(newest)
}

fn tree_bytes(path: &Path) -> u64 {
    let mut bytes = 0u64;
    for entry in walkdir::WalkDir::new(path).follow_links(false) {
        let Ok(entry) = entry else { continue };
        if let Ok(meta) = std::fs::symlink_metadata(entry.path())
            && meta.is_file()
        {
            bytes = bytes.saturating_add(meta.len());
        }
    }
    bytes
}

fn label(name: Option<&str>) -> String {
    let label: String = name
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(32)
        .collect();
    let label = label.trim_matches('.');
    if label.is_empty() {
        "scratch".into()
    } else {
        label.into()
    }
}

pub fn create(work: &Path, name: Option<&str>, now: u64) -> Result<Value> {
    prepare(work)?;
    let root = work.join(".macrun/scratch");
    let label = label(name);
    let (path, ident) = loop {
        let ident = format!("{label}-{}", &crate::model::id()[..8]);
        let path = root.join(&ident);
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => break (path, ident),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let marker_value = json!({"kind":"scratch","id":ident,"name":name,"created_at":now});
    if let Err(error) = crate::wire::atomic_json(&path.join(MARKER), &marker_value) {
        let _ = std::fs::remove_dir_all(&path);
        return Err(error);
    }
    Ok(json!({"path":path,"id":ident,"created_at":now,"retention_ms":SCRATCH_RETENTION_MS}))
}

pub fn list(work: &Path) -> Result<Value> {
    let Some(root) = existing_root(work)? else {
        return Ok(json!({"scratch_directory":work.join(".macrun/scratch"),"folders":[]}));
    };
    let mut folders = Vec::new();
    for entry in std::fs::read_dir(&root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let ident = entry.file_name().to_string_lossy().into_owned();
        let Ok(marker_value) = marker(&entry.path(), &ident) else {
            continue;
        };
        let path = entry.path();
        folders.push(json!({
            "id": ident,
            "path": path,
            "created_at": marker_value["created_at"],
            "bytes": tree_bytes(&path),
        }));
    }
    folders.sort_by(|a, b| {
        a["created_at"]
            .as_u64()
            .cmp(&b["created_at"].as_u64())
            .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
    });
    Ok(json!({"scratch_directory":root,"folders":folders}))
}

pub fn remove(work: &Path, path: &Path) -> Result<Value> {
    let Some(root) = existing_root(work)? else {
        anyhow::bail!("managed scratch directory does not exist");
    };
    let root = std::fs::canonicalize(root)?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("invalid scratch path"))?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid scratch path"))?;
    let parent = std::fs::canonicalize(parent)?;
    ensure!(
        parent == root,
        "path is outside the managed scratch directory"
    );
    let path = parent.join(name);
    let ident = name.to_string_lossy().into_owned();
    ensure!(
        std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()),
        "scratch path is not a real directory"
    );
    marker(&path, &ident)?;
    let bytes = tree_bytes(&path);
    std::fs::remove_dir_all(&path)?;
    Ok(json!({"removed":true,"path":path,"id":ident,"bytes":bytes}))
}

/// Expired scratch folders are removed only when their marker matches the directory name
/// and nothing inside has been modified within the retention window.
pub fn sweep(work: &Path, now: u64) -> Result<Value> {
    let Some(root) = existing_root(work)? else {
        return Ok(json!({"removed":0,"reclaimed_bytes":0,"errors":0}));
    };
    let cutoff = now.saturating_sub(SCRATCH_RETENTION_MS);
    let mut removed = 0usize;
    let mut reclaimed_bytes = 0u64;
    let mut errors = 0usize;
    for entry in std::fs::read_dir(&root)? {
        let Ok(entry) = entry else {
            errors += 1;
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let ident = entry.file_name().to_string_lossy().into_owned();
        let marker_path = path.join(MARKER);
        let marker_exists = std::fs::symlink_metadata(&marker_path).is_ok();
        let marker_value = match marker(&path, &ident) {
            Ok(value) => value,
            Err(_) => {
                if marker_exists {
                    errors += 1;
                }
                continue;
            }
        };
        let newest = match newest_mtime(&path) {
            Ok(value) => value,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        let created_at = marker_value["created_at"].as_u64().unwrap_or(0);
        if created_at > now || newest >= cutoff {
            continue;
        }
        let bytes = tree_bytes(&path);
        if std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
            reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
        } else {
            errors += 1;
        }
    }
    Ok(json!({"removed":removed,"reclaimed_bytes":reclaimed_bytes,"errors":errors}))
}

/// Explicit CLI destinations resolve inside the server work directory and may not escape it.
pub fn resolve_destination(work: &Path, local: &Path) -> Result<PathBuf> {
    let work = crate::workspace::resolve(work)?;
    let candidate = if local.is_absolute() {
        local.to_path_buf()
    } else {
        work.join(local)
    };
    let resolved = crate::workspace::resolve(&candidate)?;
    ensure!(
        resolved.starts_with(&work) && resolved != work && !resolved.is_dir(),
        "path_denied: download destination must be a file inside the server work directory {} (use macrun scratch or omit LOCAL)",
        work.display()
    );
    Ok(resolved)
}

pub fn download_name(remote: &str) -> String {
    Path::new(remote)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
        .unwrap_or("download")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400_000;

    #[test]
    fn create_list_remove_and_cleanup_are_scoped_to_marked_scratch_dirs() {
        let work = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let work = work.path().canonicalize().unwrap();
        std::fs::write(outside.path().join("source"), "keep").unwrap();
        let now = crate::model::now();
        let created = create(&work, Some("../review evidence"), now).unwrap();
        let path = PathBuf::from(created["path"].as_str().unwrap());
        assert!(path.starts_with(work.join(".macrun/scratch")));
        assert!(
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("reviewevidence-")
        );
        std::fs::write(path.join("evidence.txt"), "keep while fresh").unwrap();

        let listed = list(&work).unwrap();
        assert_eq!(listed["folders"].as_array().unwrap().len(), 1);
        assert_eq!(listed["folders"][0]["id"], created["id"]);

        let fresh = sweep(&work, now).unwrap();
        assert_eq!(fresh["removed"], 0);

        let expired = sweep(&work, now + 2 * DAY).unwrap();
        assert_eq!(expired["removed"], 1);
        assert!(expired["reclaimed_bytes"].as_u64().unwrap() > 0);
        assert!(!path.exists());

        let second = create(&work, None, now).unwrap();
        let second_path = PathBuf::from(second["path"].as_str().unwrap());
        std::fs::write(second_path.join("file"), "data").unwrap();
        std::os::unix::fs::symlink(outside.path(), second_path.join("link")).unwrap();
        let removed = remove(&work, &second_path).unwrap();
        assert_eq!(removed["removed"], true);
        assert!(!second_path.exists());
        assert_eq!(
            std::fs::read_to_string(outside.path().join("source")).unwrap(),
            "keep"
        );

        let unmanaged = work.join(".macrun/scratch/unmanaged");
        std::fs::create_dir(&unmanaged).unwrap();
        std::fs::write(unmanaged.join("file"), "user data").unwrap();
        assert!(remove(&work, &unmanaged).is_err());
        let untouched = sweep(&work, now + 100 * DAY).unwrap();
        assert_eq!(untouched["removed"], 0);
        assert!(unmanaged.exists());
        assert!(remove(&work, outside.path()).is_err());
    }

    #[test]
    fn symlinked_scratch_storage_and_malformed_markers_fail_closed() {
        let work = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let work = work.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(outside.path(), work.join(".macrun")).unwrap();
        assert!(prepare(&work).is_err());
        assert!(create(&work, None, crate::model::now()).is_err());
        assert!(sweep(&work, crate::model::now()).is_err());
        assert!(outside.path().read_dir().unwrap().next().is_none());

        let clean = tempfile::tempdir().unwrap();
        let clean = clean.path().canonicalize().unwrap();
        let now = crate::model::now();
        let created = create(&clean, None, now).unwrap();
        let path = PathBuf::from(created["path"].as_str().unwrap());
        let marker_path = path.join(MARKER);
        let mut value: Value =
            serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
        value["id"] = json!("different-directory");
        crate::wire::atomic_json(&marker_path, &value).unwrap();
        let report = sweep(&clean, now + 10 * DAY).unwrap();
        assert_eq!(report["removed"], 0);
        assert_eq!(report["errors"], 1);
        assert!(path.exists());
    }

    #[test]
    fn download_destination_cannot_escape_work_directory() {
        let work = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let work = work.path().canonicalize().unwrap();
        let relative = resolve_destination(&work, Path::new("review/evidence.zip")).unwrap();
        assert_eq!(relative, work.join("review/evidence.zip"));
        assert!(resolve_destination(&work, Path::new("../escape")).is_err());
        assert!(resolve_destination(&work, &outside.path().join("file")).is_err());
        assert!(resolve_destination(&work, Path::new(".")).is_err());
        std::fs::create_dir(work.join("existing-dir")).unwrap();
        assert!(resolve_destination(&work, Path::new("existing-dir")).is_err());
        std::os::unix::fs::symlink(outside.path(), work.join("alias")).unwrap();
        assert!(resolve_destination(&work, Path::new("alias/file")).is_err());
        assert_eq!(download_name("/remote/path/report.txt"), "report.txt");
        assert_eq!(download_name("/"), "download");
    }
}

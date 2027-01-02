//! Owned temporary workspaces shared by server and worker lifecycle code.
use crate::{
    model::Fault,
    storage::trash::{self, Audit, Event, Locked},
    workspace::Lease,
};
use anyhow::{Result, ensure};
use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::SystemTime,
};

pub const SCRATCH_RETENTION_MS: u64 = 86_400_000;
pub const WORKER_STORAGE: &str = ".macrun/w";
pub const MANAGED_WORKSPACE: &str = "managed_workspace_v1";
pub(crate) const MARKER: &str = ".macrun-scratch.json";

pub(crate) fn owner_marker(
    owner: uuid::Uuid,
    identity: (u64, u64),
    id: &str,
    created_at: u64,
) -> String {
    // A copied marker must not grant access to another directory.
    let (device, inode) = identity;
    blake3::hash(format!("{owner}:{device}:{inode}:{id}:{created_at}").as_bytes())
        .to_hex()
        .to_string()
}

#[derive(Clone)]
pub struct Scratch {
    work: PathBuf,
    relative: PathBuf,
    worker: bool,
}

/// Keep a workspace alive through filesystem operations, including operations
/// running in a separate CLI process. Refresh its idle time before releasing it.
pub struct ScratchUse(File);

impl ScratchUse {
    /// The child keeps the workspace pinned if its invoking CLI exits first.
    pub fn inherit(&self, command: &mut std::process::Command) {
        use std::os::{fd::AsRawFd, unix::process::CommandExt};
        let fd = self.0.as_raw_fd();
        // The closure runs after fork and only invokes the async-signal-safe fcntl.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

impl Drop for ScratchUse {
    fn drop(&mut self) {
        let _ = self.0.set_modified(SystemTime::now());
    }
}

impl Scratch {
    pub fn server(work: &Path) -> Self {
        Self {
            work: work.into(),
            relative: ".macrun/scratch".into(),
            worker: false,
        }
    }

    pub(crate) fn worker(work: &Path, owner: &str) -> Self {
        Self {
            work: work.into(),
            relative: Path::new(WORKER_STORAGE).join(owner),
            worker: true,
        }
    }

    pub fn root(&self) -> PathBuf {
        self.work.join(&self.relative)
    }

    fn storage(&self, create: bool) -> Result<Option<PathBuf>> {
        let mut dir = self.work.clone();
        ensure!(
            fs::symlink_metadata(&dir)?.is_dir(),
            "work directory must be a real directory"
        );
        for entry in self.relative.components() {
            dir.push(entry);
            if create {
                match fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
            }
            match fs::symlink_metadata(&dir) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => anyhow::bail!("reserved work storage is not a real directory"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create => {
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(Some(dir))
    }

    pub fn operate(&self, operation: &str, args: &Value, protected: &[PathBuf]) -> Result<Value> {
        match operation {
            "create" | "create_owned" => {
                let name = match args.get("name") {
                    Some(Value::String(name)) => Some(name.as_str()),
                    Some(Value::Null) | None => None,
                    Some(_) => anyhow::bail!("name must be a string"),
                };
                let keep = match args.get("keep") {
                    Some(Value::Bool(keep)) => *keep,
                    None => false,
                    Some(_) => anyhow::bail!("keep must be a boolean"),
                };
                let owner = if operation == "create_owned" {
                    Some(uuid::Uuid::parse_str(crate::files::string(
                        args,
                        "scratch_owner",
                    )?)?)
                } else {
                    None
                };
                self.create_with_owner(name, crate::model::now(), keep, owner)
            }
            "remove" => self.remove(Path::new(crate::files::string(args, "path")?), protected),
            "list" => self.list(),
            _ => anyhow::bail!("unknown scratch operation"),
        }
    }

    pub fn prepare(&self) -> Result<()> {
        self.storage(true)?;
        Ok(())
    }

    /// The path may be a child file that does not exist yet.
    pub fn pin(&self, path: &Path) -> Result<Option<ScratchUse>> {
        let root = self.root();
        // Check lexical paths as well as aliases so a replaced reserved
        // directory cannot silently turn into unmanaged storage.
        let resolved = crate::workspace::resolve(path)?;
        if !path.starts_with(&root) && !resolved.starts_with(&root) {
            return Ok(None);
        }
        ensure!(
            self.storage(false)?.is_some(),
            "managed scratch workspace is missing"
        );
        let relative = resolved.strip_prefix(&root)?;
        let Some(first) = relative.components().next() else {
            anyhow::bail!("select a managed scratch workspace");
        };
        let dir = root.join(first);
        if self.worker {
            ensure!(
                resolved.starts_with(dir.join("work")),
                "select the worker workspace payload"
            );
        } else {
            ensure!(
                resolved != dir.join(MARKER),
                "scratch ownership marker is reserved"
            );
        }
        let file = locked_directory(&dir, false)?;
        marker(&dir, first.as_os_str().to_string_lossy().as_ref())?;
        Ok(Some(ScratchUse(file)))
    }
}

fn locked_directory(dir: &Path, exclusive: bool) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    let lock = if exclusive {
        FileExt::try_lock_exclusive(&file)
    } else {
        FileExt::try_lock_shared(&file)
    };
    if let Err(error) = lock {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            return Err(Fault::new("busy", "scratch workspace is in use").into());
        }
        return Err(error.into());
    }
    let opened = file.metadata()?;
    let current = fs::symlink_metadata(dir)?;
    ensure!(
        opened.dev() == current.dev() && opened.ino() == current.ino(),
        "scratch workspace changed while acquiring its lock"
    );
    Ok(file)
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
            && value["created_at"].as_u64().is_some()
            && value.get("keep").is_none_or(Value::is_boolean),
        "invalid scratch marker"
    );
    Ok(value)
}

fn newest_mtime(path: &Path) -> Result<u64> {
    let mut newest = 0u64;
    for entry in walkdir::WalkDir::new(path)
        .follow_links(false)
        .same_file_system(true)
    {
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
    for entry in walkdir::WalkDir::new(path)
        .follow_links(false)
        .same_file_system(true)
    {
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

impl Scratch {
    pub fn create(&self, name: Option<&str>, now: u64, keep: bool) -> Result<Value> {
        self.create_with_owner(name, now, keep, None)
    }

    fn create_with_owner(
        &self,
        name: Option<&str>,
        now: u64,
        keep: bool,
        owner: Option<uuid::Uuid>,
    ) -> Result<Value> {
        let root = self.storage(true)?.expect("created storage");
        let label = label(name);
        let (path, ident) = loop {
            let random = uuid::Uuid::new_v4().simple().to_string();
            let ident = if self.worker {
                random[..16].to_owned()
            } else {
                format!("{label}-{}", &random[..12])
            };
            let path = root.join(&ident);
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => break (path, ident),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let payload = if self.worker {
            path.join("work")
        } else {
            path.clone()
        };
        let initialize = || -> Result<()> {
            let mut marker_value =
                json!({"kind":"scratch","id":ident,"name":name,"created_at":now,"keep":keep});
            if let Some(owner) = owner {
                let meta = fs::symlink_metadata(&path)?;
                marker_value["agent_owner"] =
                    json!(owner_marker(owner, (meta.dev(), meta.ino()), &ident, now));
            }
            if self.worker {
                fs::DirBuilder::new().mode(0o700).create(&payload)?;
            }
            crate::wire::atomic_json(&path.join(MARKER), &marker_value)
        };
        if let Err(error) = initialize() {
            let _ = std::fs::remove_dir_all(&path);
            return Err(error);
        }
        Ok(
            json!({"path":payload,"id":ident,"created_at":now,"keep":keep,"retention_ms":SCRATCH_RETENTION_MS}),
        )
    }

    pub fn list(&self) -> Result<Value> {
        let Some(root) = self.storage(false)? else {
            return Ok(json!({"scratch_directory":self.root(),"folders":[]}));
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
                "path": if self.worker { path.join("work") } else { path.clone() },
                "created_at": marker_value["created_at"],
                "keep": marker_value["keep"] == true,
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

    pub fn remove(&self, path: &Path, protected: &[PathBuf]) -> Result<Value> {
        let Some(root) = self.storage(false)? else {
            anyhow::bail!("managed scratch directory does not exist");
        };
        let root = std::fs::canonicalize(root)?;
        let requested = path;
        let path = if self.worker {
            ensure!(
                path.file_name().is_some_and(|name| name == "work"),
                "select the worker workspace payload"
            );
            path.parent()
                .ok_or_else(|| anyhow::anyhow!("invalid scratch path"))?
        } else {
            path
        };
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
        let (_lease, lock) = cleanup_lock(&path, protected)?;
        marker(&path, &ident)?;
        let bytes = tree_bytes(&path);
        retire_scratch(&self.work, &path, &lock, "scratch_cli", "explicit_scratch")?;
        Ok(json!({"removed":true,"path":requested,"id":ident,"bytes":bytes}))
    }

    /// Expired scratch folders are removed only when their marker matches the directory name
    /// and nothing inside has been modified within the retention window.
    pub fn sweep(&self, now: u64, protected: &[PathBuf]) -> Result<Value> {
        let Some(root) = self.storage(false)? else {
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
            if marker_value["keep"] == true
                || marker_value["created_at"].as_u64().unwrap_or(0) >= cutoff
            {
                continue;
            }
            let (_lease, lock) = match cleanup_lock(&path, protected) {
                Ok(guards) => guards,
                Err(error)
                    if error
                        .downcast_ref::<Fault>()
                        .is_some_and(|fault| fault.code == "busy") =>
                {
                    continue;
                }
                Err(_) => {
                    errors += 1;
                    continue;
                }
            };
            // Another process may have removed the workspace before we got its lock.
            if marker(&path, &ident).ok().as_ref() != Some(&marker_value) {
                continue;
            }
            let newest = match newest_mtime(&path) {
                Ok(value) => value,
                Err(_) => {
                    errors += 1;
                    continue;
                }
            };
            if newest >= cutoff {
                continue;
            }
            let bytes = tree_bytes(&path);
            if retire_scratch(&self.work, &path, &lock, "automatic", "scratch_expired").is_ok() {
                removed += 1;
                reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
            } else {
                errors += 1;
            }
        }
        Ok(json!({"removed":removed,"reclaimed_bytes":reclaimed_bytes,"errors":errors}))
    }
}

fn cleanup_lock(path: &Path, protected: &[PathBuf]) -> Result<(Lease, Locked)> {
    if protected
        .iter()
        .any(|active| active.starts_with(path) || path.starts_with(active))
    {
        return Err(Fault::new("busy", "workspace has unresolved process recovery").into());
    }
    let lease = Lease::for_cleanup(&[path.to_path_buf()])?;
    let lock = Locked::open(path, true).map_err(|error| {
        if error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
        {
            Fault::new("busy", "scratch workspace is in use").into()
        } else {
            error
        }
    })?;
    Ok((lease, lock))
}

fn retire_scratch(root: &Path, path: &Path, lock: &Locked, actor: &str, rule: &str) -> Result<()> {
    let bytes = trash::verify_unpinned(lock)?;
    let audit = Audit::open(root, true)?;
    trash::move_locked(
        root,
        path,
        lock,
        Event {
            actor,
            scope: None,
            action: "trash",
            path: Some(path),
            rule,
            bytes,
        },
        &audit,
        None,
    )?;
    Ok(())
}

/// Isolate the defaults used by shells and tools. Keep the path components
/// short for macOS tools that create Unix sockets inside TMPDIR.
pub fn isolated_shell_environment(cwd: &Path) -> Result<[(&'static str, PathBuf); 9]> {
    let cwd = fs::canonicalize(cwd)?;
    ensure!(
        cwd.is_dir(),
        "command working directory is not a real directory"
    );
    let state = cwd.join(".macrun");
    let home = state.join("h");
    let temp = state.join("t");
    for dir in [&state, &home, &temp] {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        ensure!(
            fs::symlink_metadata(dir)?.is_dir(),
            "temporary shell storage must be a real directory"
        );
    }
    Ok([
        ("HOME", home.clone()),
        ("TMPDIR", temp.clone()),
        ("TMP", temp.clone()),
        ("TEMP", temp),
        ("XDG_CACHE_HOME", home.join(".cache")),
        ("XDG_CONFIG_HOME", home.join(".config")),
        ("XDG_DATA_HOME", home.join(".local/share")),
        ("XDG_STATE_HOME", home.join(".local/state")),
        ("MACRUN_WORKSPACE", cwd),
    ])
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
        .filter(|name| !name.is_empty() && *name != "." && *name != ".." && *name != MARKER)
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
        let created = Scratch::server(&work)
            .create(Some("../review evidence"), now, false)
            .unwrap();
        let path = PathBuf::from(created["path"].as_str().unwrap());
        assert!(path.starts_with(work.join(".macrun/scratch")));
        assert!(
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("reviewevidence-")
        );
        std::fs::write(path.join("evidence.txt"), "keep while fresh").unwrap();

        let listed = Scratch::server(&work).list().unwrap();
        assert_eq!(listed["folders"].as_array().unwrap().len(), 1);
        assert_eq!(listed["folders"][0]["id"], created["id"]);

        let fresh = Scratch::server(&work).sweep(now, &[]).unwrap();
        assert_eq!(fresh["removed"], 0);

        let expired = Scratch::server(&work).sweep(now + 2 * DAY, &[]).unwrap();
        assert_eq!(expired["removed"], 1);
        assert!(expired["reclaimed_bytes"].as_u64().unwrap() > 0);
        assert!(!path.exists());

        let second = Scratch::server(&work).create(None, now, false).unwrap();
        let second_path = PathBuf::from(second["path"].as_str().unwrap());
        std::fs::write(second_path.join("file"), "data").unwrap();
        std::os::unix::fs::symlink(outside.path(), second_path.join("link")).unwrap();
        let removed = Scratch::server(&work).remove(&second_path, &[]).unwrap();
        assert_eq!(removed["removed"], true);
        assert!(!second_path.exists());
        assert_eq!(
            std::fs::read_to_string(outside.path().join("source")).unwrap(),
            "keep"
        );

        let unmanaged = work.join(".macrun/scratch/unmanaged");
        std::fs::create_dir(&unmanaged).unwrap();
        std::fs::write(unmanaged.join("file"), "user data").unwrap();
        assert!(Scratch::server(&work).remove(&unmanaged, &[]).is_err());
        let untouched = Scratch::server(&work).sweep(now + 100 * DAY, &[]).unwrap();
        assert_eq!(untouched["removed"], 0);
        assert!(unmanaged.exists());
        assert!(Scratch::server(&work).remove(outside.path(), &[]).is_err());
    }

    #[test]
    fn symlinked_scratch_storage_and_malformed_markers_fail_closed() {
        let work = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let work = work.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(outside.path(), work.join(".macrun")).unwrap();
        assert!(Scratch::server(&work).prepare().is_err());
        assert!(
            Scratch::server(&work)
                .create(None, crate::model::now(), false)
                .is_err()
        );
        assert!(
            Scratch::server(&work)
                .sweep(crate::model::now(), &[])
                .is_err()
        );
        assert!(outside.path().read_dir().unwrap().next().is_none());

        let clean = tempfile::tempdir().unwrap();
        let clean = clean.path().canonicalize().unwrap();
        let now = crate::model::now();
        let created = Scratch::server(&clean).create(None, now, false).unwrap();
        let path = PathBuf::from(created["path"].as_str().unwrap());
        let marker_path = path.join(MARKER);
        let mut value: Value =
            serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
        value["id"] = json!("different-directory");
        crate::wire::atomic_json(&marker_path, &value).unwrap();
        let report = Scratch::server(&clean).sweep(now + 10 * DAY, &[]).unwrap();
        assert_eq!(report["removed"], 0);
        assert_eq!(report["errors"], 1);
        assert!(path.exists());
    }

    #[test]
    fn worker_cleanup_excludes_active_held_and_recovering_workspaces() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path().canonicalize().unwrap();
        let scratch = Scratch::worker(&root, "owner");
        let make = |keep| {
            let created = scratch.create(None, crate::model::now(), keep).unwrap();
            PathBuf::from(created["path"].as_str().unwrap())
        };
        let active = make(false);
        let held = make(true);
        let recovering = make(false);
        let expired = make(false);
        let cache = root.join("shared-cache");
        fs::create_dir(&cache).unwrap();
        fs::write(cache.join("data"), "shared").unwrap();
        std::os::unix::fs::symlink(&cache, expired.join("cache")).unwrap();
        let guard = scratch.pin(&active.join("new-file")).unwrap().unwrap();
        let protected = [recovering.join("subdirectory")];
        let future = crate::model::now() + 2 * DAY;
        // A new Scratch instance uses the same persistent markers and lock.
        let restarted = Scratch::worker(&root, "owner");
        assert_eq!(restarted.sweep(future, &protected).unwrap()["removed"], 1);
        assert!(!expired.exists());
        assert_eq!(fs::read_to_string(cache.join("data")).unwrap(), "shared");
        assert!(restarted.remove(&active, &[]).is_err());
        assert!(restarted.remove(&recovering, &protected).is_err());
        assert!(held.exists());
        drop(guard);
        assert_eq!(restarted.sweep(future, &[]).unwrap()["removed"], 2);
        assert!(restarted.pin(&active.join("new-file")).is_err());
        restarted.remove(&held, &[]).unwrap();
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

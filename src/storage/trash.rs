//! Reversible same-volume moves. The manifest is durable before the payload moves.
use super::{fs, scan};
use crate::{model::now, workspace::Lease};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    fs::File,
    os::fd::{AsRawFd, OwnedFd, RawFd},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};
use uuid::Uuid;

pub(crate) const TRASH: &str = ".macrun-trash";
pub(crate) const STATE: &str = ".macrun-storage";
const MANIFEST: &str = "entry.json";
const PAYLOAD: &str = "payload";
const MAX_JSON: u64 = 32 * 1024;

pub(super) fn safe_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

pub(crate) struct Audit(Connection);

impl Audit {
    pub(crate) fn open(cache: &Path, create: bool) -> Result<Self> {
        let dir = fs::open_root(cache)?;
        let _state = fs::private_dir(dir.as_raw_fd(), OsStr::new(STATE), create)?;
        let mut flags = OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_READ_ONLY;
        if create {
            flags = OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE;
        } else {
            fs::stat_at(_state.as_raw_fd(), OsStr::new("audit.sqlite3"))?;
        }
        let db = Connection::open_with_flags(cache.join(STATE).join("audit.sqlite3"), flags)?;
        db.busy_timeout(Duration::from_millis(250))?;
        if create {
            db.execute_batch(
                "PRAGMA synchronous = FULL;
                 CREATE TABLE IF NOT EXISTS audit (
                   id INTEGER PRIMARY KEY, at INTEGER NOT NULL, actor TEXT NOT NULL,
                   scope TEXT, action TEXT NOT NULL, path TEXT, rule TEXT NOT NULL,
                   bytes INTEGER NOT NULL, status TEXT NOT NULL, detail TEXT
                 );",
            )?;
        }
        Ok(Self(db))
    }

    pub(crate) fn record<T>(
        &self,
        event: Event<'_>,
        apply: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.0
            .execute(
                "INSERT INTO audit(at, actor, scope, action, path, rule, bytes, status)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending')",
                params![
                    now() as i64,
                    event.actor,
                    event.scope,
                    event.action,
                    event.path.and_then(Path::to_str),
                    event.rule,
                    event.bytes.min(i64::MAX as u64) as i64,
                ],
            )
            .context("could not write audit intent")?;
        let id = self.0.last_insert_rowid();
        let result = apply();
        let (status, bytes, detail) = match &result {
            Ok(_) => ("succeeded", event.bytes.min(i64::MAX as u64) as i64, None),
            Err(error) => ("failed", 0, Some(format!("{error:#}"))),
        };
        self.0.execute(
            "UPDATE audit SET status = ?1, bytes = ?2, detail = ?3 WHERE id = ?4",
            params![status, bytes, detail, id],
        ).context("audit completion could not be recorded; inspect the pending event and trash before retrying")?;
        result
    }

    pub(super) fn list(
        &self,
        scope: Option<&str>,
        before: i64,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let mut query = self.0.prepare(
            "SELECT id, at, actor, scope, action, path, rule, bytes, status, detail FROM audit
             WHERE id < ?1 AND (?2 IS NULL OR scope = ?2) ORDER BY id DESC LIMIT ?3",
        )?;
        let rows = query.query_map(params![before, scope, limit as i64], |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?, "at":row.get::<_,i64>(1)?,
                "actor":row.get::<_,String>(2)?, "scope":row.get::<_,Option<String>>(3)?,
                "action":row.get::<_,String>(4)?, "path":row.get::<_,Option<String>>(5)?,
                "rule":row.get::<_,String>(6)?, "bytes":row.get::<_,i64>(7)?,
                "result":row.get::<_,String>(8)?, "detail":row.get::<_,Option<String>>(9)?,
                "reclaimed_bytes":if row.get::<_,String>(4)? == "purge" { row.get::<_,i64>(7)? } else { 0 },
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

pub(crate) struct Event<'a> {
    pub actor: &'a str,
    pub scope: Option<&'a str>,
    pub action: &'a str,
    pub path: Option<&'a Path>,
    pub rule: &'a str,
    pub bytes: u64,
}

/// An opened entry and its parent are held through verification and rename.
pub(crate) struct Locked {
    pub(super) file: OwnedFd,
    parent: OwnedFd,
    name: std::ffi::OsString,
    pub(super) stat: fs::Stat,
}

impl Locked {
    pub(crate) fn open(path: &Path, directory: bool) -> Result<Self> {
        ensure!(
            safe_absolute(path),
            "absolute path without traversal required"
        );
        let name = path
            .file_name()
            .context("a storage entry is required")?
            .to_owned();
        let parent = fs::open_root(path.parent().context("missing entry parent")?)?;
        let open = if directory {
            fs::open_dir
        } else {
            fs::open_file
        };
        let file = open(parent.as_raw_fd(), &name)?;
        fs::exclusive(file.as_raw_fd()).context("entry is in use or cannot be locked")?;
        let stat = fs::stat_fd(file.as_raw_fd())?;
        let locked = Self {
            file,
            parent,
            name,
            stat,
        };
        locked.verify()?;
        Ok(locked)
    }

    pub(crate) fn ensure_identity(&self, expected: (u64, u64)) -> Result<()> {
        ensure!(
            fs::identity(&self.stat) == expected,
            "storage entry was replaced since preview"
        );
        self.verify()
    }

    fn verify(&self) -> Result<()> {
        let current = fs::stat_at(self.parent.as_raw_fd(), &self.name)?;
        ensure!(
            fs::identity(&self.stat) == fs::identity(&current),
            "storage entry changed"
        );
        ensure!(
            fs::identity(&current).0 == fs::identity(&fs::stat_fd(self.parent.as_raw_fd())?).0,
            "different filesystem"
        );
        Ok(())
    }

    pub(super) fn measure(&self) -> Result<Measurement> {
        let mut result = Measurement::new(&fs::stat_fd(self.file.as_raw_fd())?);
        if fs::directory(&self.stat) {
            let copy = fs::open_dir(self.file.as_raw_fd(), OsStr::new("."))?;
            walk(copy, &mut result, 0, false)?;
        }
        self.verify()?;
        Ok(result)
    }

    pub(super) fn rename_into(&self, target: RawFd, name: &OsStr) -> Result<()> {
        self.verify()?;
        ensure!(
            fs::identity(&self.stat).0 == fs::identity(&fs::stat_fd(target)?).0,
            "different filesystem"
        );
        fs::rename(self.parent.as_raw_fd(), &self.name, target, name)?;
        fs::sync(self.parent.as_raw_fd())?;
        fs::sync(target)?;
        Ok(())
    }
}

pub(super) struct Measurement {
    pub(super) bytes: u64,
    pub(super) modified: u64,
    device: u64,
    count: usize,
    start: Instant,
}

impl Measurement {
    fn new(stat: &fs::Stat) -> Self {
        Self {
            bytes: 0,
            modified: 0,
            device: fs::identity(stat).0,
            count: 0,
            start: Instant::now(),
        }
        .with(stat)
    }

    fn with(mut self, stat: &fs::Stat) -> Self {
        self.add(stat);
        self
    }

    fn add(&mut self, stat: &fs::Stat) {
        self.count += 1;
        self.modified = self.modified.max(scan::times(stat).1.unwrap_or(u64::MAX));
        self.bytes = self
            .bytes
            .saturating_add((stat.st_blocks.max(0) as u64) * 512);
    }
}

fn walk(dir: OwnedFd, result: &mut Measurement, depth: usize, remove: bool) -> Result<()> {
    ensure!(depth < 96, "storage tree exceeds depth limit");
    let mut directory = fs::Directory::new(dir)?;
    while let Some(name) = directory.next()? {
        ensure!(
            result.count < 1_000_000 && result.start.elapsed() < Duration::from_secs(3),
            "storage tree exceeds verification budget"
        );
        let fd = directory.fd();
        let stat = fs::stat_at(fd, &name)?;
        ensure!(
            fs::identity(&stat).0 == result.device,
            "different filesystem in storage tree"
        );
        result.add(&stat);
        let is_dir = fs::directory(&stat);
        if is_dir {
            let child = fs::open_dir(fd, &name)?;
            ensure!(
                fs::identity(&fs::stat_fd(child.as_raw_fd())?) == fs::identity(&stat),
                "storage tree changed"
            );
            walk(child, result, depth + 1, remove)?;
        }
        if remove {
            ensure!(
                fs::identity(&fs::stat_at(fd, &name)?) == fs::identity(&stat),
                "storage tree changed"
            );
            fs::unlink(fd, &name, is_dir)?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Item {
    pub(super) id: Uuid,
    pub(super) root: PathBuf,
    pub(super) path: PathBuf,
    pub(super) scope: Option<String>,
    pub(super) moved_at: u64,
    pub(super) bytes: u64,
    pub(super) rule: String,
    #[serde(default)]
    pub(super) snapshot_task: Option<PathBuf>,
    identity: (u64, u64),
    directory: bool,
    #[serde(default)]
    task_identity: Option<(u64, u64)>,
}

fn directory(root: &Path, create: bool) -> Result<OwnedFd> {
    let dir = fs::open_root(root)?;
    let trash = fs::private_dir(dir.as_raw_fd(), OsStr::new(TRASH), create)?;
    ensure!(
        fs::identity(&fs::stat_fd(dir.as_raw_fd())?).0
            == fs::identity(&fs::stat_fd(trash.as_raw_fd())?).0,
        "trash is on a different filesystem"
    );
    Ok(trash)
}

pub(crate) fn move_locked(
    root: &Path,
    path: &Path,
    locked: &Locked,
    event: Event<'_>,
    audit: &Audit,
    snapshot_task: Option<&Path>,
) -> Result<Item> {
    ensure!(
        valid_location(root, path),
        "storage entry is outside its root"
    );
    let root_fd = fs::open_root(root)?;
    ensure!(
        fs::identity(&fs::stat_fd(root_fd.as_raw_fd())?).0 == fs::identity(&locked.stat).0,
        "different filesystem"
    );
    let task_identity = snapshot_task
        .map(|task| {
            let fd = fs::open_root(task)?;
            Ok::<_, anyhow::Error>(fs::identity(&fs::stat_fd(fd.as_raw_fd())?))
        })
        .transpose()?;
    let item = Item {
        id: Uuid::new_v4(),
        root: root.to_owned(),
        path: path.to_owned(),
        scope: event.scope.map(str::to_owned),
        moved_at: now(),
        bytes: event.bytes,
        rule: event.rule.to_owned(),
        snapshot_task: snapshot_task.map(Path::to_owned),
        identity: fs::identity(&locked.stat),
        directory: fs::directory(&locked.stat),
        task_identity,
    };
    audit.record(event, || {
        let trash = directory(root, true)?;
        let id = item.id.to_string();
        let name = OsStr::new(&id);
        fs::mkdir(trash.as_raw_fd(), name)?;
        let slot = fs::private_dir(trash.as_raw_fd(), name, false)?;
        fs::write_json(slot.as_raw_fd(), OsStr::new(MANIFEST), &item, false)?;
        fs::sync(trash.as_raw_fd())?;
        locked.rename_into(slot.as_raw_fd(), OsStr::new(PAYLOAD))?;
        Ok(())
    })?;
    Ok(item)
}

pub(crate) fn verify_unpinned(locked: &Locked) -> Result<u64> {
    ensure!(
        !super::lifecycle::management(locked.file.as_raw_fd())?.is_some_and(|m| m.pinned),
        "storage entry is pinned"
    );
    Ok(locked.measure()?.bytes)
}

pub(crate) fn move_owned(
    cache: &Path,
    root: &Path,
    path: &Path,
    event: Event<'_>,
    snapshot_task: Option<&Path>,
) -> Result<Item> {
    let locked = Locked::open(path, true)?;
    let measured = locked.measure()?;
    let audit = Audit::open(cache, true)?;
    move_locked(
        root,
        path,
        &locked,
        Event {
            bytes: measured.bytes,
            ..event
        },
        &audit,
        snapshot_task,
    )
}

fn valid_location(root: &Path, path: &Path) -> bool {
    safe_absolute(path)
        && path.strip_prefix(root).is_ok_and(|relative| {
            !relative.as_os_str().is_empty()
                && relative
                    .components()
                    .all(|part| part.as_os_str() != TRASH && part.as_os_str() != STATE)
        })
}

fn read_item(root: &Path, slot: RawFd, id: Uuid) -> Result<Item> {
    let item: Item = serde_json::from_slice(&fs::read(slot, OsStr::new(MANIFEST), MAX_JSON)?)?;
    ensure!(
        item.root == root && item.id == id && valid_location(root, &item.path),
        "trash ownership mismatch"
    );
    let stat = fs::stat_at(slot, OsStr::new(PAYLOAD))?;
    ensure!(
        fs::identity(&stat) == item.identity && fs::directory(&stat) == item.directory,
        "trash payload identity mismatch"
    );
    Ok(item)
}

pub(super) fn list(root: &Path) -> Result<Vec<Item>> {
    let dir = match directory(root, false) {
        Ok(dir) => dir,
        Err(e) if fs::missing(&e) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut dir = fs::Directory::new(dir)?;
    let mut items = Vec::new();
    while let Some(name) = dir.next()? {
        let Some(id) = name.to_str().and_then(|s| Uuid::parse_str(s).ok()) else {
            continue;
        };
        if let Ok(slot) = fs::private_dir(dir.fd(), &name, false)
            && let Ok(item) = read_item(root, slot.as_raw_fd(), id)
        {
            items.push(item);
        }
    }
    Ok(items)
}

pub(super) fn mutate(
    item: &Item,
    audit: &Audit,
    actor: &str,
    rule: &str,
    restore: bool,
) -> Result<()> {
    let trash = directory(&item.root, false)?;
    let id = item.id.to_string();
    let name = OsStr::new(&id);
    let slot = fs::private_dir(trash.as_raw_fd(), name, false)?;
    fs::exclusive(slot.as_raw_fd()).context("trash entry is busy")?;
    let current = read_item(&item.root, slot.as_raw_fd(), item.id)?;
    ensure!(
        current.identity == item.identity && current.path == item.path,
        "trash entry changed"
    );
    let payload = item.root.join(TRASH).join(name).join(PAYLOAD);
    let locked = Locked::open(&payload, item.directory)?;
    ensure!(
        fs::identity(&locked.stat) == item.identity,
        "trash payload changed"
    );
    let measured = locked.measure()?;
    let mut paths = vec![item.path.clone()];
    if let Some(task) = &item.snapshot_task {
        paths.push(task.clone());
    }
    let _lease = Lease::for_cleanup(&paths)?;
    let task_dir = if restore {
        current
            .snapshot_task
            .as_ref()
            .map(|task| {
                let dir = fs::open_root(task)
                    .context("restore the original task before restoring its snapshot")?;
                ensure!(
                    Some(fs::identity(&fs::stat_fd(dir.as_raw_fd())?)) == current.task_identity,
                    "original snapshot task was replaced"
                );
                ensure!(
                    crate::snapshot::task_workspace(task)? == item.path,
                    "invalid snapshot restore path"
                );
                Ok::<_, anyhow::Error>(dir)
            })
            .transpose()?
    } else {
        None
    };
    if restore && item.path.parent() == Some(item.root.join("tasks").as_path()) {
        let task_id = item
            .path
            .file_name()
            .and_then(OsStr::to_str)
            .context("invalid original task id")?;
        if let Some(tombstone) = super::dedup::lookup(&item.root, task_id)? {
            let result = match fs::read(
                locked.file.as_raw_fd(),
                OsStr::new("result.json"),
                crate::wire::MAX_FRAME as u64,
            ) {
                Ok(bytes) => serde_json::from_slice::<Value>(&bytes)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => tombstone.clone(),
                Err(e) => return Err(e.into()),
            };
            ensure!(
                result["task_id"] == tombstone["task_id"]
                    && result["request_fingerprint"] == tombstone["request_fingerprint"],
                "a different request now owns the original task id"
            );
        }
    }
    audit.record(
        Event {
            action: if restore { "restore" } else { "purge" },
            actor,
            scope: item.scope.as_deref(),
            path: Some(&item.path),
            rule,
            bytes: if restore { 0 } else { measured.bytes },
        },
        || {
            if restore {
                let dest =
                    fs::open_root(item.path.parent().context("original parent is missing")?)?;
                let name = item.path.file_name().context("invalid original name")?;
                locked
                    .rename_into(dest.as_raw_fd(), name)
                    .context("cannot restore to the original location")?;
                // A restored entry receives a new idle window.
                if let Some(dir) = &task_dir {
                    refresh_task(
                        dir.as_raw_fd(),
                        current.snapshot_task.as_deref().unwrap(),
                        true,
                    )?;
                } else if item.rule.contains("task") && item.directory {
                    refresh_task(locked.file.as_raw_fd(), &item.path, false)?;
                }
                File::from(locked.file).set_modified(SystemTime::now())?;
            } else {
                if item.directory {
                    let child = fs::open_dir(locked.file.as_raw_fd(), OsStr::new("."))?;
                    walk(child, &mut Measurement::new(&locked.stat), 0, true)?;
                }
                locked.verify()?;
                fs::unlink(slot.as_raw_fd(), OsStr::new(PAYLOAD), item.directory)?;
                fs::sync(slot.as_raw_fd())?;
            }
            fs::unlink(slot.as_raw_fd(), OsStr::new(MANIFEST), false)?;
            fs::unlink(trash.as_raw_fd(), OsStr::new(&id), true)?;
            fs::sync(trash.as_raw_fd())?;
            Ok(())
        },
    )
}

fn refresh_task(dir: RawFd, task: &Path, snapshot: bool) -> Result<()> {
    let name = OsStr::new("result.json");
    let bytes = match fs::read(dir, name, crate::wire::MAX_FRAME as u64) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut record: Value = serde_json::from_slice(&bytes)?;
    if snapshot {
        record["workspace_expired"] = json!(false);
    }
    record["storage_restored_at"] = json!(now());
    fs::write_json(dir, name, &record, true)?;
    crate::history::record_written(&task.join(name), &record);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cross_device_move_refuses_to_create_trash_or_modify_either_side() {
        let Some(other) = std::env::var_os("MACRUN_TEST_OTHER_VOLUME") else {
            // CI can provide a dedicated second filesystem for this integration case.
            return;
        };
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let path = root.join("source");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("data"), "preserve").unwrap();
        let other = fs::open_root(Path::new(&other)).unwrap();
        let locked = Locked::open(&path, true).unwrap();
        assert_ne!(
            fs::identity(&locked.stat).0,
            fs::identity(&fs::stat_fd(other.as_raw_fd()).unwrap()).0
        );
        let error = locked
            .rename_into(other.as_raw_fd(), OsStr::new("destination"))
            .unwrap_err();
        assert!(error.to_string().contains("different filesystem"));
        assert_eq!(
            std::fs::read_to_string(path.join("data")).unwrap(),
            "preserve"
        );
        assert!(!root.join(TRASH).exists());
        assert!(matches!(
            fs::stat_at(other.as_raw_fd(), OsStr::new("destination")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        ));
        eprintln!("cross-device move rejected before rename; source and destination verified");
    }
}

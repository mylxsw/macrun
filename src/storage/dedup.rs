//! A compact durable request history, with a read-through migration for v0.3 tombstones.
use super::{
    fs, scan,
    trash::{Audit, Event},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::Value;
use std::{
    ffi::OsStr,
    io,
    os::fd::{AsRawFd, OwnedFd, RawFd},
    path::Path,
    time::Duration,
};
use uuid::Uuid;

const DB: &str = "records.sqlite3";
const LEGACY_MAX_BYTES: u64 = 64 * 1024;

fn directory(data: &Path, create: bool) -> Result<Option<OwnedFd>> {
    let data = fs::open_root(&std::path::absolute(data)?)?;
    if create {
        match fs::mkdir(data.as_raw_fd(), OsStr::new("dedup")) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    match fs::open_dir(data.as_raw_fd(), OsStr::new("dedup")) {
        Ok(fd) => Ok(Some(fd)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn database(data: &Path, dir: RawFd, create: bool) -> Result<Option<Connection>> {
    if !create {
        match fs::stat_at(dir, OsStr::new(DB)) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    if create
        && matches!(fs::stat_at(dir, OsStr::new(DB)), Err(error) if error.kind() == io::ErrorKind::NotFound)
    {
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(data.join("dedup").join(DB))
        {
            Ok(file) => file.sync_all()?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    let flags = OpenFlags::SQLITE_OPEN_NOFOLLOW
        | if create {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
    let db = Connection::open_with_flags(data.join("dedup").join(DB), flags)?;
    db.busy_timeout(Duration::from_millis(250))?;
    if create {
        db.execute_batch(
            "PRAGMA synchronous = FULL;
             PRAGMA secure_delete = OFF;
             CREATE TABLE IF NOT EXISTS tombstones (
                 id TEXT PRIMARY KEY, created_at INTEGER NOT NULL, record BLOB NOT NULL
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS tombstone_age ON tombstones(created_at);",
        )?;
    }
    Ok(Some(db))
}

fn legacy(dir: RawFd, id: &str) -> Result<Option<(Value, u64)>> {
    let filename = format!("{id}.json");
    let name = OsStr::new(&filename);
    let value = match fs::read(dir, name, LEGACY_MAX_BYTES) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        value["task_id"] == id && value["history_expired"] == true,
        "invalid legacy tombstone"
    );
    let stat = fs::stat_at(dir, name)?;
    let time = scan::times(&stat).1.unwrap_or_else(crate::model::now);
    Ok(Some((value, time)))
}

fn lookup_db(db: Option<&Connection>, id: &str) -> Result<Option<Value>> {
    let Some(db) = db else { return Ok(None) };
    let record = db
        .query_row("SELECT record FROM tombstones WHERE id = ?1", [id], |row| {
            row.get::<_, Vec<u8>>(0)
        })
        .optional()?;
    record
        .map(|bytes| Ok(serde_json::from_slice(&bytes)?))
        .transpose()
}

pub fn lookup(data: &Path, id: &str) -> Result<Option<Value>> {
    Uuid::parse_str(id)?;
    let data = super::resolve_data_root(data)?;
    let Some(dir) = directory(&data, false)? else {
        return Ok(None);
    };
    let db = database(&data, dir.as_raw_fd(), false)?;
    if let Some(record) = lookup_db(db.as_ref(), id)? {
        return Ok(Some(record));
    }
    let legacy = legacy(dir.as_raw_fd(), id);
    match legacy {
        Ok(Some((record, _))) => Ok(Some(record)),
        Ok(None) | Err(_) => {
            // Another process may have migrated the JSON after our first read.
            if let Some(record) = lookup_db(database(&data, dir.as_raw_fd(), false)?.as_ref(), id)?
            {
                return Ok(Some(record));
            }
            Ok(legacy?.map(|(record, _)| record))
        }
    }
}

pub(crate) fn required(data: &Path, id: &str) -> Result<Value> {
    lookup(data, id)?.context("task record not found")
}

fn save(db: &Connection, id: &str, record: &Value, time: u64) -> Result<()> {
    db.execute(
        "INSERT INTO tombstones(id, created_at, record) VALUES(?1, ?2, ?3)
         ON CONFLICT(id) DO NOTHING",
        params![
            id,
            time.min(i64::MAX as u64) as i64,
            serde_json::to_vec(record)?
        ],
    )?;
    let existing = lookup_db(Some(db), id)?.context("tombstone was not persisted")?;
    ensure!(
        ["task_id", "kind", "request_fingerprint"]
            .iter()
            .all(|key| existing[key] == record[key]),
        "cannot replace tombstone for a different request"
    );
    Ok(())
}

pub(crate) fn persist(data: &Path, id: &str, record: &Value) -> Result<()> {
    Uuid::parse_str(id)?;
    ensure!(
        record["task_id"] == id && record["history_expired"] == true,
        "invalid tombstone"
    );
    let dir = directory(data, true)?.context("dedup directory unavailable")?;
    if let Some((previous, _)) = legacy(dir.as_raw_fd(), id)? {
        ensure!(
            previous["request_fingerprint"] == record["request_fingerprint"],
            "legacy tombstone differs"
        );
    }
    let db = database(data, dir.as_raw_fd(), true)?.context("dedup database unavailable")?;
    save(&db, id, record, crate::model::now())?;
    fs::sync(dir.as_raw_fd())?;
    Ok(())
}

/// Caller holds task admission through migration and expiry so a duplicate
/// cannot pass the task/tombstone lookup while a record is being retired.
pub(crate) fn maintain(data: &Path, ttl: u32, time: u64) -> Result<()> {
    let Some(dir) = directory(data, false)? else {
        return Ok(());
    };
    let copy = fs::open_dir(dir.as_raw_fd(), OsStr::new("."))?;
    let mut listing = fs::Directory::new(copy)?;
    let mut batch = Vec::new();
    let started = std::time::Instant::now();
    while batch.len() < 512 && started.elapsed() < Duration::from_millis(80) {
        let Some(name) = listing.next()? else { break };
        let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".json")) else {
            continue;
        };
        if Uuid::parse_str(id).is_ok()
            && let Ok(Some((value, created))) = legacy(dir.as_raw_fd(), id)
        {
            batch.push((id.to_owned(), name, value, created));
        }
    }
    if !batch.is_empty() {
        let audit = Audit::open(data, true)?;
        let mut db =
            database(data, dir.as_raw_fd(), true)?.context("dedup database unavailable")?;
        audit.record(
            Event {
                actor: "automatic",
                scope: None,
                action: "compact",
                path: Some(&data.join("dedup")),
                rule: "legacy_tombstones",
                bytes: 0,
            },
            || {
                let tx = db.transaction()?;
                for (id, _, value, created) in &batch {
                    save(&tx, id, value, *created)?;
                }
                tx.commit()?;
                fs::sync(dir.as_raw_fd())?;
                for (_, name, _, _) in &batch {
                    fs::unlink(dir.as_raw_fd(), name, false)?;
                }
                fs::sync(dir.as_raw_fd())?;
                Ok(())
            },
        )?;
    }
    if ttl == 0 {
        return Ok(());
    }
    let Some(db) = database(data, dir.as_raw_fd(), true)? else {
        return Ok(());
    };
    let cutoff = time
        .saturating_sub(u64::from(ttl) * 86_400_000)
        .min(i64::MAX as u64) as i64;
    let mut query = db.prepare(
        "SELECT id, length(record) FROM tombstones WHERE created_at < ?1 ORDER BY created_at LIMIT 128",
    )?;
    let expired = query
        .query_map([cutoff], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !expired.is_empty() {
        let audit = Audit::open(data, true)?;
        for (id, size) in expired {
            // A surviving legacy record still enforces deduplication and must be migrated first.
            if legacy(dir.as_raw_fd(), &id)?.is_some() {
                continue;
            }
            // Task recovery can still need a tombstone when its result record is missing.
            let tasks = fs::open_root(&std::path::absolute(data)?.join("tasks"))?;
            if !matches!(fs::stat_at(tasks.as_raw_fd(), OsStr::new(&id)), Err(e) if e.kind() == io::ErrorKind::NotFound)
            {
                continue;
            }
            audit.record(
                Event {
                    actor: "automatic",
                    scope: None,
                    action: "expire",
                    path: Some(&data.join("dedup").join(&id)),
                    rule: "request_replay_ttl",
                    bytes: size.max(0) as u64,
                },
                || {
                    db.execute(
                        "DELETE FROM tombstones WHERE id = ?1 AND created_at < ?2",
                        params![id, cutoff],
                    )?;
                    Ok(())
                },
            )?;
        }
    }
    Ok(())
}

//! Rotate Macrun's structured log files. Service-manager stderr remains independent.
use super::{
    Policy, fs,
    trash::{self, Audit, Event, Locked},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) static ENABLED: AtomicBool = AtomicBool::new(false);
static SINKS: OnceLock<Mutex<BTreeMap<&'static str, Sink>>> = OnceLock::new();

struct Sink {
    path: PathBuf,
    cache: PathBuf,
    policy: Policy,
    file: File,
    mirror_stderr: bool,
}

pub(crate) struct Registration(&'static str);

impl Drop for Registration {
    fn drop(&mut self) {
        SINKS.get().unwrap().lock().unwrap().remove(self.0);
    }
}

fn open(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "storage log must be a singly linked regular file"
    );
    Ok(file)
}

pub(crate) fn configure(
    component: &'static str,
    root: &Path,
    cache: &Path,
    policy: Policy,
    mirror_stderr: bool,
) -> Result<Option<Registration>> {
    if !ENABLED.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let root = std::path::absolute(root)?;
    fs::open_root(&root)?;
    let path = root.join(format!("{component}.log"));
    let file = open(&path)?;
    let sink = Sink {
        path,
        cache: std::path::absolute(cache)?,
        policy,
        file,
        mirror_stderr,
    };
    let mut sinks = SINKS.get_or_init(Default::default).lock().unwrap();
    ensure!(!sinks.contains_key(component), "log is already configured");
    sinks.insert(component, sink);
    Ok(Some(Registration(component)))
}

pub(super) fn update(component: &str, policy: Policy) {
    if let Some(sinks) = SINKS.get()
        && let Some(sink) = sinks.lock().unwrap().get_mut(component)
    {
        sink.policy = policy;
    }
}

pub(crate) fn write(component: &str, line: &str) -> bool {
    if let Some(sinks) = SINKS.get()
        && let Some(sink) = sinks.lock().unwrap().get_mut(component)
    {
        if let Err(error) = sink.rotate(line.len() as u64 + 1) {
            eprintln!("macrun: log rotation failed: {error}");
        }
        match writeln!(sink.file, "{line}") {
            Ok(()) => return sink.mirror_stderr,
            Err(error) => eprintln!("macrun: cannot write structured log: {error}"),
        }
    }
    true
}

impl Sink {
    fn rotate(&mut self, bytes: u64) -> Result<()> {
        let limit = u64::from(self.policy.log_max_mib) * 1024 * 1024;
        let length = self.file.metadata()?.len();
        if !self.policy.automatic
            || limit == 0
            || length == 0
            || length.saturating_add(bytes) <= limit
        {
            return Ok(());
        }
        let parent = self
            .path
            .parent()
            .context("log parent directory is missing")?;
        let dir = fs::open_root(parent)?;
        let fd = dir.as_raw_fd();
        let name = self
            .path
            .file_name()
            .and_then(OsStr::to_str)
            .context("invalid log name")?;
        let stat = fs::stat_fd(self.file.as_raw_fd())?;
        ensure!(
            fs::identity(&stat) == fs::identity(&fs::stat_at(fd, OsStr::new(name))?),
            "active log changed"
        );
        let active = Locked::open(&self.path, false)?;
        let audit = Audit::open(&self.cache, true)?;
        audit.record(
            Event {
                actor: "automatic",
                scope: None,
                action: "rotate",
                path: Some(&self.path),
                rule: "log_size_limit",
                bytes: 0,
            },
            || {
                let copies = self.policy.log_copies;
                let mut directory = fs::Directory::new(fs::open_dir(fd, OsStr::new("."))?)?;
                while let Some(entry) = directory.next()? {
                    let Some(suffix) = entry
                        .to_str()
                        .and_then(|name_with_suffix| name_with_suffix.strip_prefix(name))
                        .and_then(|suffix| suffix.strip_prefix('.'))
                        .and_then(|value| value.parse::<u32>().ok())
                    else {
                        continue;
                    };
                    if suffix >= copies && entry == format!("{name}.{suffix}").as_str() {
                        let path = parent.join(&entry);
                        let old = Locked::open(&path, false)?;
                        trash::move_locked(
                            parent,
                            &path,
                            &old,
                            Event {
                                actor: "automatic",
                                scope: None,
                                action: "trash",
                                path: Some(&path),
                                rule: "log_copy_limit",
                                bytes: 0,
                            },
                            &audit,
                            None,
                        )?;
                    }
                }
                for index in (1..copies).rev() {
                    let from = format!("{name}.{index}");
                    let to = format!("{name}.{}", index + 1);
                    let old = match Locked::open(&parent.join(&from), false) {
                        Ok(file) => file,
                        Err(error)
                            if error
                                .downcast_ref::<io::Error>()
                                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
                        {
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    old.rename_into(fd, OsStr::new(&to))?;
                }
                active.rename_into(fd, OsStr::new(&format!("{name}.1")))?;
                self.file = open(&self.path)?;
                fs::sync(fd)?;
                Ok(())
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn log_rotation_keeps_three_backups_and_trashes_the_oldest() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().canonicalize().unwrap();
        let current = cache.join("worker.log");
        let file = open(&current).unwrap();
        let mut sink = Sink {
            path: current.clone(),
            cache: cache.clone(),
            file,
            policy: Policy {
                log_max_mib: 1,
                ..Policy::default()
            },
            mirror_stderr: false,
        };
        for n in 1..=4 {
            writeln!(sink.file, "log {n}").unwrap();
            sink.file.set_len(1024 * 1024).unwrap();
            sink.rotate(16).unwrap();
        }
        let first_line = |path: &Path| {
            use std::io::BufRead;
            std::io::BufReader::new(File::open(path).unwrap())
                .lines()
                .next()
                .unwrap()
                .unwrap()
        };
        assert_eq!(first_line(&cache.join("worker.log.1")), "log 4");
        assert_eq!(first_line(&cache.join("worker.log.3")), "log 2");
        assert!(!cache.join("worker.log.4").exists());
        assert_eq!(std::fs::metadata(current).unwrap().len(), 0);
        let trash = trash::list(&cache).unwrap();
        assert_eq!(trash.len(), 1);
        let audit: Vec<Value> = Audit::open(&cache, false)
            .unwrap()
            .list(None, i64::MAX, 10)
            .unwrap();
        assert_eq!(
            audit.iter().filter(|row| row["action"] == "rotate").count(),
            4
        );
    }
}

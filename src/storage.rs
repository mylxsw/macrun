//! Read-only inventory. The only writes are private, replaceable index files.
#[doc(hidden)]
pub mod dedup;
pub(crate) mod fleet;
mod fs;
pub(crate) mod lifecycle;
pub(crate) mod logs;
pub use lifecycle::Policy;
mod scan;
pub(crate) mod trash;

use crate::model::now;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    os::fd::AsRawFd,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub const CAPABILITY: &str = "storage_inventory_v1";
const INDEX: &str = "storage-index.json";
const VERSION: u32 = 1;
const MAX_ROOTS: usize = 48;
const MAX_INDEX_BYTES: u64 = 128 * 1024 * 1024;
const REFRESH: Duration = Duration::from_secs(900);
const SLICE: Duration = Duration::from_millis(100);
const SLICE_PAUSE: Duration = Duration::from_millis(100);
const SLICE_ENTRIES: usize = 512;

/// Resolve aliases above a configured data root before opening its managed children.
pub(crate) fn resolve_data_root(path: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;

    let path = std::path::absolute(path)?;
    ensure!(trash::safe_absolute(&path), "invalid storage data root");
    let before = std::fs::symlink_metadata(&path)?;
    ensure!(
        before.is_dir(),
        "storage data root must be a real directory"
    );
    let resolved = std::fs::canonicalize(path)?;
    let dir = fs::open_root(&resolved)?;
    ensure!(
        fs::identity(&fs::stat_fd(dir.as_raw_fd())?) == (before.dev(), before.ino()),
        "storage data root changed during resolution"
    );
    Ok(resolved)
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub watch_roots: Vec<String>,
    pub policy: Policy,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    WorkerWork,
    WorkerData,
    ServerWork,
    ServerData,
    DesktopData,
    External,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Root {
    path: PathBuf,
    role: Role,
    profiles: BTreeSet<String>,
    namespaces: BTreeMap<String, String>,
}

impl Root {
    pub(crate) fn register_namespace(&mut self, namespace: String, profile: &str) {
        self.namespaces.insert(namespace, profile.to_owned());
    }

    pub fn builtin(path: PathBuf, role: Role, profile: Option<&str>) -> Result<Self> {
        let path = std::path::absolute(path)?;
        ensure!(path.to_str().is_some(), "storage roots require UTF-8 paths");
        Ok(Self {
            path,
            role,
            profiles: profile.into_iter().map(str::to_owned).collect(),
            namespaces: BTreeMap::new(),
        })
    }
}

impl Config {
    pub fn roots(&self, profile: Option<&str>) -> Result<Vec<Root>> {
        ensure!(
            self.watch_roots.len() <= 16,
            "at most 16 storage watch roots"
        );
        self.watch_roots
            .iter()
            .map(|value| {
                let path = crate::config::expand(value);
                ensure!(
                    path.is_absolute() && !path.components().any(|p| p == Component::ParentDir),
                    "storage watch roots must be absolute paths without parent traversal"
                );
                Root::builtin(path, Role::External, profile)
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    ManagedWorkspace,
    ExecutionSnapshot,
    Task,
    MirrorState,
    Tombstone,
    Trash,
    Log,
    Archive,
    ProjectDirectory,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum State {
    Active,
    Held,
    Idle,
    Unmanaged,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Category {
    Managed,
    Unmanaged,
    External,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Usage {
    logical_bytes: u64,
    physical_bytes: u64,
    file_count: u64,
}

impl Usage {
    fn subtract(&mut self, other: Self) {
        self.logical_bytes = self.logical_bytes.saturating_sub(other.logical_bytes);
        self.physical_bytes = self.physical_bytes.saturating_sub(other.physical_bytes);
        self.file_count = self.file_count.saturating_sub(other.file_count);
    }

    fn add(&mut self, other: Self) {
        self.logical_bytes = self.logical_bytes.saturating_add(other.logical_bytes);
        self.physical_bytes = self.physical_bytes.saturating_add(other.physical_bytes);
        self.file_count = self.file_count.saturating_add(other.file_count);
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Breakdown {
    managed: Usage,
    unmanaged: Usage,
    external: Usage,
}

impl Breakdown {
    fn add(&mut self, category: Category, usage: Usage) {
        match category {
            Category::Managed => self.managed.add(usage),
            Category::Unmanaged => self.unmanaged.add(usage),
            Category::External => self.external.add(usage),
        }
    }

    fn subtract(&mut self, other: &Self) {
        self.managed.subtract(other.managed);
        self.unmanaged.subtract(other.unmanaged);
        self.external.subtract(other.external);
    }

    fn merge(&mut self, other: &Self) {
        self.managed.add(other.managed);
        self.unmanaged.add(other.unmanaged);
        self.external.add(other.external);
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct Marker {
    kind: String,
    id: String,
    keep: bool,
    created_at: u64,
}

#[derive(Debug, Deserialize, Serialize)]
struct Entry {
    path: String,
    kind: Kind,
    owner: Option<String>,
    scope: Option<String>,
    project: Option<String>,
    category: Category,
    #[serde(flatten)]
    usage: Usage,
    created_at: Option<u64>,
    newest_mtime: Option<u64>,
    state: State,
    cleanable: bool,
    reason: String,
    marker: Option<Marker>,
    complete: bool,
    #[serde(default)]
    protection: lifecycle::Protection,
}

#[derive(Debug, Deserialize, Serialize)]
struct IndexedRoot {
    root: Root,
    entries: Vec<Entry>,
    usage: Usage,
    breakdown: Breakdown,
    scopes: BTreeMap<String, ScopeUsage>,
    disk: Option<Disk>,
    errors: u64,
    skipped_active: u64,
    skipped_mounts: u64,
    omitted_entries: u64,
    missing: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct ScopeUsage {
    total: Usage,
    breakdown: Breakdown,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Disk {
    total_bytes: u64,
    available_bytes: u64,
}

#[derive(Debug, Deserialize, Serialize)]
struct Index {
    version: u32,
    started_at: u64,
    indexed_at: u64,
    roots: Vec<IndexedRoot>,
}

#[derive(Clone, Default)]
pub(crate) struct Activity {
    pub paths: Vec<PathBuf>,
    pub retention_days: BTreeMap<PathBuf, u32>,
}

impl Activity {
    pub fn merge(&mut self, other: Self) {
        self.paths.extend(other.paths);
        self.retention_days.extend(other.retention_days);
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Query {
    pub(crate) root: Option<String>,
    offset: usize,
    limit: usize,
}

impl Default for Query {
    fn default() -> Self {
        Self {
            root: None,
            offset: 0,
            limit: 8,
        }
    }
}

impl Query {
    pub(crate) fn parse(args: Value) -> Result<Self> {
        let query: Self = serde_json::from_value(args)?;
        ensure!(query.limit <= 100, "storage limit may be at most 100");
        ensure!(
            query.root.is_some() || query.offset == 0,
            "storage offset requires a root"
        );
        ensure!(
            query.root.is_some() || query.limit <= 8,
            "select a root for a larger page"
        );
        Ok(query)
    }
}

pub struct Inventory {
    cache: PathBuf,
    roots: Vec<Root>,
    machine: String,
    role: &'static str,
    index: RwLock<Option<Arc<Index>>>,
    status: RwLock<ScanStatus>,
    requested: AtomicBool,
    notify: Notify,
    defaults: Policy,
    lifecycle: std::sync::Mutex<()>,
    notices: std::sync::Mutex<(bool, u64, u64)>,
}

#[derive(Clone, Default, Serialize)]
struct ScanStatus {
    running: bool,
    started_at: Option<u64>,
    visited: u64,
    error: Option<&'static str>,
}

impl Inventory {
    pub fn new(cache: PathBuf, roots: Vec<Root>, role: &'static str) -> Result<Arc<Self>> {
        Self::with_policy(cache, roots, role, Policy::default())
    }

    pub(crate) fn with_policy(
        cache: PathBuf,
        roots: Vec<Root>,
        role: &'static str,
        defaults: Policy,
    ) -> Result<Arc<Self>> {
        defaults.validate()?;
        let mut unique = BTreeMap::<PathBuf, Root>::new();
        for root in roots {
            let existing = unique
                .entry(root.path.clone())
                .or_insert_with(|| root.clone());
            if existing.role == root.role {
                existing.profiles.extend(root.profiles);
            } else if existing.role == Role::External {
                *existing = root;
            }
        }
        ensure!(unique.len() <= MAX_ROOTS, "too many storage roots");
        Ok(Arc::new(Self {
            cache: std::path::absolute(cache)?,
            roots: unique.into_values().collect(),
            machine: sysinfo::System::host_name().unwrap_or_else(|| "macrun".to_owned()),
            role,
            index: RwLock::default(),
            status: RwLock::default(),
            requested: AtomicBool::new(false),
            notify: Notify::new(),
            defaults,
            lifecycle: Default::default(),
            notices: Default::default(),
        }))
    }

    pub(crate) fn machine(&self, query: &Query, profile: Option<&str>) -> Value {
        let index = self.index.read().unwrap().clone();
        let indexed_at = index.as_ref().map(|i| i.indexed_at);
        let mut totals = Breakdown::default();
        let policy =
            Policy::read(&self.cache, &self.defaults).unwrap_or_else(|_| self.defaults.clone());
        let mut summary = fleet::Summary::default();
        let overview = query.limit == 0 && query.root.is_none();
        let time = now();
        let mut roots = Vec::new();
        if let Some(index) = &index {
            for indexed in &index.roots {
                let root = &indexed.root;
                if profile.is_some_and(|p| !root.profiles.is_empty() && !root.profiles.contains(p))
                    || query
                        .root
                        .as_deref()
                        .is_some_and(|p| Some(p) != root.path.to_str())
                {
                    continue;
                }
                let mut usage = indexed.usage;
                let mut breakdown = indexed.breakdown.clone();
                if let Some(profile) = profile {
                    for (scope, used) in &indexed.scopes {
                        if scope != profile {
                            usage.subtract(used.total);
                            breakdown.subtract(&used.breakdown);
                        }
                    }
                }
                totals.merge(&breakdown);
                let visible = indexed.entries.iter().filter(|entry| {
                    profile.is_none_or(|profile| {
                        entry.scope.as_deref().is_none_or(|scope| scope == profile)
                    })
                });
                let mut reclaimable = 0u64;
                let entry_count = if overview {
                    summary.used = summary.used.saturating_add(usage.physical_bytes);
                    let mut count = 0;
                    for entry in visible.clone() {
                        count += 1;
                        if lifecycle::recoverable(root, entry, &policy, time) {
                            reclaimable = reclaimable.saturating_add(entry.usage.physical_bytes);
                            summary.cleanable_entries += 1;
                        }
                    }
                    summary.recoverable = summary.recoverable.saturating_add(reclaimable);
                    count
                } else if profile.is_some() && !indexed.scopes.is_empty() {
                    visible.clone().count()
                } else {
                    indexed.entries.len()
                };
                let mut groups = BTreeMap::<_, Vec<_>>::new();
                for entry in visible.skip(query.offset).take(query.limit) {
                    let workspace = if entry.project.is_none()
                        && matches!(entry.kind, Kind::ManagedWorkspace | Kind::ExecutionSnapshot)
                    {
                        Some(entry.path.as_str())
                    } else {
                        None
                    };
                    groups
                        .entry((entry.project.as_deref(), workspace))
                        .or_default()
                        .push(lifecycle::report_entry(root, entry, &policy));
                }
                let groups: Vec<_> = groups.into_iter()
                    .map(|((project, workspace), entries)| json!({"project":project,"workspace":workspace,"entries":entries}))
                    .collect();
                let next = query.offset.saturating_add(query.limit);
                let excluded_roots: Vec<_> = self
                    .roots
                    .iter()
                    .filter(|other| other.path != root.path && other.path.starts_with(&root.path))
                    .filter(|other| {
                        profile
                            .is_none_or(|p| other.profiles.is_empty() || other.profiles.contains(p))
                    })
                    .map(|other| &other.path)
                    .collect();
                roots.push(json!({
                    "path":root.path,"role":root.role,"usage":usage,"categories":breakdown,
                    "disk":indexed.disk,"missing":indexed.missing,"excluded_roots":excluded_roots,
                    "errors":indexed.errors,"skipped_active":indexed.skipped_active,
                    "skipped_mounts":indexed.skipped_mounts,"omitted_entries":indexed.omitted_entries,
                    "complete":indexed.errors==0 && indexed.skipped_active==0 && indexed.skipped_mounts==0,
                    "entry_count":entry_count,"groups":groups,"recoverable":overview.then_some(reclaimable),
                    "next_offset":(query.limit != 0 && next < entry_count).then_some(next)
                }));
            }
        }
        let status = self.status.read().unwrap().clone();
        json!({"name":self.machine,"role":self.role,"profile":profile,"index":{
            "started_at":index.as_ref().map(|i|i.started_at),"indexed_at":indexed_at,
            "age_ms":indexed_at.map(|at|now().saturating_sub(at))},
            "scan":status,"scan_requested":self.requested.load(Ordering::Relaxed),
            "categories":totals,"roots":roots,"summary":(overview && indexed_at.is_some()).then_some(summary)})
    }

    pub(crate) fn trigger(&self) {
        if !self.status.read().unwrap().running && !self.requested.swap(true, Ordering::Relaxed) {
            self.notify.notify_one();
        }
    }

    fn invalidate(&self) {
        if !self.requested.swap(true, Ordering::Relaxed) {
            self.notify.notify_one();
        }
    }

    pub(crate) fn reply(&self, kind: &str, args: Value, profile: Option<&str>) -> Result<Value> {
        let query = Query::parse(args)?;
        if kind == "storage.scan" {
            self.trigger();
        }
        Ok(json!({"machines":[self.machine(&query, profile)],"errors":[]}))
    }

    fn load(&self) -> Result<()> {
        let dir = fs::open_root(&self.cache)?;
        let contents = match fs::read(dir.as_raw_fd(), OsStr::new(INDEX), MAX_INDEX_BYTES) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let index: Index = serde_json::from_slice(&contents)?;
        if index.version == VERSION && index.roots.iter().map(|root| &root.root).eq(&self.roots) {
            *self.index.write().unwrap() = Some(Arc::new(index));
        }
        Ok(())
    }

    pub(crate) async fn run<F, Fut>(self: Arc<Self>, stop: CancellationToken, activity: F)
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Activity>,
    {
        let service = self.clone();
        let _ = tokio::task::spawn_blocking(move || service.load()).await;
        loop {
            let started_at = now();
            self.requested.store(false, Ordering::Relaxed);
            *self.status.write().unwrap() = ScanStatus {
                running: true,
                started_at: Some(started_at),
                ..Default::default()
            };
            let mut scan = scan::Scan::new(self.roots.clone(), self.cache.clone());
            let error = loop {
                if stop.is_cancelled() {
                    break None;
                }
                let active = activity().await;
                let cancellation = stop.clone();
                let result = tokio::task::spawn_blocking(move || {
                    scan.advance(&active, &cancellation, SLICE, SLICE_ENTRIES);
                    scan
                })
                .await;
                scan = match result {
                    Ok(scan) => scan,
                    Err(_) => break Some("scan_failed"),
                };
                self.status.write().unwrap().visited = scan.visited;
                if scan.finished() && !stop.is_cancelled() {
                    let service = self.clone();
                    break match tokio::task::spawn_blocking(move || {
                        service.publish(scan, started_at)
                    })
                    .await
                    {
                        Ok(Ok(())) => None,
                        _ => Some("index_write_failed"),
                    };
                }
                tokio::select! {
                    _ = stop.cancelled() => break None,
                    _ = tokio::time::sleep(SLICE_PAUSE) => {}
                }
            };
            {
                let mut status = self.status.write().unwrap();
                status.running = false;
                status.error = error;
            }
            let refresh = tokio::time::sleep(REFRESH);
            tokio::pin!(refresh);
            while !self.requested.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = self.notify.notified() => {},
                    _ = &mut refresh => break,
                }
            }
        }
    }

    fn publish(&self, scan: scan::Scan, started_at: u64) -> Result<()> {
        let index = Index {
            version: VERSION,
            started_at,
            indexed_at: now(),
            roots: scan.results,
        };
        let index = Arc::new(index);
        *self.index.write().unwrap() = Some(index.clone());
        let cache = fs::open_root(&self.cache)?;
        Ok(fs::write_index(
            cache.as_raw_fd(),
            c"storage-index.json",
            &index,
        )?)
    }
}

#[cfg(test)]
mod tests;

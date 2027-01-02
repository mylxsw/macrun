use super::*;
use std::{
    collections::HashSet,
    ffi::OsStr,
    io,
    os::fd::{AsRawFd, RawFd},
    time::Instant,
};

const MAX_DEPTH: usize = 96;
const MAX_ENTRIES: usize = 150_000;
const MAX_LINKS: usize = 250_000;
const MARKER_LIMIT: u64 = 16 * 1024;
const RECORD_LIMIT: u64 = 256 * 1024;

pub(super) struct Scan {
    pending: std::vec::IntoIter<Root>,
    boundaries: BTreeSet<PathBuf>,
    cache: PathBuf,
    current: Option<Walk>,
    pub results: Vec<IndexedRoot>,
    pub visited: u64,
    entries_left: usize,
}

struct Frame {
    dir: fs::Directory,
    path: PathBuf,
    entry: Option<usize>,
    owns_entry: bool,
}

struct Walk {
    result: IndexedRoot,
    device: u64,
    frames: Vec<Frame>,
    links: HashSet<(u64, u64)>,
    projects: BTreeMap<PathBuf, String>,
    current_category: Category,
    current_scope: Option<String>,
}

impl Scan {
    pub(super) fn new(roots: Vec<Root>, cache: PathBuf) -> Self {
        Self {
            boundaries: roots.iter().map(|root| root.path.clone()).collect(),
            pending: roots.into_iter(),
            cache,
            current: None,
            results: Vec::new(),
            visited: 0,
            entries_left: MAX_ENTRIES,
        }
    }

    pub(super) fn finished(&self) -> bool {
        self.pending.len() == 0 && self.current.is_none()
    }

    pub(super) fn advance(
        &mut self,
        activity: &Activity,
        stop: &CancellationToken,
        time: Duration,
        limit: usize,
    ) {
        let deadline = Instant::now() + time;
        let mut remaining = limit;
        while remaining != 0 && !stop.is_cancelled() && Instant::now() < deadline {
            if self.current.is_none() {
                let Some(root) = self.pending.next() else {
                    break;
                };
                self.current = Some(Walk::new(root));
                remaining -= 1;
                continue;
            }
            let walk = self.current.as_mut().unwrap();
            if walk.frames.is_empty() {
                let walk = self.current.take().unwrap();
                self.results.push(walk.finish());
            } else {
                walk.step(
                    &self.boundaries,
                    &self.cache,
                    activity,
                    &mut self.entries_left,
                );
                self.visited = self.visited.saturating_add(1);
            }
            remaining -= 1;
        }
    }
}

pub(super) fn times(stat: &fs::Stat) -> (Option<u64>, Option<u64>) {
    let millis = |secs: i64, nanos: i64| {
        u64::try_from(secs)
            .ok()
            .filter(|&s| s != 0 || nanos > 0)
            .map(|s| {
                s.saturating_mul(1000)
                    .saturating_add((nanos.max(0) / 1_000_000) as u64)
            })
    };
    #[cfg(target_os = "macos")]
    let created = millis(stat.st_birthtime, stat.st_birthtime_nsec);
    #[cfg(not(target_os = "macos"))]
    let created = None;
    (created, millis(stat.st_mtime, stat.st_mtime_nsec))
}

impl Walk {
    fn new(root: Root) -> Self {
        let mut this = Self {
            result: IndexedRoot {
                root,
                entries: Vec::new(),
                usage: Usage::default(),
                breakdown: Breakdown::default(),
                scopes: BTreeMap::new(),
                disk: None,
                errors: 0,
                skipped_active: 0,
                skipped_mounts: 0,
                omitted_entries: 0,
                missing: false,
            },
            device: 0,
            frames: Vec::new(),
            links: HashSet::new(),
            projects: BTreeMap::new(),
            current_category: Category::Managed,
            current_scope: None,
        };
        let path = this.result.root.path.clone();
        if this.result.root.role == Role::External {
            this.current_category = Category::External;
        }
        let root = fs::open_root(&path).and_then(|fd| {
            let stat = fs::stat_fd(fd.as_raw_fd())?;
            Ok((fs::Directory::new(fd)?, stat))
        });
        match root {
            Ok((dir, stat)) => {
                this.device = fs::identity(&stat).0;
                this.result.disk = fs::disk(dir.fd())
                    .ok()
                    .map(|(total_bytes, available_bytes)| Disk {
                        total_bytes,
                        available_bytes,
                    });
                this.add(&stat, None);
                this.frames.push(Frame {
                    dir,
                    path,
                    entry: None,
                    owns_entry: false,
                });
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => this.result.missing = true,
            Err(_) => this.result.errors += 1,
        }
        this
    }

    fn finish(mut self) -> IndexedRoot {
        for entry in &mut self.result.entries {
            let path = Path::new(&entry.path);
            let candidate = match entry.kind {
                Kind::ManagedWorkspace if self.result.root.role == Role::WorkerWork => {
                    path.join("work")
                }
                _ => path.to_owned(),
            };
            if let Some(project) = candidate
                .ancestors()
                .find_map(|parent| self.projects.get(parent))
            {
                entry.project = Some(project.clone());
            }
        }
        self.result.entries.sort_unstable_by(|a, b| {
            b.usage
                .physical_bytes
                .cmp(&a.usage.physical_bytes)
                .then_with(|| b.usage.logical_bytes.cmp(&a.usage.logical_bytes))
                .then_with(|| a.path.cmp(&b.path))
        });
        self.result
    }

    fn fail(&mut self, entry: Option<usize>) {
        self.result.errors += 1;
        if let Some(entry) = entry {
            incomplete(&mut self.result.entries[entry], "incomplete_scan");
        }
    }

    fn add(&mut self, stat: &fs::Stat, entry: Option<usize>) {
        if let Some(entry) = entry {
            let newest = &mut self.result.entries[entry].newest_mtime;
            *newest = (*newest).max(times(stat).1);
        }
        let dir = fs::directory(stat);
        if !dir && stat.st_nlink > 1 {
            let inode = fs::identity(stat);
            if self.links.contains(&inode) {
                return;
            }
            if self.links.len() == MAX_LINKS {
                self.fail(entry);
                return;
            }
            self.links.insert(inode);
        }
        let usage = Usage {
            logical_bytes: if dir { 0 } else { stat.st_size.max(0) as u64 },
            physical_bytes: (stat.st_blocks.max(0) as u64).saturating_mul(512),
            file_count: u64::from(!dir),
        };
        self.result.usage.add(usage);
        self.result.breakdown.add(self.current_category, usage);
        if let Some(scope) = &self.current_scope {
            let scoped = self.result.scopes.entry(scope.clone()).or_default();
            scoped.total.add(usage);
            scoped.breakdown.add(self.current_category, usage);
        }
        if let Some(entry) = entry {
            let entry = &mut self.result.entries[entry];
            entry.usage.add(usage);
        }
    }

    fn step(
        &mut self,
        boundaries: &BTreeSet<PathBuf>,
        cache: &Path,
        activity: &Activity,
        entries_left: &mut usize,
    ) {
        // Recheck the current path each slice/step. A task can start after a
        // directory was opened, and the scan never takes a task's lease.
        let parent = self.frames.last_mut().unwrap();
        let inherited = parent.entry;
        if active_ancestor(activity, &parent.path)
            || inherited.is_some_and(|i| {
                let entry = &self.result.entries[i];
                let path = Path::new(&entry.path);
                path == parent.path && activity.paths.iter().any(|active| active.starts_with(path))
            })
        {
            if let Some(entry) = inherited {
                mark_active(&mut self.result.entries[entry]);
            }
            self.result.skipped_active += 1;
            self.leave();
            return;
        }
        let name = match parent.dir.next() {
            Ok(Some(name)) => name,
            Ok(None) => {
                self.leave();
                return;
            }
            Err(_) => {
                self.fail(inherited);
                self.leave();
                return;
            }
        };
        let fd = parent.dir.fd();
        let path = parent.path.join(&name);
        if parent.path == self.result.root.path && name == super::trash::STATE {
            return;
        }
        if boundaries.contains(&path)
            || parent.path == cache
                && (name == INDEX
                    || name == fleet::FILE
                    || (name.as_encoded_bytes().starts_with(b"storage-index-")
                        && name.as_encoded_bytes().ends_with(b".tmp")))
        {
            return;
        }
        let info = match fs::stat_at(fd, &name) {
            Ok(info) => info,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(_) => {
                self.fail(inherited);
                return;
            }
        };
        let dir = fs::directory(&info);
        let relative = path.strip_prefix(&self.result.root.path).unwrap();
        let layout = (!parent.owns_entry)
            .then(|| layout(self.result.root.role, relative, dir))
            .flatten();
        let mut open_error = false;
        let mut cross_mount = fs::identity(&info).0 != self.device;
        let mut opened = None;
        let mut busy = dir && active_overlap(activity, &path, layout.is_some());
        let mut owns_entry = false;
        let mut entry = inherited;
        if dir && !cross_mount && (!busy || layout.is_some()) {
            match fs::open_dir(fd, &name).and_then(|fd| {
                let opened = fs::stat_fd(fd.as_raw_fd())?;
                if fs::identity(&opened) != fs::identity(&info) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                fs::Directory::new(fd)
            }) {
                Ok(dir) => opened = Some(dir),
                Err(_) => open_error = true,
            }
        }

        // Reserved namespace directories are scaffolding. The ownership
        // markers and task records are inspected only at actual entry roots.
        if let Some(kind) = layout {
            owns_entry = true;
            let (mut row, project) = identify(
                &self.result.root,
                &path,
                &info,
                kind,
                opened.as_ref().map(fs::Directory::fd),
                activity,
                busy,
            );
            if row.state == State::Active {
                busy = true;
            }
            if let Some((target, name)) = project
                && self.projects.len() < MAX_ENTRIES.min(4096)
            {
                self.projects
                    .entry(target)
                    .and_modify(|current| {
                        if name < *current {
                            current.clone_from(&name);
                        }
                    })
                    .or_insert(name);
            }
            if busy && row.state != State::Unmanaged {
                mark_active(&mut row);
            }
            if busy {
                incomplete(&mut row, "active_directory");
            }
            self.current_category = row.category;
            self.current_scope.clone_from(&row.scope);
            if *entries_left > 0 {
                entry = Some(self.result.entries.len());
                *entries_left -= 1;
                self.result.entries.push(row);
            } else {
                self.result.omitted_entries += 1;
            }
        }
        if cross_mount {
            self.result.skipped_mounts += 1;
            if let Some(entry) = entry {
                incomplete(&mut self.result.entries[entry], "different_filesystem");
            }
        } else {
            self.add(&info, entry);
        }
        if busy {
            self.result.skipped_active += 1;
            if let Some(entry) = entry {
                incomplete(&mut self.result.entries[entry], "active_directory");
            }
        }
        if open_error || opened.is_some() && self.frames.len() >= MAX_DEPTH {
            self.fail(entry);
            cross_mount = true;
        }
        if !busy
            && !cross_mount
            && let Some(dir) = opened
        {
            // Carry the entry boundary even if this row exceeded the index cap.
            self.frames.push(Frame {
                dir,
                path,
                entry,
                owns_entry: owns_entry || parent_boundary(&self.frames),
            });
        } else if owns_entry {
            self.finish_entry(entry);
        }
    }

    fn finish_entry(&mut self, entry: Option<usize>) {
        if let Some(i) = entry {
            let entry = &mut self.result.entries[i];
            if entry.complete && entry.state == State::Idle && entry.marker.is_some() {
                let cutoff = now().saturating_sub(crate::server_work::SCRATCH_RETENTION_MS);
                if entry.newest_mtime.is_some_and(|mtime| mtime < cutoff)
                    && entry.created_at.is_some_and(|at| at < cutoff)
                {
                    entry.cleanable = true;
                    entry.reason = "workspace_retention_elapsed".to_owned();
                }
            }
        }
        self.current_scope = None;
        self.current_category = if self.result.root.role == Role::External {
            Category::External
        } else {
            Category::Managed
        };
    }

    fn leave(&mut self) {
        let frame = self.frames.pop().unwrap();
        if frame.owns_entry && !parent_boundary(&self.frames) {
            self.finish_entry(frame.entry);
        }
    }
}

fn parent_boundary(frames: &[Frame]) -> bool {
    frames.last().is_some_and(|parent| parent.owns_entry)
}

fn incomplete(entry: &mut Entry, reason: &str) {
    entry.complete = false;
    entry.cleanable = false;
    if entry.state != State::Unmanaged && entry.state != State::Active {
        entry.reason = reason.to_owned();
    }
}

fn mark_active(entry: &mut Entry) {
    entry.state = State::Active;
    entry.reason = "active_directory".to_owned();
    entry.cleanable = false;
    entry.complete = false;
}

fn active_ancestor(activity: &Activity, path: &Path) -> bool {
    activity.paths.iter().any(|active| path.starts_with(active))
}

fn active_overlap(activity: &Activity, path: &Path, boundary: bool) -> bool {
    active_ancestor(activity, path)
        || boundary && activity.paths.iter().any(|active| active.starts_with(path))
}

fn layout(role: Role, path: &Path, dir: bool) -> Option<Kind> {
    let parts: Vec<_> = path.iter().map(OsStr::to_str).collect();
    let kind = match (role, parts.as_slice()) {
        (_, [Some(super::trash::TRASH)]) if dir => Kind::Trash,
        (Role::WorkerWork | Role::ServerWork, [Some(".macrun")]) if dir => return None,
        (Role::WorkerWork, [Some(".macrun"), Some("w" | "snapshots")])
        | (Role::WorkerWork, [Some(".macrun"), Some("w" | "snapshots"), _])
        | (Role::ServerWork, [Some(".macrun"), Some("scratch")])
            if dir =>
        {
            return None;
        }
        (Role::WorkerWork, [Some(".macrun"), Some("w"), _, _])
        | (Role::ServerWork, [Some(".macrun"), Some("scratch"), _])
            if dir =>
        {
            Kind::ManagedWorkspace
        }
        (Role::WorkerWork, [Some(".macrun"), Some("snapshots"), _, _]) if dir => {
            Kind::ExecutionSnapshot
        }
        (Role::WorkerWork | Role::ServerWork, [name]) if dir && *name != Some(".macrun") => {
            Kind::ProjectDirectory
        }
        (
            Role::WorkerData | Role::ServerData,
            [Some("tasks" | "sync-jobs" | "dedup" | "mirrors" | "metrics-attempts")],
        )
        | (Role::DesktopData, [Some("recovered")])
            if dir =>
        {
            return None;
        }
        (Role::WorkerData | Role::ServerData, [Some("tasks" | "sync-jobs"), _]) if dir => {
            Kind::Task
        }
        (Role::WorkerData | Role::ServerData, [Some("mirrors"), _]) => Kind::MirrorState,
        (Role::WorkerData | Role::ServerData, [Some("dedup"), _]) => Kind::Tombstone,
        (Role::DesktopData, [Some("recovered"), _]) => Kind::Archive,
        (_, [Some(name)]) if !dir && (name.ends_with(".log") || name.contains(".log.")) => {
            Kind::Log
        }
        _ => Kind::Unknown,
    };
    Some(kind)
}

fn read_json(fd: RawFd, name: &str, limit: u64) -> Option<Value> {
    serde_json::from_slice(&fs::read(fd, OsStr::new(name), limit).ok()?).ok()
}

fn scratch_marker(fd: RawFd, id: &str) -> Option<Marker> {
    let value = read_json(fd, crate::server_work::MARKER, MARKER_LIMIT)?;
    if value["kind"] != "scratch"
        || value["id"] != id
        || value.get("keep").is_some_and(|v| !v.is_boolean())
    {
        return None;
    }
    Some(Marker {
        kind: "scratch".to_owned(),
        id: id.to_owned(),
        created_at: value["created_at"].as_u64()?,
        keep: value["keep"] == true,
    })
}

fn locked(fd: RawFd) -> bool {
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        unsafe { libc::flock(fd, libc::LOCK_UN) };
        false
    } else {
        true
    }
}

fn project_marker(fd: RawFd) -> Option<String> {
    let marker = read_json(fd, ".macrun-project.json", MARKER_LIMIT)?;
    let name = marker["project"].as_str()?;
    (!name.is_empty() && name.len() <= 120 && !name.chars().any(char::is_control))
        .then(|| name.to_owned())
}

fn remote_project(root: &Root, path: &Path, fd: RawFd) -> Option<(PathBuf, String)> {
    let bytes = fs::read(fd, OsStr::new("macrun.toml"), MARKER_LIMIT).ok()?;
    let config: crate::config::Project = toml::from_str(std::str::from_utf8(&bytes).ok()?).ok()?;
    if config.remote_root.is_empty() {
        return None;
    }
    let remote = crate::config::expand(&config.remote_root);
    let target = if remote.is_absolute() {
        remote
    } else {
        root.path.join(remote)
    };
    if !target.starts_with(&root.path) || target.components().any(|p| p == Component::ParentDir) {
        return None;
    }
    Some((target, path.file_name()?.to_str()?.to_owned()))
}

fn identify(
    root: &Root,
    path: &Path,
    stat: &fs::Stat,
    kind: Kind,
    fd: Option<RawFd>,
    activity: &Activity,
    busy: bool,
) -> (Entry, Option<(PathBuf, String)>) {
    let relative = path.strip_prefix(&root.path).unwrap();
    let (created_at, newest_mtime) = times(stat);
    let id = path.file_name().and_then(OsStr::to_str).unwrap_or("");
    let mut row = Entry {
        path: path.to_string_lossy().into_owned(),
        kind,
        owner: root.profiles.first().cloned(),
        scope: None,
        project: None,
        category: Category::Managed,
        usage: Usage::default(),
        created_at,
        newest_mtime,
        state: State::Idle,
        cleanable: false,
        reason: "no_existing_cleanup_policy".to_owned(),
        marker: None,
        complete: true,
        protection: Default::default(),
    };
    row.protection.identity = Some(fs::identity(stat));
    if root.role == Role::External {
        row.state = State::Unmanaged;
        row.category = Category::External;
        row.reason = "external_read_only".to_owned();
        if relative.components().count() == 1
            && let Some(fd) = fd.filter(|_| !busy)
        {
            match super::lifecycle::management(fd) {
                Ok(Some(marker)) if marker.adopted_at.is_some() => {
                    row.category = Category::Managed;
                    row.state = State::Idle;
                    row.reason = "adopted".to_owned();
                    row.protection.management = Some(marker);
                }
                Err(_) => row.protection.invalid_management = true,
                _ => {}
            }
        }
        return (row, None);
    }
    if root.role == Role::WorkerWork
        && relative.starts_with(".macrun")
        && matches!(
            relative.iter().nth(1).and_then(OsStr::to_str),
            Some("w" | "snapshots")
        )
        && let Some(namespace) = relative.iter().nth(2)
    {
        let namespace = namespace.to_string_lossy();
        let profile = root.namespaces.get(namespace.as_ref());
        row.owner = Some(profile.cloned().unwrap_or_else(|| namespace.into_owned()));
        // Historical namespaces with no configured owner are visible locally.
        row.scope = Some(profile.cloned().unwrap_or_default());
    }
    match kind {
        Kind::ManagedWorkspace => {
            if let Some((fd, marker)) =
                fd.and_then(|fd| scratch_marker(fd, id).map(|marker| (fd, marker)))
            {
                row.created_at = Some(marker.created_at);
                row.reason = "workspace_retention_protected".to_owned();
                if busy || locked(fd) {
                    mark_active(&mut row);
                } else if marker.keep {
                    row.state = State::Held;
                    row.reason = "kept_workspace".to_owned();
                }
                row.marker = Some(marker);
            } else {
                unmanaged(&mut row, "missing_or_invalid_workspace_marker");
            }
        }
        Kind::ExecutionSnapshot if uuid::Uuid::parse_str(id).is_ok() => {
            row.reason = "retained_with_task".to_owned();
        }
        Kind::ExecutionSnapshot => unmanaged(&mut row, "invalid_snapshot_directory"),
        Kind::Task => {
            let record = fd.and_then(|fd| read_json(fd, "result.json", RECORD_LIMIT));
            match record.filter(|r| {
                uuid::Uuid::parse_str(id).is_ok() && (r["task_id"] == id || r["job_id"] == id)
            }) {
                Some(record) => {
                    if root.role == Role::ServerData {
                        row.owner = record["client_id"]
                            .as_str()
                            .filter(|id| uuid::Uuid::parse_str(id).is_ok())
                            .map(str::to_owned);
                    }
                    row.created_at = record["started_at"].as_u64().or(row.created_at);
                    let protected = fd.is_some_and(|fd| ["process.json", "transfer.json"].iter()
                        .any(|name| !matches!(fs::stat_at(fd, OsStr::new(name)), Err(e) if e.kind() == io::ErrorKind::NotFound)));
                    if busy || protected || crate::history::active(&record) {
                        mark_active(&mut row);
                    } else {
                        let days = activity
                            .retention_days
                            .get(&root.path)
                            .copied()
                            .unwrap_or(30);
                        let cutoff = now().saturating_sub(u64::from(days) * 86_400_000);
                        if crate::retention::terminal(&record)
                            && record["ended_at"]
                                .as_u64()
                                .is_some_and(|ended| ended < cutoff)
                        {
                            row.cleanable = true;
                            row.reason = "task_retention_elapsed".to_owned();
                        } else {
                            row.reason = "task_retention_protected".to_owned();
                        }
                    }
                }
                None => unmanaged(&mut row, "missing_or_invalid_task_record"),
            }
        }
        Kind::ProjectDirectory => unmanaged(&mut row, "unmanaged_project"),
        Kind::Unknown
            if fs::directory(stat) || matches!(root.role, Role::WorkerWork | Role::ServerWork) =>
        {
            unmanaged(&mut row, "unmanaged_path")
        }
        _ => {}
    }
    if matches!(kind, Kind::MirrorState)
        && let Some(fd) = fd.filter(|_| !busy)
    {
        row.protection.orphan_mirror = super::lifecycle::orphan_mirror(fd, path).is_ok();
    }
    if matches!(
        kind,
        Kind::ManagedWorkspace | Kind::ProjectDirectory | Kind::Archive | Kind::Unknown
    ) && let Some(fd) = fd.filter(|_| !busy)
    {
        match super::lifecycle::management(fd) {
            Ok(marker) => {
                if marker.as_ref().is_some_and(|m| m.adopted_at.is_some()) {
                    row.category = Category::Managed;
                    row.state = State::Idle;
                    row.reason = "adopted".to_owned();
                }
                row.protection.management = marker;
            }
            Err(_) => row.protection.invalid_management = true,
        }
    }
    let project = fd
        .filter(|_| !busy && row.state != State::Active)
        .and_then(|fd| {
            if matches!(root.role, Role::WorkerWork | Role::ServerWork)
                && matches!(
                    kind,
                    Kind::ProjectDirectory | Kind::ManagedWorkspace | Kind::ExecutionSnapshot
                )
            {
                let payload = match (root.role, kind) {
                    (Role::WorkerWork, Kind::ManagedWorkspace) => {
                        fs::open_dir(fd, OsStr::new("work")).ok()
                    }
                    (Role::WorkerWork, Kind::ExecutionSnapshot) => {
                        fs::open_dir(fd, OsStr::new("workspace")).ok()
                    }
                    _ => None,
                };
                let payload = payload.filter(|dir| {
                    fs::stat_fd(dir.as_raw_fd())
                        .is_ok_and(|info| fs::identity(&info).0 == fs::identity(stat).0)
                });
                let project_fd = payload.as_ref().map_or(fd, AsRawFd::as_raw_fd);
                row.project = match kind {
                    Kind::ProjectDirectory if !id.is_empty() => Some(id.to_owned()),
                    _ => project_marker(project_fd),
                };
                return matches!(kind, Kind::ProjectDirectory)
                    .then(|| remote_project(root, path, project_fd))
                    .flatten();
            }
            None
        });
    (row, project)
}

fn unmanaged(row: &mut Entry, reason: &str) {
    row.category = Category::Unmanaged;
    row.state = State::Unmanaged;
    row.reason = reason.to_owned();
}

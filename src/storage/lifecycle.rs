use super::{Category, Disk, Entry, Inventory, Kind, Role, Root, State, fs, trash};
use crate::{model::now, workspace::Lease};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io,
    os::fd::{AsRawFd, RawFd},
    path::{Path, PathBuf},
};
use trash::{Audit, Event, Locked, STATE};
use uuid::Uuid;

pub(crate) const CAPABILITY: &str = "storage_lifecycle_v1";
pub(crate) const AGENT_CLEAN: &str = "storage.scratch.clean";
pub(crate) const MIRROR_OWNER: &str = "storage-owner.json";
const POLICY: &str = "policy.json";
pub(super) const MARKER: &str = ".macrun-storage.json";
const MARKER_SIZE: u64 = 16 * 1024;
const PAGE: usize = 100;
const DAY: u64 = 86_400_000;
const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub automatic: bool,
    pub keep_notice_days: u32,
    pub keep_expiry_days: u32,
    pub archive_days: u32,
    pub adopted_days: u32,
    pub trash_days: u32,
    pub tombstone_days: u32,
    pub allow_request_replay: bool,
    pub mirror_days: u32,
    pub log_max_mib: u32,
    pub log_copies: u32,
    pub pressure_percent: u32,
    pub pressure_gib: u32,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            automatic: true,
            keep_notice_days: 7,
            keep_expiry_days: 14,
            archive_days: 14,
            adopted_days: 14,
            trash_days: 7,
            tombstone_days: 90,
            allow_request_replay: false,
            mirror_days: 30,
            log_max_mib: 64,
            log_copies: 3,
            pressure_percent: 15,
            pressure_gib: 20,
        }
    }
}

impl Policy {
    pub(crate) fn validate(&self) -> Result<()> {
        let days = [
            self.keep_notice_days,
            self.keep_expiry_days,
            self.archive_days,
            self.adopted_days,
            self.trash_days,
            self.tombstone_days,
            self.mirror_days,
        ];
        ensure!(
            days.iter().all(|days| *days <= 36500),
            "storage durations must be between 0 and 36500 days"
        );
        ensure!(
            self.keep_notice_days == 0
                || self.keep_expiry_days == 0
                || self.keep_notice_days < self.keep_expiry_days,
            "keep notice must precede expiry"
        );
        ensure!(
            self.pressure_percent <= 100 && self.pressure_gib <= 1_000_000,
            "invalid disk pressure thresholds"
        );
        ensure!(
            self.log_max_mib <= 4096 && self.log_copies <= 100,
            "invalid log rotation limits"
        );
        ensure!(
            self.log_max_mib == 0 || self.log_copies > 0,
            "enabled rotation requires at least one copy"
        );
        Ok(())
    }

    pub(crate) fn read(cache: &Path, fallback: &Self) -> Result<Self> {
        let dir = fs::open_root(cache)?;
        let state = fs::private_dir(dir.as_raw_fd(), OsStr::new(STATE), false);
        let bytes = state.and_then(|state| {
            Ok(fs::read(
                state.as_raw_fd(),
                OsStr::new(POLICY),
                MARKER_SIZE,
            )?)
        });
        let policy = match bytes {
            Ok(bytes) => serde_json::from_slice::<Self>(&bytes)?,
            Err(e) if fs::missing(&e) => fallback.clone(),
            Err(e) => return Err(e),
        };
        policy.validate()?;
        Ok(policy)
    }

    pub(crate) fn tombstone_ttl(&self) -> u32 {
        if self.automatic && self.allow_request_replay {
            self.tombstone_days
        } else {
            0
        }
    }

    fn pressure_deficit(&self, disk: &Disk) -> u64 {
        let percentage =
            (u128::from(disk.total_bytes) * u128::from(self.pressure_percent)).div_ceil(100) as u64;
        let minimum = (u64::from(self.pressure_gib) * GIB).max(percentage);
        minimum.saturating_sub(disk.available_bytes)
    }

    fn pressure(&self, disk: &Disk) -> bool {
        self.pressure_deficit(disk) > 0
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Management {
    pub(super) adopted_at: Option<u64>,
    pub(super) pinned: bool,
    scope: Option<String>,
    identity: (u64, u64),
}

pub(super) fn management(fd: RawFd) -> Result<Option<Management>> {
    let bytes = match fs::read(fd, OsStr::new(MARKER), MARKER_SIZE) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let marker: Management = serde_json::from_slice(&bytes)?;
    ensure!(
        marker.identity == fs::identity(&fs::stat_fd(fd)?),
        "invalid storage management marker"
    );
    Ok(Some(marker))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Args {
    path: Option<PathBuf>,
    id: Option<Uuid>,
    confirm: Option<String>,
    pinned: Option<bool>,
    policy: Option<Value>,
    offset: usize,
    limit: Option<usize>,
    before: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentClean {
    path: PathBuf,
    scratch_owner: Uuid,
    confirm: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct Caller<'a> {
    pub profile: Option<&'a str>,
    pub actor: &'a str,
}

pub(crate) fn supported(kind: &str) -> bool {
    matches!(
        kind,
        "storage.clean"
            | AGENT_CLEAN
            | "storage.adopt"
            | "storage.release"
            | "storage.pin"
            | "storage.trash.list"
            | "storage.trash.restore"
            | "storage.trash.purge"
            | "storage.audit"
            | "storage.policy"
    )
}

pub(crate) fn mutates(kind: &str, args: &Value) -> bool {
    match kind {
        "storage.clean" | "storage.trash.purge" | AGENT_CLEAN => !args["confirm"].is_null(),
        "storage.policy" => !args["policy"].is_null(),
        "storage.audit" | "storage.trash.list" => false,
        _ => true,
    }
}

fn visible(root: &Root, caller: Caller<'_>) -> bool {
    caller
        .profile
        .is_none_or(|p| root.profiles.is_empty() || root.profiles.contains(p))
}

fn scope_visible(scope: Option<&str>, caller: Caller<'_>) -> bool {
    caller.profile.is_none_or(|p| scope == Some(p))
}

fn root_scope(root: &Root) -> Option<&str> {
    if root.profiles.len() == 1 {
        root.profiles.first().map(String::as_str)
    } else {
        None
    }
}

fn scratch_scope<'a>(root: &'a Root, path: &Path) -> Option<&'a str> {
    path.strip_prefix(&root.path)
        .ok()?
        .iter()
        .nth(2)
        .and_then(OsStr::to_str)
        .and_then(|namespace| root.namespaces.get(namespace))
        .map(String::as_str)
}

fn archive_protected(root: &Root, path: &Path) -> bool {
    root.role == Role::DesktopData
        && path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.eq_ignore_ascii_case("GUL-130"))
}

fn age(now: u64, since: u64, days: u32) -> bool {
    days != 0 && now.saturating_sub(since) > u64::from(days) * DAY
}

fn overlap(path: &Path, active: &[PathBuf]) -> bool {
    active
        .iter()
        .any(|p| p.starts_with(path) || path.starts_with(p))
}

fn archive(root: &Root, path: &Path) -> bool {
    root.role == Role::DesktopData && path.parent() == Some(root.path.join("recovered").as_path())
}

fn scratch(root: &Root, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(&root.path) else {
        return false;
    };
    let parts: Vec<_> = relative.iter().map(OsStr::to_str).collect();
    matches!(
        (root.role, parts.as_slice()),
        (
            Role::ServerWork,
            [Some(".macrun"), Some("scratch"), Some(_)]
        ) | (
            Role::WorkerWork,
            [Some(".macrun"), Some("w"), Some(_), Some(_)]
        )
    )
}

fn adoptable(root: &Root, path: &Path) -> bool {
    matches!(
        root.role,
        Role::WorkerWork | Role::ServerWork | Role::External
    ) && path.parent() == Some(root.path.as_path())
        && path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| !matches!(name, ".macrun" | STATE | trash::TRASH))
}

fn scratch_marker(fd: RawFd, path: &Path) -> Result<Value> {
    let marker: Value = serde_json::from_slice(&fs::read(
        fd,
        OsStr::new(crate::server_work::MARKER),
        MARKER_SIZE,
    )?)?;
    ensure!(
        marker["kind"] == "scratch"
            && marker["id"].as_str() == path.file_name().and_then(OsStr::to_str)
            && marker["created_at"].as_u64().is_some()
            && marker.get("keep").is_none_or(Value::is_boolean),
        "invalid workspace marker"
    );
    Ok(marker)
}

#[derive(Serialize)]
struct Row<'a> {
    path: &'a str,
    root: &'a Path,
    kind: Kind,
    bytes: u64,
    rule: &'static str,
    protected: bool,
    state: &'static str,
    confirm: Option<String>,
}

struct Evaluation {
    rule: &'static str,
    state: &'static str,
    protected: bool,
}

impl Evaluation {
    fn protected(rule: &'static str) -> Self {
        Self {
            rule,
            state: "protected",
            protected: true,
        }
    }

    fn eligible(rule: &'static str) -> Self {
        Self {
            rule,
            state: "eligible",
            protected: false,
        }
    }

    fn pending() -> Self {
        Self {
            rule: "keep_notice",
            state: "pending_reclaim",
            protected: true,
        }
    }
}

fn evaluate(
    root: &Root,
    entry: &Entry,
    policy: &Policy,
    time: u64,
    pressure: bool,
    manual: bool,
) -> Evaluation {
    let path = Path::new(&entry.path);
    if entry.state == State::Active {
        return Evaluation::protected("in_use");
    }
    if !entry.complete {
        return Evaluation::protected("incomplete_scan");
    }
    if entry.protection.invalid_management {
        return Evaluation::protected("invalid_management_marker");
    }
    if entry
        .protection
        .management
        .as_ref()
        .is_some_and(|m| m.pinned)
    {
        return Evaluation::protected("pinned");
    }
    if archive_protected(root, path) && !manual {
        return Evaluation::protected("historical_archive");
    }
    let Some(modified) = entry.newest_mtime else {
        return Evaluation::protected("unknown_idle_time");
    };
    if let Some(marker) = &entry.marker
        && scratch(root, path)
    {
        let since = modified.max(marker.created_at);
        if marker.keep {
            if age(time, since, policy.keep_expiry_days) {
                return Evaluation::eligible("keep_expired");
            }
            if age(time, since, policy.keep_notice_days) {
                return Evaluation::pending();
            }
            return Evaluation::protected("kept_workspace");
        }
        if time.saturating_sub(since) > crate::server_work::SCRATCH_RETENTION_MS {
            return Evaluation::eligible("scratch_expired");
        }
        if pressure && time.saturating_sub(since) > 3_600_000 {
            return Evaluation::eligible("disk_pressure");
        }
        return Evaluation::protected("scratch_retention");
    }
    if archive(root, path) {
        let Some(adopted) = entry
            .protection
            .management
            .as_ref()
            .and_then(|m| m.adopted_at)
        else {
            return Evaluation::protected("archive_ownership_unverified");
        };
        if manual {
            return Evaluation::eligible("manual_archive");
        }
        if age(time, modified.max(adopted), policy.archive_days) {
            return Evaluation::eligible("archive_expired");
        }
        if pressure && time.saturating_sub(modified.max(adopted)) > 3_600_000 {
            return Evaluation::eligible("disk_pressure");
        }
        return Evaluation::protected("archive_retention");
    }
    if matches!(entry.kind, Kind::MirrorState) && root.role == Role::WorkerData {
        if !entry.protection.orphan_mirror {
            return Evaluation::protected("mirror_referenced_or_unverified");
        }
        if age(time, modified, policy.mirror_days) {
            return Evaluation::eligible("orphan_mirror_expired");
        }
        return Evaluation::protected("mirror_retention");
    }
    if let Some(adopted) = entry
        .protection
        .management
        .as_ref()
        .and_then(|m| m.adopted_at)
        && adoptable(root, path)
    {
        if manual {
            return Evaluation::eligible("manual_adopted");
        }
        if age(time, modified.max(adopted), policy.adopted_days) {
            return Evaluation::eligible("adopted_expired");
        }
        if pressure && time.saturating_sub(modified.max(adopted)) > 3_600_000 {
            return Evaluation::eligible("disk_pressure");
        }
        return Evaluation::protected("adopted_retention");
    }
    match entry.kind {
        Kind::Task | Kind::ExecutionSnapshot => Evaluation::protected("task_retention_policy"),
        Kind::MirrorState => Evaluation::protected("mirror_reference_unverified"),
        Kind::Tombstone => Evaluation::protected("deduplication_policy"),
        _ => Evaluation::protected("unmanaged"),
    }
}

#[derive(Default, Debug, Deserialize, Serialize)]
pub(super) struct Protection {
    pub(super) identity: Option<(u64, u64)>,
    pub(super) invalid_management: bool,
    #[serde(default)]
    pub(super) orphan_mirror: bool,
    pub(super) management: Option<Management>,
}

pub(super) fn orphan_mirror(fd: RawFd, path: &Path) -> Result<PathBuf> {
    let source: PathBuf =
        serde_json::from_slice(&fs::read(fd, OsStr::new(MIRROR_OWNER), MARKER_SIZE)?)?;
    ensure!(trash::safe_absolute(&source), "invalid mirror owner path");
    let owner = source.to_str().context("invalid mirror owner path")?;
    ensure!(
        path.file_name().and_then(OsStr::to_str)
            == Some(blake3::hash(owner.as_bytes()).to_hex().as_str()),
        "mirror ownership mismatch"
    );
    ensure!(
        matches!(fs::stat_at(fd, OsStr::new("sync_incomplete.json")), Err(e) if e.kind() == io::ErrorKind::NotFound),
        "mirror has an incomplete sync"
    );
    // An inaccessible root or one replaced by a symlink is ambiguous.
    ensure!(
        matches!(fs::open_root(&source), Err(e) if e.kind() == io::ErrorKind::NotFound),
        "mirror still has a source or its source is inaccessible"
    );
    Ok(source)
}

pub(crate) fn record_mirror_source(state: &Path, source: &Path) -> Result<()> {
    if state.file_name().and_then(OsStr::to_str) == Some("mirror") {
        // Embedded scratch mirror state is retired with its workspace.
        return Ok(());
    }
    ensure!(
        trash::safe_absolute(source),
        "mirror source must be absolute"
    );
    ensure!(
        state.file_name().and_then(OsStr::to_str)
            == source
                .to_str()
                .map(|path| blake3::hash(path.as_bytes()).to_hex())
                .as_ref()
                .map(|hash| hash.as_str()),
        "mirror state path mismatch"
    );
    let dir = fs::open_root(&std::path::absolute(state)?)?;
    let fd = dir.as_raw_fd();
    match fs::read(fd, OsStr::new(MIRROR_OWNER), MARKER_SIZE) {
        Ok(bytes) => {
            ensure!(
                serde_json::from_slice::<PathBuf>(&bytes)? == source,
                "mirror owner changed"
            );
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::write_json(fd, OsStr::new(MIRROR_OWNER), &source, false)
        }
        Err(error) => Err(error.into()),
    }
}

fn confirmation(entry: &Entry, rule: &str) -> String {
    let preview = json!([
        entry.path,
        entry.protection.identity,
        entry.created_at,
        entry.newest_mtime,
        rule,
        entry.scope
    ]);
    blake3::hash(preview.to_string().as_bytes())
        .to_hex()
        .to_string()
}

impl Inventory {
    pub(crate) fn effective_policy(&self) -> Result<Policy> {
        Policy::read(&self.cache, &self.defaults)
    }

    pub(crate) fn lifecycle(
        &self,
        kind: &str,
        args: Value,
        caller: Caller<'_>,
        protected: &[PathBuf],
    ) -> Result<Value> {
        if kind == AGENT_CLEAN {
            let _guard = self.lifecycle.lock().unwrap();
            return self.clean_agent_scratch(serde_json::from_value(args)?, caller, protected);
        }
        let args: Args = serde_json::from_value(args)?;
        ensure!(
            args.limit.is_none_or(|limit| (1..=PAGE).contains(&limit)),
            "storage limit must be between 1 and 100"
        );
        if let Some(path) = &args.path {
            ensure!(
                trash::safe_absolute(path) && path.to_str().is_some(),
                "absolute UTF-8 path without traversal required"
            );
        }
        let _guard = self.lifecycle.lock().unwrap();
        match kind {
            "storage.policy" => self.policy_operation(args.policy, caller),
            "storage.audit" => self.audit_list(
                caller,
                args.path.as_deref(),
                args.before.unwrap_or(i64::MAX),
                args.limit.unwrap_or(PAGE),
            ),
            "storage.trash.list" => {
                self.trash_list(caller, args.offset, args.limit.unwrap_or(PAGE))
            }
            "storage.trash.restore" => self.trash_operation(args, caller, true),
            "storage.trash.purge" => self.trash_operation(args, caller, false),
            "storage.clean" => self.clean(args, caller, protected),
            "storage.adopt" | "storage.release" | "storage.pin" => {
                self.mark(kind, args, caller, protected)
            }
            _ => bail!("unknown storage operation"),
        }
    }

    fn clean_agent_scratch(
        &self,
        args: AgentClean,
        caller: Caller<'_>,
        protected: &[PathBuf],
    ) -> Result<Value> {
        ensure!(
            trash::safe_absolute(&args.path) && args.path.to_str().is_some(),
            "absolute UTF-8 path without traversal required"
        );
        let (root, path) = self
            .roots
            .iter()
            .filter(|root| visible(root, caller))
            .find_map(|root| {
                if scratch(root, &args.path) {
                    return Some((root, args.path.as_path()));
                }
                let parent = args.path.parent()?;
                (root.role == Role::WorkerWork
                    && args.path.file_name() == Some(OsStr::new("work"))
                    && scratch(root, parent))
                .then_some((root, parent))
            })
            .context("path is outside managed scratch storage")?;
        let scope = scratch_scope(root, path);
        ensure!(
            scope_visible(scope, caller),
            "scratch belongs to another worker profile"
        );
        ensure!(
            !self.roots.iter().any(|r| r.path.starts_with(path)),
            "scratch contains a configured storage root"
        );
        ensure!(!overlap(path, protected), "scratch is in use");
        let _lease = Lease::for_cleanup(&[path.to_owned()])?;
        let locked = Locked::open(path, true)?;
        let fd = locked.file.as_raw_fd();
        let marker =
            scratch_marker(fd, path).context("scratch ownership marker is missing or invalid")?;
        let identity = fs::identity(&locked.stat);
        let owner_marker = crate::server_work::owner_marker(
            args.scratch_owner,
            identity,
            marker["id"].as_str().context("invalid scratch id")?,
            marker["created_at"]
                .as_u64()
                .context("invalid scratch timestamp")?,
        );
        ensure!(
            marker["agent_owner"] == owner_marker,
            "scratch was not created by this MCP session"
        );
        ensure!(
            !management(fd)?.is_some_and(|marker| marker.pinned),
            "scratch is pinned"
        );
        let measured = locked.measure()?;
        let rule = "agent_scratch";
        let preview = json!([
            path,
            identity,
            measured.modified,
            measured.bytes,
            marker,
            rule
        ]);
        let confirm = blake3::hash(preview.to_string().as_bytes())
            .to_hex()
            .to_string();
        let Some(expected) = args.confirm else {
            return Ok(json!({
                "dry_run":true,"path":path,"bytes":measured.bytes,"rule":rule,"confirm":confirm,
            }));
        };
        ensure!(expected == confirm, "scratch changed since the preview");
        let audit = Audit::open(&self.cache, true)?;
        let item = trash::move_locked(
            &root.path,
            path,
            &locked,
            Event {
                actor: "mcp",
                scope,
                action: "trash",
                path: Some(path),
                rule,
                bytes: measured.bytes,
            },
            &audit,
            None,
        )?;
        self.invalidate();
        Ok(json!({"dry_run":false,"item":item}))
    }

    fn policy_operation(&self, update: Option<Value>, caller: Caller<'_>) -> Result<Value> {
        let current = Policy::read(&self.cache, &self.defaults)?;
        let mut policy = serde_json::to_value(current)?;
        if let Some(update) = update {
            ensure!(
                caller.profile.is_none(),
                "policy changes require machine-local control"
            );
            for (key, value) in update.as_object().context("policy must be an object")? {
                policy[key] = value.clone();
            }
            let validated: Policy = serde_json::from_value(policy.clone())?;
            validated.validate()?;
            let audit = Audit::open(&self.cache, true)?;
            audit.record(
                Event {
                    actor: caller.actor,
                    scope: None,
                    action: "policy",
                    path: None,
                    rule: "policy_update",
                    bytes: 0,
                },
                || {
                    let dir = fs::open_root(&self.cache)?;
                    let state = fs::private_dir(dir.as_raw_fd(), OsStr::new(STATE), true)?;
                    fs::write_json(state.as_raw_fd(), OsStr::new(POLICY), &validated, true)
                },
            )?;
            super::logs::update(self.role, validated);
            self.invalidate();
        }
        let effective: Policy = serde_json::from_value(policy.clone())?;
        Ok(json!({
            "policy":policy, "watch_roots":self.roots.iter().filter(|r| r.role == Role::External && visible(r, caller)).map(|r| &r.path).collect::<Vec<_>>(),
            "effective_tombstone_days":effective.tombstone_ttl(),
            "tombstone_warning":"After expiration the same request can execute again.",
        }))
    }

    fn audit_list(
        &self,
        caller: Caller<'_>,
        requested_root: Option<&Path>,
        before: i64,
        limit: usize,
    ) -> Result<Value> {
        let root = requested_root.unwrap_or(&self.cache);
        let scoped_separate_data_root = root != self.cache
            && self.roots.iter().any(|r| {
                r.path == root
                    && r.role == Role::WorkerData
                    && root_scope(r) == caller.profile
                    && caller.profile.is_some()
            });
        ensure!(
            root == self.cache
                || scoped_separate_data_root
                || caller.profile.is_none() && self.roots.iter().any(|r| r.path == root),
            "unknown or inaccessible audit root"
        );
        let scope = if scoped_separate_data_root {
            None
        } else {
            caller.profile
        };
        let mut entries = match Audit::open(root, false) {
            Ok(audit) => audit.list(scope, before, limit + 1)?,
            Err(error) if fs::missing(&error) => Vec::new(),
            Err(error) => return Err(error),
        };
        let more = entries.len() > limit;
        entries.truncate(limit);
        let next = more
            .then(|| entries.last().map(|row| row["id"].clone()))
            .flatten();
        Ok(json!({"entries":entries, "root":root,"next_before":next,
            "roots":self.roots.iter().filter(|r| visible(r, caller) && (caller.profile.is_none() || r.role == Role::WorkerData)).map(|r| &r.path).collect::<Vec<_>>()}))
    }

    fn trash_items(&self, caller: Caller<'_>) -> (Vec<trash::Item>, Vec<Value>) {
        let mut items = Vec::new();
        let mut errors = Vec::new();
        for root in self.roots.iter().filter(|r| visible(r, caller)) {
            match trash::list(&root.path) {
                Ok(found) => items.extend(found.into_iter().filter_map(|mut item| {
                    let scope = if scratch(root, &item.path) {
                        scratch_scope(root, &item.path)
                    } else {
                        item.scope.as_deref().or_else(|| root_scope(root))
                    };
                    if !scope_visible(scope, caller) {
                        return None;
                    }
                    item.scope = scope.map(str::to_owned);
                    Some(item)
                })),
                Err(error) => errors.push(json!({"root":root.path, "error":error.to_string()})),
            }
        }
        items.sort_unstable_by_key(|item| (item.moved_at, item.id));
        (items, errors)
    }

    fn trash_list(&self, caller: Caller<'_>, offset: usize, limit: usize) -> Result<Value> {
        let (items, errors) = self.trash_items(caller);
        let next = offset.saturating_add(limit);
        Ok(json!({
            "items": items.iter().skip(offset).take(limit).collect::<Vec<_>>(),
            "next_offset": (next < items.len()).then_some(next),
            "errors":errors,
        }))
    }

    fn trash_operation(&self, args: Args, caller: Caller<'_>, restore: bool) -> Result<Value> {
        let (items, _) = self.trash_items(caller);
        if !restore && args.confirm.is_none() {
            let selected: Vec<_> = items
                .iter()
                .filter(|item| args.id.is_none_or(|id| id == item.id))
                .skip(args.offset)
                .take(args.limit.unwrap_or(PAGE))
                .collect();
            return Ok(json!({"dry_run":true,"items":selected}));
        }
        let id = args.id.context("trash entry id is required")?;
        let item = items
            .iter()
            .find(|item| item.id == id)
            .context("unknown trash entry")?;
        if !restore {
            ensure!(
                args.confirm.as_deref() == Some(id.to_string().as_str()),
                "confirm with the previewed trash id"
            );
        }
        let audit = Audit::open(&self.cache, true)?;
        trash::mutate(
            item,
            &audit,
            caller.actor,
            if restore {
                "restore_original"
            } else {
                "manual_purge"
            },
            restore,
        )?;
        self.invalidate();
        Ok(json!({"id":id,"path":item.path,"result":if restore {"restored"} else {"purged"}}))
    }

    fn containing_root(&self, path: &Path) -> Option<&Root> {
        self.roots
            .iter()
            .filter(|root| path.starts_with(&root.path))
            .max_by_key(|root| root.path.components().count())
    }

    fn mark(
        &self,
        kind: &str,
        args: Args,
        caller: Caller<'_>,
        protected: &[PathBuf],
    ) -> Result<Value> {
        let path = args.path.context("storage path is required")?;
        let root = self
            .containing_root(&path)
            .context("path is outside configured storage roots")?;
        ensure!(
            visible(root, caller),
            "path is outside the connection's storage roots"
        );
        let built_in = scratch(root, &path) || archive(root, &path);
        ensure!(
            built_in || adoptable(root, &path),
            "path is not an eligible storage entry"
        );
        ensure!(
            !self.roots.iter().any(|r| r.path.starts_with(&path)),
            "path contains a configured storage root"
        );
        ensure!(!overlap(&path, protected), "storage entry is in use");
        let _lease = Lease::for_cleanup(std::slice::from_ref(&path))?;
        let locked = Locked::open(&path, true)?;
        let fd = locked.file.as_raw_fd();
        let mut marker = management(fd)?.unwrap_or(Management {
            adopted_at: None,
            pinned: false,
            scope: None,
            identity: fs::identity(&locked.stat),
        });
        let scope = if scratch(root, &path) {
            scratch_scope(root, &path)
        } else {
            marker.scope.as_deref().or_else(|| root_scope(root))
        };
        ensure!(
            scope_visible(scope, caller),
            "storage entry belongs to another scope"
        );
        let scope = scope.map(str::to_owned);
        let mut scratch = if scratch(root, &path) {
            Some(scratch_marker(fd, &path)?)
        } else {
            None
        };
        let audit = Audit::open(&self.cache, true)?;
        audit.record(
            Event {
                actor: caller.actor,
                scope: scope.as_deref(),
                action: kind,
                path: Some(&path),
                rule: "explicit_management",
                bytes: 0,
            },
            || match kind {
                "storage.adopt" => {
                    ensure!(scratch.is_none(), "entry is already managed");
                    locked.measure()?;
                    marker.adopted_at.get_or_insert_with(now);
                    marker.scope = scope.clone();
                    fs::write_json(fd, OsStr::new(MARKER), &marker, true)
                }
                "storage.release" => {
                    if let Some(scratch) = scratch.as_mut() {
                        scratch["keep"] = json!(false);
                        fs::write_json(fd, OsStr::new(crate::server_work::MARKER), scratch, true)?;
                    } else {
                        ensure!(marker.adopted_at.is_some(), "entry was not adopted");
                        fs::unlink(fd, OsStr::new(MARKER), false)?;
                        fs::sync(fd)?;
                    }
                    Ok(())
                }
                "storage.pin" => {
                    ensure!(
                        built_in || marker.adopted_at.is_some(),
                        "entry is unmanaged"
                    );
                    marker.pinned = args.pinned.context("pinned must be true or false")?;
                    marker.scope = scope.clone();
                    fs::write_json(fd, OsStr::new(MARKER), &marker, true)
                }
                _ => unreachable!(),
            },
        )?;
        self.invalidate();
        Ok(json!({"path":path,"operation":kind,"result":"succeeded"}))
    }

    fn clean(&self, args: Args, caller: Caller<'_>, protected: &[PathBuf]) -> Result<Value> {
        let policy = Policy::read(&self.cache, &self.defaults)?;
        let index = self
            .index
            .read()
            .unwrap()
            .clone()
            .context("storage index unavailable; run storage scan")?;
        let time = now();
        let mut rows = Vec::new();
        let mut matched = 0;
        let limit = args.limit.unwrap_or(PAGE);
        for indexed in &index.roots {
            let root = &indexed.root;
            if !visible(root, caller) {
                continue;
            }
            for entry in &indexed.entries {
                let path = Path::new(&entry.path);
                let scope = entry.scope.as_deref().or_else(|| root_scope(root));
                if !scope_visible(scope, caller) || args.path.as_deref().is_some_and(|p| p != path)
                {
                    continue;
                }
                matched += 1;
                if matched <= args.offset {
                    continue;
                }
                if rows.len() >= limit {
                    continue;
                }
                let mut evaluation = evaluate(root, entry, &policy, time, false, true);
                let worker_task = root.role == Role::WorkerData
                    && matches!(entry.kind, Kind::Task)
                    && path.parent() == Some(root.path.join("tasks").as_path());
                if worker_task && entry.state == State::Idle && entry.complete && entry.cleanable {
                    evaluation = Evaluation::eligible("explicit_task");
                }
                if overlap(path, protected) || overlap(path, &crate::workspace::active_paths()) {
                    evaluation = Evaluation::protected("in_use");
                }
                if !evaluation.protected
                    && let Err(error) = Locked::open(path, true)
                {
                    evaluation = Evaluation::protected(if error.to_string().contains("lock") {
                        "in_use"
                    } else {
                        "unavailable"
                    });
                }
                let confirm = (!evaluation.protected).then(|| confirmation(entry, evaluation.rule));
                if let Some(expected) = &args.confirm {
                    ensure!(
                        args.path.is_some(),
                        "confirmed clean requires an exact path"
                    );
                    ensure!(
                        confirm.as_ref() == Some(expected),
                        "entry is protected or the preview has changed"
                    );
                    let item = if worker_task {
                        let id = path
                            .file_name()
                            .and_then(OsStr::to_str)
                            .context("invalid task id")?;
                        let identity = entry
                            .protection
                            .identity
                            .context("task identity unavailable")?;
                        crate::retention::delete_task_with_actor(
                            &root.path,
                            id,
                            false,
                            caller.actor,
                            scope,
                            Some(identity),
                        )?
                    } else {
                        self.move_entry(
                            root,
                            entry,
                            &policy,
                            caller,
                            protected,
                            evaluation.rule,
                            true,
                        )?
                    };
                    self.invalidate();
                    return Ok(json!({"dry_run":false,"item":item}));
                }
                rows.push(Row {
                    path: &entry.path,
                    root: &root.path,
                    kind: entry.kind,
                    bytes: entry.usage.physical_bytes,
                    rule: evaluation.rule,
                    protected: evaluation.protected,
                    state: evaluation.state,
                    confirm,
                });
            }
        }
        ensure!(
            args.confirm.is_none(),
            "entry is no longer present in the index"
        );
        let next = args.offset.saturating_add(limit);
        Ok(json!({"dry_run":true,"items":rows,"next_offset":(next < matched).then_some(next)}))
    }

    #[allow(clippy::too_many_arguments)]
    fn move_entry(
        &self,
        root: &Root,
        entry: &Entry,
        policy: &Policy,
        caller: Caller<'_>,
        protected: &[PathBuf],
        rule: &str,
        manual: bool,
    ) -> Result<trash::Item> {
        let path = Path::new(&entry.path);
        ensure!(
            !self.roots.iter().any(|r| r.path.starts_with(path)),
            "entry contains a configured storage root"
        );
        ensure!(
            !overlap(path, protected),
            "entry has active or unresolved task use"
        );
        let _lease = Lease::for_cleanup(&[path.to_owned()])?;
        let locked = Locked::open(path, true)?;
        ensure!(
            entry.protection.identity == Some(fs::identity(&locked.stat)),
            "entry was replaced since the preview"
        );
        let fd = locked.file.as_raw_fd();
        let marker = management(fd)?;
        ensure!(
            !marker.as_ref().is_some_and(|m| m.pinned),
            "entry is pinned"
        );
        let measured = locked.measure()?;
        ensure!(
            entry
                .newest_mtime
                .is_some_and(|mtime| measured.modified <= mtime),
            "entry changed since the preview"
        );
        let _mirror_lease = if rule == "orphan_mirror_expired" {
            let source = orphan_mirror(fd, path)?;
            let lease = Lease::for_cleanup(&[source])?;
            orphan_mirror(fd, path)?;
            Some(lease)
        } else {
            None
        };
        if rule == "orphan_mirror_expired" {
            ensure!(
                root.role == Role::WorkerData && age(now(), measured.modified, policy.mirror_days),
                "mirror is still within retention"
            );
        } else if let Some(indexed_marker) = &entry.marker {
            let current = scratch_marker(fd, path)?;
            ensure!(
                current["keep"].as_bool().unwrap_or(false) == indexed_marker.keep
                    && current["created_at"].as_u64() == Some(indexed_marker.created_at),
                "workspace marker changed"
            );
        } else if adoptable(root, path) {
            ensure!(
                marker.as_ref().is_some_and(|m| m.adopted_at.is_some()),
                "entry is unmanaged"
            );
        } else {
            ensure!(
                archive(root, path)
                    && marker.as_ref().is_some_and(|m| m.adopted_at.is_some())
                    && (manual || !archive_protected(root, path)),
                "archive is protected"
            );
        }
        let scope = if scratch(root, path) {
            scratch_scope(root, path)
        } else {
            marker
                .as_ref()
                .and_then(|marker| marker.scope.as_deref())
                .or_else(|| root_scope(root))
        };
        ensure!(
            scope_visible(scope, caller),
            "storage entry belongs to another scope"
        );
        if rule == "disk_pressure" {
            let root_fd = fs::open_root(&root.path)?;
            let (total_bytes, available_bytes) = fs::disk(root_fd.as_raw_fd())?;
            ensure!(
                policy.pressure(&Disk {
                    total_bytes,
                    available_bytes
                }),
                "disk pressure has cleared"
            );
        }
        let audit = Audit::open(&self.cache, true)?;
        trash::move_locked(
            &root.path,
            path,
            &locked,
            Event {
                actor: caller.actor,
                scope,
                action: "trash",
                path: Some(path),
                rule,
                bytes: measured.bytes,
            },
            &audit,
            None,
        )
    }

    pub(crate) fn maintain(&self, protected: &[PathBuf]) -> Result<()> {
        let _guard = self.lifecycle.lock().unwrap();
        let policy = Policy::read(&self.cache, &self.defaults)?;
        if !policy.automatic {
            return Ok(());
        }
        let caller = Caller {
            profile: None,
            actor: "automatic",
        };
        let time = now();
        let mut changed = false;
        let mut staged = std::collections::BTreeMap::<u64, u64>::new();
        let (items, _) = self.trash_items(caller);
        for item in &items {
            if let Ok(fd) = fs::open_root(&item.root)
                && let Ok(stat) = fs::stat_fd(fd.as_raw_fd())
            {
                let bytes = staged.entry(fs::identity(&stat).0).or_default();
                *bytes = bytes.saturating_add(item.bytes);
            }
        }
        for item in items
            .iter()
            .filter(|i| age(time, i.moved_at, policy.trash_days))
            .take(16)
        {
            let audit = Audit::open(&self.cache, true)?;
            match trash::mutate(item, &audit, caller.actor, "trash_expired", false) {
                Ok(()) => changed = true,
                Err(error) => crate::logging::event(
                    self.role,
                    "storage_purge_failed",
                    json!({"id":item.id,"error":error.to_string()}),
                ),
            }
        }
        let Some(index) = self.index.read().unwrap().clone() else {
            return Ok(());
        };
        let mut candidates = Vec::new();
        let mut waiting = Vec::new();
        let mut pressure_now = false;
        let mut unmanaged = Vec::new();
        let mut remaining = std::collections::BTreeMap::new();
        for indexed in &index.roots {
            let root = &indexed.root;
            let Ok((device, disk)) = fs::open_root(&root.path).and_then(|fd| {
                let device = fs::identity(&fs::stat_fd(fd.as_raw_fd())?).0;
                let (total_bytes, available_bytes) = fs::disk(fd.as_raw_fd())?;
                Ok((
                    device,
                    Disk {
                        total_bytes,
                        available_bytes,
                    },
                ))
            }) else {
                continue;
            };
            let deficit = policy.pressure_deficit(&disk);
            let pressure = deficit > 0;
            pressure_now |= pressure;
            remaining.entry(device).or_insert_with(|| {
                deficit.saturating_sub(staged.get(&device).copied().unwrap_or(0))
            });
            for entry in &indexed.entries {
                let evaluation = evaluate(root, entry, &policy, time, pressure, false);
                if evaluation.state == "pending_reclaim" {
                    waiting.push(&entry.path);
                } else if !evaluation.protected {
                    candidates.push((root, entry, evaluation.rule, device));
                } else if pressure
                    && matches!(entry.category, Category::Unmanaged | Category::External)
                    && unmanaged.len() < 20
                {
                    unmanaged.push(json!({"path":entry.path,"bytes":entry.usage.physical_bytes}));
                }
            }
        }
        self.notice(time, pressure_now, &waiting, &unmanaged);
        candidates.sort_by_key(|(_, entry, _, _)| (entry.newest_mtime, &entry.path));
        let mut attempted = 0;
        for (root, entry, rule, device) in candidates {
            let budget = remaining.get_mut(&device).unwrap();
            if rule == "disk_pressure" && *budget == 0 {
                continue;
            }
            if attempted == 16 {
                break;
            }
            attempted += 1;
            match self.move_entry(root, entry, &policy, caller, protected, rule, false) {
                Ok(item) => {
                    *budget = budget.saturating_sub(item.bytes);
                    changed = true;
                }
                Err(error) => crate::logging::event(
                    self.role,
                    "storage_cleanup_skipped",
                    json!({"rule":rule,"reason":error.to_string()}),
                ),
            }
        }
        if changed {
            self.invalidate();
        }
        Ok(())
    }

    fn notice(&self, time: u64, pressure: bool, waiting: &[&String], unmanaged: &[Value]) {
        let mut state = self.notices.lock().unwrap();
        if state.0 != pressure || pressure && time.saturating_sub(state.1) >= DAY {
            crate::logging::event(
                self.role,
                "storage_disk_pressure",
                json!({"active":pressure,"unmanaged_candidates":unmanaged}),
            );
            state.0 = pressure;
            state.1 = time;
        }
        if !waiting.is_empty() && (state.2 == 0 || time.saturating_sub(state.2) >= DAY) {
            crate::logging::event(
                self.role,
                "storage_pending_reclaim",
                json!({"count":waiting.len(),"paths":waiting.iter().take(20).collect::<Vec<_>>()}),
            );
            state.2 = time;
        }
    }
}

fn report_evaluation(root: &Root, entry: &Entry, policy: &Policy, time: u64) -> Option<Evaluation> {
    (entry.marker.is_some()
        || archive(root, Path::new(&entry.path))
        || entry.protection.management.is_some()
        || matches!(entry.kind, Kind::MirrorState))
    .then(|| evaluate(root, entry, policy, time, false, false))
}

// Match the Desktop estimate without materializing every entry as JSON.
pub(super) fn recoverable(root: &Root, entry: &Entry, policy: &Policy, time: u64) -> bool {
    matches!(entry.category, Category::Managed)
        && entry.complete
        && entry.state != State::Active
        && report_evaluation(root, entry, policy, time).map_or(entry.cleanable, |e| !e.protected)
}

pub(super) fn report_entry(root: &Root, entry: &Entry, policy: &Policy) -> Value {
    let mut value = json!(entry);
    value.as_object_mut().unwrap().remove("protection");
    if let Some(evaluation) = report_evaluation(root, entry, policy, now()) {
        value["cleanable"] = json!(!evaluation.protected);
        value["reason"] = json!(evaluation.rule);
        if evaluation.state == "pending_reclaim" {
            value["state"] = json!("pending_reclaim");
        }
        value["pinned"] = json!(
            entry
                .protection
                .management
                .as_ref()
                .is_some_and(|m| m.pinned)
        );
    }
    value
}

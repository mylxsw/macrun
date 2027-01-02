use super::*;
use std::{
    fs::{self as stdfs, File, Permissions},
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    time::Instant,
};

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

fn index(roots: Vec<Root>, cache: &Path, activity: Activity) -> scan::Scan {
    let mut scan = scan::Scan::new(roots, cache.to_owned());
    let stop = CancellationToken::new();
    while !scan.finished() {
        scan.advance(&activity, &stop, SLICE, SLICE_ENTRIES);
    }
    scan
}

fn root(path: &Path, role: Role) -> Root {
    Root::builtin(path.to_owned(), role, None).unwrap()
}

#[test]
fn empty_root_and_symlinks_never_traverse_targets() {
    let (_temp, path) = fixture();
    let work = path.join("work");
    let empty = work.join("empty");
    stdfs::create_dir_all(&empty).unwrap();
    let untouched = path.join("outside");
    stdfs::create_dir(&untouched).unwrap();
    stdfs::write(untouched.join("outside-secret-name"), vec![4; 32768]).unwrap();
    symlink(&untouched, work.join("link")).unwrap();
    symlink("..", empty.join("loop")).unwrap();
    symlink(&work, path.join("alias")).unwrap();

    let report = index(
        vec![
            root(&work, Role::WorkerWork),
            root(&path.join("alias"), Role::External),
            root(&path.join("alias/empty"), Role::External),
            root(&path.join("absent"), Role::External),
            root(&untouched.join("outside-secret-name"), Role::External),
        ],
        &path,
        Activity::default(),
    );
    let work = &report.results[0];
    assert_eq!(work.usage.file_count, 2);
    assert!(work.usage.logical_bytes < 1024);
    assert_eq!(work.entries.len(), 2);
    assert_eq!(work.errors, 0);
    assert!(work.disk.as_ref().unwrap().total_bytes > 0);
    assert_eq!(report.results[1].errors, 1);
    assert_eq!(report.results[2].errors, 1);
    assert!(report.results[3].missing);
    assert_eq!(report.results[4].errors, 1);
    let report = index(
        vec![root(&empty, Role::External)],
        &path,
        Activity::default(),
    );
    assert_eq!(report.results[0].usage.file_count, 1);
    stdfs::remove_file(empty.join("loop")).unwrap();
    let report = index(
        vec![root(&empty, Role::External)],
        &path,
        Activity::default(),
    );
    assert!(report.results[0].entries.is_empty());
    assert_eq!(report.results[0].usage.file_count, 0);
}

#[test]
fn scratch_markers_and_project_sources_fail_closed() {
    let (_temp, path) = fixture();
    let work = path.join("work");
    let reserved = work.join(".macrun/w/namespace");
    let valid = reserved.join("valid");
    let invalid = reserved.join("invalid");
    let linked = reserved.join("linked");
    let marker_fallback = reserved.join("fallback");
    for dir in [&valid, &invalid, &linked, &marker_fallback] {
        stdfs::create_dir_all(dir.join("work")).unwrap();
    }
    let project = work.join("source");
    stdfs::create_dir(&project).unwrap();
    stdfs::write(
        project.join("macrun.toml"),
        "remote_root = '.macrun/w/namespace/valid/work'",
    )
    .unwrap();
    stdfs::write(
        project.join(".macrun-project.json"),
        r#"{"project":"ignored-fallback"}"#,
    )
    .unwrap();
    let mark = |id: &str| json!({"kind":"scratch","id":id,"keep":true,"created_at":1500});
    stdfs::write(
        valid.join(crate::server_work::MARKER),
        mark("valid").to_string(),
    )
    .unwrap();
    stdfs::write(invalid.join(crate::server_work::MARKER), "[malformed").unwrap();
    stdfs::write(path.join("elsewhere"), mark("linked").to_string()).unwrap();
    symlink(
        path.join("elsewhere"),
        linked.join(crate::server_work::MARKER),
    )
    .unwrap();
    stdfs::write(
        marker_fallback.join(crate::server_work::MARKER),
        mark("fallback").to_string(),
    )
    .unwrap();
    stdfs::write(
        marker_fallback.join("work/.macrun-project.json"),
        r#"{"project":"from-marker"}"#,
    )
    .unwrap();

    let mut work_root = root(&work, Role::WorkerWork);
    work_root.register_namespace("namespace".to_owned(), "primary");
    let report = index(vec![work_root], &path, Activity::default());
    let entries = &report.results[0].entries;
    let row = |name: &Path| {
        entries
            .iter()
            .find(|e| e.path == name.to_str().unwrap())
            .unwrap()
    };
    assert_eq!(row(&valid).state, State::Held);
    assert_eq!(row(&valid).owner.as_deref(), Some("primary"));
    assert_eq!(row(&valid).project.as_deref(), Some("source"));
    assert!(!row(&valid).cleanable);
    assert_eq!(row(&valid).marker.as_ref().unwrap().created_at, 1500);
    assert_eq!(row(&project).project.as_deref(), Some("source"));
    assert_eq!(
        row(&marker_fallback).project.as_deref(),
        Some("from-marker")
    );
    for name in [&invalid, &linked] {
        assert_eq!(row(name).state, State::Unmanaged);
        assert!(!row(name).cleanable);
        assert_eq!(row(name).reason, "missing_or_invalid_workspace_marker");
    }
}

#[test]
fn permission_denied_marks_measurement_incomplete() {
    if unsafe { libc::geteuid() } == 0 {
        // Root bypasses normal mode-bit access checks.
        return;
    }
    let (_temp, path) = fixture();
    let denied = path.join("blocked");
    stdfs::create_dir(&denied).unwrap();
    stdfs::write(denied.join("private"), "data").unwrap();
    stdfs::set_permissions(&denied, Permissions::from_mode(0o000)).unwrap();
    let report = index(
        vec![root(&path, Role::WorkerWork)],
        &path,
        Activity::default(),
    );
    stdfs::set_permissions(&denied, Permissions::from_mode(0o700)).unwrap();
    let work = &report.results[0];
    assert_eq!(work.errors, 1);
    assert_eq!(work.usage.file_count, 0);
    assert!(!work.entries[0].complete);
    assert!(!work.entries[0].cleanable);
}

#[test]
fn allocated_bytes_match_du_for_sparse_files_and_hard_links() {
    use std::os::unix::fs::MetadataExt;
    let (_temp, path) = fixture();
    let work = path.join("work");
    let nested = work.join("project");
    stdfs::create_dir_all(&nested).unwrap();
    let filename = nested.join("sparse");
    let mut file = File::create(&filename).unwrap();
    file.write_all(b"data").unwrap();
    file.set_len(8 * 1024 * 1024).unwrap();
    stdfs::hard_link(&filename, work.join("hard-link")).unwrap();

    let scan = index(
        vec![root(&work, Role::WorkerWork)],
        &path,
        Activity::default(),
    );
    let actual = scan.results[0].usage;
    let expected = std::process::Command::new("du")
        .arg("-sk")
        .arg(work)
        .output()
        .unwrap();
    let kb = String::from_utf8(expected.stdout)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!(actual.physical_bytes.abs_diff(kb * 1024) < 1024);
    assert_eq!(actual.logical_bytes, file.metadata().unwrap().size());
    assert_eq!(actual.file_count, 1);
}

#[test]
fn scan_resumes_from_its_budget_and_keeps_the_last_good_index_on_cancel() {
    let (_temp, path) = fixture();
    let work = path.join("work");
    stdfs::create_dir_all(&work).unwrap();
    let roots = vec![root(&work, Role::WorkerWork)];
    let inventory = Inventory::new(path.clone(), roots.clone(), "test").unwrap();
    inventory
        .publish(index(roots.clone(), &path, Activity::default()), now())
        .unwrap();
    let initial = inventory.machine(&Query::default(), None);

    for i in 0..3200 {
        stdfs::write(work.join(format!("file-{i}")), "data").unwrap();
    }
    let start = Instant::now();
    let stop = CancellationToken::new();
    let mut scan = scan::Scan::new(roots.clone(), path.clone());
    scan.advance(&Activity::default(), &stop, Duration::ZERO, 20);
    assert_eq!(scan.visited, 0);
    scan.advance(&Activity::default(), &stop, SLICE, 20);
    assert!(scan.visited <= 20 && !scan.finished());
    assert!(start.elapsed() < Duration::from_secs(2));
    let visited = scan.visited;
    stop.cancel();
    scan.advance(&Activity::default(), &stop, SLICE, 20);
    assert_eq!(visited, scan.visited);
    assert_eq!(
        inventory.machine(&Query::default(), None)["index"]["indexed_at"],
        initial["index"]["indexed_at"]
    );

    let resumed = CancellationToken::new();
    while !scan.finished() {
        let previous = scan.visited;
        scan.advance(&Activity::default(), &resumed, SLICE, 20);
        assert!(scan.visited - previous <= 20);
    }
    inventory.publish(scan, now()).unwrap();
    let reopened = Inventory::new(path, roots, "test").unwrap();
    reopened.load().unwrap();
    assert_eq!(
        reopened.machine(&Query::default(), None)["roots"][0]["entry_count"],
        3200
    );
}

#[test]
fn root_boundaries_and_workspaces_in_use_are_reported_without_descending() {
    let (_temp, path) = fixture();
    let workspace = path.join("work");
    let scratch = workspace.join(".macrun/scratch/held");
    let other = workspace.join("separate-data");
    let running = workspace.join("building");
    for dir in [&scratch, &other, &running] {
        stdfs::create_dir_all(dir).unwrap();
        stdfs::write(
            dir.join("payload"),
            "should only be measured in the separate root",
        )
        .unwrap();
    }
    stdfs::write(
        scratch.join(crate::server_work::MARKER),
        json!({"kind":"scratch","id":"held","created_at":1}).to_string(),
    )
    .unwrap();
    let guard = File::open(&scratch).unwrap();
    fs2::FileExt::try_lock_shared(&guard).unwrap();
    let activity = Activity {
        paths: vec![running.join("output")],
        ..Default::default()
    };
    let scan = index(
        vec![
            root(&workspace, Role::ServerWork),
            root(&other, Role::ServerData),
        ],
        &path,
        activity,
    );
    assert_eq!(scan.results[0].usage.file_count, 0);
    assert_eq!(scan.results[0].skipped_active, 2);
    assert_eq!(scan.results[1].usage.file_count, 1);
    let held = scan.results[0]
        .entries
        .iter()
        .find(|e| e.path == scratch.to_str().unwrap())
        .unwrap();
    assert_eq!(held.state, State::Active);
    assert!(!held.complete);
    assert!(!held.cleanable);
}

#[test]
fn worker_reports_scope_private_roots_and_workspace_namespaces() {
    let (_temp, path) = fixture();
    let work = path.join("work");
    let primary_data = path.join("primary");
    let another_data = path.join("other");
    stdfs::create_dir_all(&primary_data).unwrap();
    stdfs::create_dir_all(&another_data).unwrap();
    let mut work_root = root(&work, Role::WorkerWork);
    for (namespace, profile) in [
        ("owner-a", "primary"),
        ("owner-b", "other"),
        ("retired", ""),
    ] {
        let dir = work.join(".macrun/w").join(namespace).join(namespace);
        stdfs::create_dir_all(&dir).unwrap();
        stdfs::write(
            dir.join(crate::server_work::MARKER),
            json!({"kind":"scratch","id":namespace,"created_at":1}).to_string(),
        )
        .unwrap();
        stdfs::write(dir.join("payload"), namespace).unwrap();
        if !profile.is_empty() {
            work_root.register_namespace(namespace.to_owned(), profile);
        }
    }
    let roots = vec![
        Root::builtin(primary_data, Role::WorkerData, Some("primary")).unwrap(),
        Root::builtin(another_data, Role::WorkerData, Some("other")).unwrap(),
        work_root,
    ];
    let inventory = Inventory::new(path.clone(), roots.clone(), "worker").unwrap();
    inventory
        .publish(index(roots, &path, Activity::default()), now())
        .unwrap();
    let query = Query::default();
    let local = inventory.machine(&query, None);
    assert_eq!(local["roots"].as_array().unwrap().len(), 3);
    let primary = inventory.machine(&query, Some("primary"));
    assert_eq!(primary["roots"].as_array().unwrap().len(), 2);
    let text = primary.to_string();
    assert!(text.contains("owner-a"));
    assert!(!text.contains("owner-b"));
    assert!(!text.contains("retired"));
    let work = primary["roots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "worker_work")
        .unwrap();
    assert_eq!(work["entry_count"], 1);
    assert_eq!(work["usage"]["file_count"], 2);
}

const OPERATOR: lifecycle::Caller<'static> = lifecycle::Caller {
    profile: None,
    actor: "test_operator",
};

fn lifecycle(inventory: &Inventory, kind: &str, args: Value) -> Value {
    inventory.lifecycle(kind, args, OPERATOR, &[]).unwrap()
}

fn publish(inventory: &Inventory) {
    inventory
        .publish(
            index(
                inventory.roots.clone(),
                &inventory.cache,
                Activity::default(),
            ),
            now(),
        )
        .unwrap();
}

fn set_age(path: &Path, days: u64) {
    let modified = std::time::SystemTime::now() - Duration::from_secs(days * 86_400);
    for entry in walkdir::WalkDir::new(path).contents_first(true) {
        let entry = entry.unwrap();
        if !entry.file_type().is_symlink() {
            File::open(entry.path())
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
    }
}

fn scratch_fixture(work: &Path, name: &str, days: u64) -> PathBuf {
    let scratch = crate::server_work::Scratch::server(work);
    let row = scratch
        .create(Some(name), now().saturating_sub(days * 86_400_000), true)
        .unwrap();
    let path = PathBuf::from(row["path"].as_str().unwrap());
    stdfs::write(path.join("fixture"), "kept data").unwrap();
    set_age(&path, days);
    path
}

#[test]
fn agent_cleanup_requires_the_owning_worker_profile_even_with_the_same_mcp_owner() {
    let (_temp, path) = fixture();
    let work = path.join("work");
    stdfs::create_dir(&work).unwrap();
    let mut root = root(&work, Role::WorkerWork);
    root.register_namespace("first-namespace".into(), "first");
    let inventory = Inventory::new(path, vec![root], "test").unwrap();
    let scratch = crate::server_work::Scratch::worker(&work, "first-namespace");
    let owner = uuid::Uuid::new_v4();
    let creation = scratch
        .operate(
            "create_owned",
            &json!({"scratch_owner":owner,"keep":true}),
            &[],
        )
        .unwrap();
    let payload = Path::new(creation["path"].as_str().unwrap());
    let args = json!({"path":payload,"scratch_owner":owner});
    let call = |profile, args| {
        inventory.lifecycle(
            lifecycle::AGENT_CLEAN,
            args,
            lifecycle::Caller {
                profile: Some(profile),
                actor: profile,
            },
            &[],
        )
    };
    let preview = call("first", args).unwrap();
    assert_eq!(preview["dry_run"], true);
    let confirmed = json!({"path":payload,"scratch_owner":owner,"confirm":preview["confirm"]});
    let refused = call("second", confirmed.clone()).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "scratch belongs to another worker profile"
    );
    assert!(payload.is_dir());
    assert_eq!(call("first", confirmed).unwrap()["dry_run"], false);
    assert!(!payload.exists());
}

#[test]
fn lifecycle_revalidates_expiry_and_locks_and_restores_without_clobbering() {
    let (_temp, root_path) = fixture();
    let work = root_path.join("work");
    stdfs::create_dir(&work).unwrap();
    let vault = Inventory::new(root_path, vec![root(&work, Role::ServerWork)], "test").unwrap();
    let old = scratch_fixture(&work, "old", 16);
    let pending = scratch_fixture(&work, "pending", 8);
    let fresh = scratch_fixture(&work, "recent", 3);
    let unmarked = work.join(".macrun/scratch/untracked");
    stdfs::create_dir(&unmarked).unwrap();
    let malformed = work.join(".macrun/scratch/incomplete");
    stdfs::create_dir(&malformed).unwrap();
    stdfs::write(
        malformed.join(crate::server_work::MARKER),
        r#"{"kind":"scratch","id":"wrong"}"#,
    )
    .unwrap();
    publish(&vault);
    let preview = lifecycle(&vault, "storage.clean", json!({"path":old}));
    let token = preview["items"][0]["confirm"].clone();
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["items"][0]["rule"], "keep_expired");
    assert!(!vault.cache.join(trash::STATE).exists());
    assert_eq!(
        lifecycle(&vault, "storage.clean", json!({"path":pending}))["items"][0]["state"],
        "pending_reclaim"
    );
    for path in [&fresh, &unmarked, &malformed] {
        assert_eq!(
            lifecycle(&vault, "storage.clean", json!({"path":path}))["items"][0]["protected"],
            true
        );
    }
    let request = json!({"path":old,"confirm":token});
    let guard = crate::server_work::Scratch::server(&work)
        .pin(&old)
        .unwrap()
        .unwrap();
    assert!(
        vault
            .lifecycle("storage.clean", request.clone(), OPERATOR, &[])
            .is_err()
    );
    drop(guard); // Releases the directory lock and resets the idle clock.
    assert!(
        vault
            .lifecycle("storage.clean", request.clone(), OPERATOR, &[])
            .is_err()
    );
    set_age(&old, 16);
    publish(&vault);
    let request = json!({"path":old,"confirm":lifecycle(&vault, "storage.clean", json!({"path":old}))["items"][0]["confirm"]});
    let lease = crate::workspace::Lease::pin(std::slice::from_ref(&old)).unwrap();
    assert!(
        vault
            .lifecycle("storage.clean", request.clone(), OPERATOR, &[])
            .is_err()
    );
    drop(lease);
    assert!(
        vault
            .lifecycle(
                "storage.clean",
                request.clone(),
                OPERATOR,
                std::slice::from_ref(&old)
            )
            .is_err()
    );

    let moved = lifecycle(&vault, "storage.clean", request);
    let id = &moved["item"]["id"];
    assert!(!old.exists());
    assert_eq!(
        lifecycle(&vault, "storage.trash.list", json!({}))["items"][0]["id"],
        *id
    );
    stdfs::create_dir(&old).unwrap();
    stdfs::write(old.join("collision"), "sentinel").unwrap();
    assert!(
        vault
            .lifecycle("storage.trash.restore", json!({"id":id}), OPERATOR, &[])
            .is_err()
    );
    assert_eq!(
        stdfs::read_to_string(old.join("collision")).unwrap(),
        "sentinel"
    );
    stdfs::remove_file(old.join("collision")).unwrap();
    stdfs::remove_dir(&old).unwrap();
    lifecycle(&vault, "storage.trash.restore", json!({"id":id}));
    assert_eq!(
        stdfs::read_to_string(old.join("fixture")).unwrap(),
        "kept data"
    );
    publish(&vault);
    assert_eq!(
        lifecycle(&vault, "storage.clean", json!({"path":old}))["items"][0]["rule"],
        "kept_workspace"
    );
    let audit = lifecycle(&vault, "storage.audit", json!({}));
    let rows = audit["entries"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|row| row["action"] == "restore" && row["result"] == "failed")
    );
    assert!(
        rows.iter()
            .any(|row| row["action"] == "restore" && row["result"] == "succeeded")
    );
    assert!(
        rows.iter()
            .any(|row| row["action"] == "trash" && row["actor"] == "test_operator")
    );

    set_age(&old, 16);
    publish(&vault);
    let preview = lifecycle(&vault, "storage.clean", json!({"path":old}));
    let moved = lifecycle(
        &vault,
        "storage.clean",
        json!({"path":old,"confirm":preview["items"][0]["confirm"]}),
    );
    let id = moved["item"]["id"].as_str().unwrap();
    let trash_dir = work.join(trash::TRASH).join(id);
    let manifest = trash_dir.join("entry.json");
    let mut item: Value = serde_json::from_slice(&stdfs::read(&manifest).unwrap()).unwrap();
    item["moved_at"] = json!(now() - 8 * 86_400_000);
    stdfs::write(&manifest, item.to_string()).unwrap();
    vault.maintain(&[]).unwrap();
    assert!(!trash_dir.exists());
    assert_eq!(
        lifecycle(&vault, "storage.audit", json!({}))["entries"][0]["rule"],
        "trash_expired"
    );
}

#[test]
fn lifecycle_adoption_pin_release_and_failed_audit_leave_data_intact() {
    let (_temp, path) = fixture();
    let work = path.join("work");
    let project = work.join("project");
    let original = path.join("untouched");
    stdfs::create_dir_all(&project).unwrap();
    stdfs::create_dir(&original).unwrap();
    symlink(&original, project.join("escape")).unwrap();
    symlink(&project, work.join("alias")).unwrap();
    stdfs::write(original.join("sentinel"), "untouched").unwrap();
    let vault = Inventory::new(path.clone(), vec![root(&work, Role::External)], "test").unwrap();
    assert!(
        vault
            .lifecycle(
                "storage.adopt",
                json!({"path":work.join("alias")}),
                OPERATOR,
                &[]
            )
            .is_err()
    );
    assert!(
        vault
            .lifecycle(
                "storage.adopt",
                json!({"path":work.join("../untouched")}),
                OPERATOR,
                &[]
            )
            .is_err()
    );
    lifecycle(&vault, "storage.adopt", json!({"path":project}));
    lifecycle(&vault, "storage.pin", json!({"path":project,"pinned":true}));
    publish(&vault);
    assert_eq!(
        lifecycle(&vault, "storage.clean", json!({"path":project}))["items"][0]["rule"],
        "pinned"
    );
    lifecycle(
        &vault,
        "storage.pin",
        json!({"path":project,"pinned":false}),
    );
    lifecycle(&vault, "storage.release", json!({"path":project}));
    publish(&vault);
    assert_eq!(
        lifecycle(&vault, "storage.clean", json!({"path":project}))["items"][0]["protected"],
        true
    );

    lifecycle(&vault, "storage.adopt", json!({"path":project}));
    publish(&vault);
    let preview = lifecycle(&vault, "storage.clean", json!({"path":project}));
    let audit_path = path.join(trash::STATE).join("audit.sqlite3");
    stdfs::rename(&audit_path, audit_path.with_extension("backup")).unwrap();
    stdfs::create_dir(&audit_path).unwrap();
    let confirm = preview["items"][0]["confirm"].clone();
    assert!(confirm.is_string());
    assert!(
        vault
            .lifecycle(
                "storage.clean",
                json!({"path":project,"confirm":confirm}),
                OPERATOR,
                &[]
            )
            .is_err()
    );
    assert!(project.exists());
    assert!(!work.join(trash::TRASH).exists());
    assert_eq!(
        stdfs::read_to_string(original.join("sentinel")).unwrap(),
        "untouched"
    );
}

#[test]
fn pressure_stages_managed_data_and_preserves_historical_archives() {
    let (_temp, path) = fixture();
    let work = path.join("work");
    let project = work.join("adopted");
    let unknown = work.join("unknown");
    let desktop = path.join("desktop");
    let historical = desktop.join("recovered/GUL-130");
    let archive = desktop.join("recovered/future");
    for dir in [&project, &unknown, &historical, &archive] {
        stdfs::create_dir_all(dir).unwrap();
        stdfs::write(dir.join("data"), "keep or reclaim according to policy").unwrap();
    }
    let vault = Inventory::new(
        path,
        vec![
            root(&work, Role::WorkerWork),
            root(&desktop, Role::DesktopData),
        ],
        "test",
    )
    .unwrap();
    assert!(
        vault
            .lifecycle(
                "storage.policy",
                json!({"policy":{"keep_notice_days":15}}),
                OPERATOR,
                &[]
            )
            .is_err()
    );
    assert!(
        vault
            .lifecycle(
                "storage.policy",
                json!({"policy":{"pressure_percent":101}}),
                OPERATOR,
                &[]
            )
            .is_err()
    );
    assert_eq!(
        lifecycle(&vault, "storage.policy", json!({}))["effective_tombstone_days"],
        0
    );
    lifecycle(
        &vault,
        "storage.policy",
        json!({"policy":{"pressure_gib":1000000}}),
    );
    for dir in [&project, &historical, &archive] {
        lifecycle(&vault, "storage.adopt", json!({"path":dir}));
        let marker = dir.join(lifecycle::MARKER);
        let mut value: Value = serde_json::from_slice(&stdfs::read(&marker).unwrap()).unwrap();
        value["adopted_at"] = json!(now() - 2 * 86_400_000);
        stdfs::write(marker, value.to_string()).unwrap();
        set_age(dir, 2);
    }
    publish(&vault);
    vault.maintain(&[]).unwrap();
    assert!(unknown.exists() && historical.exists());
    assert!(!project.exists() && !archive.exists());
    let entries = lifecycle(&vault, "storage.trash.list", json!({}));
    assert_eq!(entries["items"].as_array().unwrap().len(), 2);
    assert!(
        entries["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["rule"] == "disk_pressure")
    );
    let id = &entries["items"][0]["id"];
    assert_eq!(
        lifecycle(&vault, "storage.trash.purge", json!({"id":id}))["dry_run"],
        true
    );
    assert_eq!(
        lifecycle(&vault, "storage.trash.list", json!({}))["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    lifecycle(&vault, "storage.trash.purge", json!({"id":id,"confirm":id}));
    assert_eq!(
        lifecycle(&vault, "storage.trash.list", json!({}))["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    lifecycle(
        &vault,
        "storage.policy",
        json!({"policy":{"pressure_gib":0,"pressure_percent":0}}),
    );
    let restored = work.join("newly-adopted");
    stdfs::create_dir(&restored).unwrap();
    lifecycle(&vault, "storage.adopt", json!({"path":restored}));
    publish(&vault);
    vault.maintain(&[]).unwrap();
    assert!(restored.exists());
}

#[test]
fn legacy_tombstones_are_compacted_and_expire_only_with_a_finite_ttl() {
    let (_temp, path) = fixture();
    stdfs::create_dir(path.join("tasks")).unwrap();
    let ident = uuid::Uuid::new_v4().to_string();
    let legacy = path.join("dedup").join(format!("{ident}.json"));
    crate::wire::atomic_json(
        &legacy,
        &json!({
            "task_id":ident, "request_fingerprint":"same-request", "kind":"exec.start",
            "status":"succeeded", "history_expired":true
        }),
    )
    .unwrap();
    set_age(&legacy, 95);
    dedup::maintain(&path, 0, now()).unwrap();
    assert!(!legacy.exists());
    assert_eq!(
        dedup::required(&path, &ident).unwrap()["request_fingerprint"],
        "same-request"
    );
    dedup::maintain(&path, 90, now()).unwrap();
    assert!(dedup::lookup(&path, &ident).unwrap().is_none());
    assert_eq!(
        trash::Audit::open(&path, false)
            .unwrap()
            .list(None, i64::MAX, 5)
            .unwrap()[0]["rule"],
        "request_replay_ttl"
    );
}

#[test]
fn mirror_cleanup_requires_a_verified_missing_source_without_pending_sync() {
    let (_temp, path) = fixture();
    let data = path.join("worker");
    let unknown = data.join("mirrors/unmarked");
    let source = path.join("sync-source");
    let mirror = data.join("mirrors").join(
        blake3::hash(source.to_str().unwrap().as_bytes())
            .to_hex()
            .as_str(),
    );
    for dir in [&unknown, &source, &mirror] {
        stdfs::create_dir_all(dir).unwrap();
    }
    lifecycle::record_mirror_source(&mirror, &source).unwrap();
    let inventory = Inventory::new(path, vec![root(&data, Role::WorkerData)], "test").unwrap();
    set_age(&mirror, 31);
    set_age(&unknown, 31);
    publish(&inventory);
    inventory.maintain(&[]).unwrap();
    assert!(mirror.is_dir() && unknown.is_dir());
    stdfs::remove_dir(source).unwrap();
    stdfs::write(mirror.join("sync_incomplete.json"), "{}").unwrap();
    set_age(&mirror, 31);
    publish(&inventory);
    inventory.maintain(&[]).unwrap();
    assert!(mirror.is_dir());
    stdfs::remove_file(mirror.join("sync_incomplete.json")).unwrap();
    set_age(&mirror, 31);
    publish(&inventory);
    inventory.maintain(&[]).unwrap();
    assert!(!mirror.exists() && unknown.exists());
    assert_eq!(
        lifecycle(&inventory, "storage.trash.list", json!({}))["items"][0]["rule"],
        "orphan_mirror_expired"
    );
}

#[test]
fn retention_through_an_ancestor_alias_restores_to_the_owned_data_root() {
    let (_temp, path) = fixture();
    let real = path.join("real");
    let data = real.join("data");
    let tasks = data.join("tasks");
    let alias = path.join("alias");
    let alias_data = alias.join("data");
    stdfs::create_dir_all(&tasks).unwrap();
    symlink(&real, &alias).unwrap();

    let explicit = uuid::Uuid::new_v4().to_string();
    let expired = uuid::Uuid::new_v4().to_string();
    let linked = uuid::Uuid::new_v4().to_string();
    let outside = path.join("outside");
    let now = now();
    let ended_at = now - 45 * 86_400_000;
    for (task, id) in [
        (tasks.join(&explicit), &explicit),
        (tasks.join(&expired), &expired),
        (outside.clone(), &linked),
    ] {
        stdfs::create_dir(&task).unwrap();
        stdfs::write(task.join("output.log"), id).unwrap();
        crate::wire::atomic_json(
            &task.join("result.json"),
            &json!({
                "task_id":id,"kind":"exec.start","status":"succeeded",
                "request_fingerprint":id,"started_at":ended_at,"ended_at":ended_at
            }),
        )
        .unwrap();
    }
    symlink(&outside, tasks.join(&linked)).unwrap();

    let lock = trash::Locked::open(&tasks.join(&explicit), true).unwrap();
    assert!(crate::retention::delete_task(&alias_data, &explicit, false).is_err());
    drop(lock);
    crate::retention::delete_task(&alias_data, &explicit, false).unwrap();
    assert!(!tasks.join(&explicit).exists());
    assert!(dedup::lookup(&alias_data, &explicit).unwrap().is_some());

    let sweep = || {
        crate::retention::task_storage(
            &alias_data,
            &crate::safety::Safety::default(),
            &BTreeSet::new(),
            now,
        )
        .unwrap()
    };
    let lease = crate::workspace::Lease::pin(&[alias_data.join("tasks").join(&expired)]).unwrap();
    let blocked = sweep();
    assert_eq!((blocked.removed, blocked.errors), (0, 0));
    drop(lease);
    let swept = sweep();
    assert_eq!((swept.removed, swept.errors), (1, 0));
    assert_eq!(
        stdfs::read_to_string(outside.join("output.log")).unwrap(),
        linked
    );

    let inventory =
        Inventory::new(data.clone(), vec![root(&data, Role::WorkerData)], "test").unwrap();
    let trash = lifecycle(&inventory, "storage.trash.list", json!({}));
    let entries = trash["items"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    for entry in entries {
        let original = Path::new(entry["path"].as_str().unwrap());
        assert_eq!(original.parent(), Some(tasks.as_path()));
        let id = original.file_name().unwrap().to_str().unwrap();
        assert!(!original.exists());
        let restored = lifecycle(
            &inventory,
            "storage.trash.restore",
            json!({"id":entry["id"]}),
        );
        assert_eq!(restored["result"], "restored");
        assert_eq!(
            stdfs::read_to_string(original.join("output.log")).unwrap(),
            id
        );
    }
    assert!(
        lifecycle(&inventory, "storage.trash.list", json!({}))["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    eprintln!(
        "alias retention: removed={} errors={}; restored=2; trash_remaining=0",
        swept.removed, swept.errors
    );
}

#[test]
fn fleet_summary_matches_the_visible_cleanable_entries() {
    let (_temp, path) = fixture();
    let work = path.join("work");
    stdfs::create_dir(&work).unwrap();
    let inventory = Inventory::new(path, vec![root(&work, Role::ServerWork)], "server").unwrap();
    scratch_fixture(&work, "expired", 16);
    scratch_fixture(&work, "pending", 8);
    scratch_fixture(&work, "kept", 1);
    stdfs::create_dir(work.join("untracked")).unwrap();
    publish(&inventory);
    let summary = inventory.machine(
        &Query {
            limit: 0,
            ..Default::default()
        },
        None,
    );
    let detail = inventory.machine(&Query::default(), None);
    let entries: Vec<_> = detail["roots"][0]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["entries"].as_array().unwrap())
        .filter(|e| e["cleanable"] == true)
        .collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(summary["summary"]["cleanable_entries"], 1);
    assert_eq!(
        summary["summary"]["recoverable"],
        entries[0]["physical_bytes"]
    );
    assert!(summary["summary"]["recoverable"].as_u64().unwrap() > 0);
    assert_eq!(
        summary["summary"]["used"],
        detail["roots"][0]["usage"]["physical_bytes"]
    );
    assert_eq!(summary["roots"][0]["groups"], json!([]));
    eprintln!("fixture physical summary: {}", summary["summary"]);
}

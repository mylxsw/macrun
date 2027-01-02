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

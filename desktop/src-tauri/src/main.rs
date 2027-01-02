#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod connection_check;
mod cua_driver;
mod localization;
mod migration;
mod native;
#[cfg(target_os = "macos")]
mod native_panel;
// Pure presentation logic; compiled everywhere so its tests run on any host.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod panel_model;
mod storage;
mod supervisor;
mod tray;
use crate::localization::{interpolate as tr_format, text as tr};
use anyhow::{Context, Result};
use macrun::{local, wire};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tauri::{Emitter, Manager};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SavedConnection {
    id: String,
    name: String,
    server: String,
    cert: String,
    token_file: String,
    #[serde(default)]
    keychain_account: String,
    #[serde(default)]
    certificate_fingerprint: String,
}
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Settings {
    #[serde(default)]
    connections: Vec<SavedConnection>,
    server: String,
    cert: String,
    token_file: String,
    backend_config: String,
    #[serde(default)]
    keychain_account: String,
    #[serde(default)]
    certificate_fingerprint: String,
    #[serde(default)]
    worker_path: String,
}
impl Settings {
    fn public_value(&self) -> Value {
        let mut value = serde_json::to_value(self).expect("settings serialize");
        value.as_object_mut().unwrap().remove("worker_path");
        value
    }

    fn apply_worker_environment(&self, command: &mut Command) {
        if !self.worker_path.is_empty() {
            command.env("PATH", &self.worker_path);
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Preferences {
    language: localization::Language,
    show_overlay: bool,
    yield_input: bool,
    notifications: bool,
    keep_awake: bool,
    auto_connect: bool,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            language: localization::Language::System,
            show_overlay: true,
            yield_input: true,
            notifications: true,
            keep_awake: true,
            auto_connect: true,
        }
    }
}

#[cfg(test)]
mod preference_tests {
    use super::*;

    #[test]
    fn old_preferences_keep_every_flag_and_default_to_system_language() {
        let old = json!({"show_overlay":false,"yield_input":false,"notifications":false,"keep_awake":false,"auto_connect":false});
        let mut preferences: Preferences = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(preferences.language, localization::Language::System);
        preferences.language = localization::Language::English;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("preferences.json");
        wire::atomic_json(&path, &preferences).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["language"], "en");
        for (key, value) in old.as_object().unwrap() {
            assert_eq!(saved[key], *value);
        }
        let restored: Preferences = serde_json::from_value(saved).unwrap();
        assert_eq!(restored.language, localization::Language::English);
        assert!(!restored.auto_connect && !restored.notifications);
    }
}
#[tauri::command]
fn save_preferences(
    preferences: Preferences,
    app: tauri::AppHandle,
    rt: tauri::State<Runtime>,
) -> std::result::Result<(), String> {
    let mut current = rt.preferences.lock().unwrap();
    wire::atomic_json(&rt.data.join("preferences.json"), &preferences)
        .map_err(|e| e.to_string())?;
    localization::apply(preferences.language);
    *current = preferences.clone();
    drop(current);
    let _ = app.emit(
        "preferences-changed",
        json!({"preferences":preferences,"locale":localization::locale()}),
    );
    if let Err(error) = native_menu(&app) {
        let _ = app.emit("control-error", error.to_string());
    }
    if let Some(icon) = app.tray_by_id("macrun") {
        let state = tray::TrayState::from_snapshot(&rt.snapshot.lock().unwrap());
        let _ = icon.set_tooltip(Some(format!("Macrun · {}", state.label())));
    }
    #[cfg(target_os = "macos")]
    native_panel::update(&app, &rt.snapshot.lock().unwrap());
    Ok(())
}
#[derive(Clone)]
struct SystemState {
    checked: Instant,
    legacy_running: bool,
    legacy_detected: bool,
    autostart: bool,
}
struct Runtime {
    data: PathBuf,
    socket: PathBuf,
    child: Mutex<Option<Child>>,
    snapshot: Mutex<Value>,
    settings: Mutex<Settings>,
    preferences: Mutex<Preferences>,
    exiting: AtomicBool,
    starting: AtomicBool,
    desired_running: AtomicBool,
    migrating: AtomicBool,
    window_layout: Mutex<WindowLayout>,
    system_state: Mutex<Option<SystemState>>,
}
#[derive(Default)]
struct WindowLayout {
    pairing: bool,
    normal_size: Option<tauri::PhysicalSize<u32>>,
}

#[tauri::command]
fn set_main_mode(
    pairing: bool,
    app: tauri::AppHandle,
    rt: tauri::State<Runtime>,
) -> std::result::Result<(), String> {
    let window = app.get_webview_window("main").ok_or(tr("主窗口不可用"))?;
    let mut layout = rt.window_layout.lock().unwrap();
    if layout.pairing == pairing {
        return Ok(());
    }
    if pairing {
        layout.normal_size = Some(window.inner_size().map_err(|e| e.to_string())?);
        window.set_decorations(false).map_err(|e| e.to_string())?;
        window
            .set_size(tauri::LogicalSize::new(800., 580.))
            .map_err(|e| e.to_string())?;
    } else {
        window.set_decorations(true).map_err(|e| e.to_string())?;
        if let Some(size) = layout.normal_size {
            window.set_size(size).map_err(|e| e.to_string())?;
        }
    }
    layout.pairing = pairing;
    Ok(())
}

#[tauri::command]
fn resize_panel(window: tauri::WebviewWindow, height: f64) -> std::result::Result<(), String> {
    if window.label() != "tray" || !height.is_finite() {
        return Err(tr("仅快捷面板支持内容高度调整").into());
    }
    window
        .set_size(tauri::LogicalSize::new(
            352.,
            height.ceil().clamp(120., 720.),
        ))
        .map_err(|e| e.to_string())
}
fn tray_image(state: tray::TrayState) -> tauri::image::Image<'static> {
    tauri::image::Image::new_owned(tray::pixels(state), tray::WIDTH, tray::HEIGHT)
}

fn tray_status(app: &tauri::AppHandle, v: &Value) {
    let next = tray::Presentation::from_snapshot(v);
    let cache = app.state::<Mutex<Option<tray::Presentation>>>();
    let mut previous = cache.lock().unwrap();
    let Some(icon) = app.tray_by_id("macrun") else {
        return;
    };
    if previous.as_ref().map(|p| p.state) != Some(next.state) {
        // A separate set_icon + set_icon_as_template briefly displays a black
        // non-template image. Update both together, only when the state changes.
        if icon
            .set_icon_with_as_template(Some(tray_image(next.state)), next.state.template())
            .is_err()
        {
            return;
        }
        let _ = icon.set_tooltip(Some(format!("Macrun · {}", next.state.label())));
    }
    if previous.as_ref().map(|p| p.approvals) != Some(next.approvals) {
        let _ = icon.set_title((next.approvals > 0).then(|| next.approvals.to_string()));
    }
    *previous = Some(next);
}

fn overlay_visible(app: &tauri::AppHandle, visible: bool) {
    static VISIBLE: AtomicBool = AtomicBool::new(false);
    if VISIBLE.swap(visible, Ordering::SeqCst) == visible {
        return;
    }
    for (label, w) in app.webview_windows() {
        if label == "overlay" || label.starts_with("border-") {
            if visible {
                let _ = w.show();
            } else {
                let _ = w.hide();
            }
        }
    }
}
fn show(app: &tauri::AppHandle, route: Option<&str>) {
    let handle = app.clone();
    let route = route.map(str::to_owned);
    let _ = app.run_on_main_thread(move || {
        let Some(window) = handle.get_webview_window("main") else {
            return;
        };
        #[cfg(target_os = "macos")]
        let _ = handle.set_activation_policy(tauri::ActivationPolicy::Regular);
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        if let Some(route) = route {
            let _ = handle.emit("navigate", route);
        }
    });
}
fn show_tray(app: &tauri::AppHandle, toggle: bool) {
    #[cfg(target_os = "macos")]
    {
        native_panel::show_panel(app, toggle);
    }
    #[cfg(not(target_os = "macos"))]
    show_web_tray(app, toggle);
}
#[cfg(not(target_os = "macos"))]
fn show_web_tray(app: &tauri::AppHandle, toggle: bool) {
    let Some(window) = app.get_webview_window("tray") else {
        return;
    };
    if toggle && window.is_visible().unwrap_or(false) {
        let _ = window.hide();
        return;
    }
    if let Some(icon) = app.tray_by_id("macrun")
        && let Ok(Some(rect)) = icon.rect()
    {
        let scale = window.scale_factor().unwrap_or(1.0);
        let anchor = rect.position.to_physical::<f64>(scale);
        let anchor_size = rect.size.to_physical::<f64>(scale);
        let monitor = window.available_monitors().ok().and_then(|monitors| {
            monitors.into_iter().find(|m| {
                let p = m.position();
                let size = m.size();
                anchor.x >= p.x as f64
                    && anchor.x < p.x as f64 + size.width as f64
                    && anchor.y >= p.y as f64
                    && anchor.y < p.y as f64 + size.height as f64
            })
        });
        let scale = monitor.as_ref().map_or(scale, |m| m.scale_factor());
        let mut x = anchor.x + anchor_size.width - 352. * scale;
        if let Some(monitor) = monitor {
            let left = monitor.position().x as f64 + 8. * scale;
            let right = monitor.position().x as f64 + monitor.size().width as f64 - 360. * scale;
            x = x.clamp(left, right.max(left));
        }
        let _ = window.set_position(tauri::PhysicalPosition::new(
            x,
            anchor.y + anchor_size.height + 6. * scale,
        ));
    }
    let _ = window.show();
    let _ = window.set_focus();
}

fn native_menu(app: &tauri::AppHandle) -> Result<()> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, WINDOW_SUBMENU_ID};
    let menu = Menu::default(app)?;
    if let Some(window) = menu
        .get(WINDOW_SUBMENU_ID)
        .and_then(|item| item.as_submenu().cloned())
    {
        window.insert(
            &MenuItem::with_id(
                app,
                "open-main",
                tr("打开主窗口"),
                true,
                Some("CmdOrCtrl+O"),
            )?,
            0,
        )?;
        window.insert(
            &MenuItem::with_id(
                app,
                "open-panel",
                tr("菜单栏面板"),
                true,
                Some("CmdOrCtrl+Shift+M"),
            )?,
            1,
        )?;
        window.insert(&PredefinedMenuItem::separator(app)?, 2)?;
    }
    #[cfg(target_os = "macos")]
    if let Some(application) = menu
        .items()?
        .first()
        .and_then(|item| item.as_submenu().cloned())
    {
        application.insert(
            &MenuItem::with_id(app, "open-settings", tr("设置…"), true, Some("CmdOrCtrl+,"))?,
            2,
        )?;
        // The native Quit item can terminate before the webview confirmation.
        // Route Cmd+Q through the same guarded flow as the tray's Quit action.
        if let Some(quit) = application.items()?.last() {
            application.remove(quit)?;
        }
        application.append(&MenuItem::with_id(
            app,
            "request-quit",
            tr("退出 Macrun"),
            true,
            Some("CmdOrCtrl+Q"),
        )?)?;
    }
    app.set_menu(menu)?;
    Ok(())
}
fn legacy_running() -> bool {
    #[cfg(target_os = "macos")]
    {
        let uid = Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .map(|v| String::from_utf8_lossy(&v.stdout).trim().to_string())
            .unwrap_or_default();
        Command::new("launchctl")
            .args(["print", &format!("gui/{uid}/dev.macrun.worker")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

fn legacy_plist_exists(launch_agents: &std::path::Path) -> bool {
    // Match the migration reader, which accepts a valid link to a plist file.
    std::fs::metadata(launch_agents.join("dev.macrun.worker.plist"))
        .is_ok_and(|metadata| metadata.is_file())
}

#[tauri::command]
async fn app_state(app: tauri::AppHandle) -> std::result::Result<Value, String> {
    // launchctl, filesystem and login-item APIs must never block AppKit's UI thread.
    tauri::async_runtime::spawn_blocking(move || read_app_state(&app))
        .await
        .map_err(|error| error.to_string())
}
fn read_app_state(app: &tauri::AppHandle) -> Value {
    let rt = app.state::<Runtime>();
    let system = {
        let mut cache = rt.system_state.lock().unwrap();
        if cache
            .as_ref()
            .is_none_or(|state| state.checked.elapsed() >= Duration::from_secs(30))
        {
            let legacy_loaded = legacy_running();
            *cache = Some(SystemState {
                checked: Instant::now(),
                legacy_running: legacy_loaded,
                legacy_detected: legacy_loaded
                    || std::env::var_os("HOME").is_some_and(|home| {
                        legacy_plist_exists(&PathBuf::from(home).join("Library/LaunchAgents"))
                    }),
                autostart: app.autolaunch().is_enabled().unwrap_or(false),
            });
        }
        cache.as_ref().unwrap().clone()
    };
    let mut child = rt.child.lock().unwrap();
    let running = child
        .as_mut()
        .is_some_and(|c| c.try_wait().ok().flatten().is_none());
    json!({"locale":localization::locale(),"preferences":*rt.preferences.lock().unwrap(),"worker_running":running,"worker_starting":rt.starting.load(Ordering::SeqCst),"snapshot":*rt.snapshot.lock().unwrap(),"settings":rt.settings.lock().unwrap().public_value(),"data_dir":rt.data,"legacy_running":system.legacy_running,"legacy_detected":system.legacy_detected,"autostart":system.autostart,"platform":std::env::consts::OS})
}

#[cfg(test)]
mod legacy_detection_tests {
    use super::legacy_plist_exists;

    #[test]
    fn detects_only_the_original_legacy_plist() {
        let directory = tempfile::tempdir().unwrap();
        assert!(!legacy_plist_exists(directory.path()));
        std::fs::write(
            directory
                .path()
                .join("dev.macrun.worker.plist.macrun-disabled"),
            b"disabled backup",
        )
        .unwrap();
        assert!(!legacy_plist_exists(directory.path()));
        std::fs::write(
            directory.path().join("dev.macrun.worker.plist"),
            b"original configuration",
        )
        .unwrap();
        assert!(legacy_plist_exists(directory.path()));
    }

    #[test]
    fn accepts_valid_plist_links_but_rejects_directories_and_broken_links() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("dev.macrun.worker.plist")).unwrap();
        assert!(!legacy_plist_exists(directory.path()));

        let linked = tempfile::tempdir().unwrap();
        let target = linked.path().join("saved.plist");
        std::fs::write(&target, b"saved configuration").unwrap();
        std::os::unix::fs::symlink(&target, linked.path().join("dev.macrun.worker.plist")).unwrap();
        assert!(legacy_plist_exists(linked.path()));

        let broken = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            broken.path().join("missing.plist"),
            broken.path().join("dev.macrun.worker.plist"),
        )
        .unwrap();
        assert!(!legacy_plist_exists(broken.path()));
    }
}

#[tauri::command]
async fn save_settings(
    settings: Settings,
    app: tauri::AppHandle,
) -> std::result::Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let rt = app.state::<Runtime>();
        save_settings_inner(settings, &rt)
    })
    .await
    .map_err(|_| tr("保存连接配置的后台任务异常，请重试").to_owned())?
}

fn save_settings_inner(mut settings: Settings, rt: &Runtime) -> std::result::Result<(), String> {
    let original = rt.settings.lock().unwrap().clone();
    // This native migration setting is not editable through the webview.
    settings.worker_path = original.worker_path.clone();
    settings.connections = original.connections.clone();
    let result: Result<()> = (|| {
        {
            let _guard = configuration_edit_guard(rt)?;
        }
        anyhow::ensure!(!settings.server.trim().is_empty(), tr("请填写服务器地址"));
        anyhow::ensure!(
            !settings
                .connections
                .iter()
                .any(|c| c.server == settings.server),
            tr("该服务器已在连接列表中")
        );
        anyhow::ensure!(
            PathBuf::from(&settings.cert).is_file(),
            tr("服务器证书文件不存在")
        );
        anyhow::ensure!(
            !settings.keychain_account.is_empty() || PathBuf::from(&settings.token_file).is_file(),
            tr("令牌文件不存在")
        );
        if !settings.backend_config.is_empty() {
            let _: macrun::config::WorkerConfig = toml_config(&settings.backend_config)?;
        }
        let cert_bytes = std::fs::read(&settings.cert)?;
        let pinned = rt
            .data
            .join(format!("certificate-{}.der", uuid::Uuid::new_v4()));
        wire::private_write(&pinned, &cert_bytes)?;
        settings.cert = pinned.to_string_lossy().into();
        settings.certificate_fingerprint = blake3::hash(&cert_bytes).to_hex().to_string();
        if settings.keychain_account.is_empty() {
            let token = std::fs::read_to_string(&settings.token_file)?;
            anyhow::ensure!(!token.trim().is_empty(), tr("令牌文件为空"));
            let account = uuid::Uuid::new_v4().to_string();
            security_framework::passwords::set_generic_password(
                "dev.macrun.desktop",
                &account,
                token.trim().as_bytes(),
            )?;
            settings.keychain_account = account;
            settings.token_file = "/dev/null".into();
        }
        // Authorization can take arbitrarily long. Recheck before changing the
        // active connection, keeping this short lock away from Keychain calls.
        let _guard = configuration_edit_guard(rt)?;
        let mut current = rt.settings.lock().unwrap();
        anyhow::ensure!(*current == original, tr("连接配置已变化，请重新检查后保存"));
        wire::atomic_json(&rt.data.join("connection.json"), &settings)?;
        *current = settings;
        Ok(())
    })();
    result.map_err(|e| e.to_string())
}
fn configuration_edit_guard(
    rt: &Runtime,
) -> Result<std::sync::MutexGuard<'_, Option<std::process::Child>>> {
    let mut child = rt.child.lock().unwrap();
    anyhow::ensure!(
        !rt.migrating.load(Ordering::SeqCst),
        tr("正在迁移，请等待完成后修改连接")
    );
    anyhow::ensure!(
        !rt.starting.load(Ordering::SeqCst),
        tr("正在启动，请等待完成后修改连接")
    );
    anyhow::ensure!(!rt.exiting.load(Ordering::SeqCst), tr("应用正在退出"));
    anyhow::ensure!(
        !child
            .as_mut()
            .is_some_and(|c| c.try_wait().ok().flatten().is_none()),
        tr("请先断开连接再修改配置")
    );
    Ok(child)
}
fn toml_config(path: &str) -> Result<macrun::config::WorkerConfig> {
    Ok(toml::from_str(&std::fs::read_to_string(path)?)?)
}

struct StartAttempt<'a> {
    starting: &'a AtomicBool,
    app: Option<tauri::AppHandle>,
}

impl<'a> StartAttempt<'a> {
    fn begin(starting: &'a AtomicBool) -> std::result::Result<Self, String> {
        starting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| tr("执行器正在启动，请先完成系统授权并等待结果").to_owned())?;
        Ok(Self {
            starting,
            app: None,
        })
    }

    fn announce(mut self, app: tauri::AppHandle) -> Self {
        let _ = app.emit("worker-starting", true);
        self.app = Some(app);
        self
    }
}

impl Drop for StartAttempt<'_> {
    fn drop(&mut self) {
        self.starting.store(false, Ordering::SeqCst);
        if let Some(app) = &self.app {
            let _ = app.emit("worker-starting", false);
        }
    }
}

async fn read_credential_in_background(
    read: impl FnOnce() -> std::result::Result<Vec<u8>, String> + Send + 'static,
) -> std::result::Result<Vec<u8>, String> {
    tauri::async_runtime::spawn_blocking(read)
        .await
        .map_err(|_| tr("读取连接凭据的后台任务异常，请重试连接").to_owned())?
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[tokio::test]
    async fn single_server_resolution_preserves_selected_transport() {
        for prefix in ["", "tcp://", "auto://"] {
            let address = resolved_worker_address(&format!("{prefix}127.0.0.1:7443"))
                .await
                .unwrap();
            assert_eq!(address, format!("{prefix}127.0.0.1:7443"));
        }
        assert!(resolved_worker_address("missing-port").await.is_err());
    }

    #[test]
    fn configuration_edits_reject_start_migration_and_exit_before_any_file_changes() {
        let directory = tempfile::tempdir().unwrap();
        let rt = Runtime {
            data: directory.path().to_path_buf(),
            socket: directory.path().join("control.sock"),
            child: Mutex::new(None),
            snapshot: Mutex::new(Value::Null),
            settings: Mutex::new(Settings::default()),
            preferences: Mutex::new(Preferences::default()),
            exiting: AtomicBool::new(false),
            starting: AtomicBool::new(false),
            desired_running: AtomicBool::new(false),
            migrating: AtomicBool::new(false),
            window_layout: Mutex::new(WindowLayout::default()),
            system_state: Mutex::new(None),
        };
        assert!(configuration_edit_guard(&rt).is_ok());
        for (flag, message) in [
            (&rt.starting, "正在启动"),
            (&rt.migrating, "正在迁移"),
            (&rt.exiting, "正在退出"),
        ] {
            flag.store(true, Ordering::SeqCst);
            let error = save_settings_inner(Settings::default(), &rt).unwrap_err();
            assert!(error.contains(message));
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
            flag.store(false, Ordering::SeqCst);
        }
    }

    #[test]
    fn startup_attempt_blocks_duplicates_and_releases_after_failure() {
        let starting = AtomicBool::new(false);
        let attempt = StartAttempt::begin(&starting).unwrap();
        assert!(StartAttempt::begin(&starting).is_err());
        drop(attempt);
        let failure: std::result::Result<(), String> = (|| {
            let _attempt = StartAttempt::begin(&starting)?;
            Err("test failure".into())
        })();
        assert!(failure.is_err());
        assert!(!starting.load(Ordering::SeqCst));
        assert!(StartAttempt::begin(&starting).is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn credential_read_runs_off_the_calling_thread_and_preserves_errors() {
        let caller = std::thread::current().id();
        let result = read_credential_in_background(move || {
            assert_ne!(std::thread::current().id(), caller);
            Ok(vec![1, 2, 3])
        })
        .await
        .unwrap();
        assert_eq!(result, vec![1, 2, 3]);
        let error = read_credential_in_background(|| Err("test read refused".into()))
            .await
            .unwrap_err();
        assert_eq!(error, "test read refused");
    }
}

async fn resolved_worker_address(address: &str) -> std::result::Result<String, String> {
    let prefix = ["tcp://", "auto://"]
        .into_iter()
        .find(|p| address.starts_with(p))
        .unwrap_or("");
    let host = &address[prefix.len()..];
    let resolved = tokio::net::lookup_host(host)
        .await
        .map_err(|e| tr_format("服务器地址无效：{0}", &[format!("{e}")]))?
        .find(|a| a.is_ipv4())
        .ok_or(tr("当前版本需要 IPv4 地址"))?;
    Ok(format!("{prefix}{resolved}"))
}

#[tauri::command]
async fn start_worker(
    app: tauri::AppHandle,
    rt: tauri::State<'_, Runtime>,
) -> std::result::Result<(), String> {
    let _attempt = StartAttempt::begin(&rt.starting)?.announce(app.clone());
    let cfg = rt.settings.lock().unwrap().clone();
    {
        let mut child = rt.child.lock().unwrap();
        if rt.migrating.load(Ordering::SeqCst) {
            return Err(tr("正在迁移旧执行器，请稍后连接").into());
        }
        if rt.exiting.load(Ordering::SeqCst) {
            return Err(tr("应用正在退出，未启动执行器").into());
        }
        if let Some(child) = child.as_mut()
            && child.try_wait().map_err(|e| e.to_string())?.is_none()
        {
            return Err(tr("执行器已经运行").into());
        }
    }
    if !cfg.certificate_fingerprint.is_empty() {
        let bytes = std::fs::read(&cfg.cert).map_err(|e| e.to_string())?;
        if blake3::hash(&bytes).to_hex().as_str() != cfg.certificate_fingerprint {
            return Err(tr("固定证书已变化，请重新配对或导入").into());
        }
    }
    let address = if cfg.connections.is_empty() {
        Some(resolved_worker_address(&cfg.server).await?)
    } else {
        None
    }; // Multi-server workers resolve each address independently.
    if legacy_running() {
        return Err(tr(
            "检测到旧 LaunchAgent。请先完成迁移，避免重复运行；本版本不会自动停止旧服务。",
        )
        .into());
    }
    // Keychain may wait for a system authorization dialog. Do not hold the
    // lifecycle lock or block an async executor thread during that wait.
    let token = if cfg.keychain_account.is_empty() {
        None
    } else {
        let account = cfg.keychain_account.clone();
        Some(
            read_credential_in_background(move || {
                security_framework::passwords::get_generic_password("dev.macrun.desktop", &account)
                    .map_err(|_| tr("无法从钥匙串读取连接凭据，请重试连接或重新配对").to_owned())
            })
            .await?,
        )
    };
    let mut profiles = Vec::new();
    let mut credentials = std::collections::BTreeMap::new();
    if let Some(token) = &token {
        credentials.insert(
            "primary".to_owned(),
            String::from_utf8(token.clone()).map_err(|e| e.to_string())?,
        );
    }
    profiles.push(macrun::worker::Profile {
        id: "primary".into(),
        name: cfg.server.clone(),
        options: macrun::worker::Options {
            server: cfg.server.clone(),
            cert: cfg.cert.clone().into(),
            token_file: cfg.token_file.clone().into(),
            data: rt.data.join("worker"),
            config: (!cfg.backend_config.is_empty()).then(|| cfg.backend_config.clone().into()),
        },
    });
    for c in &cfg.connections {
        uuid::Uuid::parse_str(&c.id).map_err(|_| tr("无效的连接编号"))?;
        if !c.certificate_fingerprint.is_empty() {
            let bytes = std::fs::read(&c.cert).map_err(|e| e.to_string())?;
            if blake3::hash(&bytes).to_hex().as_str() != c.certificate_fingerprint {
                return Err(tr_format(
                    "{0} 的固定证书已变化，请重新配对",
                    std::slice::from_ref(&c.name),
                ));
            }
        }
        if !c.keychain_account.is_empty() {
            let account = c.keychain_account.clone();
            let token = read_credential_in_background(move || {
                security_framework::passwords::get_generic_password("dev.macrun.desktop", &account)
                    .map_err(|_| tr("无法读取服务器连接凭据").to_owned())
            })
            .await?;
            credentials.insert(
                c.id.clone(),
                String::from_utf8(token).map_err(|e| e.to_string())?,
            );
        }
        profiles.push(macrun::worker::Profile {
            id: c.id.clone(),
            name: c.name.clone(),
            options: macrun::worker::Options {
                server: c.server.clone(),
                cert: c.cert.clone().into(),
                token_file: c.token_file.clone().into(),
                data: rt.data.join("worker/servers").join(&c.id),
                config: (!cfg.backend_config.is_empty()).then(|| cfg.backend_config.clone().into()),
            },
        });
    }
    let result: Result<()> = (|| {
        let mut slot = rt.child.lock().unwrap();
        anyhow::ensure!(
            !rt.migrating.load(Ordering::SeqCst),
            tr("正在迁移旧执行器，请稍后连接")
        );
        anyhow::ensure!(
            !rt.exiting.load(Ordering::SeqCst),
            tr("应用正在退出，未启动执行器")
        );
        // DNS and Keychain authorization can outlive a migration or connection
        // edit. Never spawn with credentials captured before that await.
        anyhow::ensure!(
            *rt.settings.lock().unwrap() == cfg,
            tr("连接配置已变化，请重新连接")
        );
        if let Some(c) = slot.as_mut()
            && c.try_wait()?.is_none()
        {
            anyhow::bail!(tr("执行器已经运行"));
        }
        let bundled = std::env::current_exe()?
            .parent()
            .context("missing application directory")?
            .join("macrun");
        let binary = if bundled.is_file() {
            bundled
        } else if cfg!(debug_assertions) {
            std::env::var_os("MACRUN_DESKTOP_WORKER")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/macrun")
                })
        } else {
            anyhow::bail!("bundled worker is missing");
        };
        let config_path = storage::worker_config(&rt.data, &cfg.backend_config)?;
        for profile in &mut profiles {
            profile.options.config.clone_from(&config_path);
        }
        let worker_data = rt.data.join("worker");
        if !worker_data.join("desktop-policy.json").exists() {
            wire::atomic_json(
                &worker_data.join("desktop-policy.json"),
                // Phase one favours a working setup: desktop control starts enabled
                // and every desktop tier is allowed; users tighten it locally.
                &json!({"paused":false,"desktop_enabled":true}),
            )?;
        }
        if !worker_data.join("safety.json").exists() {
            wire::atomic_json(
                &worker_data.join("safety.json"),
                &macrun::safety::Safety::default(),
            )?;
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(rt.data.join("worker.stderr.log"))?;
        let mut command = Command::new(binary);
        cfg.apply_worker_environment(&mut command);
        command.arg("worker");
        let multi = profiles.len() > 1;
        if multi {
            for profile in profiles.iter().skip(1) {
                for name in ["safety.json", "desktop-policy.json"] {
                    let destination = profile.options.data.join(name);
                    if !destination.exists() {
                        let value: Value =
                            serde_json::from_slice(&std::fs::read(worker_data.join(name))?)?;
                        wire::atomic_json(&destination, &value)?;
                    }
                }
            }
            let path = rt.data.join("worker-connections.json");
            wire::atomic_json(&path, &profiles)?;
            command.arg("--connections").arg(path);
        } else {
            command.args([
                "--server",
                &address.context("missing single-server address")?,
                "--cert",
                &cfg.cert,
                "--token-file",
                &cfg.token_file,
            ]);
            if let Some(path) = config_path {
                command.arg("--config").arg(path);
            }
        }
        command
            .arg("--data")
            .arg(&worker_data)
            .arg("--desktop-data")
            .arg(&rt.data)
            .arg("--control-socket")
            .arg(&rt.socket)
            .arg("--parent-pipe")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log));
        let token = if multi {
            (!credentials.is_empty())
                .then(|| serde_json::to_vec(&credentials))
                .transpose()?
        } else {
            token
        };
        *rt.snapshot.lock().unwrap() = Value::Null;
        if token.is_some() {
            command.arg("--token-stdin");
        }
        let mut child = command.spawn().context(tr("无法启动随应用分发的 worker"))?;
        if let Some(token) = token {
            use std::io::Write;
            let pipe = child.stdin.as_mut().context("missing credential pipe")?;
            pipe.write_all(&(token.len() as u32).to_be_bytes())?;
            pipe.write_all(&token)?;
            pipe.flush()?;
        }
        *slot = Some(child);
        Ok(())
    })();
    result.map_err(|e| e.to_string())?;
    rt.desired_running.store(true, Ordering::SeqCst);
    Ok(())
}
#[tauri::command]
async fn pair(
    uri: String,
    add: Option<bool>,
    rt: tauri::State<'_, Runtime>,
) -> std::result::Result<Value, String> {
    let result:Result<Value>=async {
        {let _guard=configuration_edit_guard(&rt)?;}
        let original=rt.settings.lock().unwrap().clone();
        anyhow::ensure!(add!=Some(true) || original.connections.len()<15,tr("最多可保存 16 台服务器"));
        let (candidate,_) = macrun::pairing::parse(&uri)?;
        anyhow::ensure!(!original.connections.iter().any(|c|c.server==candidate.server),tr("该服务器已经保存，请先移除原连接后重新添加"));
        if add==Some(true) {anyhow::ensure!(original.server!=candidate.server,tr("该服务器已是主连接"));}
        let cert=rt.data.join(format!("paired-{}.der",uuid::Uuid::new_v4()));
        let (invite,token)=macrun::pairing::exchange(&uri,&cert).await?;
        let account=uuid::Uuid::new_v4().to_string();
        let connection_id=if add==Some(true) && !original.server.is_empty() {account.clone()} else {"primary".into()};
        security_framework::passwords::set_generic_password("dev.macrun.desktop",&account,token.as_bytes()).map_err(|_|anyhow::anyhow!(tr("钥匙串写入失败，请检查系统授权并生成新邀请")))?;
        let _guard=configuration_edit_guard(&rt)?;
        let mut current=rt.settings.lock().unwrap();
        anyhow::ensure!(*current==original,tr("连接配置已变化，请重新配对"));
        let mut settings=original;
        if add==Some(true) && !settings.server.is_empty() {
            settings.connections.push(SavedConnection{id:account.clone(),name:invite.server.clone(),server:invite.server,cert:cert.to_string_lossy().into(),token_file:"/dev/null".into(),keychain_account:account,certificate_fingerprint:invite.fingerprint.clone()});
        } else {
            settings.server=invite.server;settings.cert=cert.to_string_lossy().into();settings.token_file="/dev/null".into();settings.keychain_account=account;settings.certificate_fingerprint=invite.fingerprint.clone();
        }
        wire::atomic_json(&rt.data.join("connection.json"),&settings)?;
        *current=settings;
        Ok(json!({"fingerprint":invite.fingerprint,"protocol":invite.protocol,"credentials":"keychain","connection_id":connection_id}))
    }.await;
    result.map_err(|e| e.to_string())
}
#[tauri::command]
fn remove_connection(id: String, rt: tauri::State<Runtime>) -> std::result::Result<(), String> {
    let result: Result<()> = (|| {
        let _guard = configuration_edit_guard(&rt)?;
        let mut current = rt.settings.lock().unwrap();
        let mut next = current.clone();
        anyhow::ensure!(
            next.connections.iter().any(|c| c.id == id),
            tr("未找到连接")
        );
        next.connections.retain(|c| c.id != id);
        wire::atomic_json(&rt.data.join("connection.json"), &next)?;
        *current = next;
        // History and credentials are retained for recovery; no task directory is deleted.
        Ok(())
    })();
    result.map_err(|e| e.to_string())
}
#[tauri::command]
async fn control(
    action: String,
    args: Value,
    rt: tauri::State<'_, Runtime>,
) -> std::result::Result<Value, String> {
    if action.starts_with("metrics_") {
        let profiles = metrics_profiles(&rt);
        return macrun::metrics::query(profiles, &action, args)
            .await
            .map_err(|e| e.to_string());
    }
    if ![
        "pause",
        "desktop",
        "stop_all",
        "cancel",
        "tools",
        "snapshot",
        "safety",
        "approve",
        "yield",
        "restart_backend",
        "task_detail",
        "task_list",
        "task_storage",
        "task_delete",
        "prune",
        "observe",
        "self_test",
        "revoke_rule",
    ]
    .contains(&action.as_str())
    {
        return Err(tr("不支持的控制操作").into());
    }
    local::request(&rt.socket, &action, args)
        .await
        .map_err(|e| e.to_string())
}
fn metrics_profiles(rt: &Runtime) -> Vec<macrun::metrics::Profile> {
    let cfg = rt.settings.lock().unwrap().clone();
    let mut profiles = vec![macrun::metrics::Profile {
        id: "primary".into(),
        name: cfg.server,
        data: rt.data.join("worker"),
    }];
    for c in cfg.connections {
        if uuid::Uuid::parse_str(&c.id).is_ok() {
            profiles.push(macrun::metrics::Profile {
                id: c.id.clone(),
                name: c.name,
                data: rt.data.join("worker/servers").join(c.id),
            });
        }
    }
    profiles
}
#[tauri::command]
async fn export_metrics(
    app: tauri::AppHandle,
    args: Value,
    format: String,
    rt: tauri::State<'_, Runtime>,
) -> std::result::Result<Value, String> {
    use tauri_plugin_dialog::DialogExt;
    if !["json", "csv"].contains(&format.as_str()) {
        return Err(tr("不支持的导出格式").into());
    }
    let profiles = metrics_profiles(&rt);
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_file_name(format!("macrun-performance.{format}"))
        .add_filter(tr("性能数据"), &[&format])
        .save_file(move |path| {
            let _ = tx.send(path);
        });
    let Some(path) = rx.await.map_err(|e| e.to_string())? else {
        return Ok(json!({"cancelled":true}));
    };
    let path = path.into_path().map_err(|e| e.to_string())?;
    let count = macrun::metrics::export(profiles, args, format, path)
        .await
        .map_err(|e| e.to_string())?;
    Ok(json!({"count":count,"cancelled":false}))
}
#[tauri::command]
async fn stop_worker(
    only_if_idle: Option<bool>,
    rt: tauri::State<'_, Runtime>,
) -> std::result::Result<(), String> {
    let was_desired = rt.desired_running.swap(false, Ordering::SeqCst);
    if let Err(error) = local::request(
        &rt.socket,
        "shutdown",
        json!({"only_if_idle": only_if_idle.unwrap_or(false)}),
    )
    .await
    {
        rt.desired_running.store(was_desired, Ordering::SeqCst);
        return Err(error.to_string());
    }
    // Retain the child until it is reaped; a new start checks try_wait.
    // Pairing must wait for the actual process exit, rather than a shutdown acknowledgement.
    if only_if_idle == Some(true) {
        for _ in 0..100 {
            let running = rt
                .child
                .lock()
                .unwrap()
                .as_mut()
                .is_some_and(|c| c.try_wait().ok().flatten().is_none());
            if !running {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        return Err(tr("执行器仍在退出，请稍候重试；已有连接配置已保留").into());
    }
    Ok(())
}
#[tauri::command]
async fn exit_app(
    force: bool,
    app: tauri::AppHandle,
    rt: tauri::State<'_, Runtime>,
) -> std::result::Result<(), String> {
    if rt.migrating.load(Ordering::SeqCst) {
        return Err(tr("正在迁移旧执行器，请等待完成后退出").into());
    }
    let running = rt
        .child
        .lock()
        .unwrap()
        .as_mut()
        .is_some_and(|c| c.try_wait().ok().flatten().is_none());
    if running {
        let state = local::request(&rt.socket, "snapshot", json!({})).await;
        if !force
            && state
                .as_ref()
                .map_or(true, |s| s["active_count"].as_u64().unwrap_or(0) > 0)
        {
            return Err(tr("仍有任务运行或状态未知，请确认退出。").into());
        }
        let was_desired = rt.desired_running.swap(false, Ordering::SeqCst);
        if let Err(e) = local::request(&rt.socket, "shutdown", json!({"only_if_idle":!force})).await
        {
            if force {
                // Closing the owned stdin pipe also requests a graceful worker shutdown.
                if let Some(c) = rt.child.lock().unwrap().as_mut() {
                    c.stdin.take();
                }
            } else {
                rt.desired_running.store(was_desired, Ordering::SeqCst);
                return Err(e.to_string());
            }
            return Err(tr_format(
                "已请求执行器停止，请稍后再退出：{0}",
                &[format!("{e}")],
            ));
        }
    }
    let _lifecycle = rt.child.lock().unwrap();
    if rt.migrating.load(Ordering::SeqCst) {
        return Err(tr("正在迁移旧执行器，请等待完成后退出").into());
    }
    rt.desired_running.store(false, Ordering::SeqCst);
    rt.exiting.store(true, Ordering::SeqCst);
    app.exit(0);
    Ok(())
}
#[tauri::command]
fn open_log(task_id: Option<String>, rt: tauri::State<Runtime>) -> std::result::Result<(), String> {
    let p = if let Some(id) = task_id {
        let id = uuid::Uuid::parse_str(&id).map_err(|_| tr("无效任务编号"))?;
        rt.data
            .join("worker/tasks")
            .join(id.to_string())
            .join("output.log")
    } else {
        rt.data.join("worker.log")
    };
    if !p.is_file() {
        return Err(tr("当前任务没有文本日志").into());
    }
    Command::new("open")
        .arg(p)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}
#[tauri::command]
async fn autostart(enabled: bool, app: tauri::AppHandle) -> std::result::Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let result = if enabled {
            app.autolaunch().enable()
        } else {
            app.autolaunch().disable()
        }
        .map_err(|e| e.to_string());
        *app.state::<Runtime>().system_state.lock().unwrap() = None;
        result
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
fn open_main(app: tauri::AppHandle, route: String) {
    show(&app, Some(&route));
    #[cfg(target_os = "macos")]
    native_panel::hide();
    if let Some(w) = app.get_webview_window("tray") {
        let _ = w.hide();
    }
}
#[tauri::command]
fn request_quit(app: tauri::AppHandle) {
    request_exit(&app);
}
fn request_exit(app: &tauri::AppHandle) {
    if app.state::<Runtime>().migrating.load(Ordering::SeqCst) {
        show(app, None);
        let _ = app.emit("control-error", tr("正在迁移旧执行器，请等待完成后退出"));
        return;
    }
    show(app, None);
    let _ = app.emit("exit-requested", ());
}
fn isolated_preview() -> bool {
    cfg!(debug_assertions) && std::env::var_os("MACRUN_DESKTOP_DATA").is_some()
}
fn main() {
    let builder = tauri::Builder::default();
    // A debug fixture may run beside the installed app without stealing its shortcut
    // or redirecting its launch. Release builds always retain single-instance safety.
    let builder = if isolated_preview() {
        builder
    } else {
        builder.plugin(tauri_plugin_single_instance::init(|app, _, _| {
            show(app, None)
        }))
    };
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut app = builder
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::Builder::new().build())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _, event| {
                    if event.state() == ShortcutState::Pressed {
                        let app = app.clone();
                        tauri::async_runtime::spawn(async move {
                            let rt = app.state::<Runtime>();
                            if let Err(e) = local::request(&rt.socket, "stop_all", json!({})).await
                            {
                                let _ = app.emit("control-error", e.to_string());
                            }
                        });
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            app_state,
            set_main_mode,
            resize_panel,
            save_settings,
            save_preferences,
            pair,
            remove_connection,
            native::input_status,
            native::notify_task,
            native::permissions,
            native::open_permission,
            native::open_workspace,
            native::backend_config,
            native::save_backends,
            native::diagnostics,
            native::connection_check,
            cua_driver::cua_status,
            cua_driver::install_cua_driver,
            cua_driver::configure_cua_driver,
            cua_driver::grant_cua_permissions,
            native::migrate_legacy,
            start_worker,
            control,
            storage::storage_request,
            storage::storage_totals,
            storage::storage_watch_roots,
            export_metrics,
            stop_worker,
            exit_app,
            open_log,
            autostart,
            open_main,
            request_quit
        ])
        .setup(|app| {
            let data = if cfg!(debug_assertions) {
                std::env::var_os("MACRUN_DESKTOP_DATA")
                    .map(PathBuf::from)
                    .unwrap_or(app.path().app_data_dir()?)
            } else {
                app.path().app_data_dir()?
            };
            std::fs::create_dir_all(&data)?;
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700))?;
            let settings = std::fs::read(data.join("connection.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            // macOS Unix socket paths are short; this dedicated 0700 directory is deterministic per data root.
            let hash = blake3::hash(data.to_string_lossy().as_bytes())
                .to_hex()
                .to_string();
            let socket = std::env::temp_dir()
                .join(format!("macrun-desktop-{}", &hash[..16]))
                .join("control.sock");
            let preferences: Preferences = std::fs::read(data.join("preferences.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            localization::apply(preferences.language);
            app.manage(Runtime {
                data,
                socket,
                child: Mutex::new(None),
                snapshot: Mutex::new(Value::Null),
                settings: Mutex::new(settings),
                preferences: Mutex::new(preferences),
                exiting: AtomicBool::new(false),
                starting: AtomicBool::new(false),
                desired_running: AtomicBool::new(false),
                migrating: AtomicBool::new(false),
                window_layout: Mutex::new(WindowLayout::default()),
                system_state: Mutex::new(None),
            });
            app.manage(Mutex::new(None::<tray::Presentation>));
            app.manage(Mutex::new(None::<storage::Cached>));
            let handle = app.handle().clone();
            if !isolated_preview() {
                app.global_shortcut().register("Control+Alt+Super+Period")?;
            }
            tauri::tray::TrayIconBuilder::with_id("macrun")
                .icon(tray_image(tray::TrayState::Offline))
                .icon_as_template(true)
                .tooltip(tr("Macrun · 本机执行器"))
                .on_tray_icon_event(|icon, event| {
                    if let tauri::tray::TrayIconEvent::Click {
                        button_state: tauri::tray::MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_tray(icon.app_handle(), true);
                    }
                })
                .build(app)?;
            #[cfg(target_os = "macos")]
            native_panel::init(app.handle());
            #[cfg(not(target_os = "macos"))]
            tauri::WebviewWindowBuilder::new(
                app,
                "tray",
                tauri::WebviewUrl::App("index.html?tray=1".into()),
            )
            .title(tr("Macrun · 菜单栏"))
            .shadow(false)
            .inner_size(352., 510.)
            .resizable(false)
            .decorations(false)
            .transparent(true)
            .always_on_top(true)
            .skip_taskbar(true)
            .visible(false)
            .build()?;
            tauri::WebviewWindowBuilder::new(
                app,
                "overlay",
                tauri::WebviewUrl::App("index.html?overlay=1".into()),
            )
            .title(tr("Macrun · 屏幕提示"))
            .inner_size(600., 64.)
            .resizable(false)
            .decorations(false)
            .transparent(true)
            .always_on_top(true)
            .skip_taskbar(true)
            .visible(false)
            .content_protected(true)
            .build()?;
            for (i, monitor) in app.available_monitors()?.iter().enumerate() {
                let p = monitor.position();
                let size = monitor.size();
                let width = size.width as f64;
                let height = size.height as f64;
                let rects = [
                    (0., 0., width, 3.),
                    (0., height - 3., width, 3.),
                    (0., 0., 3., height),
                    (width - 3., 0., 3., height),
                ];
                for (side, (x, y, w, h)) in rects.iter().enumerate() {
                    let border = tauri::WebviewWindowBuilder::new(
                        app,
                        format!("border-{i}-{side}"),
                        tauri::WebviewUrl::App("index.html?border=1".into()),
                    )
                    .title(tr_format(
                        "Macrun · 屏幕边框 {0}-{1}",
                        &[format!("{}", i + 1), format!("{}", side + 1)],
                    ))
                    .decorations(false)
                    .resizable(false)
                    .focusable(false)
                    .focused(false)
                    .always_on_top(true)
                    .skip_taskbar(true)
                    .visible(false)
                    .content_protected(true)
                    .build()?;
                    border.set_size(tauri::PhysicalSize::new(*w as u32, *h as u32))?;
                    border.set_position(tauri::PhysicalPosition::new(
                        p.x as f64 + x,
                        p.y as f64 + y,
                    ))?;
                    border.set_ignore_cursor_events(true)?;
                }
                if i == 0
                    && let Some(w) = app.get_webview_window("overlay")
                {
                    w.set_position(tauri::PhysicalPosition::new(
                        p.x as f64 + (width - 600. * monitor.scale_factor()) / 2.,
                        p.y as f64 + 32. * monitor.scale_factor(),
                    ))?;
                }
            }
            native_menu(app.handle())?;
            app.on_menu_event(|app, event| match event.id().as_ref() {
                "open-main" => show(app, None),
                "open-panel" => show_tray(app, false),
                "open-settings" => show(app, Some("settings")),
                "request-quit" => request_exit(app),
                _ => {}
            });
            unsafe {
                native::macrun_monitor_start();
            }
            let monitor = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let configured = !monitor
                    .state::<Runtime>()
                    .settings
                    .lock()
                    .unwrap()
                    .server
                    .is_empty();
                if configured
                    && monitor
                        .state::<Runtime>()
                        .preferences
                        .lock()
                        .unwrap()
                        .auto_connect
                    && let Err(e) = start_worker(monitor.clone(), monitor.state::<Runtime>()).await
                {
                    let _ = monitor.emit("control-error", e);
                }
                let mut sequence = 0;
                let mut budget = supervisor::RestartBudget::default();
                let mut last_yield = 0;
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let rt = monitor.state::<Runtime>();
                    if rt.exiting.load(Ordering::SeqCst) {
                        break;
                    }
                    let current = unsafe { native::macrun_input_sequence() };
                    if current != sequence && rt.preferences.lock().unwrap().yield_input {
                        sequence = current;
                        if macrun::model::now() - last_yield > 500 {
                            let _ = local::request(&rt.socket, "yield", json!({})).await;
                            last_yield = macrun::model::now();
                        }
                    }
                    let running = rt
                        .child
                        .lock()
                        .unwrap()
                        .as_mut()
                        .is_some_and(|c| c.try_wait().ok().flatten().is_none());
                    let desired = rt.desired_running.load(Ordering::SeqCst);
                    // A user-initiated start may be waiting on Keychain. Do not
                    // consume recovery attempts or report duplicate-start errors.
                    if rt.starting.load(Ordering::SeqCst) {
                        continue;
                    }
                    if budget.tick(macrun::model::now(), running, desired) {
                        if let Err(e) =
                            start_worker(monitor.clone(), monitor.state::<Runtime>()).await
                        {
                            let _ = monitor.emit("control-error", e);
                        }
                    } else if budget.take_exhausted_notice(running, desired) {
                        let _ = monitor.emit(
                            "control-error",
                            tr("执行器连续退出，已暂停自动重试。请查看日志后在设置中重新连接。"),
                        );
                    }
                }
            });
            let tray_handle = handle.clone();
            tauri::async_runtime::spawn(async move {
                while !tray_handle
                    .state::<Runtime>()
                    .exiting
                    .load(Ordering::SeqCst)
                {
                    storage::refresh_tray(&tray_handle).await;
                    tokio::time::sleep(Duration::from_secs(20)).await;
                }
            });
            tauri::async_runtime::spawn(async move {
                loop {
                    let sock = handle.state::<Runtime>().socket.clone();
                    let session: Result<()> = async {
                        let mut stream = tokio::net::UnixStream::connect(sock).await?;
                        wire::send(&mut stream, &json!({"action":"subscribe"})).await?;
                        loop {
                            let mut v: Value = wire::recv(&mut stream).await?;
                            let rt = handle.state::<Runtime>();
                            if let Some(summary) = *handle
                                .state::<Mutex<Option<storage::Cached>>>()
                                .lock()
                                .unwrap()
                                && v.is_object()
                            {
                                v["storage_inventory"] = json!(summary.totals);
                            }
                            *rt.snapshot.lock().unwrap() = v.clone();
                            let active = v["tasks"].as_array().is_some_and(|tasks| {
                                tasks
                                    .iter()
                                    .any(|t| t["kind"] == "mcp.call" && t["status"] == "running")
                            });
                            let preferences = handle
                                .state::<Runtime>()
                                .preferences
                                .lock()
                                .unwrap()
                                .clone();
                            unsafe {
                                native::macrun_keep_awake(active && preferences.keep_awake);
                            }
                            let observing = v["tasks"].as_array().is_some_and(|ts| {
                                ts.iter().any(|t| {
                                    t["status"] == "running"
                                        && (t["arguments"]["local_observation"] == true
                                            || ["screenshot", "observe", "capture"].iter().any(
                                                |s| {
                                                    t["arguments"]["tool"]
                                                        .as_str()
                                                        .unwrap_or("")
                                                        .to_lowercase()
                                                        .contains(s)
                                                },
                                            ))
                                })
                            });
                            overlay_visible(
                                &handle,
                                active && preferences.show_overlay && !observing,
                            );
                            tray_status(&handle, &v);
                            #[cfg(target_os = "macos")]
                            native_panel::update(&handle, &v);
                            // Border windows are static and do not need a worker subscription.
                            let _ = handle.emit_to("main", "worker-state", &v);
                            for label in ["overlay", "tray"] {
                                if let Some(window) = handle.get_webview_window(label)
                                    && window.is_visible().unwrap_or(false)
                                {
                                    let _ = window.emit("worker-state", &v);
                                }
                            }
                        }
                    }
                    .await;
                    if session.is_err() {
                        unsafe {
                            native::macrun_keep_awake(false);
                        }
                        overlay_visible(&handle, false);
                        let rt = handle.state::<Runtime>();
                        *rt.snapshot.lock().unwrap() = Value::Null;
                        *handle
                            .state::<Mutex<Option<storage::Cached>>>()
                            .lock()
                            .unwrap() = None;
                        tray_status(&handle, &Value::Null);
                        #[cfg(target_os = "macos")]
                        native_panel::update(&handle, &Value::Null);
                        let _ = handle.emit("worker-unavailable", ());
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            });
            Ok(())
        })
        .on_window_event(|w, e| match e {
            tauri::WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = w.hide();
                #[cfg(target_os = "macos")]
                if w.label() == "main" {
                    let _ = w
                        .app_handle()
                        .set_activation_policy(tauri::ActivationPolicy::Accessory);
                }
            }
            tauri::WindowEvent::Focused(false) if w.label() == "tray" => {
                let _ = w.hide();
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("cannot build Macrun Desktop");
    #[cfg(target_os = "macos")]
    app.set_activation_policy(tauri::ActivationPolicy::Accessory);
    app.run(|app, event| {
        if matches!(event, tauri::RunEvent::Ready) {
            native::set_application_icon();
        }
        if let tauri::RunEvent::ExitRequested { api, .. } = event
            && !app.state::<Runtime>().exiting.load(Ordering::SeqCst)
        {
            api.prevent_exit();
            request_exit(app);
        }
    });
}

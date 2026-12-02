#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeDelta, Utc};
use llm_usage_board::{alerts, core, providers, storage, ui, updater};
use serde::{Deserialize, Serialize};
use slint::{
    CloseRequestResponse, ComponentHandle, Model, ModelRc, PhysicalPosition, PhysicalSize,
    SharedString, Timer, TimerMode, VecModel, Weak,
};

use core::{AsyncPoller, BackoffPolicy, ProviderId, ProviderOrigin, UsageSnapshot, UsageStatus};
use providers::{CloudProvider, LocalAntigravityProvider, LocalCodexProvider, UsageProvider};
use storage::{AppSettings, Storage, WindowPosition, WindowSize};
use ui::{
    CLOUD_PROVIDERS_ORDERED, LOCAL_PROVIDERS_ORDERED, TrayCommand, TrayController, UiBoardRow,
    UiCloudKeyConfig, UiHistorySeries, UiLocalCliConfig, UiSidebarProvider, UiSortColumn,
    UiThemeMode, UiTone, format_tray_tooltip,
};
use updater::{DownloadProgress, GitHubUpdater, Release};

slint::include_modules!();

const POLL_INTERVAL: Duration = Duration::from_secs(60);
const TRAY_POLL_INTERVAL: Duration = Duration::from_millis(150);
const SYSTEM_THEME_CHECK_INTERVAL: Duration = Duration::from_secs(10);
const HISTORY_RETENTION_DAYS: i64 = 30;
const DEFAULT_UPDATE_OWNER: &str = "Caspi7";
const DEFAULT_UPDATE_REPO: &str = "llm-usage-board";

thread_local! {
    static APP_STATE: RefCell<Option<Rc<RefCell<AppState>>>> = const { RefCell::new(None) };
}

fn with_app_state<R>(f: impl FnOnce(&Rc<RefCell<AppState>>) -> R) -> Option<R> {
    let state = APP_STATE.with(|slot| slot.borrow().clone())?;
    Some(f(&state))
}

#[cfg(windows)]
mod single_instance {
    use std::io;

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND,
    };
    use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex};
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, IsWindowVisible, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };
    use windows::core::{PCWSTR, w};

    const MUTEX_NAME: PCWSTR = w!("Local\\LlmUsageBoardSingleInstance");

    pub enum MutexAcquire {
        Acquired(SingleInstanceMutex),
        AlreadyRunning,
    }

    pub struct SingleInstanceMutex {
        handle: Option<HANDLE>,
    }

    impl SingleInstanceMutex {
        pub fn acquire() -> io::Result<MutexAcquire> {
            // SAFETY: MUTEX_NAME is a static null-terminated UTF-16 string.
            let handle = unsafe { CreateMutexW(None, true, MUTEX_NAME) }.map_err(io::Error::from)?;
            // SAFETY: Immediately reads the thread-local Win32 error set by CreateMutexW.
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                // SAFETY: `handle` is a valid handle returned by CreateMutexW.
                let _ = unsafe { CloseHandle(handle) };
                focus_existing_window();
                return Ok(MutexAcquire::AlreadyRunning);
            }
            Ok(MutexAcquire::Acquired(Self {
                handle: Some(handle),
            }))
        }

        pub fn release(&mut self) -> io::Result<()> {
            if let Some(handle) = self.handle.take() {
                // SAFETY: `handle` was created on this thread with initial ownership.
                let _ = unsafe { ReleaseMutex(handle) };
                // SAFETY: `handle` is an open kernel handle owned exclusively by this struct.
                unsafe { CloseHandle(handle) }.map_err(io::Error::from)?;
            }
            Ok(())
        }

        pub fn reacquire(&mut self) -> io::Result<()> {
            if self.handle.is_some() {
                return Ok(());
            }
            // SAFETY: MUTEX_NAME is a static null-terminated UTF-16 string.
            let handle = unsafe { CreateMutexW(None, true, MUTEX_NAME) }.map_err(io::Error::from)?;
            // SAFETY: Immediately reads the thread-local Win32 error set by CreateMutexW.
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                // SAFETY: `handle` is a valid handle returned by CreateMutexW.
                let _ = unsafe { CloseHandle(handle) };
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another instance acquired the single-instance mutex",
                ));
            }
            self.handle = Some(handle);
            Ok(())
        }
    }

    impl Drop for SingleInstanceMutex {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                // SAFETY: `handle` is released and closed once on the owning thread.
                let _ = unsafe { ReleaseMutex(handle) };
                let _ = unsafe { CloseHandle(handle) };
            }
        }
    }

    fn focus_existing_window() {
        let title: Vec<u16> = format!("LLM Usage Board v{}\0", env!("CARGO_PKG_VERSION"))
            .encode_utf16()
            .collect();
        // SAFETY: `title` is null-terminated UTF-16 and lives for the call.
        if let Ok(hwnd) = unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) }
            && hwnd != HWND::default()
            && unsafe { IsWindowVisible(hwnd).as_bool() }
        {
            // SAFETY: `hwnd` is a valid visible top-level window from FindWindowW.
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }
}

#[cfg(not(windows))]
mod single_instance {
    use std::io;

    pub enum MutexAcquire {
        Acquired(SingleInstanceMutex),
        AlreadyRunning,
    }

    pub struct SingleInstanceMutex;

    impl SingleInstanceMutex {
        pub fn acquire() -> io::Result<MutexAcquire> {
            Ok(MutexAcquire::Acquired(Self))
        }

        pub fn release(&mut self) -> io::Result<()> {
            Ok(())
        }

        pub fn reacquire(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}

use single_instance::{MutexAcquire, SingleInstanceMutex};

#[cfg(windows)]
mod win32_windows {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, GetWindowTextW, IsIconic, IsWindow, SW_RESTORE, SW_SHOW,
        SetForegroundWindow, ShowWindow,
    };

    pub fn is_valid_hwnd(hwnd_raw: isize) -> bool {
        if hwnd_raw == 0 {
            return false;
        }
        // SAFETY: Win32 validates the window handle.
        unsafe { IsWindow(HWND(hwnd_raw as *mut _)).as_bool() }
    }

    pub fn find_thread_window_by_title(expected_title: &str) -> Option<isize> {
        find_thread_window_matching(|title| title == expected_title)
    }

    pub fn find_thread_window_by_prefix(prefix: &str) -> Option<isize> {
        find_thread_window_matching(|title| title.starts_with(prefix))
    }

    fn find_thread_window_matching(mut predicate: impl FnMut(&str) -> bool) -> Option<isize> {
        struct Search<'a> {
            predicate: &'a mut dyn FnMut(&str) -> bool,
            found: isize,
        }

        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            if hwnd.0.is_null() {
                return BOOL(1);
            }
            // SAFETY: `lparam` points to `Search` on the stack for the duration of `EnumThreadWindows`.
            let search = unsafe { &mut *(lparam.0 as *mut Search<'_>) };
            let mut buf = [0u16; 256];
            // SAFETY: `hwnd` is a valid enumerated handle and `buf` is writable.
            let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
            if len > 0 {
                let title = String::from_utf16_lossy(&buf[..len as usize]);
                if (search.predicate)(&title) {
                    search.found = hwnd.0 as isize;
                    return BOOL(0);
                }
            }
            BOOL(1)
        }

        let mut search = Search {
            predicate: &mut predicate,
            found: 0,
        };
        // SAFETY: `GetCurrentThreadId` has no preconditions.
        let tid = unsafe { GetCurrentThreadId() };
        let lparam = LPARAM((&mut search as *mut Search<'_>) as isize);
        // SAFETY: `enum_proc` and `lparam` remain valid for the duration of `EnumThreadWindows`.
        unsafe {
            let _ = EnumThreadWindows(tid, Some(enum_proc), lparam);
        }
        (search.found != 0).then_some(search.found)
    }

    pub fn bring_to_foreground(hwnd_raw: isize) {
        if hwnd_raw == 0 {
            return;
        }
        let hwnd = HWND(hwnd_raw as *mut _);
        // SAFETY: Win32 validates `hwnd`.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(not(windows))]
mod win32_windows {
    pub fn is_valid_hwnd(_hwnd_raw: isize) -> bool {
        false
    }

    pub fn window_title(_hwnd_raw: isize) -> Option<String> {
        None
    }

    pub fn find_thread_window_by_title(_expected_title: &str) -> Option<isize> {
        None
    }

    pub fn find_thread_window_by_prefix(_prefix: &str) -> Option<isize> {
        None
    }

    pub fn bring_to_foreground(_hwnd_raw: isize) {}
}

struct AppDirs {
    db_path: PathBuf,
    secrets_dir: PathBuf,
    providers_path: PathBuf,
    updates_dir: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ProviderPreferences {
    local_auto_detect: HashMap<String, bool>,
    cloud_enabled: HashMap<String, bool>,
}

struct UiModels {
    local_sidebar: Rc<VecModel<SidebarProviderItem>>,
    cloud_sidebar: Rc<VecModel<SidebarProviderItem>>,
    local_providers: Rc<VecModel<LocalCliConfig>>,
    cloud_providers: Rc<VecModel<CloudProviderConfig>>,
    board_rows: Rc<VecModel<UsageBoardRow>>,
    history_series: Rc<VecModel<HistorySeries>>,
}

impl UiModels {
    fn new() -> Self {
        Self {
            local_sidebar: Rc::new(VecModel::default()),
            cloud_sidebar: Rc::new(VecModel::default()),
            local_providers: Rc::new(VecModel::default()),
            cloud_providers: Rc::new(VecModel::default()),
            board_rows: Rc::new(VecModel::default()),
            history_series: Rc::new(VecModel::default()),
        }
    }

    fn bind(
        &self,
        app: &MainWindow,
        widget: &DesktopWidgetWindow,
        taskbar_monitor: &TaskbarMonitorWindow,
    ) {
        app.set_local_sidebar_items(ModelRc::from(self.local_sidebar.clone()));
        app.set_cloud_sidebar_items(ModelRc::from(self.cloud_sidebar.clone()));
        app.set_local_providers(ModelRc::from(self.local_providers.clone()));
        app.set_cloud_providers(ModelRc::from(self.cloud_providers.clone()));
        app.set_board_rows(ModelRc::from(self.board_rows.clone()));
        app.set_history_series(ModelRc::from(self.history_series.clone()));
        widget.set_board_rows(ModelRc::from(self.board_rows.clone()));
        taskbar_monitor.set_board_rows(ModelRc::from(self.board_rows.clone()));
    }
}

struct AppState {
    app: Weak<MainWindow>,
    widget: Weak<DesktopWidgetWindow>,
    taskbar_monitor: Weak<TaskbarMonitorWindow>,
    taskbar_monitor_visible: bool,
    main_hwnd: Option<isize>,
    widget_hwnd: Option<isize>,
    window_bounds_dirty: bool,
    window_size: Option<WindowSize>,
    drag_save_timer: Timer,
    models: UiModels,
    tray: Option<TrayController>,
    mutex: SingleInstanceMutex,
    storage: Storage,
    settings: AppSettings,
    theme_mode: UiThemeMode,
    system_dark: bool,
    secrets_dir: PathBuf,
    providers_path: PathBuf,
    updates_dir: PathBuf,
    runtime: Arc<tokio::runtime::Runtime>,
    local_auto_detect: HashMap<ProviderId, bool>,
    cloud_keys: HashMap<ProviderId, String>,
    cloud_enabled: HashMap<ProviderId, bool>,
    cloud_last_tested: HashMap<ProviderId, String>,
    cloud_test_snapshots: HashMap<ProviderId, UsageSnapshot>,
    cloud_testing: HashSet<ProviderId>,
    snapshots: HashMap<ProviderId, UsageSnapshot>,
    burn_rates: HashMap<ProviderId, f64>,
    alerts: alerts::ThresholdEvaluator,
    poll_cycle_id: u64,
    shared_cycle_id: Arc<AtomicU64>,
    active_pollers: Vec<Arc<AsyncPoller>>,
    poll_tasks: Vec<tokio::task::JoinHandle<()>>,
    expected_in_cycle: usize,
    completed_in_cycle: HashSet<ProviderId>,
    poll_started_at: Instant,
    is_polling: bool,
    test_generations: HashMap<ProviderId, u64>,
    local_scan_generations: HashMap<ProviderId, u64>,
    filter_query: String,
    origin_filter_mode: i32,
    sort_column: UiSortColumn,
    sort_ascending: bool,
    selected_provider_id: String,
    history_window_days: i32,
    updater: Option<GitHubUpdater>,
    pending_release: Option<Arc<Release>>,
    update_checking: bool,
    update_downloading: bool,
    update_check_generation: u64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mutex = match SingleInstanceMutex::acquire()? {
        MutexAcquire::Acquired(mutex) => mutex,
        MutexAcquire::AlreadyRunning => return Ok(()),
    };

    let dirs = resolve_app_dirs()?;
    let storage = Storage::open(&dirs.db_path)?;
    let _ = storage.prune_before(Utc::now() - TimeDelta::days(HISTORY_RETENTION_DAYS));
    let _ = storage.maintenance(64);

    let settings = storage.load_settings()?;
    let window_size = storage.load_window_size()?
        .filter(|size| size.width > 0 && size.height > 0);
    let theme_mode = UiThemeMode::from_str_lossy(&settings.theme);
    let system_dark = ui::detect_system_dark_mode();

    let cloud_keys = load_all_cloud_keys(&dirs.secrets_dir);
    let prefs = load_preferences(&dirs.providers_path);
    let (local_auto_detect, cloud_enabled) = resolve_provider_flags(&prefs, &cloud_keys);

    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("llm-usage-worker")
            .build()?,
    );

    let widget = DesktopWidgetWindow::new()?;
    let taskbar_monitor = TaskbarMonitorWindow::new()?;
    let app = MainWindow::new()?;
    let tray = TrayController::new("LLM Usage Board").ok();
    let tray_available = tray.is_some();

    let models = UiModels::new();
    models.bind(&app, &widget, &taskbar_monitor);

    let slint_theme = to_slint_theme(theme_mode);
    let widget_palette = Palette::get(&widget);
    widget_palette.set_system_dark(system_dark);
    widget_palette.set_mode(slint_theme);

    let monitor_palette = Palette::get(&taskbar_monitor);
    monitor_palette.set_system_dark(system_dark);
    monitor_palette.set_mode(slint_theme);

    let app_palette = Palette::get(&app);
    app_palette.set_system_dark(system_dark);
    app_palette.set_mode(slint_theme);

    app.set_current_version(SharedString::from(env!("CARGO_PKG_VERSION")));
    app.set_latest_version(SharedString::from(env!("CARGO_PKG_VERSION")));
    app.set_auto_check_updates(settings.auto_update);
    app.set_history_window_days(1);
    widget.set_status_text(app.get_status_text());
    taskbar_monitor.set_status_text(app.get_status_text());

    if let Some(size) = window_size {
        widget.window().set_size(PhysicalSize::new(size.width as u32, size.height as u32));
    }
    let (init_x, init_y) = target_widget_position(&settings, window_size);
    widget
        .window()
        .set_position(PhysicalPosition::new(init_x, init_y));

    let updater = build_updater().ok();
    let auto_update = settings.auto_update;

    let state = Rc::new(RefCell::new(AppState {
        app: app.as_weak(),
        widget: widget.as_weak(),
        taskbar_monitor: taskbar_monitor.as_weak(),
        taskbar_monitor_visible: false,
        main_hwnd: None,
        widget_hwnd: None,
        window_bounds_dirty: false,
        window_size,
        drag_save_timer: Timer::default(),
        models,
        tray,
        mutex,
        storage,
        settings,
        theme_mode,
        system_dark,
        secrets_dir: dirs.secrets_dir,
        providers_path: dirs.providers_path,
        updates_dir: dirs.updates_dir,
        runtime: Arc::clone(&runtime),
        local_auto_detect,
        cloud_keys,
        cloud_enabled,
        cloud_last_tested: HashMap::new(),
        cloud_test_snapshots: HashMap::new(),
        cloud_testing: HashSet::new(),
        snapshots: HashMap::new(),
        burn_rates: HashMap::new(),
        alerts: alerts::ThresholdEvaluator::default(),
        poll_cycle_id: 0,
        shared_cycle_id: Arc::new(AtomicU64::new(0)),
        active_pollers: Vec::new(),
        poll_tasks: Vec::new(),
        expected_in_cycle: 0,
        completed_in_cycle: HashSet::new(),
        poll_started_at: Instant::now(),
        is_polling: false,
        test_generations: HashMap::new(),
        local_scan_generations: HashMap::new(),
        filter_query: String::new(),
        origin_filter_mode: 0,
        sort_column: UiSortColumn::Provider,
        sort_ascending: true,
        selected_provider_id: String::new(),
        history_window_days: 1,
        updater,
        pending_release: None,
        update_checking: false,
        update_downloading: false,
        update_check_generation: 0,
    }));

    APP_STATE.with(|slot| {
        *slot.borrow_mut() = Some(Rc::clone(&state));
    });

    {
        let mut st = state.borrow_mut();
        sync_all_ui(&mut st);
    }

    wire_callbacks(&app, &state);
    wire_widget_callbacks(&widget, &state, tray_available);
    wire_taskbar_monitor_callbacks(&taskbar_monitor, &state);

    widget.show()?;
    pin_and_position_widget(&state);
    toggle_taskbar_monitor(&state);

    Timer::single_shot(Duration::from_millis(50), || {
        with_app_state(pin_and_position_widget);
    });
    Timer::single_shot(Duration::from_millis(250), || {
        with_app_state(pin_and_position_widget);
    });

    Timer::single_shot(Duration::ZERO, || {
        with_app_state(|state_rc| {
            start_poll_cycle(&mut state_rc.borrow_mut());
        });
    });

    if auto_update {
        with_app_state(|state_rc| {
            trigger_update_check(&mut state_rc.borrow_mut(), false);
        });
    }

    let tray_timer = Timer::default();
    tray_timer.start(TimerMode::Repeated, TRAY_POLL_INTERVAL, || {
        drain_tray_events();
    });

    let theme_timer = Timer::default();
    theme_timer.start(TimerMode::Repeated, SYSTEM_THEME_CHECK_INTERVAL, || {
        schedule_system_theme_check();
    });

    slint::run_event_loop_until_quit()?;

    drop(tray_timer);
    drop(theme_timer);
    shutdown_cleanup(&state);
    APP_STATE.with(|slot| {
        *slot.borrow_mut() = None;
    });
    drop(state);

    if let Ok(rt) = Arc::try_unwrap(runtime) {
        rt.shutdown_timeout(Duration::from_millis(150));
    }

    std::process::exit(0);
}

fn resolve_app_dirs() -> io::Result<AppDirs> {
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join("AppData").join("Local")))
        .unwrap_or_else(std::env::temp_dir);

    let root = base.join("LlmUsageBoard");
    let secrets_dir = root.join("secrets");
    let updates_dir = root.join("updates");

    fs::create_dir_all(&root)?;
    fs::create_dir_all(&secrets_dir)?;
    fs::create_dir_all(&updates_dir)?;

    Ok(AppDirs {
        db_path: root.join("usage.db"),
        secrets_dir,
        providers_path: root.join("providers.json"),
        updates_dir,
    })
}

fn build_updater() -> Result<GitHubUpdater, updater::UpdateError> {
    let owner = std::env::var("LLM_USAGE_BOARD_GITHUB_OWNER")
        .ok()
        .filter(|val| !val.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_UPDATE_OWNER.into());
    let repo = std::env::var("LLM_USAGE_BOARD_GITHUB_REPO")
        .ok()
        .filter(|val| !val.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_UPDATE_REPO.into());
    GitHubUpdater::new(&owner, &repo)
}

fn secret_path(secrets_dir: &Path, id: ProviderId) -> PathBuf {
    secrets_dir.join(format!("{}.key.dpapi", ui::provider_slug(id)))
}

fn load_all_cloud_keys(secrets_dir: &Path) -> HashMap<ProviderId, String> {
    let mut keys = HashMap::new();
    for id in CLOUD_PROVIDERS_ORDERED {
        let path = secret_path(secrets_dir, id);
        let Ok(ciphertext) = fs::read(&path) else {
            continue;
        };
        let Ok(plain) = core::decrypt_secret(&ciphertext) else {
            continue;
        };
        let Ok(text) = String::from_utf8(plain) else {
            continue;
        };
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            keys.insert(id, trimmed.to_owned());
        }
    }
    keys
}

fn save_cloud_key_file(secrets_dir: &Path, id: ProviderId, key: &str) -> io::Result<()> {
    fs::create_dir_all(secrets_dir)?;
    let encrypted = core::encrypt_secret(key.as_bytes())?;
    let target = secret_path(secrets_dir, id);
    let tmp = secrets_dir.join(format!("{}.key.dpapi.tmp", ui::provider_slug(id)));
    fs::write(&tmp, &encrypted)?;
    if target.exists() {
        let _ = fs::remove_file(&target);
    }
    fs::rename(&tmp, &target)
}

fn clear_cloud_key_file(secrets_dir: &Path, id: ProviderId) -> io::Result<()> {
    match fs::remove_file(secret_path(secrets_dir, id)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn load_preferences(path: &Path) -> ProviderPreferences {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_preferences(state: &AppState) {
    let mut local_auto_detect = HashMap::new();
    for id in LOCAL_PROVIDERS_ORDERED {
        local_auto_detect.insert(
            ui::provider_slug(id).into(),
            state.local_auto_detect.get(&id).copied().unwrap_or(true),
        );
    }
    let mut cloud_enabled = HashMap::new();
    for id in CLOUD_PROVIDERS_ORDERED {
        cloud_enabled.insert(
            ui::provider_slug(id).into(),
            state.cloud_enabled.get(&id).copied().unwrap_or(false),
        );
    }
    let prefs = ProviderPreferences {
        local_auto_detect,
        cloud_enabled,
    };
    if let Ok(json) = serde_json::to_vec_pretty(&prefs) {
        let _ = fs::write(&state.providers_path, json);
    }
}

fn resolve_provider_flags(
    prefs: &ProviderPreferences,
    cloud_keys: &HashMap<ProviderId, String>,
) -> (HashMap<ProviderId, bool>, HashMap<ProviderId, bool>) {
    let mut local = HashMap::new();
    for id in LOCAL_PROVIDERS_ORDERED {
        let slug = ui::provider_slug(id);
        let enabled = prefs.local_auto_detect.get(slug).copied().unwrap_or(true);
        local.insert(id, enabled);
    }

    let mut cloud = HashMap::new();
    for id in CLOUD_PROVIDERS_ORDERED {
        let slug = ui::provider_slug(id);
        let has_key = cloud_keys.contains_key(&id);
        let enabled = if has_key {
            prefs.cloud_enabled.get(slug).copied().unwrap_or(true)
        } else {
            false
        };
        cloud.insert(id, enabled);
    }
    (local, cloud)
}

fn build_provider(
    id: ProviderId,
    cloud_key: Option<String>,
) -> io::Result<Arc<dyn UsageProvider>> {
    match id {
        ProviderId::CodexLocal => Ok(Arc::new(LocalCodexProvider::new())),
        ProviderId::AntigravityLocal => Ok(Arc::new(LocalAntigravityProvider::new())),
        _ => Ok(Arc::new(CloudProvider::new(id, cloud_key)?)),
    }
}

fn wire_callbacks(app: &MainWindow, state: &Rc<RefCell<AppState>>) {
    app.on_refresh_all({
        let state = Rc::clone(state);
        move || {
            start_poll_cycle(&mut state.borrow_mut());
        }
    });

    app.on_cancel_refresh({
        let state = Rc::clone(state);
        move || {
            cancel_poll_cycle(&mut state.borrow_mut(), "Polling canceled");
        }
    });

    app.on_theme_changed({
        let state = Rc::clone(state);
        move |slint_mode| {
            apply_theme_change(&state, slint_mode);
        }
    });

    app.on_sidebar_provider_toggled({
        let state = Rc::clone(state);
        move |id, enabled| {
            handle_provider_toggled(&mut state.borrow_mut(), id.as_str(), enabled);
        }
    });

    app.on_sidebar_provider_selected({
        let state = Rc::clone(state);
        move |id| {
            handle_provider_selected(&mut state.borrow_mut(), id.as_str(), false);
        }
    });

    app.on_board_filter_changed({
        let state = Rc::clone(state);
        move |query, origin_mode| {
            let mut st = state.borrow_mut();
            st.filter_query = query.into();
            st.origin_filter_mode = origin_mode;
            sync_board_rows(&mut st);
        }
    });

    app.on_sort_requested({
        let state = Rc::clone(state);
        move |col, ascending| {
            let mut st = state.borrow_mut();
            st.sort_column = from_slint_sort_column(col);
            st.sort_ascending = ascending;
            sync_board_rows(&mut st);
        }
    });

    app.on_board_row_selected({
        let state = Rc::clone(state);
        move |id| {
            handle_provider_selected(&mut state.borrow_mut(), id.as_str(), false);
        }
    });

    app.on_board_row_activated({
        let state = Rc::clone(state);
        move |id| {
            handle_provider_selected(&mut state.borrow_mut(), id.as_str(), true);
        }
    });

    app.on_save_cloud_key({
        let state = Rc::clone(state);
        move |id, key| {
            handle_save_cloud_key(&mut state.borrow_mut(), id.as_str(), key.as_str());
        }
    });

    app.on_test_cloud_key({
        let state = Rc::clone(state);
        move |id, key| {
            handle_test_cloud_key(&mut state.borrow_mut(), id.as_str(), key.as_str());
        }
    });

    app.on_clear_cloud_key({
        let state = Rc::clone(state);
        move |id| {
            handle_clear_cloud_key(&mut state.borrow_mut(), id.as_str());
        }
    });

    app.on_toggle_cloud_enabled({
        let state = Rc::clone(state);
        move |id, enabled| {
            handle_cloud_enabled_toggle(&mut state.borrow_mut(), id.as_str(), enabled);
        }
    });

    app.on_toggle_local_cli({
        let state = Rc::clone(state);
        move |id, auto_detect| {
            handle_local_toggle(&mut state.borrow_mut(), id.as_str(), auto_detect);
        }
    });

    app.on_scan_local_cli({
        let state = Rc::clone(state);
        move |id| {
            handle_scan_local_cli(&mut state.borrow_mut(), id.as_str());
        }
    });

    app.on_detect_all_local_clis({
        let state = Rc::clone(state);
        move || {
            handle_detect_all_local_clis(&mut state.borrow_mut());
        }
    });

    app.on_history_window_changed({
        let state = Rc::clone(state);
        move |days| {
            let mut st = state.borrow_mut();
            st.history_window_days = if days == 7 { 7 } else { 1 };
            sync_history_series(&mut st);
        }
    });

    app.on_refresh_history({
        let state = Rc::clone(state);
        move || {
            let mut st = state.borrow_mut();
            sync_history_series(&mut st);
            set_status_strip(
                &st,
                "History refreshed from local SQLite database",
                None,
            );
        }
    });

    app.on_export_history_csv({
        let state = Rc::clone(state);
        move || {
            handle_export_history_csv(&state.borrow());
        }
    });

    app.on_check_for_updates({
        let state = Rc::clone(state);
        move || {
            trigger_update_check(&mut state.borrow_mut(), true);
        }
    });

    app.on_auto_check_updates_toggled({
        let state = Rc::clone(state);
        move |enabled| {
            let mut st = state.borrow_mut();
            let previous = st.settings.auto_update;
            st.settings.auto_update = enabled;
            if let Err(err) = st.storage.save_settings(&st.settings) {
                st.settings.auto_update = previous;
                if let Some(win) = st.app.upgrade() {
                    win.set_auto_check_updates(previous);
                }
                set_status_text_all(&st, &format!("Could not save update preference: {err}"));
            } else if enabled {
                trigger_update_check(&mut st, true);
            }
        }
    });

    app.on_install_update({
        let state = Rc::clone(state);
        move || {
            trigger_update_install(&mut state.borrow_mut());
        }
    });

    app.on_minimize_to_tray({
        let state = Rc::clone(state);
        move || {
            minimize_window_to_tray(&mut state.borrow_mut());
        }
    });

    app.on_quit_app({
        let state = Rc::clone(state);
        move || {
            request_quit(&state);
        }
    });

    app.window()
        .on_close_requested(|| CloseRequestResponse::HideWindow);
}

fn wire_taskbar_monitor_callbacks(monitor: &TaskbarMonitorWindow, state: &Rc<RefCell<AppState>>) {
    monitor.on_refresh_all({
        let state = Rc::clone(state);
        move || {
            start_poll_cycle(&mut state.borrow_mut());
        }
    });

    monitor.on_open_dashboard({
        let state = Rc::clone(state);
        move || {
            hide_taskbar_monitor(&state);
            show_main_window(&state, None);
        }
    });

    monitor.on_close_monitor({
        let state = Rc::clone(state);
        move || {
            hide_taskbar_monitor(&state);
        }
    });

    monitor.window().on_close_requested({
        let state = Rc::clone(state);
        move || {
            hide_taskbar_monitor(&state);
            CloseRequestResponse::HideWindow
        }
    });
}

fn hide_taskbar_monitor(state_rc: &Rc<RefCell<AppState>>) {
    let monitor_weak = {
        let mut st = state_rc.borrow_mut();
        st.taskbar_monitor_visible = false;
        st.taskbar_monitor.clone()
    };
    if let Some(monitor) = monitor_weak.upgrade() {
        let _ = monitor.hide();
    }
}

fn toggle_taskbar_monitor(state_rc: &Rc<RefCell<AppState>>) {
    let (currently_visible, monitor_weak, mode, sys_dark) = {
        let st = state_rc.borrow();
        (
            st.taskbar_monitor_visible,
            st.taskbar_monitor.clone(),
            st.theme_mode,
            st.system_dark,
        )
    };
    if currently_visible {
        hide_taskbar_monitor(state_rc);
        return;
    }
    if let Some(monitor) = monitor_weak.upgrade() {
        let palette = Palette::get(&monitor);
        palette.set_system_dark(sys_dark);
        palette.set_mode(to_slint_theme(mode));
        let _ = monitor.show();
        state_rc.borrow_mut().taskbar_monitor_visible = true;
        #[cfg(windows)]
        {
            let size = monitor.window().size();
            if let Ok(hwnd) = ui::extract_win32_hwnd(&monitor.window().window_handle()) {
                ui::desktop::position_taskbar_flyout(hwnd, size.width as i32, size.height as i32);
            }
        }
    }
}

fn wire_widget_callbacks(
    widget: &DesktopWidgetWindow,
    state: &Rc<RefCell<AppState>>,
    tray_available: bool,
) {
    widget.on_begin_drag({
        let state = Rc::clone(state);
        move || {
            let hwnd = {
                let mut st = state.borrow_mut();
                resolve_widget_hwnd(&mut st)
            };
            if let Some(hwnd) = hwnd {
                ui::desktop::begin_native_drag(hwnd);
            }
        }
    });

    widget.on_begin_resize({
        let state = Rc::clone(state);
        move |edge| {
            let hwnd = {
                let mut st = state.borrow_mut();
                resolve_widget_hwnd(&mut st)
            };
            if let Some(hwnd) = hwnd {
                ui::desktop::begin_native_resize(hwnd, edge);
            }
        }
    });

    widget.on_drag_delta({
        let state = Rc::clone(state);
        move |dx, dy| {
            handle_widget_drag_delta(&state, dx, dy);
        }
    });

    widget.on_refresh_all({
        let state = Rc::clone(state);
        move || {
            start_poll_cycle(&mut state.borrow_mut());
        }
    });

    widget.on_theme_changed({
        let state = Rc::clone(state);
        move |slint_mode| {
            apply_theme_change(&state, slint_mode);
        }
    });

    widget.on_open_settings({
        let state = Rc::clone(state);
        move || {
            show_main_window(&state, None);
        }
    });

    widget.on_open_provider_details({
        let state = Rc::clone(state);
        move |id| {
            handle_provider_selected(&mut state.borrow_mut(), id.as_str(), true);
            show_main_window(&state, None);
        }
    });

    widget.on_open_updates({
        let state = Rc::clone(state);
        move || {
            let win = state.borrow().app.upgrade();
            if let Some(win) = win {
                win.set_show_update_modal(true);
                if win.get_release_notes().is_empty() {
                    trigger_update_check(&mut state.borrow_mut(), true);
                }
            }
            show_main_window(&state, None);
        }
    });

    widget.on_hide_widget({
        let state = Rc::clone(state);
        move || {
            let widget_weak = {
                let mut st = state.borrow_mut();
                flush_widget_bounds(&mut st);
                st.widget.clone()
            };
            if let Some(w) = widget_weak.upgrade() {
                let _ = w.hide();
            }
        }
    });

    widget.window().on_close_requested({
        let state = Rc::clone(state);
        move || {
            if tray_available {
                flush_widget_bounds(&mut state.borrow_mut());
            } else {
                request_quit(&state);
            }
            CloseRequestResponse::HideWindow
        }
    });
}

fn apply_theme_change(state: &Rc<RefCell<AppState>>, slint_mode: ThemeMode) {
    let mode = from_slint_theme(slint_mode);
    let sys_dark = ui::detect_system_dark_mode();
    {
        let mut st = state.borrow_mut();
        st.theme_mode = mode;
        st.system_dark = sys_dark;
        st.settings.theme = mode.as_str().into();
        let _ = st.storage.save_settings(&st.settings);
        apply_palette_to_all(&st, mode, sys_dark);
        set_status_text_all(&st, &format!("Theme set to {}", mode.label()));
        sync_main_window_dwm(&mut st, mode, sys_dark);
    }
}

fn cancel_active_pollers(state: &mut AppState) {
    state.poll_cycle_id = state.poll_cycle_id.wrapping_add(1);
    state
        .shared_cycle_id
        .store(state.poll_cycle_id, Ordering::Release);
    for poller in state.active_pollers.drain(..) {
        poller.cancel();
    }
    for task in state.poll_tasks.drain(..) {
        task.abort();
    }
    state.expected_in_cycle = 0;
    state.completed_in_cycle.clear();
    state.is_polling = false;
}

fn cancel_poll_cycle(state: &mut AppState, reason: &str) {
    cancel_active_pollers(state);
    set_is_polling_all(state, false);
    if let Some(win) = state.app.upgrade() {
        win.set_poll_progress(0.0);
        win.set_progress_detail(SharedString::default());
    }
    set_status_text_all(state, reason);
}

fn active_provider_configs(state: &AppState) -> Vec<(ProviderId, Option<String>)> {
    let mut active = Vec::new();
    for id in LOCAL_PROVIDERS_ORDERED {
        if state.local_auto_detect.get(&id).copied().unwrap_or(true) {
            active.push((id, None));
        }
    }
    for id in CLOUD_PROVIDERS_ORDERED {
        if state.cloud_enabled.get(&id).copied().unwrap_or(false)
            && let Some(key) = state.cloud_keys.get(&id)
        {
            active.push((id, Some(key.clone())));
        }
    }
    active
}

fn start_poll_cycle(state: &mut AppState) {
    cancel_active_pollers(state);
    let cycle_id = state.poll_cycle_id;
    let active = active_provider_configs(state);

    if active.is_empty() {
        set_is_polling_all(state, false);
        if let Some(win) = state.app.upgrade() {
            win.set_poll_progress(0.0);
            win.set_progress_detail(SharedString::default());
        }
        set_status_text_all(
            state,
            "No active providers enabled — configure API keys or enable local CLI detection",
        );
        return;
    }

    let mut spawned = Vec::new();
    for (id, key) in active {
        match build_provider(id, key) {
            Ok(provider) => spawned.push(provider),
            Err(err) => {
                let mut snap = UsageSnapshot::new(id, UsageStatus::Error);
                snap.message = Some(format!("Provider initialization error: {err}"));
                state.snapshots.insert(id, snap);
            }
        }
    }

    let total = spawned.len();
    if total == 0 {
        sync_all_ui(state);
        return;
    }

    state.expected_in_cycle = total;
    state.completed_in_cycle.clear();
    state.is_polling = true;
    state.poll_started_at = Instant::now();

    set_is_polling_all(state, true);
    if let Some(win) = state.app.upgrade() {
        win.set_poll_progress(0.0);
        win.set_progress_detail(SharedString::from(format!("0% · 0/{total} · ETA estimating…")));
    }
    set_status_text_all(state, &format!("Polling {total} active provider(s)…"));

    for provider in spawned {
        let poller = Arc::new(AsyncPoller::new(
            provider,
            POLL_INTERVAL,
            BackoffPolicy::default(),
        ));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<UsageSnapshot>(8);
        let shared_cycle = Arc::clone(&state.shared_cycle_id);
        let poller_for_run = Arc::clone(&poller);
        let poller_for_rx = Arc::clone(&poller);

        let run_handle = state.runtime.spawn(async move {
            poller_for_run.run(tx).await;
        });

        let fwd_handle = state.runtime.spawn(async move {
            while let Some(snapshot) = rx.recv().await {
                if shared_cycle.load(Ordering::Acquire) != cycle_id {
                    break;
                }
                let valid_req = snapshot
                    .request_id
                    .is_some_and(|req| poller_for_rx.is_current(req));
                if !valid_req {
                    continue;
                }
                let poller_ref = Arc::clone(&poller_for_rx);
                let _ = slint::invoke_from_event_loop(move || {
                    with_app_state(|state_rc| {
                        handle_polled_snapshot(
                            &mut state_rc.borrow_mut(),
                            cycle_id,
                            &poller_ref,
                            snapshot,
                        );
                    });
                });
            }
        });

        state.active_pollers.push(poller);
        state.poll_tasks.push(run_handle);
        state.poll_tasks.push(fwd_handle);
    }
}

fn handle_polled_snapshot(
    state: &mut AppState,
    cycle_id: u64,
    poller: &AsyncPoller,
    snapshot: UsageSnapshot,
) {
    if state.poll_cycle_id != cycle_id {
        return;
    }
    let Some(req_id) = snapshot.request_id else {
        return;
    };
    if !poller.is_current(req_id) {
        return;
    }

    let provider_id = snapshot.provider_id;
    let is_cloud = provider_id.origin() == ProviderOrigin::CloudApi;
    if is_cloud {
        state.cloud_last_tested.insert(
            provider_id,
            format!("Synced {}", Local::now().format("%H:%M:%S")),
        );
    }

    record_and_evaluate_snapshot(state, snapshot);

    if state.is_polling {
        state.completed_in_cycle.insert(provider_id);
        let done = state.completed_in_cycle.len();
        let total = state.expected_in_cycle.max(1);
        let progress = (done as f32 / total as f32).clamp(0.0, 1.0);
        if done >= total {
            state.is_polling = false;
            set_is_polling_all(state, false);
            if let Some(win) = state.app.upgrade() {
                win.set_poll_progress(1.0);
                win.set_progress_detail(SharedString::default());
                win.set_last_sync_text(SharedString::from(format!(
                    "Last sync: {}",
                    Local::now().format("%H:%M:%S")
                )));
            }
            set_status_text_all(state, &format!("Synced {total} active provider(s)"));
        } else if let Some(win) = state.app.upgrade() {
            win.set_poll_progress(progress);
            let eta = progress_eta(state.poll_started_at.elapsed(), done as u64, total as u64);
            win.set_progress_detail(SharedString::from(format!(
                "{:.0}% · {done}/{total} · {eta}", progress * 100.0
            )));
        }
    } else if let Some(win) = state.app.upgrade() {
        win.set_last_sync_text(SharedString::from(format!(
            "Last sync: {}",
            Local::now().format("%H:%M:%S")
        )));
    }

    sync_all_ui(state);
}

fn record_and_evaluate_snapshot(state: &mut AppState, snapshot: UsageSnapshot) {
    let id = snapshot.provider_id;
    let slug = ui::provider_slug(id);
    let points_24h = state
        .storage
        .sparkline_24h(slug, snapshot.observed_at)
        .unwrap_or_default();

    let should_record = matches!(
        snapshot.status,
        UsageStatus::Online | UsageStatus::NearLimit | UsageStatus::RateLimited
    );

    if let Some(primary) = snapshot.limits.first() {
        let cap = primary.limit.unwrap_or(0.0);
        let rem = primary.remaining.unwrap_or(0.0);
        let cur_used = if cap > 0.0 {
            (cap - rem).max(0.0)
        } else {
            0.0
        };

        if let Some(rate) = compute_burn_rate(&points_24h, cur_used, snapshot.observed_at) {
            state.burn_rates.insert(id, rate);
        }

        if should_record {
            let db_snap = storage::UsageSnapshot {
                provider: slug.into(),
                used: cur_used,
                limit: cap,
                remaining: rem,
                recorded_at: snapshot.observed_at,
            };
            let _ = state.storage.record_snapshot(&db_snap);
        }

        if cap > 0.0
            && let Some(level) = state.alerts.evaluate(slug, cur_used, cap)
        {
            let pct = ((cur_used / cap) * 100.0).round();
            let title = format!("{} Quota Alert", id.display_name());
            let msg = format!(
                "{} ({}) usage reached {pct:.0}%",
                id.display_name(),
                primary.name
            );
            let _ = alerts::notify(title, msg, level);
        }
    } else if should_record {
        let db_snap = storage::UsageSnapshot {
            provider: slug.into(),
            used: 0.0,
            limit: 0.0,
            remaining: 0.0,
            recorded_at: snapshot.observed_at,
        };
        let _ = state.storage.record_snapshot(&db_snap);
    }

    state.snapshots.insert(id, snapshot);
}

fn compute_burn_rate(
    points: &[storage::SparklinePoint],
    current_used: f64,
    current_at: DateTime<Utc>,
) -> Option<f64> {
    if points.is_empty() {
        return None;
    }
    let window_start = current_at - TimeDelta::hours(1);
    let mut candidate: Option<storage::SparklinePoint> = None;
    for pt in points.iter().rev() {
        if pt.recorded_at < window_start || pt.used > current_used {
            break;
        }
        candidate = Some(*pt);
    }
    let reference = candidate.or_else(|| points.last().copied())?;
    alerts::burn_rate_per_hour(reference.used, reference.recorded_at, current_used, current_at)
}

fn handle_provider_toggled(state: &mut AppState, id_str: &str, enabled: bool) {
    let Some(id) = ui::parse_provider_slug(id_str) else {
        return;
    };
    if id.origin() == ProviderOrigin::LocalCli {
        handle_local_toggle(state, id_str, enabled);
    } else {
        handle_cloud_enabled_toggle(state, id_str, enabled);
    }
}

fn handle_local_toggle(state: &mut AppState, id_str: &str, auto_detect: bool) {
    let Some(id) = ui::parse_provider_slug(id_str) else {
        return;
    };
    if id.origin() != ProviderOrigin::LocalCli {
        return;
    }
    state.local_auto_detect.insert(id, auto_detect);
    save_preferences(state);
    if !auto_detect {
        state.snapshots.remove(&id);
        state.burn_rates.remove(&id);
        state.alerts.reset_provider(ui::provider_slug(id));
    }
    sync_all_ui(state);
    start_poll_cycle(state);
}

fn handle_cloud_enabled_toggle(state: &mut AppState, id_str: &str, enabled: bool) {
    let Some(id) = ui::parse_provider_slug(id_str) else {
        return;
    };
    if id.origin() != ProviderOrigin::CloudApi {
        return;
    }
    if enabled && !state.cloud_keys.contains_key(&id) {
        state.cloud_enabled.insert(id, false);
        sync_all_ui(state);
        set_status_strip(
            state,
            &format!(
                "Enter and save an API key for {} before enabling it",
                id.display_name()
            ),
            None,
        );
        return;
    }
    state.cloud_enabled.insert(id, enabled);
    save_preferences(state);
    if !enabled {
        state.snapshots.remove(&id);
        state.burn_rates.remove(&id);
        state.alerts.reset_provider(ui::provider_slug(id));
    }
    sync_all_ui(state);
    start_poll_cycle(state);
}

fn handle_provider_selected(state: &mut AppState, id_str: &str, activate: bool) {
    state.selected_provider_id = id_str.to_owned();
    let found_idx = (0..state.models.board_rows.row_count())
        .find(|&idx| {
            state
                .models
                .board_rows
                .row_data(idx)
                .is_some_and(|row| row.id.as_str() == id_str)
        })
        .map_or(-1, |idx| idx as i32);

    let parsed = ui::parse_provider_slug(id_str);
    let has_error = parsed
        .and_then(|id| state.snapshots.get(&id))
        .is_some_and(|s| s.status == UsageStatus::Error);

    if let Some(win) = state.app.upgrade() {
        win.set_selected_provider_id(SharedString::from(id_str));
        win.set_selected_row_index(found_idx);
        if activate {
            if has_error {
                win.set_active_tab(ActiveTab::Providers);
            } else {
                win.set_active_tab(ActiveTab::History);
            }
        }
    }

    if activate && !has_error {
        sync_history_series(state);
    }

    if let Some(id) = parsed {
        if let Some(snap) = state.snapshots.get(&id) {
            if let Some(msg) = &snap.message {
                set_status_strip(state, &format!("{}: {msg}", id.display_name()), None);
            }
        } else if found_idx < 0 && !activate {
            set_status_strip(
                state,
                &format!(
                    "Selected {} — configure or enable it in the Providers tab",
                    id.display_name()
                ),
                None,
            );
        }
    }
}

fn handle_save_cloud_key(state: &mut AppState, id_str: &str, raw_input: &str) {
    let Some(id) = ui::parse_provider_slug(id_str) else {
        return;
    };
    if id.origin() != ProviderOrigin::CloudApi {
        return;
    }

    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        set_status_strip(
            state,
            &format!(
                "API key for {} cannot be empty (use Clear to remove)",
                id.display_name()
            ),
            None,
        );
        return;
    }

    if let Some(existing) = state.cloud_keys.get(&id)
        && (trimmed == ui::mask_api_key(existing) || trimmed.contains("••••"))
    {
        state.cloud_enabled.insert(id, true);
        save_preferences(state);
        sync_all_ui(state);
        set_status_strip(
            state,
            &format!("{} key is already saved and enabled", id.display_name()),
            None,
        );
        start_poll_cycle(state);
        return;
    }

    match save_cloud_key_file(&state.secrets_dir, id, trimmed) {
        Ok(()) => {
            state.cloud_keys.insert(id, trimmed.to_owned());
            state.cloud_enabled.insert(id, true);
            state.cloud_test_snapshots.remove(&id);
            save_preferences(state);
            sync_all_ui(state);
            set_status_strip(
                state,
                &format!(
                    "Saved DPAPI-encrypted key for {} and started polling",
                    id.display_name()
                ),
                None,
            );
            start_poll_cycle(state);
        }
        Err(err) => {
            set_status_strip(
                state,
                &format!("Failed to encrypt key for {}: {err}", id.display_name()),
                None,
            );
        }
    }
}

fn handle_clear_cloud_key(state: &mut AppState, id_str: &str) {
    let Some(id) = ui::parse_provider_slug(id_str) else {
        return;
    };
    if id.origin() != ProviderOrigin::CloudApi {
        return;
    }

    let _ = clear_cloud_key_file(&state.secrets_dir, id);
    state.cloud_keys.remove(&id);
    state.cloud_enabled.insert(id, false);
    state.cloud_last_tested.remove(&id);
    state.cloud_test_snapshots.remove(&id);
    state.cloud_testing.remove(&id);
    state.snapshots.remove(&id);
    state.burn_rates.remove(&id);
    state.alerts.reset_provider(ui::provider_slug(id));
    let next_gen = state
        .test_generations
        .get(&id)
        .copied()
        .unwrap_or(0)
        .wrapping_add(1);
    state.test_generations.insert(id, next_gen);

    save_preferences(state);
    sync_all_ui(state);
    start_poll_cycle(state);
    set_status_strip(
        state,
        &format!("Cleared saved API key for {}", id.display_name()),
        None,
    );
}

fn handle_test_cloud_key(state: &mut AppState, id_str: &str, raw_input: &str) {
    let Some(id) = ui::parse_provider_slug(id_str) else {
        return;
    };
    if id.origin() != ProviderOrigin::CloudApi {
        return;
    }

    let trimmed = raw_input.trim();
    let key_to_test = if trimmed.is_empty()
        || state
            .cloud_keys
            .get(&id)
            .is_some_and(|saved| trimmed == ui::mask_api_key(saved) || trimmed.contains("••••"))
    {
        state.cloud_keys.get(&id).cloned()
    } else {
        Some(trimmed.to_owned())
    };

    let Some(key) = key_to_test else {
        set_status_strip(
            state,
            &format!("Enter an API key for {} before testing", id.display_name()),
            None,
        );
        return;
    };

    let provider = match build_provider(id, Some(key)) {
        Ok(provider) => provider,
        Err(err) => {
            set_status_strip(
                state,
                &format!("Cannot initialize {} probe: {err}", id.display_name()),
                None,
            );
            return;
        }
    };

    let generation = state
        .test_generations
        .get(&id)
        .copied()
        .unwrap_or(0)
        .wrapping_add(1);
    state.test_generations.insert(id, generation);
    state.cloud_testing.insert(id);
    sync_providers_and_sidebar(state);
    set_status_strip(
        state,
        &format!("Testing {} API key…", id.display_name()),
        None,
    );

    let poller = AsyncPoller::new(provider, POLL_INTERVAL, BackoffPolicy::default());
    state.runtime.spawn(async move {
        let Some(snapshot) = poller.poll_once().await else {
            return;
        };
        let _ = slint::invoke_from_event_loop(move || {
            with_app_state(|state_rc| {
                let mut st = state_rc.borrow_mut();
                if st.test_generations.get(&id).copied() != Some(generation) {
                    return;
                }
                st.cloud_testing.remove(&id);
                st.cloud_last_tested.insert(
                    id,
                    format!("Tested {}", Local::now().format("%H:%M:%S")),
                );
                let msg = snapshot.message.clone().unwrap_or_else(|| match snapshot.status {
                    UsageStatus::Online => "Connection verified".into(),
                    UsageStatus::NearLimit => "Verified (near quota limit)".into(),
                    UsageStatus::RateLimited => "Rate limited".into(),
                    UsageStatus::Error => "Verification failed".into(),
                    UsageStatus::Unconfigured => "Missing API key".into(),
                });
                let is_saved_and_enabled = st.cloud_keys.contains_key(&id)
                    && st.cloud_enabled.get(&id).copied().unwrap_or(false);
                if is_saved_and_enabled {
                    record_and_evaluate_snapshot(&mut st, snapshot.clone());
                }
                st.cloud_test_snapshots.insert(id, snapshot);
                sync_all_ui(&mut st);
                set_status_strip(&st, &format!("{}: {msg}", id.display_name()), None);
            });
        });
    });
}

fn handle_scan_local_cli(state: &mut AppState, id_str: &str) {
    let Some(id) = ui::parse_provider_slug(id_str) else {
        return;
    };
    if id.origin() != ProviderOrigin::LocalCli {
        return;
    }

    let Ok(provider) = build_provider(id, None) else {
        return;
    };
    let generation = state
        .local_scan_generations
        .get(&id)
        .copied()
        .unwrap_or(0)
        .wrapping_add(1);
    state.local_scan_generations.insert(id, generation);
    set_status_strip(
        state,
        &format!("Scanning local {} installation…", id.display_name()),
        None,
    );

    let poller = AsyncPoller::new(provider, POLL_INTERVAL, BackoffPolicy::default());
    state.runtime.spawn(async move {
        let Some(snapshot) = poller.poll_once().await else {
            return;
        };
        let _ = slint::invoke_from_event_loop(move || {
            with_app_state(|state_rc| {
                let mut st = state_rc.borrow_mut();
                if st.local_scan_generations.get(&id).copied() != Some(generation) {
                    return;
                }
                let summary = snapshot.message.clone().unwrap_or_else(|| match snapshot.status {
                    UsageStatus::Online => "Detected active local state".into(),
                    UsageStatus::NearLimit => "Detected (near limit)".into(),
                    UsageStatus::RateLimited => "Detected (rate limited)".into(),
                    UsageStatus::Unconfigured => "Not found locally".into(),
                    UsageStatus::Error => "Scan error".into(),
                });
                record_and_evaluate_snapshot(&mut st, snapshot);
                sync_all_ui(&mut st);
                set_status_strip(&st, &format!("{}: {summary}", id.display_name()), None);
            });
        });
    });
}

fn handle_detect_all_local_clis(state: &mut AppState) {
    for id in LOCAL_PROVIDERS_ORDERED {
        state.local_auto_detect.insert(id, true);
    }
    save_preferences(state);
    sync_all_ui(state);
    start_poll_cycle(state);
}

fn handle_export_history_csv(state: &AppState) {
    let now = Utc::now();
    let mut rows: Vec<(String, storage::SparklinePoint)> = Vec::new();
    for id in LOCAL_PROVIDERS_ORDERED
        .into_iter()
        .chain(CLOUD_PROVIDERS_ORDERED)
    {
        let slug = ui::provider_slug(id);
        let points = if state.history_window_days == 7 {
            state.storage.sparkline_7d(slug, now)
        } else {
            state.storage.sparkline_24h(slug, now)
        };
        if let Ok(points) = points {
            for pt in points {
                rows.push((id.display_name().to_owned(), pt));
            }
        }
    }

    if rows.is_empty() {
        set_status_strip(
            state,
            "No usage history snapshots in the selected window to export",
            None,
        );
        return;
    }

    let mut csv = String::from("provider,recorded_at_utc,used,limit,remaining,utilization_pct\n");
    for (provider, pt) in &rows {
        let pct = if pt.limit > 0.0 {
            format!("{:.2}", (pt.used / pt.limit) * 100.0)
        } else {
            String::new()
        };
        csv.push_str(&format!(
            "{},{},{:.4},{:.4},{:.4},{}\n",
            escape_csv(provider),
            pt.recorded_at.to_rfc3339(),
            pt.used,
            pt.limit,
            pt.remaining,
            pct
        ));
    }

    let export_dir = std::env::home_dir()
        .map(|h| h.join("Downloads"))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| {
            state
                .secrets_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(std::env::temp_dir)
        });
    let file_name = format!(
        "llm-usage-history-{}.csv",
        Local::now().format("%Y%m%d-%H%M%S")
    );
    let path = export_dir.join(file_name);
    let row_count = rows.len();

    state.runtime.spawn(async move {
        let result = tokio::fs::write(&path, csv.as_bytes()).await;
        let _ = slint::invoke_from_event_loop(move || {
            with_app_state(|state_rc| {
                let st = state_rc.borrow();
                match result {
                    Ok(()) => set_status_text_all(
                        &st,
                        &format!("Exported {row_count} history rows to {}", path.display()),
                    ),
                    Err(err) => set_status_text_all(&st, &format!("CSV export failed: {err}")),
                }
            });
        });
    });
}

fn escape_csv(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

#[derive(Deserialize)]
struct GitHubReleaseNotes {
    tag_name: String,
    body: Option<String>,
}

async fn fetch_release_notes(updater: &GitHubUpdater) -> Result<String, reqwest::Error> {
    // The updater builds this URL from the validated repository owner and name.
    let repo = updater.fallback_url()
        .strip_prefix("https://github.com/")
        .and_then(|path| path.strip_suffix("/releases/latest"))
        .expect("GitHub release URL");
    let releases: Vec<GitHubReleaseNotes> = reqwest::Client::builder()
        .https_only(true)
        .user_agent(concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(15))
        .build()?
        .get(format!("https://api.github.com/repos/{repo}/releases"))
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .query(&[("per_page", 100)])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(releases.into_iter()
        .map(|release| {
            let body = release.body.as_deref().map(str::trim).filter(|body| !body.is_empty());
            format!("{}\n\n{}", release.tag_name, body.unwrap_or("No release notes published."))
        })
        .collect::<Vec<_>>()
        .join("\n\n"))
}

fn trigger_update_check(state: &mut AppState, manual: bool) {
    let Some(updater) = state.updater.clone() else {
        if manual && let Some(win) = state.app.upgrade() {
            win.set_update_sha256(SharedString::from(
                "Invalid update repository configuration",
            ));
        }
        return;
    };

    if state.update_checking || state.update_downloading {
        return;
    }

    state.update_checking = true;
    state.update_check_generation = state.update_check_generation.wrapping_add(1);
    let generation = state.update_check_generation;

    if let Some(win) = state.app.upgrade() {
        win.set_update_checking(true);
        win.set_update_sha256(SharedString::from("Checking GitHub Releases for updates…"));
        if win.get_release_notes().is_empty() {
            win.set_release_notes(SharedString::from("Loading GitHub release notes…"));
        }
    }

    state.runtime.spawn(async move {
        let (result, notes) = tokio::join!(
            updater.check_for_update(env!("CARGO_PKG_VERSION")),
            fetch_release_notes(&updater),
        );
        let fallback_url = updater.fallback_url().to_owned();
        let _ = slint::invoke_from_event_loop(move || {
            with_app_state(|state_rc| {
                let mut st = state_rc.borrow_mut();
                if st.update_check_generation != generation {
                    return;
                }
                st.update_checking = false;
                let win_opt = st.app.upgrade();
                if let Some(win) = &win_opt {
                    win.set_update_checking(false);
                    let notes = match notes {
                        Ok(notes) if !notes.is_empty() => notes,
                        Ok(_) => "No GitHub release notes published.".into(),
                        Err(err) => format!("Could not load GitHub release notes: {err}\n\n{fallback_url}"),
                    };
                    win.set_release_notes(SharedString::from(notes));
                }
                match result {
                    Ok(Some(release)) => {
                        let tag = release.tag_name().to_owned();
                        let clean_ver = tag.trim_start_matches('v').to_owned();
                        st.pending_release = Some(Arc::new(release));
                        set_update_available_all(&st, true);
                        if let Some(win) = win_opt {
                            win.set_latest_version(SharedString::from(&clean_ver));
                            win.set_update_sha256(SharedString::from(format!(
                                "SHA-256 will be verified against GitHub Release {tag} during download"
                            )));
                        }
                        set_status_text_all(&st, &format!("Update v{clean_ver} is available"));
                    }
                    Ok(None) => {
                        st.pending_release = None;
                        set_update_available_all(&st, false);
                        if let Some(win) = win_opt {
                            win.set_latest_version(SharedString::from(env!("CARGO_PKG_VERSION")));
                            win.set_update_sha256(SharedString::from("No newer release found"));
                        }
                    }
                    Err(err) => {
                        if let Some(win) = win_opt {
                            win.set_update_sha256(SharedString::from(format!(
                                "Update check failed: {err}"
                            )));
                        }
                    }
                }
            });
        });
    });
}

fn trigger_update_install(state: &mut AppState) {
    if state.update_downloading || state.update_checking {
        return;
    }
    let Some(updater) = state.updater.clone() else {
        return;
    };
    let Some(release) = state.pending_release.clone() else {
        set_status_strip(state, "No pending release to install — check for updates first", None);
        return;
    };
    if let Err(err) = fs::create_dir_all(&state.updates_dir) {
        if let Some(win) = state.app.upgrade() {
            win.set_update_sha256(SharedString::from(format!(
                "Cannot create update staging folder: {err}"
            )));
        }
        return;
    }

    state.update_downloading = true;
    let staging_root = state.updates_dir.clone();
    let app_weak = state.app.clone();
    if let Some(win) = state.app.upgrade() {
        win.set_update_downloading(true);
        win.set_download_progress(0.0);
        win.set_download_detail(SharedString::from("ETA estimating…"));
        win.set_update_sha256(SharedString::from(
            "Downloading installer and verifying SHA-256…",
        ));
    }
    set_status_text_all(state, "Downloading verified update…");

    state.runtime.spawn(async move {
        let mut download_started_at = None;
        let mut last_emit = Instant::now() - Duration::from_secs(1);
        let result = updater
            .download_installer(&release, None, &staging_root, |progress| {
                let elapsed = download_started_at.get_or_insert_with(Instant::now).elapsed();
                if last_emit.elapsed() >= Duration::from_millis(120)
                    || progress.total_bytes.is_some_and(|t| progress.downloaded_bytes >= t)
                {
                    last_emit = Instant::now();
                    let weak = app_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(win) = weak.upgrade() {
                            update_download_progress_ui(&win, progress, elapsed);
                        }
                    });
                }
            })
            .await;

        let fallback_url = updater.fallback_url().to_owned();
        let _ = slint::invoke_from_event_loop(move || {
            with_app_state(|state_rc| {
                complete_update_handoff(state_rc, result, &fallback_url);
            });
        });
    });
}

fn progress_eta(elapsed: Duration, completed: u64, total: u64) -> String {
    if completed == 0 {
        return "ETA estimating…".into();
    }
    let seconds = (elapsed.as_secs_f64() * total.saturating_sub(completed) as f64
        / completed as f64).ceil() as u64;
    if seconds >= 60 {
        format!("ETA {}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("ETA {seconds}s")
    }
}

fn update_download_progress_ui(win: &MainWindow, progress: DownloadProgress, elapsed: Duration) {
    let kb_done = progress.downloaded_bytes / 1024;
    let detail = if let Some(total) = progress.total_bytes.filter(|&t| t > 0) {
        let kb_total = total / 1024;
        let ratio = (progress.downloaded_bytes as f32 / total as f32).clamp(0.0, 1.0);
        let eta = progress_eta(elapsed, progress.downloaded_bytes, total);
        win.set_download_progress(ratio);
        format!("{kb_done}/{kb_total} KiB · {:.0}% · {eta}", ratio * 100.0)
    } else {
        format!("{kb_done} KiB · ETA unavailable")
    };
    win.set_update_sha256(SharedString::from(format!("Downloading… {detail}")));
    win.set_download_detail(SharedString::from(detail));
}

fn complete_update_handoff(
    state_rc: &Rc<RefCell<AppState>>,
    result: Result<updater::VerifiedInstaller, updater::UpdateError>,
    fallback_url: &str,
) {
    match result {
        Ok(installer) => {
            if let Some(win) = state_rc.borrow().app.upgrade() {
                win.set_update_sha256(SharedString::from(
                    "SHA-256 verified — releasing single-instance mutex and launching installer…",
                ));
            }
            let handoff_result = installer.handoff(|| state_rc.borrow_mut().mutex.release());
            match handoff_result {
                Ok(()) => {
                    request_quit(state_rc);
                    std::process::exit(0);
                }
                Err(err) => {
                    let mut st = state_rc.borrow_mut();
                    let _ = st.mutex.reacquire();
                    st.update_downloading = false;
                    if let Some(win) = st.app.upgrade() {
                        win.set_update_downloading(false);
                        win.set_update_sha256(SharedString::from(format!(
                            "Installer handoff failed: {}",
                            err.reason
                        )));
                    }
                    set_status_text_all(
                        &st,
                        &format!(
                            "Update launch failed — download manually from {}",
                            err.fallback_url
                        ),
                    );
                }
            }
        }
        Err(err) => {
            let mut st = state_rc.borrow_mut();
            st.update_downloading = false;
            if let Some(win) = st.app.upgrade() {
                win.set_update_downloading(false);
                win.set_update_sha256(SharedString::from(format!("Download failed: {err}")));
            }
            set_status_text_all(&st, &format!("Update failed: {err} — {fallback_url}"));
        }
    }
}

fn sync_all_ui(state: &mut AppState) {
    sync_providers_and_sidebar(state);
    sync_board_rows(state);
    sync_history_series(state);
    sync_summaries(state);
}

fn sync_providers_and_sidebar(state: &mut AppState) {
    let mut local_sidebar = Vec::with_capacity(LOCAL_PROVIDERS_ORDERED.len());
    let mut local_configs = Vec::with_capacity(LOCAL_PROVIDERS_ORDERED.len());
    let default_locals = ui::default_local_cli_configs();

    for (idx, id) in LOCAL_PROVIDERS_ORDERED.into_iter().enumerate() {
        let mut cfg = default_locals[idx].clone();
        let auto_detect = state.local_auto_detect.get(&id).copied().unwrap_or(true);
        cfg.auto_detect = auto_detect;

        let (connected, side_status, side_tone) = if !auto_detect {
            cfg.detected = false;
            cfg.status_text = "Disabled".into();
            cfg.status_tone = UiTone::Neutral;
            cfg.detected_detail = "Auto-detection paused".into();
            (false, "Disabled".into(), UiTone::Neutral)
        } else if let Some(snap) = state.snapshots.get(&id) {
            let has_live_metrics = !snap.limits.is_empty() || snap.models_returned.is_some();
            let (conn, text, tone) = if snap.status == UsageStatus::Online && !has_live_metrics {
                (false, "Detected".into(), UiTone::Neutral)
            } else {
                snapshot_badge(snap.status, "Not Found")
            };
            cfg.detected = conn || snap.status == UsageStatus::Online;
            cfg.status_text = if snap.status == UsageStatus::Online && has_live_metrics {
                "Detected".into()
            } else {
                text.clone()
            };
            cfg.status_tone = tone;
            if let Some(msg) = &snap.message {
                cfg.detected_detail = msg.clone();
            } else if let Some(primary) = snap.limits.first()
                && let Some(rem) = primary.remaining
            {
                cfg.detected_detail =
                    format!("{}: {rem:.1}{} remaining", primary.name, primary.unit);
            }
            (conn, text, tone)
        } else {
            (false, "Auto".into(), UiTone::Drive)
        };

        let side_item = UiSidebarProvider {
            id: cfg.id.clone(),
            name: cfg.name.clone(),
            origin: ProviderOrigin::LocalCli,
            enabled: auto_detect,
            connected,
            status_text: side_status,
            status_tone: side_tone,
            summary_badge: "Local".into(),
        };

        local_sidebar.push(to_slint_sidebar_item(&side_item));
        local_configs.push(to_slint_local_config(&cfg));
    }

    let mut cloud_sidebar = Vec::with_capacity(CLOUD_PROVIDERS_ORDERED.len());
    let mut cloud_configs = Vec::with_capacity(CLOUD_PROVIDERS_ORDERED.len());
    let default_clouds = ui::default_cloud_provider_configs();

    for mut cfg in default_clouds {
        let id = cfg.provider_id;
        let has_key = state.cloud_keys.contains_key(&id);
        let enabled = state.cloud_enabled.get(&id).copied().unwrap_or(false);
        cfg.has_saved_key = has_key;
        cfg.enabled = enabled;
        cfg.masked_key = state
            .cloud_keys
            .get(&id)
            .map(|k| ui::mask_api_key(k))
            .unwrap_or_default();
        if let Some(tested) = state.cloud_last_tested.get(&id) {
            cfg.last_tested = tested.clone();
        }

        let snap = state
            .snapshots
            .get(&id)
            .or_else(|| state.cloud_test_snapshots.get(&id));

        let (connected, side_status, side_tone) = if state.cloud_testing.contains(&id) {
            cfg.status_text = "Testing…".into();
            cfg.status_tone = UiTone::Accent;
            cfg.last_tested = "Testing…".into();
            (false, "Testing".into(), UiTone::Accent)
        } else if !has_key {
            if let Some(test_snap) = state.cloud_test_snapshots.get(&id) {
                let (_, text, tone) = snapshot_badge(test_snap.status, "Not Set");
                cfg.status_text = text;
                cfg.status_tone = tone;
            }
            (false, "Not Set".into(), UiTone::Neutral)
        } else if !enabled {
            cfg.status_text = "Paused".into();
            cfg.status_tone = UiTone::Neutral;
            (false, "Paused".into(), UiTone::Neutral)
        } else if let Some(s) = snap {
            let (conn, text, tone) = snapshot_badge(s.status, "Saved");
            cfg.status_text = text.clone();
            cfg.status_tone = tone;
            (conn, text, tone)
        } else {
            cfg.status_text = "Saved".into();
            cfg.status_tone = UiTone::Primary;
            (false, "Saved".into(), UiTone::Primary)
        };

        let side_item = UiSidebarProvider {
            id: cfg.id.clone(),
            name: cfg.name.clone(),
            origin: ProviderOrigin::CloudApi,
            enabled,
            connected,
            status_text: side_status,
            status_tone: side_tone,
            summary_badge: String::new(),
        };

        cloud_sidebar.push(to_slint_sidebar_item(&side_item));
        cloud_configs.push(to_slint_cloud_config(&cfg));
    }

    sync_vec_model(&state.models.local_sidebar, local_sidebar);
    sync_vec_model(&state.models.cloud_sidebar, cloud_sidebar);
    sync_vec_model(&state.models.local_providers, local_configs);
    sync_vec_model(&state.models.cloud_providers, cloud_configs);
}

fn snapshot_badge(status: UsageStatus, unconfigured_label: &str) -> (bool, String, UiTone) {
    match status {
        UsageStatus::Online => (true, "Live".into(), UiTone::Success),
        UsageStatus::NearLimit => (true, "Near Limit".into(), UiTone::Warning),
        UsageStatus::RateLimited => (true, "Rate Ltd".into(), UiTone::Danger),
        UsageStatus::Error => (false, "Error".into(), UiTone::Danger),
        UsageStatus::Unconfigured => (false, unconfigured_label.into(), UiTone::Neutral),
    }
}

fn sync_board_rows(state: &mut AppState) {
    let now = Utc::now();
    let query = state.filter_query.trim().to_ascii_lowercase();
    let mut rows = Vec::new();

    for id in LOCAL_PROVIDERS_ORDERED
        .into_iter()
        .chain(CLOUD_PROVIDERS_ORDERED)
    {
        let is_active = if id.origin() == ProviderOrigin::LocalCli {
            state.local_auto_detect.get(&id).copied().unwrap_or(true)
        } else {
            state.cloud_enabled.get(&id).copied().unwrap_or(false)
                && state.cloud_keys.contains_key(&id)
        };
        if !is_active {
            continue;
        }
        let Some(snap) = state.snapshots.get(&id) else {
            continue;
        };

        let slug = ui::provider_slug(id);
        let points_24h = state.storage.sparkline_24h(slug, now).unwrap_or_default();
        let sparkline = ui::normalize_sparkline_bars(&points_24h, 12);
        let burn = state.burn_rates.get(&id).copied();

        let Some(mut row) = UiBoardRow::from_snapshot(snap, burn, sparkline, now) else {
            continue;
        };
        if row.sparkline_summary.is_empty()
            && let Some(primary) = snap.limits.first()
            && primary.limit.is_none()
            && let Some(rem) = primary.remaining
        {
            row.sparkline_summary = format!("Remaining: {rem:.2} {}", primary.unit);
        }

        let origin_matches = match state.origin_filter_mode {
            1 => row.origin == ProviderOrigin::LocalCli,
            2 => row.origin == ProviderOrigin::CloudApi,
            _ => true,
        };
        if !origin_matches {
            continue;
        }

        if !query.is_empty()
            && !row.provider.to_ascii_lowercase().contains(&query)
            && !row.id.to_ascii_lowercase().contains(&query)
            && !row.model_tier.to_ascii_lowercase().contains(&query)
            && !row.status_text.to_ascii_lowercase().contains(&query)
        {
            continue;
        }

        rows.push(row);
    }

    ui::sort_board_rows(&mut rows, state.sort_column, state.sort_ascending);

    let selected_idx = rows
        .iter()
        .position(|r| r.id == state.selected_provider_id)
        .map_or(-1, |i| i as i32);

    let slint_rows: Vec<UsageBoardRow> = rows.iter().map(to_slint_board_row).collect();
    sync_vec_model(&state.models.board_rows, slint_rows);

    if let Some(tray) = &state.tray {
        let _ = tray.set_tooltip(&format_tray_tooltip(&rows));
        let _ = tray.set_usage_icon(&rows);
    }

    if let Some(win) = state.app.upgrade() {
        win.set_selected_row_index(selected_idx);
    }
}

fn sync_history_series(state: &mut AppState) {
    let now = Utc::now();
    let mut series = Vec::new();

    for id in LOCAL_PROVIDERS_ORDERED
        .into_iter()
        .chain(CLOUD_PROVIDERS_ORDERED)
    {
        let slug = ui::provider_slug(id);
        let points_24h = state.storage.sparkline_24h(slug, now).unwrap_or_default();
        let points_7d = state.storage.sparkline_7d(slug, now).unwrap_or_default();
        if points_24h.is_empty() && points_7d.is_empty() {
            continue;
        }

        let active_points = if state.history_window_days == 7 {
            &points_7d
        } else {
            &points_24h
        };

        let mut rates = Vec::new();
        for pair in active_points.windows(2) {
            if let Some(rate) = alerts::burn_rate_per_hour(
                pair[0].used,
                pair[0].recorded_at,
                pair[1].used,
                pair[1].recorded_at,
            ) {
                rates.push(rate);
            }
        }
        let peak_burn = rates.iter().copied().fold(0.0f64, f64::max);
        let avg_burn = if rates.is_empty() {
            0.0
        } else {
            rates.iter().sum::<f64>() / rates.len() as f64
        };

        let status_tone = match state.snapshots.get(&id).map(|s| s.status) {
            Some(UsageStatus::Online) => UiTone::Success,
            Some(UsageStatus::NearLimit) => UiTone::Warning,
            Some(UsageStatus::RateLimited | UsageStatus::Error) => UiTone::Danger,
            _ => match id.origin() {
                ProviderOrigin::LocalCli => UiTone::Drive,
                ProviderOrigin::CloudApi => UiTone::Imported,
            },
        };

        let item = UiHistorySeries::from_sparklines(
            id,
            &points_24h,
            &points_7d,
            peak_burn,
            avg_burn,
            status_tone,
        );
        series.push(to_slint_history_series(&item));
    }

    sync_vec_model(&state.models.history_series, series);
}

fn sync_summaries(state: &AppState) {
    let mut connected_count = 0usize;
    let mut usd_burn = 0.0f64;
    let mut unit_burn = 0.0f64;

    for id in LOCAL_PROVIDERS_ORDERED
        .into_iter()
        .chain(CLOUD_PROVIDERS_ORDERED)
    {
        let is_active = if id.origin() == ProviderOrigin::LocalCli {
            state.local_auto_detect.get(&id).copied().unwrap_or(true)
        } else {
            state.cloud_enabled.get(&id).copied().unwrap_or(false)
                && state.cloud_keys.contains_key(&id)
        };
        if !is_active {
            continue;
        }
        let Some(snap) = state.snapshots.get(&id) else {
            continue;
        };
        if matches!(
            snap.status,
            UsageStatus::Online | UsageStatus::NearLimit | UsageStatus::RateLimited
        ) {
            connected_count += 1;
        }
        if let Some(rate) = state.burn_rates.get(&id).copied() {
            let is_usd = snap
                .limits
                .first()
                .is_some_and(|l| matches!(l.unit.as_str(), "usd" | "USD" | "credits"));
            if is_usd {
                usd_burn += rate;
            } else {
                unit_burn += rate;
            }
        }
    }

    let connected_text = format!("{connected_count} connected · 2 local · 9 cloud");
    let burn_text = if usd_burn > 0.0 || unit_burn == 0.0 {
        format!("Est. burn: ${usd_burn:.2}/h")
    } else {
        format!("Est. burn: {unit_burn:.1}/h")
    };

    if let Some(win) = state.app.upgrade() {
        win.set_connected_summary(SharedString::from(connected_text));
        win.set_burn_summary(SharedString::from(burn_text));
    }

    if let Some(tray) = &state.tray {
        let _ = tray.set_tooltip(&format!(
            "LLM Usage Board — {connected_count} connected"
        ));
    }
}

fn sync_vec_model<T: Clone + PartialEq + 'static>(model: &VecModel<T>, items: Vec<T>) {
    if model.row_count() == items.len() {
        for (idx, item) in items.into_iter().enumerate() {
            if model.row_data(idx).as_ref() != Some(&item) {
                model.set_row_data(idx, item);
            }
        }
    } else {
        model.set_vec(items);
    }
}

fn set_status_text_all(state: &AppState, text: &str) {
    let shared = SharedString::from(text);
    if let Some(win) = state.app.upgrade() {
        win.set_status_text(shared.clone());
    }
    if let Some(widget) = state.widget.upgrade() {
        widget.set_status_text(shared.clone());
    }
    if let Some(monitor) = state.taskbar_monitor.upgrade() {
        monitor.set_status_text(shared);
    }
}

fn set_is_polling_all(state: &AppState, polling: bool) {
    if let Some(win) = state.app.upgrade() {
        win.set_is_polling(polling);
    }
    if let Some(widget) = state.widget.upgrade() {
        widget.set_is_polling(polling);
    }
    if let Some(monitor) = state.taskbar_monitor.upgrade() {
        monitor.set_is_polling(polling);
    }
}

fn set_update_available_all(state: &AppState, available: bool) {
    if let Some(win) = state.app.upgrade() {
        win.set_update_available(available);
    }
    if let Some(widget) = state.widget.upgrade() {
        widget.set_update_available(available);
    }
}

fn apply_palette_to_all(state: &AppState, mode: UiThemeMode, system_dark: bool) {
    let slint_mode = to_slint_theme(mode);
    if let Some(win) = state.app.upgrade() {
        let palette = Palette::get(&win);
        palette.set_system_dark(system_dark);
        palette.set_mode(slint_mode);
    }
    if let Some(widget) = state.widget.upgrade() {
        let palette = Palette::get(&widget);
        palette.set_system_dark(system_dark);
        palette.set_mode(slint_mode);
    }
    if let Some(monitor) = state.taskbar_monitor.upgrade() {
        let palette = Palette::get(&monitor);
        palette.set_system_dark(system_dark);
        palette.set_mode(slint_mode);
    }
}

fn set_status_strip(state: &AppState, text: &str, detail: Option<&str>) {
    set_status_text_all(state, text);
    if let Some(d) = detail
        && let Some(win) = state.app.upgrade()
    {
        win.set_progress_detail(SharedString::from(d));
    }
}

fn target_widget_position(settings: &AppSettings, size: Option<WindowSize>) -> (i32, i32) {
    #[cfg(windows)]
    {
        let size_for_visibility = size.unwrap_or(WindowSize { width: 480, height: 220 });
        if let Some(pos) = settings
            .window_pos
            .filter(|p| ui::desktop::is_on_screen(
                p.x, p.y, size_for_visibility.width, size_for_visibility.height,
            ))
        {
            return (pos.x, pos.y);
        }
        ui::desktop::default_widget_position(size.map_or(500, |size| size.width), 260)
    }
    #[cfg(not(windows))]
    {
        let _ = size;
        if let Some(pos) = settings.window_pos.filter(|p| p.x > -30_000 && p.y > -30_000) {
            return (pos.x, pos.y);
        }
        (20, 20)
    }
}

#[cfg(windows)]
fn resolve_widget_hwnd(state: &mut AppState) -> Option<isize> {
    if let Some(hwnd) = state.widget_hwnd.filter(|&h| win32_windows::is_valid_hwnd(h)) {
        return Some(hwnd);
    }
    let found = state
        .widget
        .upgrade()
        .and_then(|w| ui::extract_win32_hwnd(&w.window().window_handle()).ok())
        .or_else(|| win32_windows::find_thread_window_by_title("LLM Usage"));
    if let Some(hwnd) = found {
        state.widget_hwnd = Some(hwnd);
    }
    found
}

#[cfg(not(windows))]
fn resolve_widget_hwnd(_state: &mut AppState) -> Option<isize> {
    None
}

#[cfg(windows)]
fn resolve_main_hwnd(state: &mut AppState) -> Option<isize> {
    if let Some(hwnd) = state.main_hwnd.filter(|&h| win32_windows::is_valid_hwnd(h)) {
        return Some(hwnd);
    }
    let expected = format!("LLM Usage Board v{}", env!("CARGO_PKG_VERSION"));
    let found = win32_windows::find_thread_window_by_title(&expected)
        .or_else(|| win32_windows::find_thread_window_by_prefix("LLM Usage Board"));
    if let Some(hwnd) = found {
        state.main_hwnd = Some(hwnd);
    }
    found
}

#[cfg(not(windows))]
fn resolve_main_hwnd(_state: &mut AppState) -> Option<isize> {
    None
}

fn sync_main_window_dwm(state: &mut AppState, mode: UiThemeMode, system_dark: bool) {
    if let Some(hwnd) = resolve_main_hwnd(state) {
        let _ = ui::apply_dwm_theme_hwnd(hwnd, mode, system_dark);
    }
}

fn pin_and_position_widget(state_rc: &Rc<RefCell<AppState>>) {
    #[cfg(windows)]
    {
        let (hwnd_opt, target_x, target_y, size) = {
            let mut st = state_rc.borrow_mut();
            let hwnd = resolve_widget_hwnd(&mut st);
            let size = st.window_size;
            let (x, y) = target_widget_position(&st.settings, size);
            (hwnd, x, y, size)
        };
        if let Some(hwnd) = hwnd_opt {
            ui::desktop::pin_to_desktop_bottom(hwnd);
            ui::desktop::set_window_bounds(hwnd, target_x, target_y, size);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = state_rc;
    }
}

fn handle_widget_drag_delta(state_rc: &Rc<RefCell<AppState>>, dx: f32, dy: f32) {
    let (scale, hwnd_opt) = {
        let mut st = state_rc.borrow_mut();
        let scale = st
            .widget
            .upgrade()
            .map_or(1.0, |w| w.window().scale_factor().max(1.0));
        let hwnd = resolve_widget_hwnd(&mut st);
        (scale, hwnd)
    };
    let move_dx = (dx * scale).round() as i32;
    let move_dy = (dy * scale).round() as i32;
    if move_dx == 0 && move_dy == 0 {
        return;
    }
    #[cfg(windows)]
    if let Some(hwnd) = hwnd_opt
        && let Some((pos, size)) = ui::desktop::move_window_by(hwnd, move_dx, move_dy)
    {
        let mut st = state_rc.borrow_mut();
        store_widget_bounds(&mut st, pos, size);
        schedule_widget_bounds_save(&mut st);
    }
    #[cfg(not(windows))]
    let _ = hwnd_opt;
}

#[cfg(windows)]
fn store_widget_bounds(state: &mut AppState, pos: WindowPosition, size: WindowSize) {
    if state.settings.window_pos != Some(pos) || state.window_size != Some(size) {
        state.settings.window_pos = Some(pos);
        state.window_size = Some(size);
        state.window_bounds_dirty = true;
    }
}

#[cfg(windows)]
fn schedule_widget_bounds_save(state: &mut AppState) {
    state.drag_save_timer.stop();
    state
        .drag_save_timer
        .start(TimerMode::SingleShot, Duration::from_millis(350), || {
            with_app_state(|state_rc| {
                flush_widget_bounds(&mut state_rc.borrow_mut());
            });
        });
}

fn flush_widget_bounds(state: &mut AppState) {
    #[cfg(windows)]
    if let Some((pos, size)) = ui::desktop::take_last_widget_bounds() {
        store_widget_bounds(state, pos, size);
    }
    if state.window_bounds_dirty
        && state.storage.save_settings_with_window_size(&state.settings, state.window_size).is_ok()
    {
        state.window_bounds_dirty = false;
    }
}

fn show_main_window(state_rc: &Rc<RefCell<AppState>>, target_tab: Option<ActiveTab>) {
    let (app_weak, mode, sys_dark) = {
        let st = state_rc.borrow();
        (st.app.clone(), st.theme_mode, st.system_dark)
    };
    if let Some(win) = app_weak.upgrade() {
        if let Some(tab) = target_tab {
            win.set_active_tab(tab);
        }
        let palette = Palette::get(&win);
        palette.set_system_dark(sys_dark);
        palette.set_mode(to_slint_theme(mode));
        let _ = win.show();
    }
    {
        let mut st = state_rc.borrow_mut();
        if let Some(hwnd) = resolve_main_hwnd(&mut st) {
            win32_windows::bring_to_foreground(hwnd);
            let _ = ui::apply_dwm_theme_hwnd(hwnd, mode, sys_dark);
        }
    }
    Timer::single_shot(Duration::ZERO, || {
        with_app_state(|inner| {
            let mut st = inner.borrow_mut();
            let (m, sd) = (st.theme_mode, st.system_dark);
            if let Some(hwnd) = resolve_main_hwnd(&mut st) {
                win32_windows::bring_to_foreground(hwnd);
                let _ = ui::apply_dwm_theme_hwnd(hwnd, m, sd);
            }
        });
    });
}

fn drain_tray_events() {
    let commands = with_app_state(|state_rc| {
        state_rc
            .borrow()
            .tray
            .as_ref()
            .map(TrayController::poll_events)
            .unwrap_or_default()
    })
    .unwrap_or_default();

    #[cfg(windows)]
    if let Some((pos, size)) = ui::desktop::take_last_widget_bounds() {
        with_app_state(|state_rc| {
            let mut st = state_rc.borrow_mut();
            store_widget_bounds(&mut st, pos, size);
            schedule_widget_bounds_save(&mut st);
        });
    }

    for cmd in commands {
        match cmd {
            TrayCommand::ToggleTaskbarMonitor => {
                with_app_state(toggle_taskbar_monitor);
            }
            TrayCommand::ShowWindow => restore_widget_from_tray(),
            TrayCommand::OpenDashboard => {
                with_app_state(|state_rc| show_main_window(state_rc, None));
            }
            TrayCommand::OpenProviders => {
                with_app_state(|state_rc| show_main_window(state_rc, Some(ActiveTab::Providers)));
            }
            TrayCommand::RefreshAll => {
                with_app_state(|state_rc| start_poll_cycle(&mut state_rc.borrow_mut()));
            }
            TrayCommand::Exit => {
                with_app_state(request_quit);
                break;
            }
        }
    }
}

fn schedule_system_theme_check() {
    with_app_state(|state_rc| {
        let st = state_rc.borrow();
        let rt = Arc::clone(&st.runtime);
        let prev = st.system_dark;
        rt.spawn(async move {
            let Ok(detected) = tokio::task::spawn_blocking(ui::detect_system_dark_mode).await else {
                return;
            };
            if detected == prev {
                return;
            }
            let _ = slint::invoke_from_event_loop(move || {
                with_app_state(|inner| {
                    let mut st = inner.borrow_mut();
                    st.system_dark = detected;
                    let mode = st.theme_mode;
                    apply_palette_to_all(&st, mode, detected);
                    sync_main_window_dwm(&mut st, mode, detected);
                });
            });
        });
    });
}

fn restore_widget_from_tray() {
    with_app_state(|state_rc| {
        let (widget_weak, mode, sys_dark) = {
            let st = state_rc.borrow();
            (st.widget.clone(), st.theme_mode, st.system_dark)
        };
        if let Some(widget) = widget_weak.upgrade() {
            let palette = Palette::get(&widget);
            palette.set_system_dark(sys_dark);
            palette.set_mode(to_slint_theme(mode));
            let _ = widget.show();
        }
        pin_and_position_widget(state_rc);
        Timer::single_shot(Duration::ZERO, || {
            with_app_state(|inner| {
                #[cfg(windows)]
                if let Some(hwnd) = resolve_widget_hwnd(&mut inner.borrow_mut()) {
                    ui::desktop::pin_to_desktop_bottom(hwnd);
                }
            });
        });
    });
}

fn minimize_window_to_tray(state: &mut AppState) {
    flush_widget_bounds(state);
    if let Some(win) = state.app.upgrade() {
        let _ = win.hide();
    }
}

fn request_quit(state_rc: &Rc<RefCell<AppState>>) {
    let (app_weak, widget_weak, monitor_weak) = {
        let mut st = state_rc.borrow_mut();
        st.drag_save_timer.stop();
        cancel_active_pollers(&mut st);
        flush_widget_bounds(&mut st);
        st.tray = None;
        (st.app.clone(), st.widget.clone(), st.taskbar_monitor.clone())
    };
    if let Some(win) = app_weak.upgrade() {
        let _ = win.hide();
    }
    if let Some(widget) = widget_weak.upgrade() {
        let _ = widget.hide();
    }
    if let Some(monitor) = monitor_weak.upgrade() {
        let _ = monitor.hide();
    }
    let _ = slint::quit_event_loop();
}

fn shutdown_cleanup(state_rc: &Rc<RefCell<AppState>>) {
    let mut st = state_rc.borrow_mut();
    st.drag_save_timer.stop();
    cancel_active_pollers(&mut st);
    flush_widget_bounds(&mut st);
    let _ = st.storage.maintenance(32);
}

fn to_slint_theme(mode: UiThemeMode) -> ThemeMode {
    match mode {
        UiThemeMode::System => ThemeMode::System,
        UiThemeMode::Light => ThemeMode::Light,
        UiThemeMode::Dark => ThemeMode::Dark,
        UiThemeMode::DarkBlue => ThemeMode::DarkBlue,
    }
}

fn from_slint_theme(mode: ThemeMode) -> UiThemeMode {
    match mode {
        ThemeMode::System => UiThemeMode::System,
        ThemeMode::Light => UiThemeMode::Light,
        ThemeMode::Dark => UiThemeMode::Dark,
        ThemeMode::DarkBlue => UiThemeMode::DarkBlue,
    }
}

fn to_slint_tone(tone: UiTone) -> Tone {
    match tone {
        UiTone::Neutral => Tone::Neutral,
        UiTone::Primary => Tone::Primary,
        UiTone::Accent => Tone::Accent,
        UiTone::Success => Tone::Success,
        UiTone::Warning => Tone::Warning,
        UiTone::Danger => Tone::Danger,
        UiTone::Drive => Tone::Drive,
        UiTone::Imported => Tone::Imported,
        UiTone::Teal => Tone::Teal,
    }
}

fn to_slint_kind(origin: ProviderOrigin) -> ProviderKind {
    match origin {
        ProviderOrigin::LocalCli => ProviderKind::LocalCli,
        ProviderOrigin::CloudApi => ProviderKind::CloudApi,
    }
}

fn from_slint_sort_column(column: SortColumn) -> UiSortColumn {
    match column {
        SortColumn::Provider => UiSortColumn::Provider,
        SortColumn::ModelTier => UiSortColumn::ModelTier,
        SortColumn::Used => UiSortColumn::Used,
        SortColumn::Limit => UiSortColumn::Limit,
        SortColumn::BurnRate => UiSortColumn::BurnRate,
        SortColumn::Reset => UiSortColumn::Reset,
        SortColumn::Status => UiSortColumn::Status,
    }
}

fn to_slint_sidebar_item(item: &UiSidebarProvider) -> SidebarProviderItem {
    SidebarProviderItem {
        id: SharedString::from(&item.id),
        name: SharedString::from(&item.name),
        kind: to_slint_kind(item.origin),
        enabled: item.enabled,
        connected: item.connected,
        status_text: SharedString::from(&item.status_text),
        status_tone: to_slint_tone(item.status_tone),
        summary_badge: SharedString::from(&item.summary_badge),
    }
}

fn to_slint_board_row(row: &UiBoardRow) -> UsageBoardRow {
    UsageBoardRow {
        id: SharedString::from(&row.id),
        provider: SharedString::from(&row.provider),
        kind: to_slint_kind(row.origin),
        model_tier: SharedString::from(&row.model_tier),
        used_text: SharedString::from(&row.used_text),
        limit_text: SharedString::from(&row.limit_text),
        used_ratio: row.used_ratio,
        primary_label: SharedString::from(&row.primary_label),
        primary_text: SharedString::from(&row.primary_text),
        primary_ratio: row.primary_ratio,
        has_secondary: row.has_secondary,
        secondary_label: SharedString::from(&row.secondary_label),
        secondary_text: SharedString::from(&row.secondary_text),
        secondary_ratio: row.secondary_ratio,
        burn_rate_text: SharedString::from(&row.burn_rate_text),
        reset_text: SharedString::from(&row.reset_text),
        status_text: SharedString::from(&row.status_text),
        status_tone: to_slint_tone(row.status_tone),
        sparkline: ModelRc::new(VecModel::from(row.sparkline.clone())),
        sparkline_summary: SharedString::from(&row.sparkline_summary),
    }
}

fn to_slint_cloud_config(cfg: &UiCloudKeyConfig) -> CloudProviderConfig {
    CloudProviderConfig {
        id: SharedString::from(&cfg.id),
        name: SharedString::from(&cfg.name),
        env_hint: SharedString::from(&cfg.env_hint),
        key_prefix_hint: SharedString::from(&cfg.key_prefix_hint),
        masked_key: SharedString::from(&cfg.masked_key),
        has_saved_key: cfg.has_saved_key,
        enabled: cfg.enabled,
        status_text: SharedString::from(&cfg.status_text),
        status_tone: to_slint_tone(cfg.status_tone),
        last_tested: SharedString::from(&cfg.last_tested),
    }
}

fn to_slint_local_config(cfg: &UiLocalCliConfig) -> LocalCliConfig {
    LocalCliConfig {
        id: SharedString::from(&cfg.id),
        name: SharedString::from(&cfg.name),
        path_hint: SharedString::from(&cfg.path_hint),
        auto_detect: cfg.auto_detect,
        detected: cfg.detected,
        status_text: SharedString::from(&cfg.status_text),
        status_tone: to_slint_tone(cfg.status_tone),
        detected_detail: SharedString::from(&cfg.detected_detail),
    }
}

fn to_slint_history_series(item: &UiHistorySeries) -> HistorySeries {
    HistorySeries {
        id: SharedString::from(&item.id),
        provider: SharedString::from(&item.provider),
        kind: to_slint_kind(item.origin),
        range_24h_total: SharedString::from(&item.range_24h_total),
        range_7d_total: SharedString::from(&item.range_7d_total),
        peak_burn: SharedString::from(&item.peak_burn),
        avg_burn: SharedString::from(&item.avg_burn),
        bars_24h: ModelRc::new(VecModel::from(item.bars_24h.clone())),
        bars_7d: ModelRc::new(VecModel::from(item.bars_7d.clone())),
        status_tone: to_slint_tone(item.status_tone),
    }
}

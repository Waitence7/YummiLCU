#[cfg(windows)]
use std::{
    io::Write,
    net::TcpListener,
    sync::{atomic::{AtomicU64, AtomicUsize, Ordering}, Mutex, OnceLock},
};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(windows)]
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(windows)]
use sha2::{Digest, Sha256};
use tauri::AppHandle;
#[cfg(windows)]
use tauri::Manager;
use tokio::time::sleep;

use crate::{
    lcu::{discover_lockfile_nonblocking, LcuClient},
    state::{AppState, GameBarSnapshot, GameBarToast},
    updater::verify_manifest_payload_signature,
};

const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(1);
const FRIEND_REFRESH_EVERY_TICKS: u8 = 3;
static OVERLAY_SAFETY_DISABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(crate) fn overlay_safety_disabled() -> bool {
    OVERLAY_SAFETY_DISABLED.load(std::sync::atomic::Ordering::Acquire)
}
pub(crate) fn apply_overlay_safety(disabled: bool) {
    OVERLAY_SAFETY_DISABLED.store(disabled, std::sync::atomic::Ordering::Release);
    if disabled {
        #[cfg(windows)]
        {
            if let Ok(mut input) = native_input_block_state().lock() { *input = NativeInputBlockState::default(); }
            if let Ok(mut input) = external_click_test_state().lock() { *input = ExternalClickTestState::default(); }
            set_gamebar_input_shield_visible(false);
        }
    }
    if let Err(error) = crate::session::save_overlay_safety_marker(disabled) {
        eprintln!("[overlay safety] marker: {error}");
    }
}

#[cfg(windows)]
const OVERLAY_UPDATE_INTERVAL: Duration = Duration::from_secs(300);
#[cfg(windows)]
#[cfg(windows)]
const GAMEBAR_PUBLISHED_INDEX_URL: &str = "https://raw.githubusercontent.com/Waitence7/YummiLCU/refs/heads/main/release-manifests/gamebar-latest.json";
#[cfg(windows)]
const MAX_GAMEBAR_MANIFEST_BYTES: usize = 64 * 1024;
#[cfg(windows)]
const MAX_GAMEBAR_ARCHIVE_BYTES: usize = 128 * 1024 * 1024;
#[cfg(windows)]
const GAMEBAR_LOOPBACK_ADDR: &str = "127.0.0.1:19514";
#[cfg(windows)]
const GAMEBAR_COMMAND_LOOPBACK_ADDR: &str = "127.0.0.1:19515";
#[cfg(windows)]
const GAMEBAR_WS_LOOPBACK_ADDR: &str = "127.0.0.1:19517";

#[cfg(windows)]
static LAST_CLICKTHROUGH_ENFORCE_MS: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
const GAMEBAR_INPUT_SHIELD_LABEL: &str = "gamebar-input-shield";
#[cfg(windows)]
static GAMEBAR_INPUT_SHIELD_HWND: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OverlayInstallStatus {
    pub supported: bool,
    pub installed: bool,
    pub installed_version: Option<String>,
    pub updater_ready: bool,
}

#[cfg(windows)]
fn overlay_install_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(windows)]
#[derive(Clone, Debug, Default)]
struct ExternalClickTestState {
    active: bool,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    alt_x: f64,
    alt_y: f64,
    alt_width: f64,
    alt_height: f64,
    geometry_updated_at_ms: u64,
    sequence: u64,
    click_count: u64,
    hud_toggle_sequence: u64,
    event: String,
    event_x: i32,
    event_y: i32,
    cursor_x: i32,
    cursor_y: i32,
    monitor_x: i32,
    monitor_y: i32,
    matched_geometry: String,
    event_at_ms: u64,
    poll_count: u64,
    poll_updated_at_ms: u64,
    cursor_source: String,
    physical_x: i32,
    physical_y: i32,
    logical_x: i32,
    logical_y: i32,
    cursor_info_x: i32,
    cursor_info_y: i32,
    cursor_info_valid: bool,
    cursor_info_flags: u32,
    cursor_info_handle: u64,
    gamebar_cursor_x: i32,
    gamebar_cursor_y: i32,
    gamebar_cursor_updated_at_ms: u64,
    hovered: bool,
    mouse_down: bool,
    raw_mouse_down: bool,
    click_gesture_owned: bool,
}

#[cfg(windows)]
static EXTERNAL_CLICK_TEST: OnceLock<Mutex<ExternalClickTestState>> = OnceLock::new();

#[cfg(windows)]
fn external_click_test_state() -> &'static Mutex<ExternalClickTestState> {
    EXTERNAL_CLICK_TEST.get_or_init(|| Mutex::new(ExternalClickTestState::default()))
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, Default)]
struct NativeInputBlockRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    alt_x: f64,
    alt_y: f64,
    alt_width: f64,
    alt_height: f64,
}

#[cfg(windows)]
#[derive(Debug, Default)]
struct NativeInputBlockState {
    active: bool,
    updated_at_ms: u64,
    left_captured: bool,
    blocked_left_down: bool,
    rects: Vec<NativeInputBlockRect>,
    blocked_down_count: u64,
    blocked_up_count: u64,
}

// A Game Bar process/dispatcher can stop updating while its last input rectangles
// remain in the Agent. A stale rectangle must always fail open.
#[cfg(any(windows, test))]
const NATIVE_INPUT_BLOCK_TIMEOUT_MS: u64 = 2_000;

#[cfg(any(windows, test))]
fn native_input_block_fresh(now_ms: u64, updated_at_ms: u64) -> bool {
    updated_at_ms > 0 && now_ms.saturating_sub(updated_at_ms) < NATIVE_INPUT_BLOCK_TIMEOUT_MS
}

#[cfg(windows)]
static NATIVE_INPUT_BLOCK: OnceLock<Mutex<NativeInputBlockState>> = OnceLock::new();

#[cfg(windows)]
fn native_input_block_state() -> &'static Mutex<NativeInputBlockState> {
    NATIVE_INPUT_BLOCK.get_or_init(|| Mutex::new(NativeInputBlockState::default()))
}

#[cfg(windows)]
#[derive(Debug, Default)]
struct NativeInputDiagnosticState {
    last_periodic_log_ms: u64,
    last_native_x: i32,
    last_native_y: i32,
    native_unchanged_since_ms: u64,
    native_stale_reported: bool,
    last_cursor_source: String,
}

#[cfg(windows)]
static NATIVE_INPUT_DIAGNOSTIC: OnceLock<Mutex<NativeInputDiagnosticState>> = OnceLock::new();

#[cfg(windows)]
fn native_input_diagnostic_state() -> &'static Mutex<NativeInputDiagnosticState> {
    NATIVE_INPUT_DIAGNOSTIC.get_or_init(|| Mutex::new(NativeInputDiagnosticState::default()))
}

#[cfg(windows)]
fn append_bounded_agent_log(file_name: &str, message: &str, max_bytes: u64) {
    use std::{
        env,
        fs::{self, OpenOptions},
        io::Write,
        path::PathBuf,
    };

    let Some(local_app_data) = env::var_os("LOCALAPPDATA") else {
        return;
    };
    let log_dir = PathBuf::from(local_app_data).join("Yummi").join("Agent");
    if fs::create_dir_all(&log_dir).is_err() {
        return;
    }
    let path = log_dir.join(file_name);
    if fs::metadata(&path).map(|m| m.len() >= max_bytes).unwrap_or(false) {
        let rotated = log_dir.join(format!("{file_name}.1"));
        let _ = fs::remove_file(&rotated);
        let _ = fs::rename(&path, &rotated);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{}] {}", now_ms(), message);
    }
}

#[cfg(windows)]
fn append_native_input_log(message: &str) {
    append_bounded_agent_log("native-input.log", message, 4 * 1024 * 1024);
}

#[cfg(windows)]
fn append_uia_probe_log(message: &str) {
    append_bounded_agent_log("uia-probe.log", message, 512 * 1024);
}

#[cfg(windows)]
unsafe extern "system" fn gamebar_input_shield_wndproc(
    hwnd: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::DefWindowProcW;
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

#[cfg(windows)]
fn gamebar_input_shield_thread() {
    use windows::{
        core::w,
        Win32::{
            Foundation::{HINSTANCE, HWND},
            Graphics::Gdi::HBRUSH,
            UI::WindowsAndMessaging::{
                CreateWindowExW, DispatchMessageW, GetMessageW, RegisterClassW, TranslateMessage,
                CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, MSG, SW_HIDE, WNDCLASSW, WS_EX_LAYERED,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    };

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut core::ffi::c_void;
    }
    let module = unsafe { GetModuleHandleW(core::ptr::null()) };
    if module.is_null() {
        append_native_input_log("input-shield module-handle-failed");
        return;
    }
    let instance = HINSTANCE(module);
    let class_name = w!("YummiGameBarInputShield");
    let class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(gamebar_input_shield_wndproc),
        hInstance: instance,
        hbrBackground: HBRUSH(core::ptr::null_mut()),
        lpszClassName: class_name,
        ..Default::default()
    };
    let atom = unsafe { RegisterClassW(&class) };
    if atom == 0 {
        append_native_input_log("input-shield register-class-failed");
        return;
    }

    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class_name,
            w!(""),
            WS_POPUP,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            16,
            16,
            None,
            None,
            Some(instance),
            None,
        )
    } {
        Ok(hwnd) => hwnd,
        Err(error) => {
            append_native_input_log(&format!("input-shield create-window-failed error={error}"));
            return;
        }
    };

    // Alpha 1/255 is visually imperceptible while remaining hit-testable. Fully
    // transparent layered pixels may be treated as click-through by Windows.
    if let Err(error) = unsafe {
        windows::Win32::UI::WindowsAndMessaging::SetLayeredWindowAttributes(
            hwnd,
            windows::Win32::Foundation::COLORREF(0),
            1,
            windows::Win32::UI::WindowsAndMessaging::LWA_ALPHA,
        )
    } {
        append_native_input_log(&format!("input-shield alpha-failed error={error}"));
    }
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::ShowWindow(hwnd, SW_HIDE) };
    GAMEBAR_INPUT_SHIELD_HWND.store(hwnd.0 as usize, Ordering::SeqCst);
    append_native_input_log(&format!("input-shield ready hwnd=0x{:X}", hwnd.0 as usize));

    let mut message = MSG::default();
    while unsafe { GetMessageW(&mut message, Some(HWND(core::ptr::null_mut())), 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    GAMEBAR_INPUT_SHIELD_HWND.store(0, Ordering::SeqCst);
}

#[cfg(windows)]
fn set_gamebar_input_shield_visible(visible: bool) {
    let visible = visible && !overlay_safety_disabled();
    use windows::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{
            GetSystemMetrics, SetWindowPos, ShowWindow, HWND_TOPMOST, SM_CXVIRTUALSCREEN,
            SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOWNOACTIVATE,
            SWP_NOACTIVATE, SWP_NOSENDCHANGING, SWP_SHOWWINDOW,
        },
    };

    let raw = GAMEBAR_INPUT_SHIELD_HWND.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    unsafe {
        if visible {
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_NOSENDCHANGING | SWP_SHOWWINDOW,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        } else {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

pub(crate) fn start(app: AppHandle, state: Arc<AppState>) {
    if crate::session::overlay_safety_marker() {
        apply_overlay_safety(true);
        tauri::async_runtime::spawn(async { let _ = stop_yummi_widget_process().await; });
    }
    let watcher_state = state.clone();
    tauri::async_runtime::spawn(async move {
        watch_snapshot(watcher_state).await;
    });

    #[cfg(windows)]
    {
        append_native_input_log(&format!(
            "agent-start pid={} release={} build={} commit={} snapshotAddr={} commandAddr={} wsAddr={}",
            std::process::id(),
            option_env!("YUMMI_AGENT_RELEASE_LABEL").unwrap_or(env!("CARGO_PKG_VERSION")),
            option_env!("YUMMI_AGENT_BUILD_ID").unwrap_or("local"),
            option_env!("YUMMI_AGENT_GIT_COMMIT").unwrap_or("unknown"),
            GAMEBAR_LOOPBACK_ADDR,
            GAMEBAR_COMMAND_LOOPBACK_ADDR,
            GAMEBAR_WS_LOOPBACK_ADDR,
        ));
        std::thread::Builder::new()
            .name("yummi-gamebar-input-shield".into())
            .spawn(gamebar_input_shield_thread)
            .ok();
        let snapshot_state = state.clone();
        std::thread::Builder::new()
            .name("yummi-gamebar-pipe".into())
            .spawn(move || pipe_server(snapshot_state))
            .ok();

        let tcp_app = app.clone();
        let tcp_state = state.clone();
        std::thread::Builder::new()
            .name("yummi-gamebar-loopback".into())
            .spawn(move || loopback_server(tcp_app, tcp_state))
            .ok();

        let command_tcp_app = app.clone();
        let command_tcp_state = state.clone();
        std::thread::Builder::new()
            .name("yummi-gamebar-command-loopback".into())
            .spawn(move || command_loopback_server(command_tcp_app, command_tcp_state))
            .ok();

        let ws_state = state.clone();
        tauri::async_runtime::spawn(async move {
            gamebar_ws_server(ws_state).await;
        });

        let update_state = state.clone();
        tauri::async_runtime::spawn(async move {
            watch_overlay_updates(update_state).await;
        });

        std::thread::Builder::new()
            .name("yummi-gamebar-mouse-input".into())
            .spawn(external_mouse_input_thread)
            .ok();

        std::thread::Builder::new()
            .name("yummi-gamebar-input-block".into())
            .spawn(native_input_block_hook_thread)
            .ok();

        std::thread::Builder::new()
            .name("yummi-gamebar-command-pipe".into())
            .spawn(move || command_pipe_server(app, state))
            .ok();
    }

    #[cfg(not(windows))]
    {
        let _ = app;
        let _ = state;
    }
}

#[cfg(windows)]
async fn watch_overlay_updates(state: Arc<AppState>) {
    let mut shutdown = state.shutdown_receiver();

    // Check once immediately after Agent startup, then periodically. Background checks only stage a verified ZIP; Win+G is required to apply it.
    loop {
        if *shutdown.borrow() {
            break;
        }

        // Missing updater simply means the overlay has never been installed.
        // Other failures are persisted by check_overlay_update() so update problems
        // are diagnosable instead of silently disappearing.
        if !overlay_safety_disabled() {
        if let Err(error) = check_overlay_update(false).await {
            append_gamebar_update_log(&format!("오버레이 업데이트 확인 실패: {error}"));
        }
        }

        tokio::select! {
            _ = sleep(OVERLAY_UPDATE_INTERVAL) => {},
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

async fn watch_snapshot(state: Arc<AppState>) {
    let mut shutdown = state.shutdown_receiver();
    let mut friend_tick = 0u8;
    let mut cached_online_friends = Vec::new();
    let mut friend_presence_initialized = false;
    loop {
        if *shutdown.borrow() {
            break;
        }

        let refresh_friends = friend_tick == 0;
        let previous_online_friends = cached_online_friends.clone();
        let snapshot = collect_snapshot(&state, refresh_friends, &cached_online_friends).await;
        let connected = snapshot.connected;
        let refreshed_online_friends = snapshot.online_friends.clone();
        friend_tick = (friend_tick + 1) % FRIEND_REFRESH_EVERY_TICKS;
        state.set_gamebar_snapshot(snapshot);

        if refresh_friends {
            if !connected {
                friend_presence_initialized = false;
                cached_online_friends.clear();
            } else {
                if friend_presence_initialized {
                    for friend in newly_online_friends(
                        &previous_online_friends,
                        &refreshed_online_friends,
                    ) {
                        state.push_gamebar_toast(friend_online_toast(&friend, now_ms()));
                    }
                } else {
                    // First successful friend snapshot is a baseline, not a burst of
                    // notifications for everyone who was already online at startup.
                    friend_presence_initialized = true;
                }
                cached_online_friends = refreshed_online_friends;
            }
        }

        tokio::select! {
            _ = sleep(SNAPSHOT_INTERVAL) => {},
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

async fn collect_snapshot(
    state: &Arc<AppState>,
    refresh_friends: bool,
    cached_online_friends: &[String],
) -> GameBarSnapshot {
    if overlay_safety_disabled() { return GameBarSnapshot::default(); }
    let config = state.config.read().await.clone();
    let path = if let Some(path) = state.lcu_lockfile_path() {
        Some(path)
    } else {
        match discover_lockfile_nonblocking(&config).await {
            Ok(discovery) => {
                if let Some(path) = discovery.path.clone() {
                    state.set_lcu_lockfile_path(Some(path));
                }
                discovery.path
            }
            Err(_) => None,
        }
    };
    let Some(path) = path else {
        let previous = state.gamebar_snapshot();
        let agent_lcu = state.lcu_state().await;
        if agent_lcu.is_ready() && previous.connected {
            return GameBarSnapshot {
                updated_at_ms: now_ms(),
                ..previous
            };
        }
        return GameBarSnapshot {
            connected: agent_lcu.is_ready(),
            phase: if agent_lcu.is_ready() {
                "Connected".into()
            } else {
                "Offline".into()
            },
            updated_at_ms: now_ms(),
            ..GameBarSnapshot::default()
        };
    };

    let client =
        LcuClient::from_lockfile(&path).or_else(|_| LcuClient::from_lockfile_legacy(&path));
    let Ok(client) = client else {
        return GameBarSnapshot {
            phase: "LCU Error".into(),
            updated_at_ms: now_ms(),
            ..GameBarSnapshot::default()
        };
    };

    let phase = client
        .gameflow_phase()
        .await
        .unwrap_or_else(|_| "Unknown".into());
    let riot_id = client
        .current_summoner()
        .await
        .ok()
        .and_then(|value| riot_id_from_summoner(&value));
    let party_members = client
        .lobby()
        .await
        .ok()
        .map(|value| lobby_riot_ids(&value))
        .unwrap_or_default();
    let online_friends = if refresh_friends {
        client
            .friends()
            .await
            .ok()
            .map(|value| online_friend_riot_ids(&value))
            .unwrap_or_else(|| cached_online_friends.to_vec())
    } else {
        cached_online_friends.to_vec()
    };

    GameBarSnapshot {
        overlay_safety_disabled: false,
        connected: true,
        riot_id,
        phase,
        party_members,
        online_friends,
        overlay_toasts: Vec::new(),
        voice_chat_channel_id: None,
        voice_chat_messages: Vec::new(),
        tutorial_reset_generation: 0,
        updated_at_ms: now_ms(),
    }
}

fn riot_id_from_summoner(value: &Value) -> Option<String> {
    let name = value
        .get("gameName")
        .or_else(|| value.get("riotIdGameName"))
        .or_else(|| value.get("displayName"))
        .and_then(Value::as_str)?
        .trim();
    if name.is_empty() {
        return None;
    }
    let tag = value
        .get("tagLine")
        .or_else(|| value.get("riotIdTagLine"))
        .or_else(|| value.get("riotIdTagline"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    Some(match tag {
        Some(tag) if !name.contains('#') => format!("{name}#{tag}"),
        _ => name.to_owned(),
    })
}

fn lobby_riot_ids(value: &Value) -> Vec<String> {
    let Some(members) = value.get("members").and_then(Value::as_array) else {
        return Vec::new();
    };
    members
        .iter()
        .filter_map(|member| {
            let name = member
                .get("gameName")
                .or_else(|| member.get("riotIdGameName"))
                .or_else(|| member.get("summonerName"))
                .and_then(Value::as_str)?
                .trim();
            if name.is_empty() {
                return None;
            }
            let tag = member
                .get("tagLine")
                .or_else(|| member.get("riotIdTagLine"))
                .or_else(|| member.get("riotIdTagline"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            Some(match tag {
                Some(tag) if !name.contains('#') => format!("{name}#{tag}"),
                _ => name.to_owned(),
            })
        })
        .take(5)
        .collect()
}

fn newly_online_friends(previous: &[String], current: &[String]) -> Vec<String> {
    current
        .iter()
        .filter(|friend| !previous.contains(friend))
        .cloned()
        .collect()
}

fn friend_online_toast(friend: &str, timestamp_ms: u64) -> GameBarToast {
    GameBarToast {
        id: format!("friend-online:{friend}:{timestamp_ms}"),
        source: "lcu.friend.online".into(),
        title: "친구 온라인".into(),
        body: friend.to_owned(),
        tone: "success".into(),
        timestamp_ms,
        expires_at_ms: timestamp_ms.saturating_add(6_000),
    }
}

fn online_friend_riot_ids(value: &Value) -> Vec<String> {
    let Some(friends) = value.as_array() else {
        return Vec::new();
    };
    let mut result = friends
        .iter()
        .filter(|friend| {
            friend
                .get("availability")
                .and_then(Value::as_str)
                .is_some_and(|availability| !matches!(availability, "offline" | "mobile"))
        })
        .filter_map(|friend| {
            let name = friend
                .get("gameName")
                .or_else(|| friend.get("riotIdGameName"))
                .or_else(|| friend.get("summonerName"))
                .and_then(Value::as_str)?
                .trim();
            if name.is_empty() {
                return None;
            }
            let tag = friend
                .get("gameTag")
                .or_else(|| friend.get("tagLine"))
                .or_else(|| friend.get("riotIdTagLine"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            Some(match tag {
                Some(tag) if !name.contains('#') => format!("{name}#{tag}"),
                _ => name.to_owned(),
            })
        })
        .collect::<Vec<_>>();
    result.sort_unstable();
    result.dedup();
    result
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(windows)]
fn loopback_server(app: AppHandle, state: Arc<AppState>) {
    use std::io::{BufRead, BufReader};

    // During an in-place update the previous Agent can take a moment to fully
    // release the loopback listener. Retry instead of silently disabling the
    // Game Bar bridge for the lifetime of the new process.
    let listener = {
        let mut bound = None;
        for attempt in 1..=20 {
            match TcpListener::bind(GAMEBAR_LOOPBACK_ADDR) {
                Ok(listener) => {
                    append_native_input_log(&format!(
                        "snapshot-tcp bind-ok addr={GAMEBAR_LOOPBACK_ADDR} attempt={attempt}"
                    ));
                    bound = Some(listener);
                    break;
                }
                Err(error) => {
                    append_native_input_log(&format!("snapshot-tcp bind-failed addr={GAMEBAR_LOOPBACK_ADDR} attempt={attempt}/20 error={error}"));
                    eprintln!(
                        "[gamebar bridge] loopback bind failed attempt={attempt}/20 addr={GAMEBAR_LOOPBACK_ADDR}: {error}"
                    );
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
        let Some(listener) = bound else {
            append_native_input_log(&format!(
                "snapshot-tcp bind-permanent-failure addr={GAMEBAR_LOOPBACK_ADDR}"
            ));
            eprintln!(
                "[gamebar bridge] loopback bind permanently failed addr={GAMEBAR_LOOPBACK_ADDR}"
            );
            return;
        };
        listener
    };

    for incoming in listener.incoming() {
        let mut stream = match incoming {
            Ok(stream) => stream,
            Err(error) => {
                append_native_input_log(&format!("snapshot-tcp accept-failed error={error}"));
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
        let app = app.clone();
        let state = state.clone();
        std::thread::spawn(move || {
            // Preserve the legacy snapshot protocol: every connection receives
            // a snapshot immediately, without having to send a request first.
            let mut snapshot =
                serde_json::to_vec(&state.gamebar_snapshot()).unwrap_or_else(|_| b"{}".to_vec());
            snapshot.push(b'\n');
            if let Err(error) = stream.write_all(&snapshot) {
                append_native_input_log(&format!(
                    "snapshot-tcp snapshot-write-failed error={error}"
                ));
                return;
            }
            if let Err(error) = stream.flush() {
                append_native_input_log(&format!(
                    "snapshot-tcp snapshot-flush-failed error={error}"
                ));
                return;
            }

            // Command-capable clients consume the snapshot greeting, then send
            // one newline-delimited command on the same localhost connection.
            // Snapshot-only clients close after the first line, yielding EOF.
            let Ok(reader_stream) = stream.try_clone() else {
                return;
            };
            let _ = reader_stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(reader_stream);
            let mut raw = String::new();
            let Ok(read) = reader.read_line(&mut raw) else {
                return;
            };
            if read == 0 {
                return;
            }
            let response = if raw.len() > 4096 {
                json_response(false, "명령을 읽지 못했습니다.")
            } else {
                handle_command(&app, state, raw.trim_end_matches(['\r', '\n']))
            };
            let mut payload = response.into_bytes();
            payload.push(b'\n');
            let _ = stream.write_all(&payload);
            let _ = stream.flush();
        });
    }
}

#[cfg(windows)]
async fn gamebar_ws_server(state: Arc<AppState>) {
    use tokio::net::TcpListener as TokioTcpListener;

    let listener = {
        let mut bound = None;
        for attempt in 1..=20 {
            match TokioTcpListener::bind(GAMEBAR_WS_LOOPBACK_ADDR).await {
                Ok(listener) => {
                    append_native_input_log(&format!(
                        "snapshot-ws bind-ok addr={GAMEBAR_WS_LOOPBACK_ADDR} attempt={attempt}"
                    ));
                    bound = Some(listener);
                    break;
                }
                Err(error) => {
                    append_native_input_log(&format!(
                        "snapshot-ws bind-failed addr={GAMEBAR_WS_LOOPBACK_ADDR} attempt={attempt}/20 error={error}"
                    ));
                    sleep(Duration::from_millis(500)).await;
                }
            }
        }
        let Some(listener) = bound else {
            append_native_input_log(&format!(
                "snapshot-ws bind-permanent-failure addr={GAMEBAR_WS_LOOPBACK_ADDR}"
            ));
            return;
        };
        listener
    };

    let mut shutdown = state.shutdown_receiver();
    loop {
        tokio::select! {
            incoming = listener.accept() => {
                match incoming {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let client_state = state.clone();
                        tauri::async_runtime::spawn(async move {
                            gamebar_ws_connection(stream, client_state).await;
                        });
                    }
                    Err(error) => {
                        append_native_input_log(&format!("snapshot-ws accept-failed error={error}"));
                    }
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

#[cfg(windows)]
async fn gamebar_ws_connection(stream: tokio::net::TcpStream, state: Arc<AppState>) {
    use tokio::sync::broadcast::error::RecvError;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    let socket = match accept_async(stream).await {
        Ok(socket) => socket,
        Err(error) => {
            append_native_input_log(&format!("snapshot-ws handshake-failed error={error}"));
            return;
        }
    };
    append_native_input_log("snapshot-ws connected");
    let (mut writer, mut reader) = socket.split();
    let mut updates = state.gamebar_snapshot_update_receiver();

    if send_gamebar_ws_snapshot(&mut writer, &state).await.is_err() {
        return;
    }

    let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Consume the immediate first tick; the initial full snapshot above is enough.
    heartbeat.tick().await;

    loop {
        tokio::select! {
            update = updates.recv() => {
                match update {
                    Ok(()) | Err(RecvError::Lagged(_)) => {
                        if send_gamebar_ws_snapshot(&mut writer, &state).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            incoming = reader.next() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(payload))) => {
                        if writer.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        append_native_input_log(&format!("snapshot-ws read-failed error={error}"));
                        break;
                    }
                }
            }
            _ = heartbeat.tick() => {
                if writer.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
        }
    }
    append_native_input_log("snapshot-ws disconnected");
}

#[cfg(windows)]
async fn send_gamebar_ws_snapshot<S>(writer: &mut S, state: &Arc<AppState>) -> Result<(), ()>
where
    S: futures_util::Sink<tokio_tungstenite::tungstenite::Message> + Unpin,
    S::Error: std::fmt::Display,
{
    use tokio_tungstenite::tungstenite::Message;

    let payload = serde_json::to_string(&state.gamebar_snapshot()).unwrap_or_else(|_| "{}".into());
    writer
        .send(Message::Text(payload.into()))
        .await
        .map_err(|error| {
            append_native_input_log(&format!("snapshot-ws write-failed error={error}"));
        })
}

#[cfg(windows)]
fn command_loopback_server(app: AppHandle, state: Arc<AppState>) {
    use std::io::{BufRead, BufReader};

    let listener = {
        let mut bound = None;
        for attempt in 1..=20 {
            match TcpListener::bind(GAMEBAR_COMMAND_LOOPBACK_ADDR) {
                Ok(listener) => {
                    append_native_input_log(&format!("command-tcp bind-ok addr={GAMEBAR_COMMAND_LOOPBACK_ADDR} attempt={attempt}"));
                    bound = Some(listener);
                    break;
                }
                Err(error) => {
                    append_native_input_log(&format!("command-tcp bind-failed addr={GAMEBAR_COMMAND_LOOPBACK_ADDR} attempt={attempt}/20 error={error}"));
                    eprintln!(
                        "[gamebar bridge] command loopback bind failed attempt={attempt}/20 addr={GAMEBAR_COMMAND_LOOPBACK_ADDR}: {error}"
                    );
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
        let Some(listener) = bound else {
            append_native_input_log(&format!(
                "command-tcp bind-permanent-failure addr={GAMEBAR_COMMAND_LOOPBACK_ADDR}"
            ));
            eprintln!(
                "[gamebar bridge] command loopback bind permanently failed addr={GAMEBAR_COMMAND_LOOPBACK_ADDR}"
            );
            return;
        };
        listener
    };

    for incoming in listener.incoming() {
        let mut stream = match incoming {
            Ok(stream) => stream,
            Err(error) => {
                append_native_input_log(&format!("command-tcp accept-failed error={error}"));
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
        let app = app.clone();
        let state = state.clone();
        std::thread::spawn(move || {
            let reader_stream = match stream.try_clone() {
                Ok(stream) => stream,
                Err(error) => {
                    append_native_input_log(&format!("command-tcp clone-failed error={error}"));
                    return;
                }
            };
            let _ = reader_stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(reader_stream);
            let mut raw = String::new();
            let read = match reader.read_line(&mut raw) {
                Ok(read) => read,
                Err(error) => {
                    append_native_input_log(&format!("command-tcp read-failed error={error}"));
                    return;
                }
            };
            if read == 0 {
                append_native_input_log("command-tcp eof-before-command");
                return;
            }
            let command_name = serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|value| {
                    value
                        .get("command")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "invalid-json".to_owned());
            let noisy_native_sync = command_name == "sync_external_click_test";
            if !noisy_native_sync {
                append_native_input_log(&format!(
                    "command-tcp request command={command_name} bytes={read}"
                ));
            }
            let response = if raw.len() > 4096 {
                json_response(false, "명령을 읽지 못했습니다.")
            } else {
                handle_command(&app, state, raw.trim_end_matches(['\r', '\n']))
            };
            let mut payload = response.into_bytes();
            payload.push(b'\n');
            if let Err(error) = stream.write_all(&payload) {
                append_native_input_log(&format!(
                    "command-tcp response-write-failed command={command_name} error={error}"
                ));
                return;
            }
            if let Err(error) = stream.flush() {
                append_native_input_log(&format!(
                    "command-tcp response-flush-failed command={command_name} error={error}"
                ));
                return;
            }
            if !noisy_native_sync {
                append_native_input_log(&format!(
                    "command-tcp response-ok command={command_name} bytes={}",
                    payload.len()
                ));
            }
        });
    }
}

#[cfg(windows)]
fn named_pipe_connected(result: windows::core::Result<()>) -> bool {
    const ERROR_PIPE_CONNECTED_HRESULT: i32 = 0x80070217u32 as i32;
    match result {
        Ok(()) => true,
        Err(error) => error.code().0 == ERROR_PIPE_CONNECTED_HRESULT,
    }
}

#[cfg(windows)]
fn pipe_server(state: Arc<AppState>) {
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::{CloseHandle, LocalFree, HLOCAL, INVALID_HANDLE_VALUE},
            Security::{
                Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
                PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
            },
            Storage::FileSystem::{FlushFileBuffers, WriteFile, PIPE_ACCESS_OUTBOUND},
            System::Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
                PIPE_TYPE_BYTE, PIPE_WAIT,
            },
        },
    };

    const PIPE_NAME: &str = r"\\.\pipe\LOCAL\YummiLcuGameBarV1";
    // Read-only bridge data is intentionally exposed to local AppContainer clients.
    // The payload never contains Riot lockfile credentials, Discord tokens, or relay secrets.
    const SDDL: &str = "D:(A;;GA;;;WD)(A;;GA;;;AC)";
    const SDDL_REVISION_1: u32 = 1;

    let pipe_name = wide_null(PIPE_NAME);
    let sddl = wide_null(SDDL);

    loop {
        let mut descriptor = PSECURITY_DESCRIPTOR(std::ptr::null_mut());
        let descriptor_result = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        };
        if descriptor_result.is_err() || descriptor.0.is_null() {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        let mut security = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };

        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(pipe_name.as_ptr()),
                PIPE_ACCESS_OUTBOUND,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                4,
                16 * 1024,
                1024,
                0,
                Some(&mut security),
            )
        };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }
        if pipe == INVALID_HANDLE_VALUE {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        let connected = named_pipe_connected(unsafe { ConnectNamedPipe(pipe, None) });
        if connected {
            let mut payload =
                serde_json::to_vec(&state.gamebar_snapshot()).unwrap_or_else(|_| b"{}".to_vec());
            payload.push(b'\n');
            let mut written = 0u32;
            unsafe {
                let _ = WriteFile(pipe, Some(&payload), Some(&mut written), None);
                let _ = FlushFileBuffers(pipe);
                let _ = DisconnectNamedPipe(pipe);
            }
        }
        unsafe {
            let _ = CloseHandle(pipe);
        }
    }
}

#[cfg(windows)]
fn monitor_origin_for_point(x: i32, y: i32) -> Option<(i32, i32)> {
    use std::mem::size_of;
    use windows::Win32::{
        Foundation::POINT,
        Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST},
    };

    let handle = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    if handle.0.is_null() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(handle, &mut info) }.as_bool() {
        return None;
    }
    Some((info.rcMonitor.left, info.rcMonitor.top))
}

#[cfg(windows)]
unsafe extern "system" fn native_input_block_hook(
    code: i32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::{
        Foundation::LRESULT,
        UI::WindowsAndMessaging::{
            CallNextHookEx, MSLLHOOKSTRUCT, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
        },
    };

    if code >= 0 && !overlay_safety_disabled() {
        let message = wparam.0 as u32;
        if message == WM_LBUTTONDOWN || message == WM_LBUTTONDBLCLK || message == WM_LBUTTONUP {
            let hook = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            if let Ok(mut state) = native_input_block_state().lock() {
                if state.active && !native_input_block_fresh(now_ms(), state.updated_at_ms) {
                    state.active = false;
                    state.rects.clear();
                    state.left_captured = false;
                    state.blocked_left_down = false;
                    set_gamebar_input_shield_visible(false);
                }
                let inside = |rect: &NativeInputBlockRect| {
                    let x = hook.pt.x as f64;
                    let y = hook.pt.y as f64;
                    let hit = |rx: f64, ry: f64, rw: f64, rh: f64| {
                        rw > 0.0 && rh > 0.0 && x >= rx && x < rx + rw && y >= ry && y < ry + rh
                    };
                    let (monitor_x, monitor_y) =
                        monitor_origin_for_point(hook.pt.x, hook.pt.y).unwrap_or((0, 0));
                    let mx = monitor_x as f64;
                    let my = monitor_y as f64;

                    // WindowBounds can be reported in either monitor-local DIPs or
                    // desktop-space coordinates depending on the Game Bar host/scaling
                    // path. Runtime drag already accepts all four mappings. The blocker
                    // must use the same mappings; otherwise a press can leak to the app
                    // behind the overlay and Windows starts a text/image drag before the
                    // overlay poller sees it.
                    hit(rect.x, rect.y, rect.width, rect.height)
                        || hit(rect.alt_x, rect.alt_y, rect.alt_width, rect.alt_height)
                        || hit(rect.x + mx, rect.y + my, rect.width, rect.height)
                        || hit(rect.alt_x + mx, rect.alt_y + my, rect.alt_width, rect.alt_height)
                };

                if message == WM_LBUTTONUP && state.left_captured {
                    state.blocked_left_down = false;
                    state.left_captured = false;
                    state.blocked_up_count = state.blocked_up_count.wrapping_add(1);
                    set_gamebar_input_shield_visible(false);
                    return LRESULT(1);
                }

                if message == WM_LBUTTONDOWN || message == WM_LBUTTONDBLCLK {
                    if state.left_captured || (state.active && state.rects.iter().any(inside)) {
                        state.left_captured = true;
                        // A swallowed low-level click may never become visible through
                        // GetAsyncKeyState. Mirror the physical button state here so
                        // the runtime drag / WebView forwarding path can still observe
                        // the press while the underlying game remains protected.
                        state.blocked_left_down = true;
                        state.blocked_down_count = state.blocked_down_count.wrapping_add(1);
                        // The down event is swallowed so the app behind the Game Bar
                        // never owns the gesture. While the physical button remains
                        // held, a transparent no-focus shield receives normal mouse
                        // motion instead of the underlying text/image surface. This
                        // preserves the real cursor position without consuming
                        // WM_MOUSEMOVE in the low-level hook.
                        set_gamebar_input_shield_visible(true);
                        return LRESULT(1);
                    }
                }
            }
        }
    }

    CallNextHookEx(None, code, wparam, lparam)
}

#[cfg(windows)]
fn native_input_block_hook_thread() {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
        MSG, WH_MOUSE_LL,
    };

    let hook = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(native_input_block_hook), None, 0) } {
        Ok(hook) => hook,
        Err(error) => {
            append_native_input_log(&format!("input-block hook-install-failed error={error}"));
            return;
        }
    };
    append_native_input_log("input-block hook-installed");

    let mut message = MSG::default();
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    set_gamebar_input_shield_visible(false);
    let _ = unsafe { UnhookWindowsHookEx(hook) };
    append_native_input_log("input-block hook-stopped");
}

#[cfg(windows)]
fn external_mouse_input_thread() {
    use windows::Win32::{
        Foundation::POINT,
        UI::{
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F9, VK_LBUTTON},
            WindowsAndMessaging::{GetCursorPos, GetPhysicalCursorPos},
        },
    };

    // Poll the native mouse state instead of depending on WH_MOUSE_LL. Some
    // Game Bar / elevation combinations allow the Agent to query global mouse
    // state but do not deliver low-level hook callbacks reliably.
    let mut was_down = false;
    let mut was_f9_down = false;
    loop {
        if overlay_safety_disabled() { was_down = false; was_f9_down = false; std::thread::sleep(Duration::from_millis(100)); continue; }
        let f9_down = unsafe { GetAsyncKeyState(VK_F9.0 as i32) } < 0;
        if f9_down && !was_f9_down {
            if let Ok(mut state) = external_click_test_state().lock() {
                state.hud_toggle_sequence = state.hud_toggle_sequence.wrapping_add(1);
                append_native_input_log(&format!(
                    "hud-toggle hotkey=F9 sequence={}",
                    state.hud_toggle_sequence
                ));
            }
        }

        let diagnostics_active = external_click_test_state()
            .lock()
            .map(|state| state.active)
            .unwrap_or(false);
        if !diagnostics_active {
            // The widget's official Game Bar hotkey watcher handles F9. Keep only
            // a low-rate Agent fallback while native hit-testing diagnostics are idle.
            was_down = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } < 0;
            if let Ok(mut state) = external_click_test_state().lock() {
                state.hovered = false;
                state.mouse_down = false;
                state.raw_mouse_down = was_down;
                state.click_gesture_owned = false;
            }
            was_f9_down = f9_down;
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        let async_down = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } < 0;
        // WH_MOUSE_LL runs before the normal async button state is committed.
        // When our input blocker intentionally swallows a click, Windows may never
        // expose that press through GetAsyncKeyState. Merge the hook-owned state so
        // pinned drag and forwarded overlay clicks continue to work in click-through.
        let blocked_down = native_input_block_state()
            .lock()
            .map(|state| state.blocked_left_down)
            .unwrap_or(false);
        let down = async_down || blocked_down;
        use windows::Win32::UI::WindowsAndMessaging::{GetCursorInfo, CURSORINFO};
        let mut physical = POINT::default();
        let mut logical = POINT::default();
        let mut cursor_info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        let physical_ok = unsafe { GetPhysicalCursorPos(&mut physical) }.is_ok();
        let logical_ok = unsafe { GetCursorPos(&mut logical) }.is_ok();
        let cursor_info_ok = unsafe { GetCursorInfo(&mut cursor_info) }.is_ok();
        let (point, cursor_source) = if cursor_info_ok {
            (cursor_info.ptScreenPos, Some("cursor-info"))
        } else if physical_ok {
            (physical, Some("physical-fallback"))
        } else if logical_ok {
            (logical, Some("logical-fallback"))
        } else {
            (POINT::default(), None)
        };
        if let Some(cursor_source) = cursor_source {
            let now = now_ms();
            if let Ok(mut state) = external_click_test_state().lock() {
                // Prefer GetCursorInfo's screen-space cursor position. It stayed
                // aligned with the visible cursor most reliably in Game Bar tests.
                // Keep the other Win32 sources as fallbacks and diagnostics.
                state.poll_count = state.poll_count.wrapping_add(1);
                state.poll_updated_at_ms = now;
                state.cursor_source = cursor_source.into();
                state.cursor_x = point.x;
                state.cursor_y = point.y;
                state.physical_x = physical.x;
                state.physical_y = physical.y;
                state.logical_x = logical.x;
                state.logical_y = logical.y;
                state.cursor_info_x = cursor_info.ptScreenPos.x;
                state.cursor_info_y = cursor_info.ptScreenPos.y;
                state.cursor_info_valid = cursor_info_ok;
                state.cursor_info_flags = if cursor_info_ok {
                    cursor_info.flags.0
                } else {
                    0
                };
                state.cursor_info_handle = if cursor_info_ok {
                    cursor_info.hCursor.0 as usize as u64
                } else {
                    0
                };
                let (monitor_x, monitor_y) =
                    monitor_origin_for_point(point.x, point.y).unwrap_or((0, 0));
                state.monitor_x = monitor_x;
                state.monitor_y = monitor_y;

                // Compute hover/pressed from the exact same native geometry used for
                // click counting. The XAML button does not receive pointer states when
                // the pinned overlay is click-through, so the widget mirrors these flags.
                let fresh = now.saturating_sub(state.geometry_updated_at_ms) <= 2_000;
                let hit_x = point.x;
                let hit_y = point.y;
                let px = hit_x as f64;
                let py = hit_y as f64;
                let mx = monitor_x as f64;
                let my = monitor_y as f64;
                let inside = |rx: f64, ry: f64, rw: f64, rh: f64| {
                    fresh && state.active && px >= rx && px < rx + rw && py >= ry && py < ry + rh
                };
                let inside_primary = inside(state.x, state.y, state.width, state.height);
                let inside_alt =
                    inside(state.alt_x, state.alt_y, state.alt_width, state.alt_height);
                let inside_primary_monitor =
                    inside(state.x + mx, state.y + my, state.width, state.height);
                let inside_alt_monitor = inside(
                    state.alt_x + mx,
                    state.alt_y + my,
                    state.alt_width,
                    state.alt_height,
                );
                let hovered =
                    inside_primary || inside_alt || inside_primary_monitor || inside_alt_monitor;
                if down && !was_down {
                    // Gesture ownership is fixed at the physical DOWN edge. Entering
                    // this hitbox while a button that started elsewhere is still held
                    // must never turn the background drag into an overlay press/click.
                    state.click_gesture_owned = hovered;
                }
                state.hovered = hovered;
                state.mouse_down = hovered && down && state.click_gesture_owned;
                state.raw_mouse_down = down;

                if down != was_down {
                    let gamebar_fresh =
                        now.saturating_sub(state.gamebar_cursor_updated_at_ms) <= 500;
                    append_native_input_log(&format!(
                        "button={} native=({}, {}) hit=({}, {}) gamebarFresh={} gamebar=({}, {}) active={} fresh={} inside=[{},{},{},{}] rect=({:.1},{:.1},{:.1},{:.1}) alt=({:.1},{:.1},{:.1},{:.1})",
                        if down { "down" } else { "up" },
                        point.x, point.y, hit_x, hit_y, gamebar_fresh,
                        state.gamebar_cursor_x, state.gamebar_cursor_y, state.active, fresh,
                        inside_primary, inside_alt, inside_primary_monitor, inside_alt_monitor,
                        state.x, state.y, state.width, state.height,
                        state.alt_x, state.alt_y, state.alt_width, state.alt_height,
                    ));
                    let inside_now =
                        inside_primary || inside_alt || inside_primary_monitor || inside_alt_monitor;
                    let owned_event = if down { inside_now } else { state.click_gesture_owned };
                    if owned_event
                    {
                        state.sequence = state.sequence.wrapping_add(1);
                        if !down && inside_now {
                            state.click_count = state.click_count.wrapping_add(1);
                        }
                        state.event = if down { "down" } else { "up" }.into();
                        state.event_x = hit_x;
                        state.event_y = hit_y;
                        state.matched_geometry = if inside_primary {
                            "scaled-bounds"
                        } else if inside_alt {
                            "raw-bounds"
                        } else if inside_primary_monitor {
                            "scaled-bounds+monitor"
                        } else {
                            "raw-bounds+monitor"
                        }
                        .into();
                        state.event_at_ms = now;
                    }
                    if !down {
                        state.click_gesture_owned = false;
                    }
                }
            }
        }
        was_down = down;
        was_f9_down = f9_down;
        std::thread::sleep(Duration::from_millis(8));
    }
}

#[cfg(windows)]
fn sync_external_click_test(parsed: &Value) -> String {
    if overlay_safety_disabled() { return json_response(false, "Yummi overlay safety disabled"); }
    let active = parsed
        .get("active")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let number = |key: &str| parsed.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    let block_input = parsed
        .get("blockInput")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut block_rects = Vec::new();
    if let Some(rects) = parsed.get("blockRects").and_then(Value::as_array) {
        for value in rects.iter().take(16) {
            let Some(parts) = value.as_array() else { continue };
            if parts.len() != 8 { continue; }
            let mut numbers = [0.0_f64; 8];
            let mut valid = true;
            for (index, slot) in numbers.iter_mut().enumerate() {
                let Some(number) = parts[index].as_f64() else { valid = false; break };
                if !number.is_finite() { valid = false; break; }
                *slot = number;
            }
            if !valid { continue; }
            let rect = NativeInputBlockRect {
                x: numbers[0], y: numbers[1], width: numbers[2], height: numbers[3],
                alt_x: numbers[4], alt_y: numbers[5], alt_width: numbers[6], alt_height: numbers[7],
            };
            if rect.width > 0.0 && rect.height > 0.0 && rect.alt_width > 0.0 && rect.alt_height > 0.0
                && rect.width <= 4_000.0 && rect.height <= 4_000.0
                && rect.alt_width <= 4_000.0 && rect.alt_height <= 4_000.0
            {
                block_rects.push(rect);
            }
        }
    }
    let x = number("x");
    let y = number("y");
    let width = number("width");
    let height = number("height");
    let alt_x = number("altX");
    let alt_y = number("altY");
    let alt_width = number("altWidth");
    let alt_height = number("altHeight");
    let gamebar_cursor_x = number("gamebarCursorX");
    let gamebar_cursor_y = number("gamebarCursorY");
    let gamebar_alt_cursor_x = number("gamebarAltCursorX");
    let gamebar_alt_cursor_y = number("gamebarAltCursorY");
    let gamebar_cursor_at_ms = parsed
        .get("gamebarCursorAtMs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let valid_rect = |rx: f64, ry: f64, rw: f64, rh: f64| {
        rx.is_finite()
            && ry.is_finite()
            && rw.is_finite()
            && rh.is_finite()
            && rx.abs() <= 100_000.0
            && ry.abs() <= 100_000.0
            && (1.0..=2_000.0).contains(&rw)
            && (1.0..=2_000.0).contains(&rh)
    };
    let valid_geometry =
        valid_rect(x, y, width, height) && valid_rect(alt_x, alt_y, alt_width, alt_height);
    if active && !valid_geometry {
        return json_response(false, "외부 클릭 테스트 영역이 올바르지 않습니다.");
    }

    let now = now_ms();

    // Refresh the cursor synchronously for every Game Bar sync request. This
    // keeps diagnostics and hit testing fresh even if the background poller is
    // delayed, starved, or failed to start in a particular Windows/Game Bar
    // environment.
    let direct_cursor = {
        use windows::Win32::{
            Foundation::POINT,
            UI::WindowsAndMessaging::{
                GetCursorInfo, GetCursorPos, GetPhysicalCursorPos, CURSORINFO,
            },
        };
        let mut physical = POINT::default();
        let mut logical = POINT::default();
        let mut cursor_info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        let physical_ok = unsafe { GetPhysicalCursorPos(&mut physical) }.is_ok();
        let logical_ok = unsafe { GetCursorPos(&mut logical) }.is_ok();
        let cursor_info_ok = unsafe { GetCursorInfo(&mut cursor_info) }.is_ok();
        if cursor_info_ok {
            Some((
                cursor_info.ptScreenPos.x,
                cursor_info.ptScreenPos.y,
                "direct-cursor-info",
                physical,
                logical,
                cursor_info.ptScreenPos,
                true,
                cursor_info.flags.0,
                cursor_info.hCursor.0 as usize as u64,
            ))
        } else if physical_ok {
            Some((
                physical.x,
                physical.y,
                "direct-physical-fallback",
                physical,
                logical,
                cursor_info.ptScreenPos,
                cursor_info_ok,
                if cursor_info_ok {
                    cursor_info.flags.0
                } else {
                    0
                },
                if cursor_info_ok {
                    cursor_info.hCursor.0 as usize as u64
                } else {
                    0
                },
            ))
        } else if logical_ok {
            Some((
                logical.x,
                logical.y,
                "direct-logical-fallback",
                physical,
                logical,
                cursor_info.ptScreenPos,
                cursor_info_ok,
                if cursor_info_ok {
                    cursor_info.flags.0
                } else {
                    0
                },
                if cursor_info_ok {
                    cursor_info.hCursor.0 as usize as u64
                } else {
                    0
                },
            ))
        } else {
            None
        }
    };

    let gamebar_cursor = if gamebar_cursor_at_ms > 0
        && now.saturating_sub(gamebar_cursor_at_ms) <= 500
        && gamebar_cursor_x.is_finite()
        && gamebar_cursor_y.is_finite()
        && gamebar_alt_cursor_x.is_finite()
        && gamebar_alt_cursor_y.is_finite()
    {
        let native = direct_cursor
            .as_ref()
            .map(|cursor| (cursor.0 as f64, cursor.1 as f64));
        let primary = (gamebar_cursor_x, gamebar_cursor_y);
        let alternate = (gamebar_alt_cursor_x, gamebar_alt_cursor_y);
        let chosen = if let Some((nx, ny)) = native {
            let primary_distance = (primary.0 - nx).powi(2) + (primary.1 - ny).powi(2);
            let alternate_distance = (alternate.0 - nx).powi(2) + (alternate.1 - ny).powi(2);
            if alternate_distance < primary_distance {
                alternate
            } else {
                primary
            }
        } else {
            primary
        };
        Some((chosen.0.round() as i32, chosen.1.round() as i32))
    } else {
        None
    };

    let mut state = match external_click_test_state().lock() {
        Ok(state) => state,
        Err(_) => return json_response(false, "외부 클릭 상태 잠금에 실패했습니다."),
    };
    if let Some((
        cursor_x,
        cursor_y,
        source,
        physical,
        logical,
        cursor_info,
        cursor_info_valid,
        cursor_info_flags,
        cursor_info_handle,
    )) = direct_cursor
    {
        state.cursor_x = cursor_x;
        state.cursor_y = cursor_y;
        state.physical_x = physical.x;
        state.physical_y = physical.y;
        state.logical_x = logical.x;
        state.logical_y = logical.y;
        state.cursor_info_x = cursor_info.x;
        state.cursor_info_y = cursor_info.y;
        state.cursor_info_valid = cursor_info_valid;
        state.cursor_info_flags = cursor_info_flags;
        state.cursor_info_handle = cursor_info_handle;
        let (monitor_x, monitor_y) = monitor_origin_for_point(cursor_x, cursor_y).unwrap_or((0, 0));
        state.monitor_x = monitor_x;
        state.monitor_y = monitor_y;
        state.cursor_source = source.into();
    }
    if let Some((cursor_x, cursor_y)) = gamebar_cursor {
        // Keep Game Bar cursor data for comparison only. Do not overwrite the
        // selected/native cursor used for hit testing.
        state.gamebar_cursor_x = cursor_x;
        state.gamebar_cursor_y = cursor_y;
        state.gamebar_cursor_updated_at_ms = now;
    }

    if let Ok(mut diagnostic) = native_input_diagnostic_state().lock() {
        let native_x = state.physical_x;
        let native_y = state.physical_y;
        if native_x != diagnostic.last_native_x || native_y != diagnostic.last_native_y {
            diagnostic.last_native_x = native_x;
            diagnostic.last_native_y = native_y;
            diagnostic.native_unchanged_since_ms = now;
            diagnostic.native_stale_reported = false;
        } else if diagnostic.native_unchanged_since_ms == 0 {
            diagnostic.native_unchanged_since_ms = now;
        } else if !diagnostic.native_stale_reported
            && now.saturating_sub(diagnostic.native_unchanged_since_ms) >= 1_000
        {
            append_native_input_log(&format!(
                "native-stale ageMs={}\n  physical(GetPhysicalCursorPos)=({}, {})\n  logical(GetCursorPos)=({}, {})\n  cursorInfo(GetCursorInfo)=({}, {}) valid={}\n  gamebarStored=({}, {}) ageMs={}\n  selected=({}, {}) source={}",
                now.saturating_sub(diagnostic.native_unchanged_since_ms),
                state.physical_x, state.physical_y,
                state.logical_x, state.logical_y,
                state.cursor_info_x, state.cursor_info_y, state.cursor_info_valid,
                state.gamebar_cursor_x, state.gamebar_cursor_y,
                now.saturating_sub(state.gamebar_cursor_updated_at_ms),
                state.cursor_x, state.cursor_y, state.cursor_source,
            ));
            diagnostic.native_stale_reported = true;
        }

        let source_changed = diagnostic.last_cursor_source != state.cursor_source;
        let periodic_interval_ms = if active { 1_000 } else { 5_000 };
        if source_changed || now.saturating_sub(diagnostic.last_periodic_log_ms) >= periodic_interval_ms {
            append_native_input_log(&format!(
                "sync active={}\n  physical(GetPhysicalCursorPos)=({}, {})\n  logical(GetCursorPos)=({}, {})\n  cursorInfo(GetCursorInfo)=({}, {}) valid={} flags=0x{:X} showing={} hCursor=0x{:X}\n  gamebarPrimary=({:.1}, {:.1})\n  gamebarAlt=({:.1}, {:.1})\n  gamebarStored=({}, {}) ageMs={}\n  selected=({}, {}) source={}\n  monitorOrigin=({}, {})\n  eventHit=({}, {}) matched={}\n  pollAgeMs={}\n  rect=({:.1},{:.1},{:.1},{:.1})\n  altRect=({:.1},{:.1},{:.1},{:.1})",
                active,
                state.physical_x, state.physical_y,
                state.logical_x, state.logical_y,
                state.cursor_info_x, state.cursor_info_y, state.cursor_info_valid,
                state.cursor_info_flags, state.cursor_info_valid && (state.cursor_info_flags & 1) != 0, state.cursor_info_handle,
                gamebar_cursor_x, gamebar_cursor_y,
                gamebar_alt_cursor_x, gamebar_alt_cursor_y,
                state.gamebar_cursor_x, state.gamebar_cursor_y,
                now.saturating_sub(state.gamebar_cursor_updated_at_ms),
                state.cursor_x, state.cursor_y, state.cursor_source,
                state.monitor_x, state.monitor_y,
                state.event_x, state.event_y, state.matched_geometry,
                now.saturating_sub(state.poll_updated_at_ms),
                x, y, width, height,
                alt_x, alt_y, alt_width, alt_height,
            ));
            diagnostic.last_periodic_log_ms = now;
            diagnostic.last_cursor_source = state.cursor_source.clone();
        }
    }

    state.active = active;
    if active {
        state.x = x;
        state.y = y;
        state.width = width;
        state.height = height;
        state.alt_x = alt_x;
        state.alt_y = alt_y;
        state.alt_width = alt_width;
        state.alt_height = alt_height;
    }
    state.geometry_updated_at_ms = now;
    let (input_block_active, input_block_captured, blocked_down_count, blocked_up_count, hide_input_shield) =
        match native_input_block_state().lock() {
            Ok(mut block) => {
                block.active = active && block_input && !block_rects.is_empty();
                block.updated_at_ms = if block.active { now } else { 0 };
                block.rects = if block.active { block_rects } else { Vec::new() };
                let hide_shield = !block.active && (block.left_captured || block.blocked_left_down);
                if hide_shield {
                    block.left_captured = false;
                    block.blocked_left_down = false;
                }
                (
                    block.active,
                    block.left_captured,
                    block.blocked_down_count,
                    block.blocked_up_count,
                    hide_shield,
                )
            }
            Err(_) => (false, false, 0, 0, true),
        };
    if hide_input_shield {
        set_gamebar_input_shield_visible(false);
    }
    let remote_pointer = crate::live_sfu::remote_pointer_snapshot();
    let remote_ping = crate::live_sfu::remote_ping_snapshot();
    serde_json::json!({
        "ok": true,
        "active": state.active,
        "sequence": state.sequence,
        "clickCount": state.click_count,
        "hovered": state.hovered,
        "mouseDown": state.mouse_down,
        // Keep the legacy field overlay-owned so existing Game Bar builds cannot
        // acquire a gesture merely by being entered while the button is held.
        "leftButtonDown": state.raw_mouse_down && input_block_captured,
        "physicalLeftButtonDown": state.raw_mouse_down,
        "inputBlockActive": input_block_active,
        "inputBlockCaptured": input_block_captured,
        "inputBlockedDownCount": blocked_down_count,
        "inputBlockedUpCount": blocked_up_count,
        "hudToggleSequence": state.hud_toggle_sequence,
        "event": state.event,
        "eventX": state.event_x,
        "eventY": state.event_y,
        "cursorX": state.cursor_x,
        "cursorY": state.cursor_y,
        "monitorX": state.monitor_x,
        "monitorY": state.monitor_y,
        "matchedGeometry": state.matched_geometry,
        "rectX": state.x,
        "rectY": state.y,
        "rectWidth": state.width,
        "rectHeight": state.height,
        "altRectX": state.alt_x,
        "altRectY": state.alt_y,
        "altRectWidth": state.alt_width,
        "altRectHeight": state.alt_height,
        "eventAtMs": state.event_at_ms,
        "pollCount": state.poll_count,
        "pollUpdatedAtMs": state.poll_updated_at_ms,
        "cursorSource": state.cursor_source,
        "physicalX": state.physical_x,
        "physicalY": state.physical_y,
        "logicalX": state.logical_x,
        "logicalY": state.logical_y,
        "cursorInfoX": state.cursor_info_x,
        "cursorInfoY": state.cursor_info_y,
        "cursorInfoValid": state.cursor_info_valid,
        "cursorInfoFlags": state.cursor_info_flags,
        "cursorInfoShowing": state.cursor_info_valid && (state.cursor_info_flags & 1) != 0,
        "cursorInfoHandle": format!("0x{:X}", state.cursor_info_handle),
        "gamebarCursorAtMs": gamebar_cursor_at_ms,
        "gamebarCursorAgeMs": if state.gamebar_cursor_updated_at_ms > 0 { now.saturating_sub(state.gamebar_cursor_updated_at_ms) } else { 0 },
        "gamebarPrimaryX": gamebar_cursor_x,
        "gamebarPrimaryY": gamebar_cursor_y,
        "gamebarAltX": gamebar_alt_cursor_x,
        "gamebarAltY": gamebar_alt_cursor_y,
        "gamebarStoredCursorX": state.gamebar_cursor_x,
        "gamebarStoredCursorY": state.gamebar_cursor_y,
        "remotePointerVisible": remote_pointer.visible,
        "remotePointerX": remote_pointer.x,
        "remotePointerY": remote_pointer.y,
        "remotePointerAgeMs": now.saturating_sub(remote_pointer.updated_at_ms),
        "remotePointerViewer": remote_pointer.viewer,
        "remotePingX": remote_ping.x,
        "remotePingY": remote_ping.y,
        "remotePingType": remote_ping.ping_type,
        "remotePingSequence": remote_ping.sequence,
        "remotePingAgeMs": now.saturating_sub(remote_ping.updated_at_ms),
        "remotePingViewer": remote_ping.viewer,
        "remotePingViewerDiscordId": remote_ping.viewer_discord_id,
        "remotePingViewerName": remote_ping.viewer_name,
        "remotePingAvatarUrl": remote_ping.viewer_avatar_url,
        "pollAgeMs": now.saturating_sub(state.poll_updated_at_ms),
        "agentPid": std::process::id(),
        "agentReleaseLabel": option_env!("YUMMI_AGENT_RELEASE_LABEL")
            .unwrap_or(env!("CARGO_PKG_VERSION")),
        "agentBuildId": option_env!("YUMMI_AGENT_BUILD_ID").unwrap_or("local"),
        "agentCommit": option_env!("YUMMI_AGENT_GIT_COMMIT").unwrap_or("unknown"),
    })
    .to_string()
}

#[cfg(windows)]
fn command_pipe_server(app: AppHandle, state: Arc<AppState>) {
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::{CloseHandle, LocalFree, HLOCAL, INVALID_HANDLE_VALUE},
            Security::{
                Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
                PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
            },
            Storage::FileSystem::{FlushFileBuffers, ReadFile, WriteFile, PIPE_ACCESS_DUPLEX},
            System::Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
                PIPE_TYPE_BYTE, PIPE_WAIT,
            },
        },
    };

    const PIPE_NAME: &str = r"\\.\pipe\LOCAL\YummiLcuGameBarCommandV1";
    const SDDL: &str = "D:(A;;GA;;;WD)(A;;GA;;;AC)";
    const SDDL_REVISION_1: u32 = 1;
    const MAX_REQUEST_BYTES: usize = 4096;

    let pipe_name = wide_null(PIPE_NAME);
    let sddl = wide_null(SDDL);

    loop {
        let mut descriptor = PSECURITY_DESCRIPTOR(std::ptr::null_mut());
        let descriptor_result = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        };
        if descriptor_result.is_err() || descriptor.0.is_null() {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        let mut security = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(pipe_name.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                2,
                4096,
                4096,
                0,
                Some(&mut security),
            )
        };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }
        if pipe == INVALID_HANDLE_VALUE {
            append_native_input_log("command-pipe create-failed");
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        if named_pipe_connected(unsafe { ConnectNamedPipe(pipe, None) }) {
            append_native_input_log("command-pipe connected");
            let mut buffer = [0u8; MAX_REQUEST_BYTES];
            let mut read = 0u32;
            let read_result = unsafe { ReadFile(pipe, Some(&mut buffer), Some(&mut read), None) };
            let response = if read_result.is_ok() && read > 0 {
                let raw = String::from_utf8_lossy(&buffer[..read as usize]);
                let command_name = serde_json::from_str::<Value>(&raw)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("command")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "invalid-json".to_owned());
                append_native_input_log(&format!(
                    "command-pipe request command={command_name} bytes={read}"
                ));
                handle_command(&app, state.clone(), raw.trim_end_matches(['\r', '\n']))
            } else {
                append_native_input_log("command-pipe read-failed-or-empty");
                json_response(false, "명령을 읽지 못했습니다.")
            };

            let mut payload = response.into_bytes();
            payload.push(b'\n');
            let mut written = 0u32;
            unsafe {
                let _ = WriteFile(pipe, Some(&payload), Some(&mut written), None);
                let _ = FlushFileBuffers(pipe);
                let _ = DisconnectNamedPipe(pipe);
            }
        }
        unsafe {
            let _ = CloseHandle(pipe);
        }
    }
}


#[cfg(windows)]
pub(crate) fn probe_overlay_controls(
    pin_target: Option<bool>,
    clickthrough_target: Option<bool>,
    select_if_missing: bool,
) -> Result<Value, String> {
    probe_gamebar_uia(pin_target, clickthrough_target, select_if_missing)
}

#[cfg(windows)]
fn probe_gamebar_uia(
    pin_target: Option<bool>,
    clickthrough_target: Option<bool>,
    select_if_missing: bool,
) -> Result<Value, String> {
    let probe_started = std::time::Instant::now();
    // Serialize direct UI controls with the widget's foreground auto-setup.
    // Otherwise a delayed probe can undo a just-completed user toggle.
    static UIA_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    let lock = UIA_LOCK.get_or_init(|| std::sync::Mutex::new(()));
    let _guard = lock
        .lock()
        .map_err(|_| "Game Bar UIA 제어 잠금 실패".to_string())?;
    let lock_wait_ms = probe_started.elapsed().as_millis();
    // A widget foreground auto-setup reads the preferences *after* locking,
    // so it cannot replay stale ON values after a desktop OFF toggle.
    let (pin_target, clickthrough_target) =
        if select_if_missing && pin_target.is_none() && clickthrough_target.is_none() {
            let config = crate::config::Config::load();
            (
                Some(config.overlay_pin_preference.unwrap_or(true)),
                Some(config.overlay_click_through_preference.unwrap_or(true)),
            )
        } else {
            (pin_target, clickthrough_target)
        };
    use windows::{
        core::PWSTR,
        Win32::{
            Foundation::CloseHandle,
            System::{
                Com::{
                    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
                },
                Threading::{
                    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                    PROCESS_QUERY_LIMITED_INFORMATION,
                },
            },
            UI::Accessibility::{
                CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
                IUIAutomationTogglePattern, ToggleState_On, TreeScope_Children, TreeScope_Subtree,
                UIA_ButtonControlTypeId, UIA_InvokePatternId, UIA_TogglePatternId,
            },
        },
    };

    fn text<T: ToString>(value: windows::core::Result<T>) -> String {
        value.map(|v| v.to_string()).unwrap_or_default()
    }

    fn process_image(process_id: i32) -> String {
        let Ok(process_id) = u32::try_from(process_id) else {
            return String::new();
        };
        if process_id == 0 {
            return String::new();
        }
        let Ok(handle) =
            (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) })
        else {
            return String::new();
        };
        let mut buffer = vec![0_u16; 32_768];
        let mut length = buffer.len() as u32;
        let query = unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut length,
            )
        };
        let _ = unsafe { CloseHandle(handle) };
        if query.is_err() {
            return String::new();
        }
        String::from_utf16_lossy(&buffer[..length as usize])
    }

    fn is_gamebar_process(image: &str) -> bool {
        let normalized = image.replace('/', "\\").to_ascii_lowercase();
        normalized.ends_with("\\gamebar.exe")
    }

    fn is_yummi_widget_process(image: &str) -> bool {
        let normalized = image.replace('/', "\\").to_ascii_lowercase();
        normalized.contains("\\yummigamebarwidget_")
            && normalized.ends_with("\\yummigamebarwidget.exe")
    }

    unsafe {
        let com_hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let message = format!("uia-probe com-init={:#x}", com_hr.0 as u32);
        append_native_input_log(&message);
        append_uia_probe_log(&message);

        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("UI Automation 생성 실패: {e}"))?;
        let root = automation
            .GetRootElement()
            .map_err(|e| format!("UI Automation desktop root 실패: {e}"))?;
        let true_condition = automation
            .CreateTrueCondition()
            .map_err(|e| format!("UI Automation condition 생성 실패: {e}"))?;

        let focused = automation.GetFocusedElement().ok();
        let focused_pid = focused
            .as_ref()
            .and_then(|element| element.CurrentProcessId().ok())
            .unwrap_or(0);
        if let Some(element) = focused.as_ref() {
            let name = text(element.CurrentName());
            let automation_id = text(element.CurrentAutomationId());
            let class_name = text(element.CurrentClassName());
            let framework = text(element.CurrentFrameworkId());
            let process_id = element.CurrentProcessId().unwrap_or(0);
            let image = process_image(process_id);
            let message = format!(
                "uia-probe focused name={:?} automationId={:?} class={:?} framework={:?} pid={} image={:?}",
                name, automation_id, class_name, framework, process_id, image
            );
            append_native_input_log(&message);
            append_uia_probe_log(&message);
        }

        let top = root
            .FindAll(TreeScope_Children, &true_condition)
            .map_err(|e| format!("UI Automation top-level 조회 실패: {e}"))?;

        let mut top_windows = Vec::new();
        let mut candidates = Vec::new();
        // A UIA descendant query can block for seconds in Discord/Chrome/Office.
        // Cache process paths so the Game Bar subtree does not open a process
        // handle for every individual accessibility node.
        let mut process_images: std::collections::HashMap<i32, String> =
            std::collections::HashMap::new();
        let mut hosted_windows_scanned = 0usize;
        let mut non_gamebar_windows_skipped = 0usize;
        let mut scanned_descendants = 0usize;
        let mut gamebar_process_seen = false;
        let mut yummi_widget_seen = false;
        let mut yummi_selected = false;
        let mut yummi_home_button: Option<IUIAutomationElement> = None;
        let mut yummi_title_element: Option<IUIAutomationElement> = None;
        let mut pin_toggles: Vec<IUIAutomationElement> = Vec::new();
        let mut clickthrough_toggles: Vec<IUIAutomationElement> = Vec::new();
        let top_len = top.Length().unwrap_or(0).clamp(0, 96);
        for i in 0..top_len {
            let Ok(element) = top.GetElement(i) else {
                continue;
            };
            let name = text(element.CurrentName());
            let automation_id = text(element.CurrentAutomationId());
            let class_name = text(element.CurrentClassName());
            let framework = text(element.CurrentFrameworkId());
            let process_id = element.CurrentProcessId().unwrap_or(0);
            let image = process_images
                .entry(process_id)
                .or_insert_with(|| process_image(process_id))
                .clone();
            let likely_gamebar = is_gamebar_process(&image);
            let likely_yummi_widget = is_yummi_widget_process(&image);
            gamebar_process_seen |= likely_gamebar;
            // Game Bar is often hosted by Explorer in an unnamed
            // ApplicationFrameWindow. Its top-level PID alone is not enough,
            // but scanning unrelated Win32 windows is both slow and risky.
            let hosted_window = class_name.eq_ignore_ascii_case("ApplicationFrameWindow")
                || class_name.to_ascii_lowercase().contains("corewindow")
                || class_name.to_ascii_lowercase().contains("xaml")
                || likely_gamebar
                || likely_yummi_widget;

            if !name.is_empty() || !class_name.is_empty() {
                let message = format!(
                    "uia-probe top name={:?} automationId={:?} class={:?} framework={:?} pid={} image={:?} likelyGameBar={} hostedWindow={}",
                    name, automation_id, class_name, framework, process_id, image, likely_gamebar, hosted_window
                );
                append_native_input_log(&message);
                append_uia_probe_log(&message);
                top_windows.push(serde_json::json!({
                    "name": name,
                    "automationId": automation_id,
                    "className": class_name,
                    "framework": framework,
                    "processId": process_id,
                    "processImage": image,
                    "likelyGameBar": likely_gamebar,
                    "hostedWindow": hosted_window,
                }));
            }

            // Game Bar can be hosted under an unnamed ApplicationFrameWindow
            // owned by Explorer, so preserve those host trees. Never enumerate
            // unrelated Win32 app subtrees (Discord/Chrome/Goodnotes/etc.).
            if !hosted_window {
                non_gamebar_windows_skipped += 1;
                continue;
            }
            hosted_windows_scanned += 1;
            let Ok(descendants) = element.FindAll(TreeScope_Subtree, &true_condition) else {
                continue;
            };
            let descendant_len = descendants.Length().unwrap_or(0).clamp(0, 1200);
            scanned_descendants += descendant_len as usize;
            for j in 0..descendant_len {
                let Ok(child) = descendants.GetElement(j) else {
                    continue;
                };
                let child_pid = child.CurrentProcessId().unwrap_or(process_id);
                let child_image = process_images
                    .entry(child_pid)
                    .or_insert_with(|| process_image(child_pid));
                let child_is_gamebar_process = is_gamebar_process(child_image);
                let child_is_yummi_widget = is_yummi_widget_process(child_image);
                // These two processes own the only controls we may interact
                // with. Skip expensive name/type/bounds queries on other apps.
                if !child_is_gamebar_process && !child_is_yummi_widget {
                    continue;
                }
                let child_image = child_image.clone();
                let child_name = text(child.CurrentName());
                let child_id = text(child.CurrentAutomationId());
                let child_class = text(child.CurrentClassName());
                let localized_type = text(child.CurrentLocalizedControlType());
                let control_type = child.CurrentControlType().unwrap_or_default();
                let child_descriptor =
                    format!("{child_name} {child_id} {child_class} {localized_type} {child_image}");
                let child_lower = child_descriptor.to_ascii_lowercase();
                let keyword = child_lower.contains("click")
                    || child_lower.contains("through")
                    || child_lower.contains("pass through")
                    || child_lower.contains("input")
                    || child_name.contains("통과")
                    || child_name.contains("클릭")
                    || child_name.contains("입력");
                let child_gamebar = true;
                let focused_process = focused_pid != 0 && child_pid == focused_pid;
                let is_button = control_type == UIA_ButtonControlTypeId;
                let enabled = child
                    .CurrentIsEnabled()
                    .map(|v| v.as_bool())
                    .unwrap_or(false);
                let offscreen = child
                    .CurrentIsOffscreen()
                    .map(|v| v.as_bool())
                    .unwrap_or(false);

                if child_is_gamebar_process {
                    gamebar_process_seen = true;
                    if child_id == "TitleText"
                        && child_name.contains("유미지지 오버레이")
                        && !offscreen
                    {
                        yummi_selected = true;
                        yummi_title_element = Some(child.clone());
                    }
                    if child_id == "HomeBarItemButton"
                        && child_name.contains("유미지지 오버레이")
                        && yummi_home_button.is_none()
                    {
                        yummi_home_button = Some(child.clone());
                    }
                    if child_id == "PinToggle" {
                        pin_toggles.push(child.clone());
                    }
                    if child_id == "ClickThroughToggleButton" {
                        clickthrough_toggles.push(child.clone());
                    }
                }
                if child_is_yummi_widget {
                    yummi_widget_seen = true;
                }

                // Only log nodes owned by Game Bar or the Yummi widget. Other
                // hosted app controls are never candidates for our toggles.
                let rect = child.CurrentBoundingRectangle().ok();
                let bounds = rect.map(|r| {
                    serde_json::json!({
                        "left": r.left, "top": r.top, "right": r.right, "bottom": r.bottom
                    })
                });
                let message = format!(
                    "uia-probe candidate topClass={:?} name={:?} automationId={:?} class={:?} type={:?} controlType={} pid={} image={:?} keyword={} gamebar={} focusedProcess={} enabled={} offscreen={}",
                    class_name, child_name, child_id, child_class, localized_type,
                    control_type.0, child_pid, child_image, keyword, child_gamebar,
                    focused_process, enabled, offscreen
                );
                append_native_input_log(&message);
                append_uia_probe_log(&message);
                if candidates.len() < 240 {
                    candidates.push(serde_json::json!({
                        "topClassName": class_name,
                        "name": child_name,
                        "automationId": child_id,
                        "className": child_class,
                        "localizedControlType": localized_type,
                        "controlType": control_type.0,
                        "isButton": is_button,
                        "keywordMatch": keyword,
                        "gameBarMatch": child_gamebar,
                        "focusedProcess": focused_process,
                        "enabled": enabled,
                        "offscreen": offscreen,
                        "bounds": bounds,
                        "processId": child_pid,
                        "processImage": child_image,
                    }));
                }
            }
        }

        let invoke_element = |element: &IUIAutomationElement, label: &str| -> Result<(), String> {
            match element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
                Ok(pattern) => pattern
                    .Invoke()
                    .map_err(|error| format!("{label} Invoke 실패: {error}")),
                Err(invoke_error) => element.SetFocus().map_err(|focus_error| {
                    format!(
                        "{label} Invoke 패턴 없음({invoke_error}); SetFocus 실패: {focus_error}"
                    )
                }),
            }
        };

        let set_or_read_toggle = |element: &IUIAutomationElement,
                                  label: &str,
                                  requested: Option<bool>|
         -> Result<Value, String> {
            let pattern = element
                .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                .map_err(|error| format!("{label} Toggle 패턴 조회 실패: {error}"))?;
            let before = pattern
                .CurrentToggleState()
                .map_err(|error| format!("{label} 상태 조회 실패: {error}"))?;
            let mut toggled = false;
            if requested.is_some_and(|wanted| (before == ToggleState_On) != wanted) {
                pattern
                    .Toggle()
                    .map_err(|error| format!("{label} Toggle 실패: {error}"))?;
                toggled = true;
                std::thread::sleep(std::time::Duration::from_millis(65));
            }
            let after = pattern
                .CurrentToggleState()
                .map_err(|error| format!("{label} 변경 후 상태 조회 실패: {error}"))?;
            let enabled = after == ToggleState_On;
            let verified = requested.is_none_or(|wanted| enabled == wanted);
            let message = format!(
                "uia-control {label} requested={requested:?} before={} toggled={} after={} enabled={} verified={verified}",
                before.0, toggled, after.0, enabled
            );
            append_uia_probe_log(&message);
            append_native_input_log(&message);
            Ok(serde_json::json!({
                "found": true,
                "before": before.0,
                "after": after.0,
                "toggled": toggled,
                "enabled": enabled,
                "verified": verified,
            }))
        };

        let mut selection_invoked = false;
        let mut selection_error = String::new();
        if select_if_missing && gamebar_process_seen && !yummi_selected {
            if let Some(button) = yummi_home_button.as_ref() {
                match invoke_element(button, "유미지지 오버레이 선택") {
                    Ok(()) => {
                        selection_invoked = true;
                        append_uia_probe_log("uia-auto yummi-select invoked");
                        append_native_input_log("uia-auto yummi-select invoked");
                    }
                    Err(error) => {
                        selection_error = error;
                        let message =
                            format!("uia-auto yummi-select failed error={selection_error}");
                        append_uia_probe_log(&message);
                        append_native_input_log(&message);
                    }
                }
            } else {
                selection_error = "유미지지 HomeBarItemButton을 찾지 못했습니다.".into();
                let message = format!("uia-auto yummi-select missing error={selection_error}");
                append_uia_probe_log(&message);
                append_native_input_log(&message);
            }
        }

        // Prefer toolbar controls that share the nearest raw-view ancestor with
        // Yummi's visible TitleText. This prevents a second pinned Game Bar widget
        // from donating its PinToggle when multiple widgets are open at once.
        let raw_walker = automation.RawViewWalker().ok();
        let choose_nearest_to_yummi =
            |elements: &[IUIAutomationElement]| -> Option<(IUIAutomationElement, i32)> {
                let Some(title) = yummi_title_element.as_ref() else {
                    return elements.first().cloned().map(|element| (element, -1));
                };
                let Some(walker) = raw_walker.as_ref() else {
                    return elements.first().cloned().map(|element| (element, -1));
                };

                let mut title_ancestors = Vec::new();
                let mut current = title.clone();
                for _ in 0..12 {
                    let Ok(parent) = walker.GetParentElement(&current) else {
                        break;
                    };
                    title_ancestors.push(parent.clone());
                    current = parent;
                }

                let mut best: Option<(IUIAutomationElement, i32)> = None;
                for element in elements {
                    let mut current = element.clone();
                    let mut candidate_ancestors = Vec::new();
                    for _ in 0..12 {
                        let Ok(parent) = walker.GetParentElement(&current) else {
                            break;
                        };
                        candidate_ancestors.push(parent.clone());
                        current = parent;
                    }
                    let mut score = -10_000;
                    'outer: for (candidate_depth, candidate_parent) in
                        candidate_ancestors.iter().enumerate()
                    {
                        for (title_depth, title_parent) in title_ancestors.iter().enumerate() {
                            if automation
                                .CompareElements(candidate_parent, title_parent)
                                .map(|same| same.as_bool())
                                .unwrap_or(false)
                            {
                                score = 1_000 - (candidate_depth + title_depth) as i32;
                                break 'outer;
                            }
                        }
                    }
                    if best
                        .as_ref()
                        .map(|(_, best_score)| score > *best_score)
                        .unwrap_or(true)
                    {
                        best = Some((element.clone(), score));
                    }
                }
                best
            };

        // Never toggle toolbar controls until the Game Bar title explicitly says that
        // Yummi is the selected widget. If selection was just invoked, the widget side
        // retries this command after the hosted tree refreshes.
        let selected_pin = if yummi_selected {
            choose_nearest_to_yummi(&pin_toggles)
        } else {
            None
        };
        let selected_clickthrough = if yummi_selected {
            choose_nearest_to_yummi(&clickthrough_toggles)
        } else {
            None
        };
        let pin_scope_score = selected_pin.as_ref().map(|(_, score)| *score).unwrap_or(-1);
        let clickthrough_scope_score = selected_clickthrough
            .as_ref()
            .map(|(_, score)| *score)
            .unwrap_or(-1);
        let mut pin = serde_json::json!({"found": !pin_toggles.is_empty(), "enabled": false, "scopeScore": pin_scope_score});
        let mut clickthrough = serde_json::json!({"found": !clickthrough_toggles.is_empty(), "enabled": false, "scopeScore": clickthrough_scope_score});
        if yummi_selected {
            pin = match selected_pin.as_ref() {
                Some((element, score)) => set_or_read_toggle(element, "PinToggle", pin_target)
                    .map(|mut value| {
                        if let Some(object) = value.as_object_mut() {
                            object.insert("scopeScore".into(), Value::from(*score));
                        }
                        value
                    })
                    .unwrap_or_else(|error| serde_json::json!({"found": true, "enabled": false, "scopeScore": score, "error": error})),
                None => serde_json::json!({"found": false, "enabled": false, "scopeScore": -1}),
            };
            clickthrough = match selected_clickthrough.as_ref() {
                Some((element, score)) => set_or_read_toggle(element, "ClickThroughToggleButton", clickthrough_target)
                    .map(|mut value| {
                        if let Some(object) = value.as_object_mut() {
                            object.insert("scopeScore".into(), Value::from(*score));
                        }
                        value
                    })
                    .unwrap_or_else(|error| serde_json::json!({"found": true, "enabled": false, "scopeScore": score, "error": error})),
                None => serde_json::json!({"found": false, "enabled": false, "scopeScore": -1}),
            };
        }

        let pin_enabled = pin.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let clickthrough_enabled = clickthrough
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let pin_verified = pin
            .get("verified")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let clickthrough_verified = clickthrough
            .get("verified")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ready = gamebar_process_seen && yummi_selected && pin_verified && clickthrough_verified;
        let message = format!(
            "uia-probe complete elapsedMs={} lockWaitMs={} topWindows={} hostedWindowsScanned={} otherWindowsSkipped={} processImageLookups={} scannedDescendants={} candidates={} focusedPid={} gameBar={} yummiWidget={} yummiSelected={} selectInvoked={} pin={} clickThrough={} ready={}",
            probe_started.elapsed().as_millis(), lock_wait_ms,
            top_windows.len(), hosted_windows_scanned, non_gamebar_windows_skipped,
            process_images.len(), scanned_descendants, candidates.len(), focused_pid,
            gamebar_process_seen, yummi_widget_seen, yummi_selected, selection_invoked,
            pin_enabled, clickthrough_enabled, ready
        );
        append_native_input_log(&message);
        append_uia_probe_log(&message);
        Ok(serde_json::json!({
            "topWindows": top_windows,
            "candidates": candidates,
            "scannedDescendants": scanned_descendants,
            "focusedProcessId": focused_pid,
            "gameBarFound": gamebar_process_seen,
            "yummiWidgetFound": yummi_widget_seen,
            "yummiSelected": yummi_selected,
            "selectionInvoked": selection_invoked,
            "selectionError": selection_error,
            "pin": pin,
            "clickThrough": clickthrough,
            "ready": ready,
        }))
    }
}

#[cfg(windows)]
fn handle_command(app: &AppHandle, state: Arc<AppState>, raw: &str) -> String {
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(value) => value,
        Err(error) => {
            append_native_input_log(&format!(
                "command parse-failed bytes={} error={error}",
                raw.len()
            ));
            return json_response(false, "잘못된 명령 형식입니다.");
        }
    };
    if overlay_safety_disabled() { return json_response(false, "Yummi overlay safety disabled"); }
    let command = parsed
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if command != "sync_external_click_test" {
        append_native_input_log(&format!("command handle name={command}"));
    }

    if command == "check_overlay_update" {
        let force_finalize = parsed
            .get("forceFinalize")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        tauri::async_runtime::spawn(async move {
            if let Err(error) = check_overlay_update(force_finalize).await {
                let mode = if force_finalize {
                    "Win+G 즉시 적용"
                } else {
                    "수동"
                };
                append_gamebar_update_log(&format!("{mode} 오버레이 업데이트 확인 실패: {error}"));
            }
        });
        return json_response(
            true,
            if force_finalize {
                "Win+G 오버레이 업데이트 즉시 적용을 시작했습니다."
            } else {
                "오버레이 업데이트 확인을 시작했습니다."
            },
        );
    }
    if command == "enforce_clickthrough_on" {
        // Coalesce notifications from the SDK so a failed Game Bar activation
        // cannot reopen it repeatedly within seconds.
        let now = now_ms();
        let previous = LAST_CLICKTHROUGH_ENFORCE_MS.load(Ordering::Acquire);
        if now.saturating_sub(previous) < 15_000 {
            return json_response(true, "클릭 패스스루 ON 복구는 이미 처리 중입니다.");
        }
        if LAST_CLICKTHROUGH_ENFORCE_MS
            .compare_exchange(previous, now, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return json_response(true, "클릭 패스스루 ON 복구 요청이 합쳐졌습니다.");
        }
        append_uia_probe_log("clickthrough enforce requested by widget");
        tauri::async_runtime::spawn(async move {
            crate::commands::overlay::enforce_clickthrough_from_widget(state).await;
        });
        return json_response(true, "클릭 패스스루 ON 복구를 시작했습니다.");
    }
    if command == "enable_gamebar_pin" {
        // The Win+G recovery CTA intentionally saves the ON preference before
        // applying it. A one-off UIA toggle would revert after saved pin=OFF.
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let result = crate::commands::overlay::set_overlay_control(
                app.clone(),
                app.state::<Arc<AppState>>(),
                "pin".into(),
                true,
            )
            .await;
            if let Err(error) = result {
                state
                    .report_diagnostic("overlay", "widget_pin_request_failed", &error)
                    .await;
            }
        });
        return json_response(true, "Game Bar 고정 ON 요청을 접수했습니다.");
    }
    if command == "probe_gamebar_uia" {
        append_uia_probe_log("uia-probe request-received");
        return match probe_gamebar_uia(None, None, true) {
            Ok(data) => serde_json::json!({
                "ok": true,
                "message": "Game Bar UI Automation probe를 완료했습니다.",
                "data": data,
            })
            .to_string(),
            Err(error) => {
                let message = format!("uia-probe failed error={error}");
                append_native_input_log(&message);
                append_uia_probe_log(&message);
                json_response(false, &error)
            }
        };
    }
    if command == "play_league_ping_sound" {
        let Some(ping_type) = parsed.get("pingType").and_then(Value::as_str) else {
            return json_response(false, "핑 타입이 없습니다.");
        };
        if !crate::live_sfu::valid_ping_type(ping_type) {
            return json_response(false, "지원하지 않는 핑 타입입니다.");
        }
        crate::league_ping_audio::warm_up();
        return if crate::league_ping_audio::play(ping_type) {
            json_response(true, "League 원본 핑 효과음을 재생했습니다.")
        } else {
            json_response(false, "League 원본 핑 효과음을 준비 중입니다.")
        };
    }
    if command == "open_url" {
        let Some(url) = parsed.get("url").and_then(Value::as_str) else {
            return json_response(false, "열 URL이 없습니다.");
        };
        if !(url == "https://www.youtube.com/"
            || url.starts_with("https://www.youtube.com/watch?v="))
        {
            return json_response(false, "허용되지 않은 URL입니다.");
        }
        return match crate::platform::open_login_url(app, url) {
            Ok(()) => json_response(true, "기본 브라우저를 열었습니다."),
            Err(error) => json_response(false, &format!("브라우저 열기 실패: {error}")),
        };
    }
    if command == "sync_external_click_test" {
        return sync_external_click_test(&parsed);
    }
    if command != "set_status_message" {
        return json_response(false, "허용되지 않은 명령입니다.");
    }
    let Some(value) = parsed.get("value").and_then(Value::as_str) else {
        return json_response(false, "상태 메시지가 없습니다.");
    };
    let value = match validate_status_message(value) {
        Ok(value) => value,
        Err(message) => return json_response(false, message),
    };

    let result = tauri::async_runtime::block_on(set_status_message(state, value.clone()));
    match result {
        Ok(()) => json_response(true, "상태 메시지를 변경했습니다."),
        Err(error) => json_response(false, &error),
    }
}

#[cfg(windows)]
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GameBarUpdateTarget {
    version: String,
    release_tag: String,
    build_id: String,
    commit: String,
    url: String,
    sha256: String,
    size: u64,
}

#[cfg(windows)]
fn validate_gamebar_update_target_archive(target: &GameBarUpdateTarget) -> Result<(), String> {
    if target.sha256.len() != 64 || !target.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Game Bar manifest SHA256 형식이 올바르지 않습니다.".into());
    }
    if target.size == 0 || target.size > MAX_GAMEBAR_ARCHIVE_BYTES as u64 {
        return Err("Game Bar ZIP 크기가 허용 범위를 벗어났습니다.".into());
    }
    let parsed =
        url::Url::parse(&target.url).map_err(|e| format!("Game Bar 다운로드 URL 오류: {e}"))?;
    let expected_release_path = format!(
        "/Waitence7/YummiLCU/releases/download/{}/",
        target.release_tag
    );
    if parsed.scheme() != "https"
        || parsed.host_str() != Some("github.com")
        || !parsed.path().starts_with(&expected_release_path)
        || !parsed.path().ends_with(".zip")
    {
        return Err("Game Bar 다운로드 URL이 허용되지 않았습니다.".into());
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod gamebar_update_target_validation_tests {
    use super::*;

    fn valid_target() -> GameBarUpdateTarget {
        GameBarUpdateTarget {
            version: "0.1.119".to_owned(),
            release_tag: "gamebar-v0.1.119".to_owned(),
            build_id: "255".to_owned(),
            commit: "test".to_owned(),
            url: "https://github.com/Waitence7/YummiLCU/releases/download/gamebar-v0.1.119/test.zip".to_owned(),
            sha256: "a".repeat(64),
            size: 1024,
        }
    }

    #[test]
    fn gamebar_update_rejects_mismatched_or_untrusted_release_assets() {
        let target = valid_target();
        assert!(validate_gamebar_update_target_archive(&target).is_ok());

        let mut invalid = valid_target();
        invalid.sha256 = "xyz".to_owned();
        assert!(validate_gamebar_update_target_archive(&invalid).is_err());

        invalid = valid_target();
        invalid.size = 0;
        assert!(validate_gamebar_update_target_archive(&invalid).is_err());

        invalid = valid_target();
        invalid.url = "http://github.com/Waitence7/YummiLCU/releases/download/gamebar-v0.1.119/test.zip".to_owned();
        assert!(validate_gamebar_update_target_archive(&invalid).is_err());

        invalid = valid_target();
        invalid.url = "https://github.com/Waitence7/YummiLCU/releases/download/gamebar-v0.1.118/test.zip".to_owned();
        assert!(validate_gamebar_update_target_archive(&invalid).is_err());
    }
}

#[cfg(windows)]
#[derive(Debug, Deserialize, Serialize, Default)]
struct GameBarUpdateState {
    build_id: String,
    sha256: String,
    release_tag: String,
    #[serde(default)]
    pending_registration: bool,
}

#[cfg(windows)]
static GAMEBAR_TARGET_CACHE: OnceLock<Mutex<Option<(u64, GameBarUpdateTarget)>>> = OnceLock::new();

#[cfg(windows)]
fn gamebar_target_cache() -> &'static Mutex<Option<(u64, GameBarUpdateTarget)>> {
    GAMEBAR_TARGET_CACHE.get_or_init(|| Mutex::new(None))
}

fn parse_gamebar_release_version(tag: &str) -> Option<(u64, u64, u64)> {
    let raw = tag.strip_prefix("gamebar-v")?;
    let mut parts = raw.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn select_gamebar_manifest(releases: &Value) -> Option<(String, String)> {
    releases
        .as_array()?
        .iter()
        .filter_map(|release| {
            if release
                .get("draft")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return None;
            }
            let tag = release.get("tag_name")?.as_str()?;
            let version = parse_gamebar_release_version(tag)?;
            let manifest_url = release
                .get("assets")?
                .as_array()?
                .iter()
                .find_map(|asset| {
                    (asset.get("name")?.as_str()? == "gamebar-version.json")
                        .then(|| {
                            asset
                                .get("browser_download_url")?
                                .as_str()
                                .map(str::to_owned)
                        })
                        .flatten()
                })?;
            Some((version, tag.to_owned(), manifest_url))
        })
        .max_by_key(|(version, _, _)| *version)
        .map(|(_, tag, url)| (tag, url))
}

#[cfg(windows)]
async fn fetch_gamebar_manifest_response(
    client: &reqwest::Client,
    manifest_url: &str,
) -> Result<Option<reqwest::Response>, String> {
    // A release asset can still take a moment to become downloadable after GitHub
    // reports it in the release API. Treat a short-lived 404 as publication lag,
    // not as a broken update; the normal updater loop will retry again later.
    const RETRY_DELAYS_MS: &[u64] = &[0, 250, 750, 1500, 3000];
    for (index, delay_ms) in RETRY_DELAYS_MS.iter().enumerate() {
        if *delay_ms > 0 {
            sleep(Duration::from_millis(*delay_ms)).await;
        }
        let response = client
            .get(manifest_url)
            .send()
            .await
            .map_err(|e| format!("Game Bar manifest 다운로드 실패: {e}"))?;
        let status = response.status();
        if status.is_success() {
            return Ok(Some(response));
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            if index + 1 < RETRY_DELAYS_MS.len() {
                append_gamebar_update_log(&format!(
                    "Game Bar manifest 전파 대기: HTTP 404 retry={}/{}",
                    index + 1,
                    RETRY_DELAYS_MS.len() - 1
                ));
                continue;
            }
            append_gamebar_update_log(
                "Game Bar manifest 아직 전파되지 않음: 다음 업데이트 주기에서 재시도",
            );
            return Ok(None);
        }
        return response
            .error_for_status()
            .map(Some)
            .map_err(|e| format!("Game Bar manifest 응답 실패: {e}"));
    }
    Ok(None)
}

#[cfg(windows)]
async fn fetch_published_gamebar_target(
    client: &reqwest::Client,
) -> Result<GameBarUpdateTarget, String> {
    const TARGET_CACHE_MS: u64 = 15_000;
    let now = now_ms();
    if let Ok(cache) = gamebar_target_cache().lock() {
        if let Some((fetched_at, target)) = cache.as_ref() {
            if now.saturating_sub(*fetched_at) < TARGET_CACHE_MS {
                return Ok(target.clone());
            }
        }
    }

    // This index is updated only after the GitHub Release assets are uploaded.
    // It avoids the unauthenticated GitHub Releases API rate limit and prevents
    // main/version.json from advertising an asset before that asset exists.
    let index_response = client
        .get(GAMEBAR_PUBLISHED_INDEX_URL)
        .query(&[("t", now.to_string())])
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .send()
        .await
        .map_err(|e| format!("Game Bar 게시 인덱스 조회 실패: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Game Bar 게시 인덱스 응답 실패: {e}"))?;
    if index_response.content_length().unwrap_or(0) > 16 * 1024 {
        return Err("Game Bar 게시 인덱스가 너무 큽니다.".into());
    }
    let index: Value = index_response
        .json()
        .await
        .map_err(|e| format!("Game Bar 게시 인덱스 JSON 실패: {e}"))?;
    let published = index.get("gamebar").unwrap_or(&index);
    let version = published
        .get("version")
        .or_else(|| index.get("version"))
        .and_then(Value::as_str)
        .ok_or_else(|| "Game Bar 게시 인덱스에 version이 없습니다.".to_owned())?;
    let release_tag = published
        .get("releaseTag")
        .or_else(|| index.get("releaseTag"))
        .and_then(Value::as_str)
        .ok_or_else(|| "Game Bar 게시 인덱스에 releaseTag가 없습니다.".to_owned())?;
    if release_tag != format!("gamebar-v{version}")
        || parse_gamebar_release_version(release_tag).is_none()
    {
        return Err("Game Bar 게시 인덱스 버전 형식이 올바르지 않습니다.".into());
    }

    let manifest_url = format!(
        "https://github.com/Waitence7/YummiLCU/releases/download/{release_tag}/gamebar-version.json"
    );
    let response = fetch_gamebar_manifest_response(client, &manifest_url)
        .await?
        .ok_or_else(|| "Game Bar manifest 릴리즈 자산이 아직 전파 중입니다.".to_owned())?;
    if response.content_length().unwrap_or(0) > MAX_GAMEBAR_MANIFEST_BYTES as u64 {
        return Err("Game Bar manifest가 너무 큽니다.".into());
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("Game Bar manifest 읽기 실패: {e}"))?;
    if bytes.len() > MAX_GAMEBAR_MANIFEST_BYTES {
        return Err("Game Bar manifest가 너무 큽니다.".into());
    }
    let root: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Game Bar manifest JSON 오류: {e}"))?;
    let mut payload = root
        .get("gamebar")
        .cloned()
        .ok_or_else(|| "Game Bar manifest에 gamebar 블록이 없습니다.".to_owned())?;
    let signature = payload
        .as_object_mut()
        .and_then(|o| o.remove("signature"))
        .and_then(|v| v.as_str().map(str::to_owned))
        .ok_or_else(|| "Game Bar manifest 서명이 없습니다.".to_owned())?;
    verify_manifest_payload_signature(&payload, &signature).map_err(|e| e.to_string())?;
    let target: GameBarUpdateTarget = serde_json::from_value(payload)
        .map_err(|e| format!("Game Bar manifest 형식 오류: {e}"))?;
    if target.release_tag != release_tag || target.version != version {
        return Err("Game Bar manifest 버전이 게시 인덱스와 일치하지 않습니다.".into());
    }

    if let Ok(mut cache) = gamebar_target_cache().lock() {
        // Never replace a newer in-process target with a stale raw-CDN response.
        let new_semver = parse_gamebar_release_version(&target.release_tag);
        let keep_cached = cache
            .as_ref()
            .and_then(|(_, current)| parse_gamebar_release_version(&current.release_tag))
            .zip(new_semver)
            .map(|(current, new)| current > new)
            .unwrap_or(false);
        if keep_cached {
            if let Some((_, current)) = cache.as_ref() {
                return Ok(current.clone());
            }
        }
        *cache = Some((now, target.clone()));
    }
    Ok(target)
}

#[cfg(windows)]
fn append_gamebar_update_log(message: &str) {
    use std::{
        env,
        fs::{self, OpenOptions},
        io::Write,
        path::PathBuf,
    };
    let Some(local_app_data) = env::var_os("LOCALAPPDATA") else {
        return;
    };
    let updater_dir = PathBuf::from(local_app_data)
        .join("Yummi")
        .join("GameBarUpdater");
    if fs::create_dir_all(&updater_dir).is_err() {
        return;
    }
    let path = updater_dir.join("update.log");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(file, "[{now}] {message}");
    }
    append_native_input_log(&format!("update {message}"));
}

#[cfg(windows)]
async fn check_overlay_update(force_finalize_requested: bool) -> Result<(), String> {
    if overlay_safety_disabled() { return Ok(()); }
    let _guard = overlay_install_lock().lock().await;
    if overlay_safety_disabled() { return Ok(()); }
    use std::os::windows::process::CommandExt;
    use std::{env, fs, path::PathBuf, process::Command};

    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let local_app_data =
        env::var_os("LOCALAPPDATA").ok_or_else(|| "LOCALAPPDATA를 찾지 못했습니다.".to_owned())?;
    let updater_dir = PathBuf::from(local_app_data)
        .join("Yummi")
        .join("GameBarUpdater");
    let updater = updater_dir.join("Update-YummiGameBar.ps1");
    if !updater.is_file() {
        return Ok(());
    }
    append_gamebar_update_log(if force_finalize_requested {
        "오버레이 업데이트 확인 시작 (Win+G 즉시 적용)"
    } else {
        "오버레이 업데이트 확인 시작"
    });

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(3))
        .user_agent("Yummi-LCU-Agent-GameBar-Updater")
        .build()
        .map_err(|e| format!("Game Bar 업데이트 클라이언트 생성 실패: {e}"))?;
    let target = fetch_published_gamebar_target(&client).await?;
    let selected_release_tag = target.release_tag.clone();
    let selected_semver = parse_gamebar_release_version(&selected_release_tag)
        .ok_or_else(|| "Game Bar 최신 버전 형식이 올바르지 않습니다.".to_owned())?;
    append_gamebar_update_log(&format!(
        "최신 오버레이 릴리즈 감지: {selected_release_tag}"
    ));

    validate_gamebar_update_target_archive(&target)?;

    let expected_appx_version = format!("{}.{}", target.version, target.build_id);
    let installed_appx_version = || -> Option<String> {
        let output = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                "(Get-AppxPackage -Name 'YummiGameBarWidget' -ErrorAction SilentlyContinue | Select-Object -First 1).Version.ToString()",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!value.is_empty()).then_some(value)
    };

    let state_path = updater_dir.join("state.json");
    if let Ok(raw) = fs::read_to_string(&state_path) {
        if let Ok(state) = serde_json::from_str::<GameBarUpdateState>(&raw) {
            if let Some(installed_semver) = parse_gamebar_release_version(&state.release_tag) {
                if installed_semver > selected_semver {
                    append_gamebar_update_log(&format!(
                        "설치된 오버레이가 최신 채널보다 높아 유지: {}",
                        state.release_tag
                    ));
                    return Ok(());
                }
            }
            if state.build_id == target.build_id
                && state.sha256.eq_ignore_ascii_case(&target.sha256)
            {
                match installed_appx_version() {
                    Some(version) if version == expected_appx_version => {
                        append_gamebar_update_log(&format!(
                            "이미 최신 오버레이: {} / build {} / appx {}",
                            target.release_tag, target.build_id, version
                        ));
                        return Ok(());
                    }
                    actual if state.pending_registration => {
                        if !force_finalize_requested {
                            append_gamebar_update_log(&format!(
                                "오버레이 업데이트 적용 대기 중: expected={} active={} (Win+G를 열면 적용)",
                                expected_appx_version,
                                actual.as_deref().unwrap_or("missing")
                            ));
                            return Ok(());
                        }

                        let pending_zip = updater_dir.join("verified-update.zip");
                        if pending_zip.is_file() {
                            append_gamebar_update_log(&format!(
                                "Win+G 오버레이 예약 업데이트 적용 시작: expected={} active={}",
                                expected_appx_version,
                                actual.as_deref().unwrap_or("missing")
                            ));
                            let mut command = Command::new("powershell.exe");
                            command
                                .args([
                                    "-NoProfile",
                                    "-WindowStyle",
                                    "Hidden",
                                    "-ExecutionPolicy",
                                    "Bypass",
                                    "-File",
                                ])
                                .arg(&updater)
                                .arg("-PackagePath")
                                .arg(&pending_zip)
                                .arg("-ExpectedSha256")
                                .arg(&target.sha256)
                                .arg("-BuildId")
                                .arg(&target.build_id)
                                .arg("-ReleaseTag")
                                .arg(&target.release_tag)
                                .arg("-Quiet")
                                .arg("-ForceFinalize");
                            command.creation_flags(CREATE_NO_WINDOW);
                            let expected_version = expected_appx_version.clone();
                            let release_tag = target.release_tag.clone();
                            let build_id = target.build_id.clone();
                            let status = tokio::task::spawn_blocking(move || {
                                command
                                    .status()
                                    .map_err(|e| format!("Win+G Game Bar 재등록 실행 실패: {e}"))
                            })
                            .await
                            .map_err(|e| format!("Win+G Game Bar 재등록 worker 실패: {e}"))??;
                            if !status.success() {
                                return Err(format!(
                                    "Win+G Game Bar 재등록이 종료 코드 {}로 실패했습니다.",
                                    status.code().map_or_else(
                                        || "unknown".to_owned(),
                                        |code| code.to_string()
                                    )
                                ));
                            }
                            let current = installed_appx_version();
                            if current.as_deref() != Some(expected_version.as_str()) {
                                return Err(format!(
                                    "Win+G Game Bar 재등록 후 버전 검증 실패: expected={expected_version} actual={}",
                                    current.as_deref().unwrap_or("missing")
                                ));
                            }
                            append_gamebar_update_log(&format!(
                                "Win+G 오버레이 예약 업데이트 적용 완료: {release_tag} / build {build_id} / appx {expected_version}"
                            ));
                            return Ok(());
                        }

                        append_gamebar_update_log(&format!(
                            "오버레이 예약 ZIP 없음, Win+G 요청에서 다시 다운로드: expected={} active={}",
                            expected_appx_version,
                            actual.as_deref().unwrap_or("missing")
                        ));
                    }
                    actual => {
                        append_gamebar_update_log(&format!(
                            "오버레이 state와 실제 AppX 불일치, 재설치: expected={} actual={}",
                            expected_appx_version,
                            actual.as_deref().unwrap_or("missing")
                        ));
                    }
                }
            }
        }
    }

    fs::create_dir_all(&updater_dir)
        .map_err(|e| format!("Game Bar updater 폴더 생성 실패: {e}"))?;
    let zip_path = updater_dir.join("verified-update.zip");
    let staged_valid = fs::read(&zip_path)
        .ok()
        .filter(|bytes| {
            bytes.len() as u64 == target.size && bytes.len() <= MAX_GAMEBAR_ARCHIVE_BYTES
        })
        .map(|bytes| format!("{:x}", Sha256::digest(&bytes)).eq_ignore_ascii_case(&target.sha256))
        .unwrap_or(false);

    if !staged_valid {
        let response = client
            .get(&target.url)
            .send()
            .await
            .map_err(|e| format!("Game Bar ZIP 다운로드 실패: {e}"))?
            .error_for_status()
            .map_err(|e| format!("Game Bar ZIP 응답 실패: {e}"))?;
        if response.content_length().unwrap_or(target.size) != target.size {
            return Err("Game Bar ZIP 크기가 manifest와 다릅니다.".into());
        }
        let archive = response
            .bytes()
            .await
            .map_err(|e| format!("Game Bar ZIP 읽기 실패: {e}"))?;
        if archive.len() as u64 != target.size || archive.len() > MAX_GAMEBAR_ARCHIVE_BYTES {
            return Err("Game Bar ZIP 크기 검증 실패".into());
        }
        let actual = format!("{:x}", Sha256::digest(&archive));
        if !actual.eq_ignore_ascii_case(&target.sha256) {
            return Err("Game Bar ZIP SHA256 검증 실패".into());
        }
        fs::write(&zip_path, &archive)
            .map_err(|e| format!("검증된 Game Bar ZIP 저장 실패: {e}"))?;
    }

    if !force_finalize_requested {
        append_gamebar_update_log(&format!(
            "오버레이 업데이트 준비 완료: {} / build {} (Win+G를 열면 적용)",
            target.release_tag, target.build_id
        ));
        return Ok(());
    }

    append_gamebar_update_log(&format!(
        "Win+G 오버레이 업데이트 적용 시작: {} / build {}",
        target.release_tag, target.build_id
    ));
    let mut install_command = Command::new("powershell.exe");
    install_command
        .args([
            "-NoProfile",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&updater)
        .arg("-PackagePath")
        .arg(&zip_path)
        .arg("-ExpectedSha256")
        .arg(&target.sha256)
        .arg("-BuildId")
        .arg(&target.build_id)
        .arg("-ReleaseTag")
        .arg(&target.release_tag)
        .arg("-Quiet");
    install_command.arg("-ForceFinalize");
    install_command.creation_flags(CREATE_NO_WINDOW);
    let expected_version = expected_appx_version.clone();
    let release_tag = target.release_tag.clone();
    let build_id = target.build_id.clone();
    let status = tokio::task::spawn_blocking(move || {
        install_command
            .status()
            .map_err(|e| format!("Game Bar 설치 실행 실패: {e}"))
    })
    .await
    .map_err(|e| format!("Game Bar 설치 worker 실패: {e}"))??;
    if !status.success() {
        return Err(format!(
            "Game Bar 설치가 종료 코드 {}로 실패했습니다.",
            status
                .code()
                .map_or_else(|| "unknown".to_owned(), |code| code.to_string())
        ));
    }

    let actual = installed_appx_version();
    if actual.as_deref() != Some(expected_version.as_str()) {
        return Err(format!(
            "Game Bar 설치 후 버전 검증 실패: expected={expected_version} actual={}",
            actual.as_deref().unwrap_or("missing")
        ));
    }
    append_gamebar_update_log(&format!(
        "Win+G 오버레이 업데이트 적용 완료: {release_tag} / build {build_id} / appx {expected_version}"
    ));
    Ok(())
}

#[cfg(windows)]
fn gamebar_updater_dir() -> Result<std::path::PathBuf, String> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| "LOCALAPPDATA를 찾지 못했습니다.".to_owned())?;
    Ok(std::path::PathBuf::from(local_app_data)
        .join("Yummi")
        .join("GameBarUpdater"))
}

#[cfg(windows)]
fn installed_overlay_appx_version() -> Option<String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-Command",
            "(Get-AppxPackage -Name 'YummiGameBarWidget' -ErrorAction SilentlyContinue | Select-Object -First 1).Version.ToString()",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!value.is_empty()).then_some(value)
}

pub(crate) fn overlay_install_status() -> Result<OverlayInstallStatus, String> {
    #[cfg(windows)]
    {
        let updater = gamebar_updater_dir()?.join("Update-YummiGameBar.ps1");
        let installed_version = installed_overlay_appx_version();
        return Ok(OverlayInstallStatus {
            supported: true,
            installed: installed_version.is_some(),
            installed_version,
            updater_ready: updater.is_file(),
        });
    }
    #[cfg(not(windows))]
    {
        Ok(OverlayInstallStatus {
            supported: false,
            installed: false,
            installed_version: None,
            updater_ready: false,
        })
    }
}

#[cfg(windows)]
async fn fetch_verified_overlay_archive() -> Result<(GameBarUpdateTarget, Vec<u8>), String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(3))
        .user_agent("Yummi-LCU-Agent-GameBar-Installer")
        .build()
        .map_err(|e| format!("Game Bar 설치 클라이언트 생성 실패: {e}"))?;
    let target = fetch_published_gamebar_target(&client).await?;
    validate_gamebar_update_target_archive(&target)?;
    let response = client
        .get(&target.url)
        .send()
        .await
        .map_err(|e| format!("Game Bar ZIP 다운로드 실패: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Game Bar ZIP 응답 실패: {e}"))?;
    if response.content_length().unwrap_or(target.size) != target.size {
        return Err("Game Bar ZIP 크기가 manifest와 다릅니다.".into());
    }
    let archive = response
        .bytes()
        .await
        .map_err(|e| format!("Game Bar ZIP 읽기 실패: {e}"))?
        .to_vec();
    if archive.len() as u64 != target.size || archive.len() > MAX_GAMEBAR_ARCHIVE_BYTES {
        return Err("Game Bar ZIP 크기 검증 실패".into());
    }
    let actual = format!("{:x}", Sha256::digest(&archive));
    if !actual.eq_ignore_ascii_case(&target.sha256) {
        return Err("Game Bar ZIP SHA256 검증 실패".into());
    }
    Ok((target, archive))
}

#[cfg(windows)]
fn stage_overlay_updater(
    archive: &[u8],
    updater_dir: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    use std::io::{Cursor, Read};
    let mut zip = zip::ZipArchive::new(Cursor::new(archive))
        .map_err(|e| format!("Game Bar ZIP 열기 실패: {e}"))?;
    let mut entry = zip
        .by_name("Update-YummiGameBar.ps1")
        .map_err(|_| "검증된 Game Bar ZIP에 updater 스크립트가 없습니다.".to_owned())?;
    if entry.size() == 0 || entry.size() > 512 * 1024 {
        return Err("Game Bar updater 스크립트 크기가 올바르지 않습니다.".into());
    }
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Game Bar updater 스크립트 읽기 실패: {e}"))?;
    std::fs::create_dir_all(updater_dir)
        .map_err(|e| format!("Game Bar updater 폴더 생성 실패: {e}"))?;
    let path = updater_dir.join("Update-YummiGameBar.ps1");
    std::fs::write(&path, bytes)
        .map_err(|e| format!("Game Bar updater 스크립트 저장 실패: {e}"))?;
    Ok(path)
}

#[cfg(windows)]
pub(crate) async fn install_overlay_latest() -> Result<OverlayInstallStatus, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let _guard = overlay_install_lock().lock().await;
    if overlay_safety_disabled() { return Err("Yummi overlay safety disabled".into()); }
    append_gamebar_update_log("Agent 버튼에서 오버레이 최초 설치 시작");
    let (target, archive) = fetch_verified_overlay_archive().await?;
    if overlay_safety_disabled() { return Err("Yummi overlay safety disabled".into()); }
    let updater_dir = gamebar_updater_dir()?;
    let updater = stage_overlay_updater(&archive, &updater_dir)?;
    let zip_path = updater_dir.join("verified-install.zip");
    std::fs::write(&zip_path, &archive)
        .map_err(|e| format!("검증된 Game Bar ZIP 저장 실패: {e}"))?;
    let expected_version = format!("{}.{}", target.version, target.build_id);
    let updater_for_worker = updater.clone();
    let zip_for_worker = zip_path.clone();
    let sha = target.sha256.clone();
    let build_id = target.build_id.clone();
    let release_tag = target.release_tag.clone();
    let status = tokio::task::spawn_blocking(move || {
        Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-WindowStyle",
                "Hidden",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&updater_for_worker)
            .arg("-PackagePath")
            .arg(&zip_for_worker)
            .arg("-ExpectedSha256")
            .arg(&sha)
            .arg("-BuildId")
            .arg(&build_id)
            .arg("-ReleaseTag")
            .arg(&release_tag)
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("Game Bar 설치 프로세스 시작 실패: {e}"))
    })
    .await
    .map_err(|e| format!("Game Bar 설치 worker 실패: {e}"))??;
    if !status.success() {
        return Err(format!(
            "Game Bar 설치가 종료 코드 {}로 실패했습니다.",
            status
                .code()
                .map_or_else(|| "unknown".to_owned(), |code| code.to_string())
        ));
    }
    let actual = installed_overlay_appx_version()
        .ok_or_else(|| "Game Bar 설치 후 AppX 패키지를 찾지 못했습니다.".to_owned())?;
    if actual != expected_version {
        return Err(format!(
            "Game Bar 설치 버전 검증 실패: expected={expected_version} actual={actual}"
        ));
    }
    append_gamebar_update_log(&format!(
        "Agent 버튼 오버레이 설치 완료: {} / appx {}",
        target.release_tag, actual
    ));
    overlay_install_status()
}

#[cfg(windows)]
pub(crate) async fn reset_overlay_installation_for_development(
) -> Result<OverlayInstallStatus, String> {
    use std::os::windows::process::CommandExt;
    use std::{env, fs, process::Command};

    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let _guard = overlay_install_lock().lock().await;
    append_gamebar_update_log("개발용 오버레이 완전 초기화 시작");

    let script = r#"param([Parameter(Mandatory=$true)][string]$ResultPath)
$ErrorActionPreference = 'Stop'

function Write-ResetResult([string]$text) {
  try { [IO.File]::WriteAllText($ResultPath, $text, [Text.UTF8Encoding]::new($false)) } catch {}
}

try {
  $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
  $principal = New-Object Security.Principal.WindowsPrincipal($identity)
  $isAdmin = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
  if (-not $isAdmin) {
    $quote = [char]34
    $arguments = '-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File ' + $quote + $PSCommandPath + $quote + ' -ResultPath ' + $quote + $ResultPath + $quote
    $process = Start-Process -FilePath 'powershell.exe' -Verb RunAs -WindowStyle Hidden -ArgumentList $arguments -Wait -PassThru
    exit $process.ExitCode
  }

  $package = Get-AppxPackage -Name 'YummiGameBarWidget' -ErrorAction SilentlyContinue | Select-Object -First 1
  $family = $null
  $signerThumbprint = $null
  $signerSubject = $null
  $signerIssuer = $null

  if ($package) {
    $family = $package.PackageFamilyName
    try {
      $candidate = Get-ChildItem -LiteralPath $package.InstallLocation -Filter '*.exe' -File -ErrorAction SilentlyContinue | Select-Object -First 1
      if ($candidate) {
        $signature = Get-AuthenticodeSignature -FilePath $candidate.FullName
        if ($signature.SignerCertificate) {
          $signerThumbprint = $signature.SignerCertificate.Thumbprint
          $signerSubject = $signature.SignerCertificate.Subject
          $signerIssuer = $signature.SignerCertificate.Issuer
        }
      }
    } catch {}
    if (-not $signerSubject -and $package.Publisher -match '(?i)Yummi Game Bar Overlay') {
      $signerSubject = $package.Publisher
      $signerIssuer = $package.Publisher
    }
  }

  Get-Process -Name 'GameBar','GameBarFTServer' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue

  if ($family) {
    try {
      & "$env:SystemRoot\System32\CheckNetIsolation.exe" LoopbackExempt -d ('-n=' + $family) | Out-Null
    } catch {}
  }

  if ($package) {
    Remove-AppxPackage -Package $package.PackageFullName -ErrorAction Stop
  }

  $updaterDir = Join-Path $env:LOCALAPPDATA 'Yummi\GameBarUpdater'
  Remove-Item $updaterDir -Recurse -Force -ErrorAction SilentlyContinue
  Get-ChildItem $env:TEMP -Directory -Filter 'YummiGameBarUpdate-*' -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
  Remove-Item (Join-Path $env:TEMP 'Yummi-GameBar-install.log') -Force -ErrorAction SilentlyContinue

  $certRemoved = $false
  if ($signerSubject -and $signerIssuer -and
      $signerSubject -eq $signerIssuer -and
      $signerSubject -match '(?i)Yummi Game Bar Overlay') {
    foreach ($store in @('TrustedPeople','Root')) {
      $storePath = "Cert:\LocalMachine\$store"
      $matches = Get-ChildItem $storePath -ErrorAction SilentlyContinue | Where-Object {
        $_.Subject -eq $signerSubject -and $_.Issuer -eq $signerIssuer -and
        ((-not $signerThumbprint) -or $_.Thumbprint -eq $signerThumbprint)
      }
      foreach ($cert in $matches) {
        Remove-Item $cert.PSPath -Force -ErrorAction Stop
        $certRemoved = $true
      }
    }
  }

  Write-ResetResult ("ok package_removed=" + [bool]$package + " loopback_family=" + [bool]$family + " cert_removed=" + $certRemoved)
  exit 0
} catch {
  Write-ResetResult ("error " + $_.Exception.Message)
  exit 1
}
"#;

    let marker = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let temp_dir = env::temp_dir();
    let script_path = temp_dir.join(format!(
        "YummiOverlayReset-{}-{marker}.ps1",
        std::process::id()
    ));
    let result_path = temp_dir.join(format!(
        "YummiOverlayReset-{}-{marker}.result",
        std::process::id()
    ));
    fs::write(&script_path, script)
        .map_err(|e| format!("오버레이 초기화 스크립트 생성 실패: {e}"))?;

    let script_for_worker = script_path.clone();
    let result_for_worker = result_path.clone();
    let status = tokio::task::spawn_blocking(move || {
        Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-WindowStyle",
                "Hidden",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script_for_worker)
            .arg("-ResultPath")
            .arg(&result_for_worker)
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("오버레이 초기화 프로세스 시작 실패: {e}"))
    })
    .await
    .map_err(|e| format!("오버레이 초기화 worker 실패: {e}"))??;

    let result = fs::read_to_string(&result_path).unwrap_or_default();
    let _ = fs::remove_file(&script_path);
    let _ = fs::remove_file(&result_path);
    if !status.success() {
        let detail = result.trim();
        return Err(if detail.is_empty() {
            format!(
                "오버레이 초기화가 종료 코드 {}로 실패했습니다.",
                status
                    .code()
                    .map_or_else(|| "unknown".to_owned(), |code| code.to_string())
            )
        } else {
            format!("오버레이 초기화 실패: {detail}")
        });
    }

    // Do not append to the Game Bar updater log after cleanup: that helper
    // creates the updater directory, defeating a true first-install state.
    overlay_install_status()
}

#[cfg(not(windows))]
pub(crate) async fn reset_overlay_installation_for_development(
) -> Result<OverlayInstallStatus, String> {
    Err("오버레이 완전 초기화는 Windows에서만 지원됩니다.".into())
}

#[cfg(not(windows))]
pub(crate) async fn install_overlay_latest() -> Result<OverlayInstallStatus, String> {
    Err("Xbox Game Bar 오버레이 설치는 Windows에서만 지원됩니다.".into())
}

async fn set_status_message(state: Arc<AppState>, value: String) -> Result<(), String> {
    let config = state.config.read().await.clone();
    let path = discover_lockfile_nonblocking(&config)
        .await
        .map_err(|error| format!("LCU 탐색 실패: {error}"))?
        .path
        .ok_or_else(|| "League 클라이언트가 실행 중이 아닙니다.".to_owned())?;
    let client = LcuClient::from_lockfile(&path)
        .or_else(|_| LcuClient::from_lockfile_legacy(&path))
        .map_err(|error| format!("LCU 연결 실패: {error}"))?;
    client
        .set_status_message(&value)
        .await
        .map_err(|error| format!("상태 메시지 변경 실패: {error}"))
}

fn validate_status_message(raw: &str) -> Result<String, &'static str> {
    let value = raw.trim();
    if value.chars().count() > 128 {
        return Err("상태 메시지는 128자 이하로 입력해 주세요.");
    }
    if value
        .chars()
        .any(|character| character == '\0' || character == '\r' || character == '\n')
    {
        return Err("상태 메시지에는 줄바꿈을 사용할 수 없습니다.");
    }
    Ok(value.to_owned())
}

fn json_response(ok: bool, message: &str) -> String {
    serde_json::json!({ "ok": ok, "message": message }).to_string()
}

#[cfg(windows)]
fn wide_null(value: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(value)
        .encode_wide()
        .chain(Some(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        friend_online_toast, lobby_riot_ids, newly_online_friends, online_friend_riot_ids,
        parse_gamebar_release_version, riot_id_from_summoner, select_gamebar_manifest,
        validate_status_message,
    };
    use serde_json::json;

    #[test]
    fn stale_gamebar_input_rectangles_fail_open() {
        assert!(!super::native_input_block_fresh(1_000, 0));
        assert!(super::native_input_block_fresh(2_999, 1_000));
        assert!(!super::native_input_block_fresh(3_000, 1_000));
        assert!(!super::native_input_block_fresh(9_000, 1_000));
    }

    #[test]
    fn selects_highest_gamebar_release_independent_of_api_order() {
        let releases = json!([
            {"tag_name":"v0.8.0-beta.3","draft":false,"assets":[{"name":"agent-version.json","browser_download_url":"https://example.invalid/agent"}]},
            {"tag_name":"gamebar-v0.1.9","draft":false,"assets":[{"name":"gamebar-version.json","browser_download_url":"https://example.invalid/0.1.9"}]},
            {"tag_name":"gamebar-v0.1.11","draft":false,"assets":[{"name":"gamebar-version.json","browser_download_url":"https://example.invalid/0.1.11"}]},
            {"tag_name":"gamebar-v0.1.10","draft":false,"assets":[{"name":"gamebar-version.json","browser_download_url":"https://example.invalid/0.1.10"}]}
        ]);
        let (tag, url) = select_gamebar_manifest(&releases).unwrap();
        assert_eq!(tag, "gamebar-v0.1.11");
        assert_eq!(url, "https://example.invalid/0.1.11");
        assert_eq!(parse_gamebar_release_version(&tag), Some((0, 1, 11)));
    }

    #[test]
    fn formats_current_riot_id() {
        assert_eq!(
            riot_id_from_summoner(&json!({"gameName":"Yummi","tagLine":"KR1"})).as_deref(),
            Some("Yummi#KR1")
        );
    }

    #[test]
    fn validates_status_message_command_input() {
        assert_eq!(validate_status_message("  hello  ").unwrap(), "hello");
        assert_eq!(validate_status_message("").unwrap(), "");
        assert!(validate_status_message("line\nbreak").is_err());
        assert!(validate_status_message(&"x".repeat(129)).is_err());
    }

    #[test]
    fn extracts_lobby_members() {
        assert_eq!(
            lobby_riot_ids(
                &json!({"members":[{"gameName":"A","tagLine":"KR1"},{"summonerName":"B#KR2"}]})
            ),
            vec!["A#KR1", "B#KR2"]
        );
    }
    #[test]
    fn detects_only_new_online_friend_transitions() {
        let previous = vec!["A#KR1".to_owned(), "B#KR2".to_owned()];
        let current = vec!["B#KR2".to_owned(), "C#KR3".to_owned()];
        assert_eq!(newly_online_friends(&previous, &current), vec!["C#KR3"]);
    }

    #[test]
    fn friend_online_uses_shared_toast_contract() {
        let toast = friend_online_toast("Yummi#KR1", 1_000);
        assert_eq!(toast.source, "lcu.friend.online");
        assert_eq!(toast.title, "친구 온라인");
        assert_eq!(toast.body, "Yummi#KR1");
        assert_eq!(toast.tone, "success");
        assert_eq!(toast.expires_at_ms, 7_000);
    }

    #[test]
    fn extracts_only_online_friends() {
        assert_eq!(
            online_friend_riot_ids(&json!([
                {"gameName":"Online","gameTag":"KR1","availability":"online"},
                {"gameName":"Away","gameTag":"KR2","availability":"away"},
                {"gameName":"Offline","gameTag":"KR3","availability":"offline"},
                {"gameName":"Mobile","gameTag":"KR4","availability":"mobile"}
            ])),
            vec!["Away#KR2", "Online#KR1"]
        );
    }
}

#[cfg(windows)]
pub(crate) async fn remove_yummi_widget_local() -> Result<OverlayInstallStatus, String> {
    use std::os::windows::process::CommandExt;
    let _guard = overlay_install_lock().lock().await;
    let output = tokio::task::spawn_blocking(|| {
        std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "$ErrorActionPreference='Stop'; Get-AppxPackage -Name 'YummiGameBarWidget' | Where-Object { $_.Name -eq 'YummiGameBarWidget' -and $_.Publisher -in @('CN=Yummi','CN=Yummi Game Bar Overlay') } | ForEach-Object { Remove-AppxPackage -Package $_.PackageFullName -ErrorAction Stop }"])
            .creation_flags(0x08000000).output()
    }).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
    if !output.status.success() { return Err(String::from_utf8_lossy(&output.stderr).chars().take(400).collect()); }
    overlay_install_status()
}
#[cfg(not(windows))]
pub(crate) async fn remove_yummi_widget_local() -> Result<OverlayInstallStatus, String> {
    Err("Windows only".into())
}

#[cfg(windows)]
pub(crate) async fn stop_yummi_widget_process() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    // Exact current-user package path, not GameBar or other programs.
    let output = tokio::task::spawn_blocking(|| {
        std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "$ErrorActionPreference='Stop'; $sid=(Get-Process -Id $PID).SessionId; $packages=Get-AppxPackage -Name 'YummiGameBarWidget' | Where-Object { $_.Name -eq 'YummiGameBarWidget' -and $_.Publisher -in @('CN=Yummi','CN=Yummi Game Bar Overlay') }; foreach($p in $packages){ if($p.InstallLocation){ $prefix=$p.InstallLocation.TrimEnd([char]92)+[char]92; Get-Process | Where-Object { try { $_.SessionId -eq $sid -and $_.Path -and $_.Path.StartsWith($prefix,[StringComparison]::OrdinalIgnoreCase) } catch { $false } } | Stop-Process -Force -ErrorAction Stop } }"])
            .creation_flags(0x08000000).output()
    }).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
    if !output.status.success() { return Err(String::from_utf8_lossy(&output.stderr).chars().take(400).collect()); }
    Ok(())
}
#[cfg(not(windows))]
pub(crate) async fn stop_yummi_widget_process() -> Result<(), String> { Ok(()) }

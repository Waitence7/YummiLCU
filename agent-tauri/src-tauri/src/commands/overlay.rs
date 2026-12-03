use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, OnceLock,
};
use std::time::{Duration, Instant};

// Every toggle updates the same persisted pin/click-through settings. Coalesce
// rapid requests so an old UIA traversal cannot clog the queue for minutes.
static CONTROL_REQUEST_GENERATION: AtomicU64 = AtomicU64::new(0);

fn control_apply_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

use serde::Serialize;
use serde_json::Value;

use tauri::{AppHandle, State};

use crate::{
    commands::agent::logout_inner,
    config::Config,
    gamebar_bridge::{self, OverlayInstallStatus},
    state::AppState,
};

#[cfg(windows)]
#[derive(Debug)]
struct GameBarLaunch {
    method: &'static str,
    process_id: Option<u32>,
}

#[cfg(windows)]
fn launch_windows_game_bar() -> Result<GameBarLaunch, String> {
    use windows::{
        core::w,
        Win32::{
            System::Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_LOCAL_SERVER,
                COINIT_APARTMENTTHREADED,
            },
            UI::{
                Shell::{
                    ApplicationActivationManager, IApplicationActivationManager, ShellExecuteW,
                    AO_NONE,
                },
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        },
    };

    // Game Bar is a packaged app. Activate its registered Start-menu AUMID
    // rather than dispatching a URI whose shell handler can report success
    // while no Game Bar window is opened. This asks Windows to launch the
    // actual registered GameBar app in the interactive user's session.
    let aumid_result = (|| {
        let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .map_err(|e| format!("COM initialization failed: {e}"))?;
        let result = (|| {
            let manager: IApplicationActivationManager = unsafe {
                CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)
            }
            .map_err(|e| format!("Game Bar activation manager unavailable: {e}"))?;
            let pid = unsafe {
                manager.ActivateApplication(
                    w!("Microsoft.XboxGamingOverlay_8wekyb3d8bbwe!App"),
                    w!(""),
                    AO_NONE,
                )
            }
            .map_err(|e| format!("Game Bar AUMID activation failed: {e}"))?;
            Ok::<u32, String>(pid)
        })();
        // Every successful CoInitializeEx call, including S_FALSE, must be
        // paired with CoUninitialize on this same blocking worker thread.
        let _ = initialized;
        unsafe { CoUninitialize() };
        result
    })();
    if let Ok(pid) = aumid_result {
        return Ok(GameBarLaunch {
            method: "aumid",
            process_id: Some(pid),
        });
    }

    // Fallback: ask Explorer to activate the same registered packaged app.
    // This is a Start-menu app launch, not a synthetic Win+G hotkey.
    let fallback = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            w!("explorer.exe"),
            w!("shell:AppsFolder\\Microsoft.XboxGamingOverlay_8wekyb3d8bbwe!App"),
            None,
            SW_SHOWNORMAL,
        )
    };
    if (fallback.0 as isize) > 32 {
        return Ok(GameBarLaunch {
            method: "explorer_appsfolder",
            process_id: None,
        });
    }
    Err(format!(
        "Xbox Game Bar 앱 활성화 실패: {} (Explorer 응답={}). Windows 설정에서 Xbox Game Bar 설치 상태를 확인하세요.",
        aumid_result.unwrap_err(),
        fallback.0 as isize,
    ))
}

#[cfg(not(windows))]
fn launch_windows_game_bar() -> Result<(), String> {
    Err("Xbox Game Bar 열기는 Windows에서만 지원됩니다.".into())
}

#[tauri::command]
pub(crate) async fn open_windows_game_bar(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    if gamebar_bridge::overlay_safety_disabled() { return Err("오버레이 안전 정지 상태입니다.".into()); }
    state
        .record_flight("overlay", "game_bar_open_requested")
        .await;
    // COM activation can take time. Do not block Tauri's async/UI runtime.
    let result = tokio::task::spawn_blocking(launch_windows_game_bar)
        .await
        .map_err(|error| format!("Game Bar 실행 작업 실패: {error}"))?;
    match &result {
        #[cfg(windows)]
        Ok(launch) => {
            state
                .record_flight(
                    "overlay",
                    format!(
                        "game_bar_app_activation_requested method={} pid={:?}",
                        launch.method, launch.process_id
                    ),
                )
                .await;
        }
        #[cfg(not(windows))]
        Ok(()) => {}
        Err(error) => {
            state
                .record_flight("overlay_error", format!("game_bar_open_failed {error}"))
                .await;
            state
                .report_diagnostic("overlay", "game_bar_open_failed", error)
                .await;
        }
    }
    result.map(|_| ())
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OverlayControlsStatus {
    supported: bool,
    game_bar_found: bool,
    yummi_selected: bool,
    pin: Option<bool>,
    click_through: Option<bool>,
    pin_source: Option<String>,
    click_through_source: Option<String>,
    widget_report_age_secs: Option<u64>,
    pin_preference: Option<bool>,
    click_through_preference: Option<bool>,
    selection_invoked: bool,
    message: Option<String>,
}

fn ui_toggle_state(result: &Value, field: &str) -> Option<bool> {
    let toggle = result.get(field)?;
    (toggle.get("found")?.as_bool()? && toggle.get("error").is_none())
        .then(|| toggle.get("enabled").and_then(Value::as_bool))
        .flatten()
}

fn controls_from_probe(
    config: &Config,
    probe: Option<&Value>,
    fallback_message: Option<String>,
) -> OverlayControlsStatus {
    let selected = probe
        .and_then(|result| result.get("yummiSelected"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pin = probe
        .filter(|_| selected)
        .and_then(|result| ui_toggle_state(result, "pin"));
    let click_through = probe
        .filter(|_| selected)
        .and_then(|result| ui_toggle_state(result, "clickThrough"));
    let game_bar_found = probe
        .and_then(|result| result.get("gameBarFound"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let selection_invoked = probe
        .and_then(|result| result.get("selectionInvoked"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let message = fallback_message.or_else(|| {
        if probe.is_none() {
            Some("현재 설정은 저장되어 있습니다. Game Bar 실제 상태는 ‘상태 새로고침’에서 확인할 수 있습니다.".into())
        } else if !game_bar_found {
            Some("Game Bar 상태를 UI 자동화에서 찾지 못했습니다. 위젯을 연 뒤 다시 확인해 주세요.".into())
        } else if !selected {
            Some("Game Bar에서 유미지지 오버레이를 선택하면 제어가 적용됩니다.".into())
        } else if probe
            .and_then(|result| result.pointer("/pin/error"))
            .is_some()
            || probe
                .and_then(|result| result.pointer("/clickThrough/error"))
                .is_some()
        {
            Some("Game Bar 토글 상태 조회에 실패했습니다. Win+G에서 직접 확인해 주세요.".into())
        } else {
            None
        }
    });
    OverlayControlsStatus {
        pin_source: pin.map(|_| "uia".to_string()),
        click_through_source: click_through.map(|_| "uia".to_string()),
        widget_report_age_secs: None,
        supported: cfg!(windows),
        game_bar_found,
        yummi_selected: selected,
        pin,
        click_through,
        pin_preference: config.overlay_pin_preference,
        click_through_preference: Some(true),
        selection_invoked,
        message,
    }
}

#[cfg(windows)]
fn read_widget_last_report() -> Option<(Value, u64)> {
    use std::time::SystemTime;

    // The UWP widget writes its own authoritative host SDK state into
    // LocalState/hud-status.json. The desktop UI can read this report even
    // when the Game Bar titlebar is hidden or UI Automation cannot attach.
    // Treat it as last-reported state, never as a verified live UIA result.
    let package_root = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Packages");
    let mut latest: Option<(SystemTime, std::path::PathBuf)> = None;
    for entry in std::fs::read_dir(package_root).ok()?.flatten().take(512) {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("YummiGameBarWidget_") {
            continue;
        }
        let path = entry.path().join("LocalState").join("hud-status.json");
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > 64 * 1024 {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if latest
            .as_ref()
            .is_none_or(|(previous, _)| modified > *previous)
        {
            latest = Some((modified, path));
        }
    }
    let (modified, path) = latest?;
    let age_secs = modified.elapsed().ok()?.as_secs();
    // Do not represent a report from a previous day as the current state.
    if age_secs > 6 * 60 * 60 {
        return None;
    }
    let report: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    report.get("pinned")?.as_bool()?;
    report.get("clickThroughEnabled")?.as_bool()?;
    Some((report, age_secs))
}

#[cfg(not(windows))]
fn read_widget_last_report() -> Option<(Value, u64)> {
    None
}

fn enrich_with_widget_report(mut status: OverlayControlsStatus) -> OverlayControlsStatus {
    if status.pin.is_some() && status.click_through.is_some() {
        return status;
    }
    let Some((report, age)) = read_widget_last_report() else {
        return status;
    };
    if status.pin.is_none() {
        status.pin = report.get("pinned").and_then(Value::as_bool);
        if status.pin.is_some() {
            status.pin_source = Some("widget_last_report".into());
        }
    }
    if status.click_through.is_none() {
        status.click_through = report.get("clickThroughEnabled").and_then(Value::as_bool);
        if status.click_through.is_some() {
            status.click_through_source = Some("widget_last_report".into());
        }
    }
    status.widget_report_age_secs = Some(age);
    status.message = Some(format!(
        "Game Bar 제목줄에서 상태를 읽을 수 없어 위젯의 마지막 보고({age}초 전)를 표시합니다. 실시간 상태가 아닐 수 있습니다."
    ));
    status
}

async fn probe_controls(
    pin_target: Option<bool>,
    click_through_target: Option<bool>,
    auto_select: bool,
) -> Result<Option<Value>, String> {
    #[cfg(windows)]
    {
        let data = tokio::task::spawn_blocking(move || {
            gamebar_bridge::probe_overlay_controls(pin_target, click_through_target, auto_select)
        })
        .await
        .map_err(|error| format!("Game Bar 제어 작업 실패: {error}"))??;
        Ok(Some(data))
    }
    #[cfg(not(windows))]
    {
        let _ = (pin_target, click_through_target, auto_select);
        Ok(None)
    }
}

// Called when the widget SDK reports click-through was turned OFF. Restore
// the always-on policy, including after Game Bar is reactivated. The UIA
// mutex prevents this recovery from racing direct pin controls.
#[cfg(windows)]
pub(crate) async fn enforce_clickthrough_from_widget(state: Arc<AppState>) {
    if gamebar_bridge::overlay_safety_disabled() { return; }
    let _guard = control_apply_lock().lock().await;
    let started = Instant::now();
    let is_on = |probe: &Result<Option<Value>, String>| {
        probe
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .and_then(|data| {
                data.get("yummiSelected")
                    .and_then(Value::as_bool)
                    .filter(|selected| *selected)
                    .and_then(|_| ui_toggle_state(data, "clickThrough"))
            })
            == Some(true)
    };
    let mut result = probe_controls(None, Some(true), true).await;
    if !is_on(&result) {
        let launch = tokio::task::spawn_blocking(launch_windows_game_bar).await;
        state
            .record_flight(
                "overlay",
                format!("clickthrough_enforce_activate_gamebar result={launch:?}",),
            )
            .await;
        for (attempt, delay_ms) in [(1, 300u64), (2, 550), (3, 900), (4, 1200)] {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            result = probe_controls(None, Some(true), true).await;
            state
                .record_flight(
                    "overlay",
                    format!(
                        "clickthrough_enforce_retry attempt={attempt} applied={} elapsedMs={}",
                        is_on(&result),
                        started.elapsed().as_millis(),
                    ),
                )
                .await;
            if is_on(&result) {
                break;
            }
        }
    }
    state
        .record_flight(
            "overlay",
            format!(
                "clickthrough_enforce_result applied={} elapsedMs={}",
                is_on(&result),
                started.elapsed().as_millis(),
            ),
        )
        .await;
}

#[tauri::command]
pub(crate) async fn get_overlay_controls_status(
    state: State<'_, Arc<AppState>>,
    force_live: Option<bool>,
) -> Result<OverlayControlsStatus, String> {
    let config = state.config.read().await.clone();
    // A full desktop-wide UIA traversal can take a long time (or fail if Game
    // Bar isn't focused). Never gate the initial toggle UI on it.
    let probe = if force_live.unwrap_or(false) {
        probe_controls(None, None, false).await
    } else {
        Ok(None)
    };
    Ok(enrich_with_widget_report(match probe {
        Ok(data) => controls_from_probe(&config, data.as_ref(), None),
        Err(error) => controls_from_probe(
            &config,
            None,
            Some(format!("Game Bar 상태 확인 실패: {error}")),
        ),
    }))
}

#[tauri::command]
pub(crate) async fn set_overlay_control(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    control: String,
    enabled: bool,
) -> Result<OverlayControlsStatus, String> {
    if !cfg!(windows) {
        return Err("Game Bar 제어는 Windows에서만 지원됩니다.".into());
    }
    if gamebar_bridge::overlay_safety_disabled() { return Err("오버레이 안전 정지 상태입니다.".into()); }
    if control != "pin" && control != "clickThrough" {
        return Err("지원하지 않는 Game Bar 제어 항목입니다.".into());
    }
    if control == "clickThrough" && !enabled {
        return Err("클릭 패스스루는 항상 ON으로 유지됩니다.".into());
    }
    let _guard = state.command_lock.lock().await;
    let mut config = state.config.read().await.clone();
    match control.as_str() {
        "pin" => config.overlay_pin_preference = Some(enabled),
        "clickThrough" => config.overlay_click_through_preference = Some(true),
        _ => unreachable!(),
    }
    config.normalize();
    if let Err(error) = config.save() {
        let detail = format!("control={control} enabled={enabled} error={error}");
        state
            .report_diagnostic("overlay", "control_save_failed", &detail)
            .await;
        return Err(format!("오버레이 제어 설정 저장 실패: {error}"));
    }
    state.update_config(config.clone()).await;
    state.emit(&app).await;
    state
        .record_flight(
            "overlay",
            format!("control_requested control={control} enabled={enabled}"),
        )
        .await;
    let request_generation = CONTROL_REQUEST_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    drop(_guard);

    // The settings write is the user-visible operation and must complete
    // promptly. Game Bar UIA can enumerate thousands of desktop elements, so
    // apply it *asynchronously* instead of holding the Tauri command open and
    // leaving the toggle visually disabled for the entire probe.
    let apply_state = state.inner().clone();
    let apply_control = control.clone();
    tauri::async_runtime::spawn(async move {
        let requested_at = Instant::now();
        // Rapid ON/OFF/ON changes need only one traversal with the latest
        // persisted preferences. Do not hold the UIA lock during the debounce.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _apply_guard = control_apply_lock().lock().await;
        if request_generation != CONTROL_REQUEST_GENERATION.load(Ordering::SeqCst) {
            apply_state
                .record_flight(
                    "overlay",
                    format!("control_superseded control={apply_control} generation={request_generation}"),
                )
                .await;
            return;
        }
        let queue_wait_ms = requested_at.elapsed().as_millis();
        let probe_started = Instant::now();
        // The native bridge loads the latest preferences while holding its
        // UIA mutex, so an older running probe cannot replay a stale state.
        let mut result = probe_controls(None, None, true).await;
        if result
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .and_then(|data| data.get("selectionInvoked"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            tokio::time::sleep(Duration::from_millis(350)).await;
            // A newer toggle may arrive while Game Bar switches widgets.
            // Let its queued job perform the refreshed lookup instead.
            if request_generation != CONTROL_REQUEST_GENERATION.load(Ordering::SeqCst) {
                apply_state.record_flight(
                    "overlay",
                    format!("control_superseded_after_select control={apply_control} generation={request_generation}"),
                ).await;
                return;
            }
            result = probe_controls(None, None, true).await;
        }
        // Unlike OFF, pin ON may be requested while Game Bar is closed and
        // unpinned widget toolbar controls are absent from the UIA tree. Bring
        // up the packaged Game Bar first, then retry selection and pinning.
        // This is intentionally only for an explicit pin-ON action; clicking
        // pass-through or turning pin OFF must not raise Game Bar unexpectedly.
        let pin_is_on = |probe: &Result<Option<Value>, String>| {
            probe
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .and_then(|data| {
                    data.get("yummiSelected")
                        .and_then(Value::as_bool)
                        .filter(|selected| *selected)
                        .and_then(|_| ui_toggle_state(data, "pin"))
                })
                == Some(true)
        };
        if apply_control == "pin" && enabled && !pin_is_on(&result) {
            apply_state
                .record_flight(
                    "overlay",
                    format!("pin_on_open_gamebar_started generation={request_generation}"),
                )
                .await;
            let activation = tokio::task::spawn_blocking(launch_windows_game_bar).await;
            match &activation {
                Ok(Ok(launch)) => {
                    apply_state
                        .record_flight(
                            "overlay",
                            format!("pin_on_open_gamebar_dispatched activation={launch:?}"),
                        )
                        .await;
                }
                Ok(Err(error)) => {
                    apply_state
                        .record_flight(
                            "overlay_error",
                            format!("pin_on_open_gamebar_failed error={error}"),
                        )
                        .await;
                }
                Err(error) => {
                    apply_state
                        .record_flight(
                            "overlay_error",
                            format!("pin_on_open_gamebar_task_failed error={error}"),
                        )
                        .await;
                }
            }
            // Game Bar host/titlebar and Yummi selection become available at
            // different times. Retry in a bounded window, without blocking the
            // UI thread. Every attempt checks the request generation first.
            for (attempt, delay_ms) in [(1, 300u64), (2, 600), (3, 950), (4, 1200)] {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                if request_generation != CONTROL_REQUEST_GENERATION.load(Ordering::SeqCst) {
                    apply_state.record_flight(
                        "overlay",
                        format!("control_superseded_after_gamebar_open generation={request_generation}"),
                    ).await;
                    return;
                }
                result = probe_controls(None, None, true).await;
                apply_state
                    .record_flight(
                        "overlay",
                        format!(
                            "pin_on_retry attempt={attempt} selected={} applied={} elapsedMs={}",
                            result
                                .as_ref()
                                .ok()
                                .and_then(Option::as_ref)
                                .and_then(|data| data.get("yummiSelected"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            pin_is_on(&result),
                            requested_at.elapsed().as_millis(),
                        ),
                    )
                    .await;
                if pin_is_on(&result) {
                    break;
                }
            }
            if !pin_is_on(&result) {
                apply_state
                    .record_flight(
                        "overlay",
                        format!(
                    "pin_on_requires_gamebar_foreground generation={request_generation} attempts=4"
                ),
                    )
                    .await;
            }
        }
        let probe_ms = probe_started.elapsed().as_millis();
        match result {
            Ok(Some(data)) => {
                let latest = Config::load();
                // A single traversal applies both preferences. Report both
                // outcomes even if the most recent request changed only one.
                for (name, field, expected) in [
                    (
                        "pin",
                        "pin",
                        Some(latest.overlay_pin_preference.unwrap_or(true)),
                    ),
                    (
                        "clickThrough",
                        "clickThrough",
                        Some(latest.overlay_click_through_preference.unwrap_or(true)),
                    ),
                ] {
                    let actual = ui_toggle_state(&data, field);
                    let toggled = data
                        .get(field)
                        .and_then(|value| value.get("toggled"))
                        .and_then(Value::as_bool);
                    let event = if actual.is_some() && actual == expected {
                        "control_applied"
                    } else {
                        "control_pending"
                    };
                    apply_state.record_flight("overlay", format!(
                        "{event} control={name} trigger={apply_control} requested={expected:?} actual={actual:?} toggleInvoked={toggled:?} selected={} queueWaitMs={queue_wait_ms} probeMs={probe_ms} totalMs={}",
                        data.get("yummiSelected").and_then(Value::as_bool).unwrap_or(false),
                        requested_at.elapsed().as_millis(),
                    )).await;
                }
            }
            Ok(None) => {}
            Err(error) => {
                apply_state
                    .report_diagnostic(
                        "overlay",
                        "control_apply_failed",
                        format!("control={apply_control} queueWaitMs={queue_wait_ms} probeMs={probe_ms} error={error}"),
                    )
                    .await;
            }
        }
    });

    let mut result = controls_from_probe(&config, None, None);
    result = enrich_with_widget_report(result);
    result.message = Some("설정 저장 완료 · Game Bar에 적용을 요청했습니다. 실제 반영 여부는 상태 새로고침으로 확인하세요.".into());
    Ok(result)
}

#[cfg(test)]
mod control_tests {
    use super::*;

    #[test]
    fn UI_status_distinguishes_unknown_from_disabled() {
        let config = Config {
            overlay_pin_preference: Some(false),
            overlay_click_through_preference: Some(true),
            ..Config::default()
        };
        let absent = controls_from_probe(&config, None, None);
        assert_eq!(absent.pin, None);
        assert_eq!(absent.click_through, None);
        assert_eq!(absent.pin_preference, Some(false));
        let actual = serde_json::json!({
            "gameBarFound":true, "yummiSelected":true,
            "pin":{"found":true,"enabled":false},
            "clickThrough":{"found":true,"enabled":true},
        });
        let present = controls_from_probe(&config, Some(&actual), None);
        assert_eq!(present.pin, Some(false));
        assert_eq!(present.click_through, Some(true));
        assert!(present.yummi_selected);
    }

    #[test]
    fn other_widget_controls_are_not_assumed_to_be_yummi() {
        let config = Config::default();
        let not_selected = serde_json::json!({
            "gameBarFound":true, "yummiSelected":false,
            "pin":{"found":true,"enabled":true},
            "clickThrough":{"found":true,"enabled":false}
        });
        let status = controls_from_probe(&config, Some(&not_selected), None);
        assert_eq!(status.pin, None);
        assert_eq!(status.click_through, None);
    }
}

#[tauri::command]
pub(crate) async fn get_overlay_install_status(
    state: State<'_, Arc<AppState>>,
) -> Result<OverlayInstallStatus, String> {
    match tokio::task::spawn_blocking(gamebar_bridge::overlay_install_status).await {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(error)) => {
            state
                .report_diagnostic("updater", "overlay_status_failed", &error)
                .await;
            Err(error)
        }
        Err(error) => {
            let detail = format!("overlay status worker failed: {error}");
            state
                .report_diagnostic("updater", "overlay_status_failed", &detail)
                .await;
            Err(detail)
        }
    }
}

#[tauri::command]
pub(crate) async fn install_overlay(
    state: State<'_, Arc<AppState>>,
) -> Result<OverlayInstallStatus, String> {
    if gamebar_bridge::overlay_safety_disabled() { return Err("오버레이 안전 정지 상태입니다.".into()); }
    state
        .record_flight("overlay_install", "user_requested")
        .await;
    // Only the first installation should raise Game Bar. Recovery or a
    // subsequent version update must not unexpectedly steal foreground focus.
    let was_installed = tokio::task::spawn_blocking(gamebar_bridge::overlay_install_status)
        .await
        .ok()
        .and_then(Result::ok)
        .map(|status| status.installed);
    match gamebar_bridge::install_overlay_latest().await {
        Ok(status) => {
            state
                .record_flight(
                    "overlay_install",
                    format!(
                        "completed version={}",
                        status.installed_version.as_deref().unwrap_or("unknown")
                    ),
                )
                .await;
            if was_installed == Some(false) && status.installed {
                state
                    .record_flight("overlay_install", "first_install_gamebar_open_requested")
                    .await;
                // Game Bar's manifest ActivateAfterInstall=true opens the
                // widget, while activating the Game Bar packaged app brings
                // its host on screen. A launch failure does not undo a verified
                // AppX installation; it is reported separately to the user.
                match tokio::task::spawn_blocking(launch_windows_game_bar).await {
                    #[cfg(windows)]
                    Ok(Ok(launch)) => {
                        state
                            .record_flight(
                                "overlay_install",
                                format!(
                                    "first_install_gamebar_open_dispatched method={} pid={:?}",
                                    launch.method, launch.process_id
                                ),
                            )
                            .await;
                    }
                    #[cfg(not(windows))]
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        state
                            .record_flight(
                                "overlay_install_error",
                                format!("first_install_gamebar_open_failed {error}"),
                            )
                            .await;
                        state
                            .report_diagnostic(
                                "overlay",
                                "first_install_gamebar_open_failed",
                                &error,
                            )
                            .await;
                    }
                    Err(error) => {
                        state
                            .record_flight(
                                "overlay_install_error",
                                format!("first_install_gamebar_open_task_failed {error}"),
                            )
                            .await;
                    }
                }
            }
            Ok(status)
        }
        Err(error) => {
            state.record_flight("overlay_install_error", &error).await;
            state
                .report_diagnostic("updater", "overlay_install_failed", &error)
                .await;
            Err(error)
        }
    }
}

#[tauri::command]
pub(crate) async fn reset_overlay_tutorial(state: State<'_, Arc<AppState>>) -> Result<u64, String> {
    if !matches!(state.release_channel().await.as_str(), "beta" | "dev")
        || !state.runtime_settings().beta_overlay_tutorial_reset_enabled {
        return Err("튜토리얼 초기화 기능이 비활성화되었습니다.".into());
    }
    let generation = state.request_gamebar_tutorial_reset();
    state
        .record_flight(
            "overlay_tutorial",
            format!("developer_reset_requested generation={generation}"),
        )
        .await;
    Ok(generation)
}

#[tauri::command]
pub(crate) async fn reset_development_onboarding(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<OverlayInstallStatus, String> {
    let channel = state.release_channel().await;
    if (channel != "beta" && channel != "dev") || !state.runtime_settings().beta_overlay_onboarding_reset_enabled {
        return Err("완전 온보딩 초기화는 beta/dev 채널에서만 사용할 수 있습니다.".into());
    }

    state
        .record_flight("overlay_onboarding", "developer_full_reset_requested")
        .await;
    logout_inner(&app, state.inner(), "developer_full_onboarding_reset").await?;

    match gamebar_bridge::reset_overlay_installation_for_development().await {
        Ok(status) => {
            let generation = state.request_gamebar_tutorial_reset();
            state
                .record_flight(
                    "overlay_onboarding",
                    format!("developer_full_reset_completed generation={generation}"),
                )
                .await;
            Ok(status)
        }
        Err(error) => {
            state
                .record_flight("overlay_onboarding_error", &error)
                .await;
            state
                .report_diagnostic("updater", "overlay_install_failed", &error)
                .await;
            Err(error)
        }
    }
}

// Removal is a local, explicit action. Relay can only request a safe stop.
#[tauri::command]
pub(crate) async fn remove_disabled_overlay(window: tauri::WebviewWindow, state: State<'_, Arc<AppState>>, confirmed: bool) -> Result<OverlayInstallStatus, String> {
    if window.label() != "main" || !confirmed || !gamebar_bridge::overlay_safety_disabled() {
        return Err("안전 정지 상태에서 사용자 확인 후 제거할 수 있습니다.".into());
    }
    let result = gamebar_bridge::remove_yummi_widget_local().await?;
    state.record_flight("overlay_safety", format!("user_confirmed_removal installed={}", result.installed)).await;
    Ok(result)
}

use std::{
    future::Future,
    panic::AssertUnwindSafe,
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::FutureExt;
use tauri::{AppHandle, Manager, RunEvent, WindowEvent};
use tokio::time::sleep;

use crate::{
    commands::agent::start_agent_inner,
    config::Config,
    discord_presence::watch_discord_presence,
    lcu::{discover_lockfile_nonblocking, watch_local_preferences, LcuClient, LcuConnectionState},
    platform::{migrate_windows_branding, sync_windows_startup},
    relay::supervisor::RelaySupervisor,
    state::{AgentEvent, AppState},
    tray,
    updater::auto_update_on_startup,
};

const INSTALLER_SHUTDOWN_ARG: &str = "--shutdown-for-install";
const BACKGROUND_START_ARG: &str = "--background";
const POST_INSTALL_LAUNCH_PREFIX: &str = "--post-install-launch=";
const POST_UPDATE_LAUNCH_PREFIX: &str = "--post-update-launch=";
const RELAY_SUPERVISOR_WATCHDOG_INTERVAL: Duration = Duration::from_secs(10);
#[cfg(windows)]
const POST_INSTALL_PARENT_WAIT_MS: u32 = 15_000;

pub(crate) fn run() -> Result<(), tauri::Error> {
    let branding_migration_result = migrate_windows_branding();
    let config = Config::load();
    let startup_sync_result = sync_windows_startup(config.run_at_windows_startup);
    let update_policy = (
        config.check_updates_on_startup,
        config.auto_update_enabled,
        config.update_channel.clone(),
    );
    let args = std::env::args().collect::<Vec<_>>();
    let shutdown_on_start = installer_shutdown_requested(&args);
    let startup_post_install_parent_pid = post_install_parent_pid(&args);
    let start_hidden = background_start_requested(&args);
    let startup_update_id = post_update_launch_id(&args);
    let state = Arc::new(AppState::new(config));
    let update_state = state.clone();
    let connect_state = state.clone();
    let lcu_state = state.clone();
    let presence_state = state.clone();
    let relay_watchdog_state = state.clone();
    let lifecycle_state = state.clone();

    let mut builder = tauri::Builder::default();
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if installer_shutdown_requested(&args) {
                tray::request_exit(app);
                return;
            }
            if let Some(parent_pid) = post_install_parent_pid(&args) {
                if let Some(state) = app.try_state::<Arc<AppState>>() {
                    schedule_post_install_window(
                        app.clone(),
                        state.inner().clone(),
                        parent_pid,
                        "single_instance",
                    );
                    return;
                }
            }
            if let Some(id) = post_update_launch_id(&args) {
                if let Some(state) = app.try_state::<Arc<AppState>>() {
                    let expected = !background_start_requested(&args);
                    if expected { tray::request_main_window(app); }
                    schedule_launch_observation(app.clone(), state.inner().clone(), "post_update_launch", expected, Some(id), "single_instance");
                    return;
                }
            }
            if !background_start_requested(&args) {
                tray::request_main_window(app);
            }
        }));
    }

    let app = builder
        .plugin(tauri_plugin_opener::init())
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            crate::commands::config::load_config,
            crate::commands::config::save_config,
            crate::commands::config::set_window_glide_strength,
            crate::commands::config::set_auto_record_league_games,
            crate::commands::agent::start_agent,
            crate::commands::agent::stop_agent,
            crate::commands::agent::logout,
            crate::commands::agent::get_agent_state,
            crate::commands::diagnostics::get_diagnostic_bundle,
            crate::commands::diagnostics::export_diagnostic_bundle,
            crate::commands::diagnostics::report_unexpected_error,
            crate::commands::diagnostics::report_recording_diagnostic,
            crate::commands::diagnostics::report_tray_effect_diagnostic,
            crate::commands::lcu::recent_match,
            crate::commands::lcu::match_history,
            crate::commands::lcu::match_fights,
            crate::commands::lcu::match_replay,
            crate::commands::lcu::match_replay_remote,
            crate::commands::lcu::match_replay_analysis,
            crate::commands::lcu::download_match_replay,
            crate::commands::overlay::get_overlay_install_status,
            crate::commands::overlay::open_windows_game_bar,
            crate::commands::overlay::get_overlay_controls_status,
            crate::commands::overlay::set_overlay_control,
            crate::commands::overlay::install_overlay,
            crate::commands::overlay::remove_disabled_overlay,
            crate::commands::overlay::reset_overlay_tutorial,
            crate::commands::overlay::reset_development_onboarding,
            crate::commands::recording::get_recording_status,
            crate::commands::recording::list_recording_sessions,
            crate::commands::recording::recording_game_context,
            crate::commands::lcu::personal_custom_games,
            crate::commands::recording::request_borderless_capture_access,
            crate::commands::recording::start_recording,
            crate::commands::recording::stop_recording,
            crate::commands::recording::start_clip_buffer,
            crate::commands::recording::stop_clip_buffer,
            crate::commands::recording::save_last_clip,
            crate::commands::live::get_live_control_status,
            crate::commands::live::set_live_control_enabled,
            crate::commands::update::get_beta_release_info,
            crate::commands::update::open_beta_download,
            crate::commands::update::apply_beta_update_now,
            crate::commands::window::dismiss_login_reminder,
            crate::commands::window::hide_main_window,
            crate::commands::window::complete_tray_hide,
            crate::commands::window::minimize_main_window,
            crate::commands::window::request_tray_hide,
            crate::commands::window::start_main_window_drag,
            crate::commands::window::window_ui_heartbeat,
            crate::commands::window::show_window_glide_hint,
            crate::commands::window::close_window_glide_hint,
            crate::commands::window::sync_main_window_rotation_mode,
            crate::commands::window::freeze_main_window_motion,
            crate::commands::window::stabilize_main_window_rotation
        ])
        .setup(move |app| {
            // Prepare the real League ping SFX cache early so the first remote
            // ping can play immediately once live sharing starts.
            crate::league_ping_audio::warm_up();
            // The installer only launches this argument when it observed an
            // older Agent process. If that process exits during the race
            // between the check and launch, this process becomes primary and
            // must terminate without creating another tray icon.
            if shutdown_on_start {
                app.handle().exit(0);
                return Ok(());
            }
            let launch_mode = if startup_post_install_parent_pid.is_some() {
                "post_install"
            } else if startup_update_id.is_some() {
                "post_update"
            } else if start_hidden {
                "background"
            } else {
                "interactive"
            };
            let lifecycle_handle = app.handle().clone();
            let lifecycle_state = lifecycle_state.clone();
            tauri::async_runtime::spawn(async move {
                lifecycle_state
                    .record_flight("app_lifecycle", format!("started mode={launch_mode}"))
                    .await;
                lifecycle_state
                    .record_flight(
                        "update_policy",
                        format!(
                            "check_on_startup={} auto_install={} channel={}",
                            update_policy.0, update_policy.1, update_policy.2
                        ),
                    )
                    .await;
                match branding_migration_result {
                    Ok(()) => {
                        lifecycle_state
                            .record_flight("windows_branding", "migration_ok")
                            .await;
                    }
                    Err(error) => {
                        let summary = error.to_string();
                        lifecycle_state
                            .record_flight(
                                "windows_branding",
                                format!("migration_failed: {summary}"),
                            )
                            .await;
                        lifecycle_state
                            .log(
                                &lifecycle_handle,
                                format!("Windows 앱 이름 마이그레이션 실패: {summary}"),
                            )
                            .await;
                    }
                }
                match startup_sync_result {
                    Ok(()) => {
                        lifecycle_state
                            .record_flight("windows_startup", "registration_ok")
                            .await;
                        lifecycle_state
                            .log(&lifecycle_handle, "Windows 로그인 자동 시작 등록 확인")
                            .await;
                    }
                    Err(error) => {
                        let summary = error.to_string();
                        lifecycle_state
                            .record_flight(
                                "windows_startup",
                                format!("registration_failed: {summary}"),
                            )
                            .await;
                        lifecycle_state
                            .log(
                                &lifecycle_handle,
                                format!("Windows 로그인 자동 시작 등록 실패: {summary}"),
                            )
                            .await;
                        lifecycle_state
                            .report_unexpected_error(
                                "startup",
                                "windows_startup_registration_failed",
                                summary,
                            )
                            .await;
                    }
                }
            });

            tray::setup(app)?;
            crate::gamebar_bridge::start(app.handle().clone(), update_state.clone());
            crate::recording_http::start(update_state.clone());
            crate::commands::window::start_window_ui_watchdog(
                app.handle().clone(),
                update_state.clone(),
            );
            // Tauri creates the configured main window before setup. Recreate it through
            // our builder so beta/dev builds can opt into HTML-in-Canvas WebView2 flags,
            // and background startup does not keep an unused WebView alive.
            tray::destroy_main_window(app.handle());
            if let Some(parent_pid) = startup_post_install_parent_pid {
                schedule_post_install_window(
                    app.handle().clone(),
                    update_state.clone(),
                    parent_pid,
                    "primary",
                );
            } else {
                if !start_hidden {
                    tray::request_main_window(app.handle());
                }
                schedule_launch_observation(
                    app.handle().clone(),
                    update_state.clone(),
                    if startup_update_id.is_some() { "post_update_launch" } else { "startup_window" },
                    !start_hidden,
                    startup_update_id,
                    "primary",
                );
            }
            let handle = app.handle().clone();
            spawn_monitored(
                update_state.clone(),
                "updater",
                "task_panicked",
                auto_update_on_startup(handle.clone(), update_state),
            );
            let recording_state = lcu_state.clone();
            spawn_monitored(
                recording_state.clone(),
                "recording_watcher",
                "task_panicked",
                watch_game_recording(handle.clone(), recording_state),
            );
            spawn_monitored(
                lcu_state.clone(),
                "lcu_watcher",
                "task_panicked",
                watch_lcu(handle.clone(), lcu_state.clone()),
            );
            spawn_monitored(
                lcu_state.clone(),
                "lcu_watcher",
                "task_panicked",
                watch_local_preferences(handle.clone(), lcu_state.clone()),
            );
            spawn_monitored(
                presence_state.clone(),
                "discord_presence",
                "task_panicked",
                watch_discord_presence(handle.clone(), presence_state),
            );
            spawn_monitored(
                relay_watchdog_state.clone(),
                "relay_watchdog",
                "task_panicked",
                watch_relay_supervisor(handle.clone(), relay_watchdog_state),
            );
            spawn_monitored(
                lcu_state.clone(),
                "live_status_watcher",
                "task_panicked",
                watch_live_control_status(lcu_state.clone()),
            );
            let start_report_state = connect_state.clone();
            spawn_monitored(connect_state, "relay", "task_panicked", async move {
                if let Err(error) = start_agent_inner(handle, start_report_state.clone()).await {
                    start_report_state
                        .report_unexpected_error("relay", "startup_failed", error)
                        .await;
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())?;

    app.run(|app, event| match event {
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::CloseRequested { api, .. },
            ..
        } if label == "main" => {
            // Closing the window means minimize-to-tray, not stopping the relay.
            // The UI window is destroyed after its animation so the next tray open
            // always starts from a clean WebView state. Background workers stay alive.
            api.prevent_close();
            tray::request_animated_hide(app);
        }
        RunEvent::WindowEvent {
            label, event: WindowEvent::CloseRequested { .. }, ..
        } if label == "login-reminder" => {
            crate::commands::window::record_reminder_close(app);
        }
        RunEvent::ExitRequested { code, api, .. } => {
            if should_keep_running(code) {
                api.prevent_exit();
            } else if let Some(state) = app.try_state::<Arc<AppState>>() {
                state.begin_shutdown();
            }
        }
        _ => {}
    });
    Ok(())
}

fn spawn_monitored<F>(state: Arc<AppState>, component: &'static str, code: &'static str, future: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    tauri::async_runtime::spawn(async move {
        if let Err(payload) = AssertUnwindSafe(future).catch_unwind().await {
            let summary = payload
                .downcast_ref::<&str>()
                .map(|value| (*value).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "background task panicked".into());
            state
                .report_unexpected_error(component, code, summary)
                .await;
        }
    });
}

fn should_keep_running(exit_code: Option<i32>) -> bool {
    exit_code.is_none()
}

fn installer_shutdown_requested(args: &[String]) -> bool {
    args.iter()
        .any(|argument| argument == INSTALLER_SHUTDOWN_ARG)
}

fn background_start_requested(args: &[String]) -> bool {
    args.iter().any(|argument| argument == BACKGROUND_START_ARG)
}

fn post_install_parent_pid(args: &[String]) -> Option<u32> {
    args.iter().find_map(|argument| {
        argument
            .strip_prefix(POST_INSTALL_LAUNCH_PREFIX)
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|pid| *pid > 0)
    })
}

fn post_update_launch_id(args: &[String]) -> Option<uuid::Uuid> {
    args.iter().find_map(|arg| arg.strip_prefix(POST_UPDATE_LAUNCH_PREFIX).and_then(|value| uuid::Uuid::parse_str(value).ok()))
}

// Read actual window state without showing a hidden window or overriding a
// user's subsequent close. A visible window is observed as soon as it exists.
fn schedule_launch_observation(
    app: AppHandle, state: Arc<AppState>, category: &'static str,
    expected: bool, id: Option<uuid::Uuid>, source: &'static str,
) {
    spawn_monitored(state.clone(), "ui", "task_panicked", async move {
        let id = id.map(|v| v.to_string()).unwrap_or_else(|| "none".into());
        state.record_flight(category, format!("received source={source} launch_id={id} expected_visible={expected}")).await;
        for attempt in 1..=12 {
            sleep(Duration::from_millis(500)).await;
            let window = app.get_webview_window("main");
            let visible = window.as_ref().and_then(|w| w.is_visible().ok());
            let minimized = window.as_ref().and_then(|w| w.is_minimized().ok());
            let actual = if window.is_none() { Some(false) } else { visible };
            if actual == Some(expected) || attempt == 12 {
                let detail = format!("launch_id={id} expected_visible={expected} actual_visible={actual:?} present={} minimized={minimized:?} attempt={attempt} matched={}", window.is_some(), actual == Some(expected));
                state.record_flight(category, &detail).await;
                if category == "post_update_launch" {
                    state.report_update_diagnostic(if actual == Some(expected) { "install_success" } else { "failure" }, format!("post_update_window {detail}"), Some(env!("CARGO_PKG_VERSION").into())).await;
                }
                return;
            }
        }
    });
}

fn schedule_post_install_window(
    app: AppHandle,
    state: Arc<AppState>,
    parent_pid: u32,
    source: &'static str,
) {
    spawn_monitored(state.clone(), "ui", "task_panicked", async move {
        state
            .record_flight(
                "post_install_launch",
                format!("received source={source} installer_pid={parent_pid}"),
            )
            .await;
        wait_for_installer_exit(parent_pid).await;
        state
            .record_flight("post_install_launch", "installer_exited")
            .await;
        sleep(Duration::from_millis(180)).await;
        for attempt in 1..=4 {
            tray::request_main_window(&app);
            sleep(Duration::from_millis(450)).await;
            let window = app.get_webview_window("main");
            let visible = window.as_ref().and_then(|w| w.is_visible().ok());
            let detail = format!("window_ready attempt={attempt} present={} visible={}", window.is_some(), visible.map(|v| v.to_string()).unwrap_or_else(|| "unknown".into()));
            state.record_flight("post_install_launch", &detail).await;
            if visible == Some(true) {
                state.report_update_diagnostic("install_success", format!("post_install_window {detail}"), Some(env!("CARGO_PKG_VERSION").into())).await;
                return;
            }
        }
        state
            .record_flight("post_install_launch", "window_not_visible_after_retries")
            .await;
        state.report_update_diagnostic("failure", "post_install_window_not_visible_after_retries", Some(env!("CARGO_PKG_VERSION").into())).await;
        state
            .report_unexpected_error(
                "ui",
                "window_creation_failed",
                "post-install window was not visible after retries",
            )
            .await;
    });
}

async fn wait_for_installer_exit(process_id: u32) {
    #[cfg(windows)]
    {
        let _ = tokio::task::spawn_blocking(move || {
            use windows::Win32::{
                Foundation::CloseHandle,
                System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
            };

            let Ok(handle) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, process_id) })
            else {
                // The installer already exited between RunAsUser and Agent startup.
                return;
            };
            let _ = unsafe { WaitForSingleObject(handle, POST_INSTALL_PARENT_WAIT_MS) };
            let _ = unsafe { CloseHandle(handle) };
        })
        .await;
    }

    #[cfg(not(windows))]
    {
        let _ = process_id;
    }
}

async fn watch_relay_supervisor(app: AppHandle, state: Arc<AppState>) {
    let mut shutdown = state.shutdown_receiver();
    loop {
        if *shutdown.borrow() {
            break;
        }

        // This tick is observed by a native std::thread watchdog. If the Tokio
        // runtime stops scheduling altogether, that thread can relaunch the
        // Agent without depending on this executor to recover itself.
        RelaySupervisor::note_native_watchdog_tick();

        let hard_revived =
            match RelaySupervisor::hard_revive_if_unhealthy(app.clone(), state.clone()).await {
                Ok(true) => true,
                Ok(false) => false,
                Err(error) => {
                    let summary = error.to_string();
                    state
                        .record_flight("relay_error", format!("hard_revive_failed: {summary}"))
                        .await;
                    state
                        .report_unexpected_error("relay_watchdog", "hard_revive_failed", summary)
                        .await;
                    false
                }
            };

        let stale_restarted = if hard_revived {
            true
        } else {
            match RelaySupervisor::restart_if_stale(app.clone(), state.clone()).await {
                Ok(true) => {
                    state
                        .report_diagnostic(
                            "relay",
                            "watchdog_stale_restart",
                            "relay supervisor was alive but stopped making progress",
                        )
                        .await;
                    true
                }
                Ok(false) => false,
                Err(error) => {
                    let summary = error.to_string();
                    state
                        .record_flight(
                            "relay_error",
                            format!("watchdog_stale_restart_failed: {summary}"),
                        )
                        .await;
                    state
                        .report_unexpected_error("relay_watchdog", "stale_restart_failed", summary)
                        .await;
                    false
                }
            }
        };

        if !stale_restarted {
            match RelaySupervisor::restart_if_desired(app.clone(), state.clone()).await {
                Ok(true) => {
                    state.record_flight("relay", "watchdog_restart").await;
                    state
                        .log(&app, "Relay supervisor watchdog 자동 재시작")
                        .await;
                    state
                        .report_diagnostic(
                            "relay",
                            "watchdog_restart",
                            "relay supervisor task was no longer running",
                        )
                        .await;
                }
                Ok(false) => {}
                Err(error) => {
                    let summary = error.to_string();
                    state
                        .record_flight("relay_error", format!("watchdog_restart_failed: {summary}"))
                        .await;
                    state
                        .report_unexpected_error("relay_watchdog", "restart_failed", summary)
                        .await;
                }
            }
        }

        tokio::select! {
            _ = sleep(RELAY_SUPERVISOR_WATCHDOG_INTERVAL) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

fn recording_game_id(session: &serde_json::Value) -> Option<String> {
    session
        .pointer("/gameData/gameId")
        .or_else(|| session.pointer("/gameData/id"))
        .or_else(|| session.get("gameId"))
        .and_then(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .or_else(|| value.as_u64().map(|id| id.to_string()))
        })
        .filter(|value| !value.trim().is_empty() && value != "0")
}

fn recording_game_clock_ms(value: &serde_json::Value) -> i64 {
    value
        .pointer("/gameData/gameTime")
        .and_then(serde_json::Value::as_f64)
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map(|seconds| (seconds * 1000.0).round() as i64)
        .unwrap_or(0)
}

fn recording_riot_id(value: &serde_json::Value) -> Option<String> {
    let name = value
        .get("gameName")
        .or_else(|| value.get("riotIdGameName"))
        .or_else(|| value.get("displayName"))
        .and_then(serde_json::Value::as_str)?
        .trim();
    if name.is_empty() {
        return None;
    }
    let tag = value
        .get("tagLine")
        .or_else(|| value.get("riotIdTagLine"))
        .or_else(|| value.get("riotIdTagline"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    Some(match tag {
        Some(tag) if !name.contains('#') => format!("{name}#{tag}"),
        _ => name.to_owned(),
    })
}

async fn probe_recording_clock(state: &Arc<AppState>, game_id: &str) -> i64 {
    match LcuClient::live_game_request("/liveclientdata/allgamedata").await {
        Ok(value) => recording_game_clock_ms(&value),
        Err(error) => {
            state
                .report_diagnostic(
                    "recording",
                    "live_clock_probe_failed",
                    format!("game_id={game_id} error={error}"),
                )
                .await;
            0
        }
    }
}

async fn watch_game_recording(app: AppHandle, state: Arc<AppState>) {
    let mut shutdown = state.shutdown_receiver();
    let mut inactive_ticks = 0u8;
    let mut last_start_error: Option<String> = None;
    let mut last_start_failure: Option<(String, Instant)> = None;
    let mut last_clock_probe: Option<(String, Instant, i64)> = None;
    loop {
        if *shutdown.borrow() {
            break;
        }

        let enabled = state.config.read().await.auto_record_league_games && state.runtime_settings().recording_enabled && state.runtime_settings().auto_recording_enabled;
        if !enabled {
            last_start_error = None;
            last_start_failure = None;
            last_clock_probe = None;
        }
        let mut active_game: Option<(String, Option<String>, i64)> = None;
        if enabled {
            let config = state.config.read().await.clone();
            match discover_lockfile_nonblocking(&config).await {
                Ok(discovery) => {
                    if let Some(path) = discovery.path {
                        match LcuClient::from_lockfile(&path)
                            .or_else(|_| LcuClient::from_lockfile_legacy(&path))
                        {
                            Ok(client) => match client.gameflow_phase().await {
                                Ok(phase) if phase == "InProgress" => {
                                    match client.gameflow_session().await {
                                        Ok(session) => {
                                            if let Some(game_id) = recording_game_id(&session) {
                                                let needs_start = crate::recording::auto_game_id()
                                                    .as_deref()
                                                    != Some(game_id.as_str());
                                                let riot_id = if needs_start {
                                                    match client.current_summoner().await {
                                                        Ok(value) => recording_riot_id(&value),
                                                        Err(error) => {
                                                            state.report_diagnostic(
                                                                "recording", "identity_probe_failed",
                                                                format!("game_id={game_id} error={error}"),
                                                            ).await;
                                                            None
                                                        }
                                                    }
                                                } else {
                                                    None
                                                };
                                                let game_clock_offset_ms = if !needs_start {
                                                    0
                                                } else if let Some((
                                                    cached_game,
                                                    checked_at,
                                                    offset,
                                                )) = &last_clock_probe
                                                {
                                                    if cached_game == &game_id
                                                        && checked_at.elapsed()
                                                            < Duration::from_secs(60)
                                                    {
                                                        *offset
                                                    } else {
                                                        let offset =
                                                            probe_recording_clock(&state, &game_id)
                                                                .await;
                                                        last_clock_probe = Some((
                                                            game_id.clone(),
                                                            Instant::now(),
                                                            offset,
                                                        ));
                                                        offset
                                                    }
                                                } else {
                                                    let offset =
                                                        probe_recording_clock(&state, &game_id)
                                                            .await;
                                                    last_clock_probe = Some((
                                                        game_id.clone(),
                                                        Instant::now(),
                                                        offset,
                                                    ));
                                                    offset
                                                };
                                                active_game =
                                                    Some((game_id, riot_id, game_clock_offset_ms));
                                            } else {
                                                state
                                                    .report_diagnostic(
                                                        "recording",
                                                        "game_id_missing",
                                                        "phase=InProgress gameflow_session_missing_game_id",
                                                    )
                                                    .await;
                                            }
                                        }
                                        Err(error) => {
                                            state
                                                .report_diagnostic(
                                                    "recording",
                                                    "gameflow_session_failed",
                                                    error.to_string(),
                                                )
                                                .await;
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    state
                                        .report_diagnostic(
                                            "recording",
                                            "gameflow_phase_failed",
                                            error.to_string(),
                                        )
                                        .await;
                                }
                            },
                            Err(error) => {
                                state
                                    .report_diagnostic(
                                        "recording",
                                        "lcu_client_init_failed",
                                        error.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                }
                Err(error) => {
                    state
                        .report_diagnostic(
                            "recording",
                            "lockfile_discovery_failed",
                            error.to_string(),
                        )
                        .await;
                }
            }
        }

        if let Some((game_id, riot_id, game_clock_offset_ms)) = active_game {
            inactive_ticks = 0;
            let previous_game = crate::recording::auto_game_id();
            if previous_game
                .as_deref()
                .is_some_and(|previous| previous != game_id)
            {
                let old_game = previous_game.clone().unwrap_or_default();
                match tokio::task::spawn_blocking(crate::recording::stop_auto_game_recording).await
                {
                    Ok(Ok(status)) => {
                        crate::commands::recording::sync_recording_overlay_toast(&state, &status);
                        state
                            .record_flight(
                                "recording",
                                format!("auto_switch_stop game_id={old_game}"),
                            )
                            .await;
                    }
                    Ok(Err(error)) => {
                        let detail = format!("game_id={old_game} error={error}");
                        state
                            .record_flight(
                                "recording_error",
                                format!("auto_switch_stop_failed {detail}"),
                            )
                            .await;
                        state
                            .report_diagnostic("recording", "auto_switch_stop_failed", &detail)
                            .await;
                    }
                    Err(error) => {
                        let detail = format!("game_id={old_game} worker_error={error}");
                        state
                            .record_flight(
                                "recording_error",
                                format!("auto_switch_stop_worker_failed {detail}"),
                            )
                            .await;
                        state
                            .report_diagnostic(
                                "recording",
                                "auto_switch_stop_worker_failed",
                                &detail,
                            )
                            .await;
                    }
                }
            }
            if crate::recording::auto_game_id().as_deref() != Some(game_id.as_str()) {
                // Avoid attempting Media Foundation encoder initialization every
                // two seconds when the machine repeatedly rejects a codec profile.
                if last_start_failure
                    .as_ref()
                    .is_some_and(|(failed_game, failed_at)| {
                        failed_game == &game_id && failed_at.elapsed() < Duration::from_secs(60)
                    })
                {
                    tokio::select! {
                        _ = sleep(Duration::from_secs(2)) => {}
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() { break; }
                        }
                    }
                    continue;
                }
                // Serialize toggling with starting a recording. Otherwise a
                // settings change during LCU polling can start a new capture
                // *after* the disable command has already returned.
                let auto_start_guard = state.command_lock.lock().await;
                if !state.config.read().await.auto_record_league_games || !state.runtime_settings().recording_enabled || !state.runtime_settings().auto_recording_enabled {
                    drop(auto_start_guard);
                    tokio::select! {
                        _ = sleep(Duration::from_secs(2)) => {}
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() { break; }
                        }
                    }
                    continue;
                }
                let game_id_for_worker = game_id.clone();
                let profile = state.runtime_settings().into();
                let result = tokio::task::spawn_blocking(move || {
                    crate::recording::start_auto_game_recording(
                        game_id_for_worker,
                        riot_id,
                        game_clock_offset_ms,
                        profile,
                    )
                })
                .await;
                drop(auto_start_guard);
                match result {
                    Ok(Ok(status)) if status.auto_game_recording => {
                        crate::commands::recording::sync_recording_overlay_toast(&state, &status);
                        last_start_error = None;
                        last_start_failure = None;
                        state
                            .record_flight(
                                "recording",
                                format!(
                                    "auto_start game_id={game_id} path={}",
                                    status.recording_path.as_deref().unwrap_or("unknown")
                                ),
                            )
                            .await;
                        state
                            .log(&app, format!("게임 자동 녹화 시작 · {game_id}"))
                            .await;
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        last_start_failure = Some((game_id.clone(), Instant::now()));
                        if last_start_error.as_deref() != Some(error.as_str()) {
                            let detail = format!("game_id={game_id} error={error}");
                            state
                                .record_flight(
                                    "recording_error",
                                    format!("auto_start_failed {detail}"),
                                )
                                .await;
                            state
                                .report_diagnostic("recording", "auto_start_failed", &detail)
                                .await;
                            last_start_error = Some(error);
                        }
                    }
                    Err(error) => {
                        last_start_failure = Some((game_id.clone(), Instant::now()));
                        let message = format!("auto recording worker failed: {error}");
                        if last_start_error.as_deref() != Some(message.as_str()) {
                            state.record_flight("recording_error", &message).await;
                            state
                                .report_diagnostic(
                                    "recording",
                                    "auto_start_worker_failed",
                                    format!("game_id={game_id} error={error}"),
                                )
                                .await;
                            last_start_error = Some(message);
                        }
                    }
                }
            }
        } else if crate::recording::auto_game_id().is_some() {
            inactive_ticks = inactive_ticks.saturating_add(1);
            if inactive_ticks >= 3 {
                let stopped_game = crate::recording::auto_game_id();
                let result =
                    tokio::task::spawn_blocking(crate::recording::stop_auto_game_recording).await;
                match result {
                    Ok(Ok(status)) => {
                        crate::commands::recording::sync_recording_overlay_toast(&state, &status);
                        state
                            .record_flight(
                                "recording",
                                format!(
                                    "auto_stop game_id={} path={}",
                                    stopped_game.as_deref().unwrap_or("unknown"),
                                    status.recording_path.as_deref().unwrap_or("unknown")
                                ),
                            )
                            .await;
                        state.log(&app, "게임 자동 녹화 저장 완료").await;
                    }
                    Ok(Err(error)) => {
                        let detail = format!(
                            "game_id={} error={error}",
                            stopped_game.as_deref().unwrap_or("unknown")
                        );
                        state
                            .record_flight("recording_error", format!("auto_stop_failed {detail}"))
                            .await;
                        state
                            .report_diagnostic("recording", "auto_stop_failed", &detail)
                            .await;
                    }
                    Err(error) => {
                        let detail = format!(
                            "game_id={} worker_error={error}",
                            stopped_game.as_deref().unwrap_or("unknown")
                        );
                        state
                            .record_flight(
                                "recording_error",
                                format!("auto_stop_worker_failed {detail}"),
                            )
                            .await;
                        state
                            .report_diagnostic("recording", "auto_stop_worker_failed", &detail)
                            .await;
                    }
                }
                inactive_ticks = 0;
            }
        } else {
            inactive_ticks = 0;
        }

        tokio::select! {
            _ = sleep(Duration::from_secs(2)) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() { break; }
            }
        }
    }
}

async fn watch_live_control_status(state: Arc<AppState>) {
    let mut shutdown = state.shutdown_receiver();
    loop {
        if *shutdown.borrow() {
            break;
        }
        let _ = crate::commands::live::refresh_live_control_status(&state).await;
        tokio::select! {
            _ = sleep(Duration::from_secs(10)) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() { break; }
            }
        }
    }
}

async fn watch_lcu(app: AppHandle, state: Arc<AppState>) {
    let mut shutdown = state.shutdown_receiver();
    loop {
        if *shutdown.borrow() {
            break;
        }
        let next = inspect_lcu(&app, &state).await;
        state.publish(&app, AgentEvent::LcuStateChanged(next)).await;
        tokio::select! {
            _ = sleep(Duration::from_secs(4)) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        background_start_requested, installer_shutdown_requested, post_install_parent_pid,
        should_keep_running, post_update_launch_id,
    };

    #[test]
    fn user_window_close_keeps_background_services_running() {
        assert!(should_keep_running(None));
        assert!(!should_keep_running(Some(0)));
        assert!(!should_keep_running(Some(1)));
    }

    #[test]
    fn installer_shutdown_requires_the_exact_argument() {
        assert!(installer_shutdown_requested(&[
            "yummi-lcu-tauri.exe".into(),
            "--shutdown-for-install".into(),
        ]));
        assert!(!installer_shutdown_requested(&[
            "yummi-lcu-tauri.exe".into(),
            "--shutdown-for-installer".into(),
        ]));
    }

    #[test]
    fn post_install_launch_parses_only_valid_parent_pid() {
        assert_eq!(
            post_install_parent_pid(&[
                "yummi-lcu-tauri.exe".into(),
                "--post-install-launch=12345".into(),
            ]),
            Some(12345)
        );
        assert_eq!(
            post_install_parent_pid(&[
                "yummi-lcu-tauri.exe".into(),
                "--post-install-launch=0".into(),
            ]),
            None
        );
        assert_eq!(
            post_install_parent_pid(&[
                "yummi-lcu-tauri.exe".into(),
                "--post-install-launch=abc".into(),
            ]),
            None
        );
    }

    #[test]
    fn update_launch_identity_requires_valid_uuid() {
        let id = uuid::Uuid::nil();
        assert_eq!(post_update_launch_id(&[format!("--post-update-launch={id}")]), Some(id));
        assert_eq!(post_update_launch_id(&["--post-update-launch=invalid".into()]), None);
    }

    #[test]
    fn only_background_launches_start_hidden() {
        assert!(background_start_requested(&[
            "yummi-lcu-tauri.exe".into(),
            "--background".into(),
        ]));
        assert!(!background_start_requested(
            &["yummi-lcu-tauri.exe".into(),]
        ));
        assert!(!background_start_requested(&[
            "yummi-lcu-tauri.exe".into(),
            "--shutdown-for-install".into(),
        ]));
    }
}

async fn inspect_lcu(app: &AppHandle, state: &Arc<AppState>) -> LcuConnectionState {
    if !state.relay.is_running().await {
        return LcuConnectionState::ClientStopped;
    }
    let config = state.config.read().await.clone();
    let path = match discover_lockfile_nonblocking(&config).await {
        Ok(discovery) => discovery.path,
        Err(error) => {
            state
                .report_diagnostic("lcu", "lockfile_discovery_failed", &error)
                .await;
            None
        }
    };
    let Some(path) = path else {
        state.set_lcu_lockfile_path(None);
        return match LcuClient::probe_live_game().await {
            Ok(()) => LcuConnectionState::LoggedIn,
            Err(error) => {
                // No lockfile and no live game is normal when League is closed.
                // Retain the first failure on transition from an active state.
                if state.lcu_state().await != LcuConnectionState::ClientStopped {
                    state
                        .report_diagnostic("lcu", "live_client_probe_failed", error.to_string())
                        .await;
                }
                LcuConnectionState::ClientStopped
            }
        };
    };

    state.set_lcu_lockfile_path(Some(path.clone()));
    let current = state.lcu_state().await;
    if matches!(
        current,
        LcuConnectionState::ClientStopped | LcuConnectionState::Error
    ) {
        state
            .publish(
                app,
                AgentEvent::LcuStateChanged(LcuConnectionState::LockfileFound),
            )
            .await;
        state
            .publish(
                app,
                AgentEvent::LcuStateChanged(LcuConnectionState::Connecting),
            )
            .await;
    }

    let client = match LcuClient::from_lockfile(&path) {
        Ok(client) => client,
        Err(strict_error) => match LcuClient::from_lockfile_legacy(&path) {
            Ok(client) => {
                state
                    .report_diagnostic(
                        "lcu",
                        "lockfile_legacy_fallback",
                        format!("strict={strict_error}"),
                    )
                    .await;
                client
            }
            Err(legacy_error) => {
                state
                    .report_diagnostic(
                        "lcu",
                        "lockfile_auth_failed",
                        format!("strict={strict_error}; legacy={legacy_error}"),
                    )
                    .await;
                return LcuConnectionState::Error;
            }
        },
    };
    if current != LcuConnectionState::LoggedIn {
        state
            .publish(
                app,
                AgentEvent::LcuStateChanged(LcuConnectionState::Connected),
            )
            .await;
    }
    match client.probe_logged_in().await {
        Ok(()) => LcuConnectionState::LoggedIn,
        Err(auth_error) => match LcuClient::probe_live_game().await {
            Ok(()) => {
                state
                    .report_diagnostic(
                        "lcu",
                        "authenticated_via_live_client",
                        format!("lcu_auth={auth_error}"),
                    )
                    .await;
                LcuConnectionState::LoggedIn
            }
            Err(live_error) => {
                state
                    .report_diagnostic(
                        "lcu",
                        "authentication_failed",
                        format!("lcu_auth={auth_error}; live_client={live_error}"),
                    )
                    .await;
                LcuConnectionState::Error
            }
        },
    }
}

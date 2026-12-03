use std::sync::Arc;

use tauri::{AppHandle, State};

use crate::{
    config::Config, platform::sync_windows_startup, relay::supervisor::RelaySupervisor,
    state::AppState,
};

#[tauri::command]
pub(crate) async fn load_config(state: State<'_, Arc<AppState>>) -> Result<Config, String> {
    Ok(state.config.read().await.clone())
}

#[tauri::command]
pub(crate) async fn save_config(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    mut config: Config,
) -> Result<(), String> {
    // Keep the agent alive after login; the UI is a tray-only background app.
    config.run_at_windows_startup = true;
    config.normalize();
    if let Err(error) = config.validate() {
        let summary = error.to_string();
        state
            .record_flight("config_error", format!("validation_failed: {summary}"))
            .await;
        state
            .report_diagnostic("command", "config_validation_failed", &summary)
            .await;
        state.log(&app, format!("설정 검증 실패: {summary}")).await;
        return Err(summary);
    }
    if let Err(error) = sync_windows_startup(config.run_at_windows_startup) {
        let summary = error.to_string();
        state
            .record_flight(
                "windows_startup",
                format!("registration_failed_during_save: {summary}"),
            )
            .await;
        state
            .report_diagnostic("command", "config_startup_registration_failed", &summary)
            .await;
        state
            .log(
                &app,
                format!("설정 저장 중 Windows 자동 시작 등록 실패: {summary}"),
            )
            .await;
        state
            .report_unexpected_error("config", "windows_startup_registration_failed", &summary)
            .await;
        return Err(summary);
    }
    if let Err(error) = config.save() {
        let summary = error.to_string();
        state
            .record_flight("config_error", format!("save_failed: {summary}"))
            .await;
        state
            .report_diagnostic("command", "config_save_failed", &summary)
            .await;
        state
            .log(&app, format!("설정 파일 저장 실패: {summary}"))
            .await;
        state
            .report_unexpected_error("config", "save_failed", &summary)
            .await;
        return Err(summary);
    }

    let previous_channel = state.config.read().await.update_channel.clone();
    if previous_channel != config.update_channel {
        state.record_flight("update_policy", format!("channel_changed from={} to={}", previous_channel, config.update_channel)).await;
    }
    state.record_flight("config", "saved").await;
    let relay_url_changed =
        state.config.read().await.relay_public_base_url != config.relay_public_base_url;
    let relay_was_running = state.relay.is_running().await;
    state.update_config(config).await;
    state.emit(&app).await;

    if relay_url_changed && relay_was_running {
        if let Err(error) = RelaySupervisor::restart(app.clone(), state.inner().clone()).await {
            let summary = error.to_string();
            state
                .record_flight(
                    "relay_error",
                    format!("restart_after_config_failed: {summary}"),
                )
                .await;
            state
                .log(&app, format!("설정 변경 후 Relay 재시작 실패: {summary}"))
                .await;
            state
                .report_unexpected_error("relay", "restart_after_config_failed", &summary)
                .await;
            return Err(summary);
        }
        state
            .record_flight("relay", "restarted_after_config_change")
            .await;
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn set_auto_record_league_games(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> Result<(), String> {
    let _guard = state.command_lock.lock().await;
    if enabled && (!state.runtime_settings().recording_enabled || !state.runtime_settings().auto_recording_enabled) {
        return Err("자동 녹화 기능이 비활성화되었습니다.".into());
    }
    let mut config = state.config.read().await.clone();
    if config.auto_record_league_games == enabled {
        return Ok(());
    }
    config.auto_record_league_games = enabled;
    if let Err(error) = config.save() {
        let detail = format!("auto_record_setting_save_failed enabled={enabled} error={error}");
        state.record_flight("recording_error", &detail).await;
        state
            .report_diagnostic("recording", "auto_record_setting_save_failed", &detail)
            .await;
        return Err(error.to_string());
    }
    state.update_config(config).await;
    state
        .record_flight(
            "recording",
            format!("auto_record_setting enabled={enabled}"),
        )
        .await;
    state
        .report_diagnostic(
            "recording",
            "auto_record_setting_changed",
            format!("enabled={enabled}"),
        )
        .await;
    state.emit(&app).await;
    if !enabled && crate::recording::auto_game_id().is_some() {
        match tokio::task::spawn_blocking(crate::recording::stop_auto_game_recording).await {
            Ok(Ok(status)) => {
                crate::commands::recording::sync_recording_overlay_toast(state.inner(), &status);
                state
                    .record_flight(
                        "recording",
                        format!(
                            "auto_record_disabled_stopped file_present={}",
                            status.recording_path.is_some()
                        ),
                    )
                    .await;
            }
            Ok(Err(error)) => {
                state
                    .report_diagnostic("recording", "auto_record_disable_stop_failed", &error)
                    .await;
                return Err(format!(
                    "자동 녹화 설정은 꺼졌지만 진행 중인 녹화 종료에 실패했습니다: {error}"
                ));
            }
            Err(error) => {
                state
                    .report_diagnostic(
                        "recording",
                        "auto_record_disable_worker_failed",
                        error.to_string(),
                    )
                    .await;
                return Err(format!(
                    "자동 녹화 설정은 꺼졌지만 종료 작업이 실패했습니다: {error}"
                ));
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn set_window_glide_strength(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    strength: Option<f64>,
) -> Result<(), String> {
    let _guard = state.command_lock.lock().await;
    let mut config = state.config.read().await.clone();
    config.window_glide_strength = strength;
    config.normalize();
    if let Err(error) = config.validate() {
        return Err(error.to_string());
    }
    config.save().map_err(|error| error.to_string())?;
    state.update_config(config).await;
    state
        .record_flight(
            "window_glide",
            match strength {
                None => "strength=inf".to_string(),
                Some(value) => format!("strength={value:.3}"),
            },
        )
        .await;
    state.emit(&app).await;
    Ok(())
}

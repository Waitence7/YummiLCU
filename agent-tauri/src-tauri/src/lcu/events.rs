use futures_util::SinkExt;
use reqwest::Method;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout, Duration, Instant};
use tokio_tungstenite::{
    connect_async_tls_with_config,
    tungstenite::{
        client::IntoClientRequest,
        http::{header::AUTHORIZATION, HeaderValue},
        protocol::WebSocketConfig,
        Message,
    },
    Connector,
};
use uuid::Uuid;

use crate::{config::Config, error::AgentError, state::AppState};

use super::{
    collect_replay_bundle, collect_replay_file, find_existing_replay_path, LcuClient, LcuIdentity,
    LockfileDiscovery, RoflMatchHint,
};

const GAMEFLOW_PHASE: &str = "/lol-gameflow/v1/gameflow-phase";
const READY_CHECK: &str = "/lol-matchmaking/v1/ready-check";
const CHAMP_SELECT: &str = "/lol-champ-select/v1/session";
const LOBBY: &str = "/lol-lobby/v2/lobby";
const EOG_STATS: &str = "/lol-end-of-game/v1/eog-stats-block";
const GAMEFLOW_SESSION: &str = "/lol-gameflow/v1/session";
const LIVE_GAME_DATA: &str = "/liveclientdata/allgamedata";
const LIVE_GAME_EVENTS: &str = "/liveclientdata/eventdata";
const LCU_SOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const LCU_SOCKET_RETRY_DELAY: Duration = Duration::from_secs(5);
const LIVE_GAME_POLL_INTERVAL: Duration = Duration::from_secs(1);
const LIVE_GAME_HEARTBEAT_MS: u64 = 10_000;
const LIVE_GAME_PAUSE_CONFIRM: Duration = Duration::from_secs(3);
const LIVE_GAME_PAUSE_MAX_SAMPLE_GAP: Duration = Duration::from_secs(4);
const GAMEFLOW_SNAPSHOT_INTERVAL: Duration = Duration::from_secs(8);
const LOCKFILE_DISCOVERY_INTERVAL: Duration = Duration::from_secs(5);
const RECENT_MATCH_VERIFICATION_TIMEOUT: Duration = Duration::from_secs(3);
// The end-of-game stats block can transiently return 404 during the phase
// transition. Probe more frequently at first, then back off to bound LCU load.
const EOG_RECOVERY_EARLY_RETRY_INTERVAL: Duration = Duration::from_secs(2);
const EOG_RECOVERY_EARLY_WINDOW: Duration = Duration::from_secs(20);
const EOG_RECOVERY_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const EOG_POSTGAME_RECOVERY_GRACE: Duration = Duration::from_secs(90);
const ROFL_RECOVERY_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const ROFL_DOWNLOAD_COMPONENT_TYPE: &str = "replay-button_end-of-game";
const ROFL_POSTGAME_RECOVERY_GRACE: Duration = Duration::from_secs(300);
const ROFL_PARSE_TIMEOUT: Duration = Duration::from_secs(25);
const LIVE_GAME_PARTICIPANT_COUNT: usize = 10;
const MAX_LCU_EVENT_MESSAGE_BYTES: usize = 1024 * 1024;

#[derive(Default)]
pub(crate) struct LcuEventPoller {
    gameflow: Option<String>,
    last_gameflow_emit: Option<Instant>,
    ready_check: Option<String>,
    online_presence_shared: bool,
    last_online_presence: Option<Instant>,
    champ_select: Option<String>,
    party: Option<String>,
    participant: Option<String>,
    live_game: Option<String>,
    live_game_state: Option<Value>,
    live_clock: LiveGameClock,
    live_stream_id: Option<String>,
    live_seq: u64,
    live_respawn_samples: HashMap<String, u8>,
    last_live_game_poll: Option<Instant>,
    // None keeps legacy agents compatible until Relay sends the first control message.
    live_game_polling: Option<bool>,
    live_game_delta_enabled: bool,
    // Complete 10-player result has been collected, so EOG polling can stop.
    eog_sent: bool,
    // One result hint may be forwarded once, but must not stop full EOG polling.
    eog_partial_sent: bool,
    last_eog_attempt: Option<Instant>,
    eog_recovery_started_at: Option<Instant>,
    eog_attempt_count: u32,
    eog_expected_game_id: Option<String>,
    rofl_match_hint: Option<RoflMatchHint>,
    rofl_preflight_requested_game_id: Option<String>,
    rofl_preflight_resolved_game_id: Option<String>,
    rofl_upload_authorized_game_id: Option<String>,
    rofl_sent_game_id: Option<String>,
    rofl_file_ready_game_id: Option<String>,
    rofl_recovery_started_at: Option<Instant>,
    last_rofl_attempt: Option<Instant>,
    rofl_attempt_count: u32,
    rofl_download_requested_game_id: Option<String>,
    rofl_auto_download_owned_game_id: Option<String>,
    diagnostics: Vec<String>,
    last_lockfile_diagnostics: Vec<String>,
    cached_lockfile_discovery: Option<LockfileDiscovery>,
    last_lockfile_discovery: Option<Instant>,
    lockfile_discovery_slow: bool,
    lockfile_available: Option<bool>,
    lcu_available: Option<bool>,
    live_client_available: Option<bool>,
    live_observer_unverified: bool,
    last_watch_unknown_alert: Option<Instant>,
    live_events_available: Option<bool>,
    live_game_id: Option<String>,
    authoritative_game_id: Option<String>,
    custom_game_id: Option<String>,
    // Unsubscribed custom matches only need one complete roster per game.
    custom_discovery_sampled_game_id: Option<String>,
    custom_active_riot_id: Option<String>,
    connection_identity: Option<LcuIdentity>,
    connection_generation: u64,
    schema_warnings: HashSet<&'static str>,
}

impl LcuEventPoller {
    async fn live_replay_watch_phase(&mut self, config: &Config) -> Option<String> {
        let discovery = if let Some(discovery) = self.cached_lockfile_discovery.clone() {
            discovery
        } else {
            let discovery = discover_lockfile_nonblocking(config).await.ok()?;
            self.cached_lockfile_discovery = Some(discovery.clone());
            discovery
        };
        let path = discovery.path?;
        let client = LcuClient::from_lockfile(&path)
            .or_else(|_| LcuClient::from_lockfile_legacy(&path))
            .ok()?;
        client.gameflow_watch_phase().await.ok().flatten()
    }

    fn clear_eog_recovery(&mut self) {
        self.eog_partial_sent = false;
        self.last_eog_attempt = None;
        self.eog_recovery_started_at = None;
        self.eog_attempt_count = 0;
        self.eog_expected_game_id = None;
    }

    fn reset_lcu_snapshot(&mut self) {
        // A League Client restart changes its lockfile PID/port, but the Agent
        // remains alive. Preserve an unfinished EOG recovery across that
        // connection generation so a transient eog-stats 404 can be retried
        // after the client reconnects. Never carry an expired or unidentified
        // recovery over to an unrelated match.
        let pending_eog = match (
            self.eog_recovery_started_at,
            self.eog_expected_game_id.as_deref(),
        ) {
            (Some(started), Some(game_id))
                if !self.eog_sent
                    && game_id != "0"
                    && started.elapsed() <= EOG_POSTGAME_RECOVERY_GRACE =>
            {
                Some((
                    started,
                    self.last_eog_attempt,
                    self.eog_attempt_count,
                    self.eog_partial_sent,
                    game_id.to_owned(),
                ))
            }
            _ => None,
        };
        self.gameflow = None;
        self.last_gameflow_emit = None;
        self.ready_check = None;
        self.last_online_presence = None;
        self.champ_select = None;
        self.party = None;
        self.participant = None;
        self.live_respawn_samples.clear();
        self.eog_sent = false;
        self.clear_eog_recovery();
        if let Some((started, last_attempt, attempts, partial_sent, game_id)) = pending_eog {
            self.eog_recovery_started_at = Some(started);
            self.last_eog_attempt = last_attempt;
            self.eog_attempt_count = attempts;
            self.eog_partial_sent = partial_sent;
            self.eog_expected_game_id = Some(game_id.clone());
            self.diagnostic(format!(
                "LCU 연결 전환 중 EOG 복구 상태 유지: game_id={game_id} attempts={attempts}"
            ));
        }
        self.authoritative_game_id = None;
        self.custom_game_id = None;
        self.custom_active_riot_id = None;
        self.rofl_match_hint = None;
        self.rofl_preflight_requested_game_id = None;
        self.rofl_preflight_resolved_game_id = None;
        self.rofl_upload_authorized_game_id = None;
        self.rofl_sent_game_id = None;
        self.rofl_file_ready_game_id = None;
        self.rofl_recovery_started_at = None;
        self.last_rofl_attempt = None;
        self.rofl_attempt_count = 0;
        self.rofl_download_requested_game_id = None;
        self.rofl_auto_download_owned_game_id = None;
        self.lcu_available = None;
        self.live_events_available = None;
        self.schema_warnings.clear();
    }

    fn observe_connection(&mut self, identity: LcuIdentity) {
        if self.connection_identity == Some(identity) {
            return;
        }
        self.connection_generation = self.connection_generation.wrapping_add(1);
        self.connection_identity = Some(identity);
        self.reset_lcu_snapshot();
        self.diagnostic(format!(
            "LCU 연결 세대 #{} 시작: pid={}, port={}",
            self.connection_generation, identity.process_id, identity.port
        ));
    }

    fn observe_disconnected(&mut self) {
        if self.connection_identity.take().is_none() {
            return;
        }
        self.connection_generation = self.connection_generation.wrapping_add(1);
        self.reset_lcu_snapshot();
        self.diagnostic(format!(
            "LCU 연결 세대 #{} 종료 — 다음 연결은 새 상태로 초기화",
            self.connection_generation
        ));
    }

    fn mark_lcu_unavailable(
        &mut self,
        events: &mut Vec<(&'static str, Value)>,
        disconnected: bool,
    ) {
        if self.online_presence_shared {
            self.online_presence_shared = false;
            self.last_online_presence = None;
            events.push(("league_presence_update", json!({"online": false})));
        }
        let was_available = self.lcu_available == Some(true);
        if disconnected {
            self.observe_disconnected();
        }
        self.lcu_available = Some(false);
        if !was_available {
            return;
        }
        let status = json!({
            "status": "waiting",
            "phase": "None",
            "game_started_at_ms": Value::Null,
            "lcu_ready": false,
            "agent_online": true
        });
        push_changed(
            &mut self.participant,
            fingerprint(&status),
            "participant_status_update",
            status,
            events,
        );
    }

    pub(crate) fn set_live_game_polling(&mut self, enabled: bool) {
        if self.live_game_polling != Some(enabled) {
            self.live_game_polling = Some(enabled);
            self.last_live_game_poll = None;
            if !enabled {
                self.live_game = None;
                self.live_game_state = None;
                self.live_clock = LiveGameClock::default();
                self.live_stream_id = None;
                self.live_seq = 0;
                self.live_game_id = None;
                self.live_respawn_samples.clear();
            }
        }
    }

    pub(crate) fn force_live_game_resync(&mut self) {
        self.live_game = None;
        self.live_game_state = None;
        self.live_clock = LiveGameClock::default();
        self.live_stream_id = None;
        self.live_seq = 0;
        // On a Relay restart the initial one-shot frame may have been lost.
        // Re-arm it only on explicit resync or a new authenticated session.
        self.custom_discovery_sampled_game_id = None;
        self.live_respawn_samples.clear();
        self.last_live_game_poll = None;
    }

    pub(crate) fn set_live_game_delta_enabled(&mut self, enabled: bool) {
        if self.live_game_delta_enabled != enabled {
            self.live_game_delta_enabled = enabled;
            self.force_live_game_resync();
        }
    }

    pub(crate) fn set_rofl_upload_decision(&mut self, game_id: &str, needed: bool) {
        let current_game_id = self
            .rofl_match_hint
            .as_ref()
            .map(|hint| hint.game_id.as_str());
        if current_game_id != Some(game_id) {
            self.diagnostic(format!(
                "ROFL 선확인 결과 무시 — 현재 게임과 불일치: game_id={game_id} current={}",
                current_game_id.unwrap_or("none")
            ));
            return;
        }

        self.rofl_preflight_resolved_game_id = Some(game_id.to_owned());
        if needed {
            self.rofl_upload_authorized_game_id = Some(game_id.to_owned());
            self.diagnostic(format!(
                "ROFL 업로드 필요 확인 완료 — 다운로드 허용: game_id={game_id}"
            ));
            return;
        }

        self.rofl_match_hint = None;
        self.rofl_preflight_requested_game_id = None;
        self.rofl_upload_authorized_game_id = None;
        self.rofl_file_ready_game_id = None;
        self.rofl_recovery_started_at = None;
        self.last_rofl_attempt = None;
        self.rofl_attempt_count = 0;
        self.rofl_download_requested_game_id = None;
        self.rofl_auto_download_owned_game_id = None;
        self.diagnostic(format!(
            "ROFL 업로드 불필요 확인 완료 — 다운로드 생략: game_id={game_id}"
        ));
    }

    pub(crate) fn retry_rofl_upload_check(&mut self, game_id: &str) {
        if self
            .rofl_match_hint
            .as_ref()
            .is_some_and(|hint| hint.game_id == game_id)
            && self.rofl_upload_authorized_game_id.as_deref() != Some(game_id)
        {
            self.rofl_preflight_requested_game_id = None;
            self.diagnostic(format!(
                "ROFL 업로드 필요 여부 재확인 예약: game_id={game_id}"
            ));
        }
    }

    fn diagnostic(&mut self, message: impl Into<String>) {
        self.diagnostics.push(message.into());
        if self.diagnostics.len() > 64 {
            self.diagnostics.remove(0);
        }
    }

    fn observe_schema(&mut self, endpoint: &'static str, healthy: bool) {
        if healthy {
            if self.schema_warnings.remove(endpoint) {
                self.diagnostic(format!("LCU schema canary 복구: {endpoint}"));
            }
        } else if self.schema_warnings.insert(endpoint) {
            self.diagnostic(format!("LCU schema canary 변경 감지: {endpoint}"));
        }
    }

    pub(crate) fn take_diagnostics(&mut self) -> Vec<String> {
        std::mem::take(&mut self.diagnostics)
    }

    pub(crate) async fn watch_socket(
        state: Arc<AppState>,
        config: Config,
        changed: mpsc::Sender<()>,
        mut stop: watch::Receiver<bool>,
    ) {
        loop {
            if *stop.borrow() {
                return;
            }
            let discovery = match discover_lockfile_nonblocking(&config).await {
                Ok(discovery) => discovery,
                Err(error) => {
                    state
                        .report_diagnostic("lcu_socket", "lockfile_discovery_failed", &error)
                        .await;
                    if !wait_for_socket_retry(&mut stop).await {
                        return;
                    }
                    continue;
                }
            };
            let Some(path) = discovery.path else {
                if !wait_for_socket_retry(&mut stop).await {
                    return;
                }
                continue;
            };
            let client = match LcuClient::from_lockfile(&path)
                .or_else(|_| LcuClient::from_lockfile_legacy(&path))
            {
                Ok(client) => client,
                Err(error) => {
                    state
                        .report_diagnostic(
                            "lcu_socket",
                            "client_from_lockfile_failed",
                            error.to_string(),
                        )
                        .await;
                    if !wait_for_socket_retry(&mut stop).await {
                        return;
                    }
                    continue;
                }
            };
            let (port, password) = client.event_connection();
            let mut request = match format!("wss://127.0.0.1:{port}").into_client_request() {
                Ok(request) => request,
                Err(error) => {
                    state
                        .report_diagnostic("lcu_socket", "request_build_failed", error.to_string())
                        .await;
                    if !wait_for_socket_retry(&mut stop).await {
                        return;
                    }
                    continue;
                }
            };
            let mut credentials = format!("riot:{password}");
            let mut token = base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                credentials.as_bytes(),
            );
            let header: Result<HeaderValue, _> = format!("Basic {token}").parse();
            // Both values are ASCII, so NUL replacement keeps each String valid before drop.
            unsafe {
                credentials.as_bytes_mut().fill(0);
                token.as_bytes_mut().fill(0);
            }
            drop(client);
            let header = match header {
                Ok(header) => header,
                Err(error) => {
                    state
                        .report_diagnostic(
                            "lcu_socket",
                            "authorization_header_failed",
                            error.to_string(),
                        )
                        .await;
                    if !wait_for_socket_retry(&mut stop).await {
                        return;
                    }
                    continue;
                }
            };
            request.headers_mut().insert(AUTHORIZATION, header);
            let mut builder = native_tls::TlsConnector::builder();
            // Riot's local LCU certificate is self-signed. Host and process identity
            // are constrained separately before these credentials are used.
            builder.danger_accept_invalid_certs(true);
            let tls = match builder.build() {
                Ok(tls) => tls,
                Err(error) => {
                    state
                        .report_diagnostic("lcu_socket", "tls_build_failed", error.to_string())
                        .await;
                    if !wait_for_socket_retry(&mut stop).await {
                        return;
                    }
                    continue;
                }
            };
            let connected = connect_async_tls_with_config(
                request,
                Some(
                    WebSocketConfig::default()
                        .max_message_size(Some(MAX_LCU_EVENT_MESSAGE_BYTES))
                        .max_frame_size(Some(MAX_LCU_EVENT_MESSAGE_BYTES)),
                ),
                false,
                Some(Connector::NativeTls(tls)),
            );
            let mut socket = match timeout(LCU_SOCKET_CONNECT_TIMEOUT, connected).await {
                Ok(Ok((socket, _))) => socket,
                Ok(Err(error)) => {
                    state
                        .report_diagnostic("lcu_socket", "connect_failed", error.to_string())
                        .await;
                    if !wait_for_socket_retry(&mut stop).await {
                        return;
                    }
                    continue;
                }
                Err(error) => {
                    state
                        .report_diagnostic("lcu_socket", "connect_timeout", error.to_string())
                        .await;
                    if !wait_for_socket_retry(&mut stop).await {
                        return;
                    }
                    continue;
                }
            };
            if let Err(error) = socket
                .send(Message::Text("[5,\"OnJsonApiEvent\"]".into()))
                .await
            {
                state
                    .report_diagnostic("lcu_socket", "subscribe_failed", error.to_string())
                    .await;
                if !wait_for_socket_retry(&mut stop).await {
                    return;
                }
                continue;
            }
            loop {
                tokio::select! {
                    changed_stop = stop.changed() => { if changed_stop.is_err() || *stop.borrow() { return; } }
                    message = futures_util::StreamExt::next(&mut socket) => match message {
                        Some(Ok(Message::Text(text))) if is_lcu_event(text.as_str()) => {
                            if changed.is_closed() { return; }
                            let _ = changed.try_send(());
                        }
                        Some(Err(error)) => {
                            state
                                .report_diagnostic(
                                    "lcu_socket",
                                    "stream_failed",
                                    error.to_string(),
                                )
                                .await;
                            break;
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        _ => {}
                    }
                }
            }
            if !wait_for_socket_retry(&mut stop).await {
                return;
            }
        }
    }

    async fn poll_pending_rofl(&mut self, client: &LcuClient, events: &mut Vec<(&'static str, Value)>) {
        if let Some(hint) = self.rofl_match_hint.clone() {
            if self.rofl_sent_game_id.as_deref() != Some(hint.game_id.as_str()) {
                if self.rofl_upload_authorized_game_id.as_deref() != Some(hint.game_id.as_str()) {
                    if self.rofl_preflight_requested_game_id.as_deref()
                        != Some(hint.game_id.as_str())
                    {
                        self.rofl_preflight_requested_game_id = Some(hint.game_id.clone());
                        events.push((
                            "match_rofl_candidate",
                            json!({"gameId": hint.game_id.clone()}),
                        ));
                        self.diagnostic(format!(
                            "ROFL 서버 필요 여부 확인 요청: game_id={}",
                            hint.game_id
                        ));
                    }
                } else {
                    if self.rofl_download_requested_game_id.as_deref()
                        != Some(hint.game_id.as_str())
                    {
                        let precheck_hint = hint.clone();
                        let preexisting = timeout(
                            ROFL_PARSE_TIMEOUT,
                            tokio::task::spawn_blocking(move || {
                                find_existing_replay_path(&precheck_hint)
                            }),
                        )
                        .await;

                        let mut safe_auto_delete = false;
                        let should_request_download = match preexisting {
                            Ok(Ok(Ok(Some(path)))) => {
                                self.rofl_download_requested_game_id = Some(hint.game_id.clone());
                                self.rofl_auto_download_owned_game_id = None;
                                self.diagnostic(format!(
                                "기존 ROFL 감지 — 사용자 파일 보호, 자동 다운로드/삭제 생략: game_id={} file={}",
                                hint.game_id,
                                path.file_name()
                                    .and_then(|value| value.to_str())
                                    .unwrap_or("replay.rofl")
                            ));
                                false
                            }
                            Ok(Ok(Ok(None))) => {
                                safe_auto_delete = true;
                                true
                            }
                            Ok(Ok(Err(error))) => {
                                self.diagnostic(format!(
                                "ROFL 기존 파일 확인 실패 — 자동 삭제 비활성 상태로 다운로드 계속: game_id={} error={error}",
                                hint.game_id
                            ));
                                true
                            }
                            Ok(Err(error)) => {
                                self.diagnostic(format!(
                                "ROFL 기존 파일 확인 worker 실패 — 자동 삭제 비활성 상태로 다운로드 계속: game_id={} error={error}",
                                hint.game_id
                            ));
                                true
                            }
                            Err(_) => {
                                self.diagnostic(format!(
                                "ROFL 기존 파일 확인 시간 초과 — 자동 삭제 비활성 상태로 다운로드 계속: game_id={}",
                                hint.game_id
                            ));
                                true
                            }
                        };

                        if should_request_download {
                            let endpoint =
                                format!("/lol-replays/v1/rofls/{}/download/graceful", hint.game_id);
                            let context_data = json!({
                                "componentType": ROFL_DOWNLOAD_COMPONENT_TYPE,
                            });
                            match client
                            .request(Method::POST, &endpoint, Some(context_data))
                            .await
                        {
                            Ok(_) => {
                                self.rofl_download_requested_game_id = Some(hint.game_id.clone());
                                self.rofl_auto_download_owned_game_id =
                                    safe_auto_delete.then(|| hint.game_id.clone());
                                self.diagnostic(format!(
                                    "LCU ROFL 다운로드 요청 완료: game_id={} auto_cleanup={}",
                                    hint.game_id,
                                    if safe_auto_delete { "eligible" } else { "disabled" }
                                ));
                            }
                            Err(error) => self.diagnostic(format!(
                                "LCU ROFL 다운로드 요청 실패(다음 poll에서 재시도): game_id={} error={error}",
                                hint.game_id
                            )),
                        }
                        }
                    }

                    let should_attempt_rofl = self
                        .last_rofl_attempt
                        .is_none_or(|last| last.elapsed() >= ROFL_RECOVERY_RETRY_INTERVAL);
                    if should_attempt_rofl {
                        self.last_rofl_attempt = Some(Instant::now());
                        self.rofl_attempt_count = self.rofl_attempt_count.saturating_add(1);
                        let attempt = self.rofl_attempt_count;
                        let game_id = hint.game_id.clone();

                        if self.rofl_file_ready_game_id.as_deref() != Some(game_id.as_str()) {
                            let worker_hint = hint.clone();
                            let discovered = timeout(
                                ROFL_PARSE_TIMEOUT,
                                tokio::task::spawn_blocking(move || {
                                    collect_replay_file(&worker_hint)
                                }),
                            )
                            .await;
                            match discovered {
                                Ok(Ok(Ok(Some(file)))) => {
                                    let file_name = file
                                        .path
                                        .file_name()
                                        .and_then(|value| value.to_str())
                                        .unwrap_or("replay.rofl")
                                        .to_owned();
                                    let file_path = file.path.to_string_lossy().into_owned();
                                    if let Err(error) =
                                        crate::recording::link_rofl(&game_id, &file_path)
                                    {
                                        crate::diagnostics::write_bootstrap_error(&format!(
                                            "recording_rofl_link_failed game_id={game_id} error={error}"
                                        ));
                                    }
                                    let delete_after_upload =
                                        self.rofl_auto_download_owned_game_id.as_deref()
                                            == Some(game_id.as_str())
                                            && file.modified_at_ms.is_some();
                                    events.push((
                                        "match_rofl_file_ready",
                                        json!({
                                            "gameId": game_id,
                                            "path": file_path,
                                            "fileName": file_name,
                                            "fileSize": file.size,
                                            "fileModifiedAtMs": file.modified_at_ms,
                                            "deleteAfterUpload": delete_after_upload,
                                        }),
                                    ));
                                    self.rofl_file_ready_game_id = Some(game_id.clone());
                                    self.diagnostic(format!(
                                    "ROFL 원본 준비 완료, 웹 업로드 시작: game_id={game_id} file_bytes={} attempts={attempt}",
                                    file.size
                                ));
                                }
                                Ok(Ok(Ok(None))) => {
                                    if attempt == 1 || attempt % 4 == 0 {
                                        self.diagnostic(format!(
                                        "ROFL 다운로드 파일 대기 중: game_id={game_id} attempt={attempt}"
                                    ));
                                    }
                                }
                                Ok(Ok(Err(error))) => {
                                    self.diagnostic(format!(
                                    "ROFL 파일 아직 준비되지 않음: game_id={game_id} attempt={attempt} error={error}"
                                ));
                                }
                                Ok(Err(error)) => {
                                    self.diagnostic(format!(
                                    "ROFL 파일 탐색 worker 실패: game_id={game_id} attempt={attempt} error={error}"
                                ));
                                }
                                Err(_) => {
                                    self.diagnostic(format!(
                                    "ROFL 파일 탐색 시간 초과: game_id={game_id} attempt={attempt}"
                                ));
                                }
                            }
                        } else {
                            // The original file has already been handed to the upload task.
                            // Agent-side semantic extraction is intentionally secondary so it
                            // cannot delay the browser's richer ROFL analysis pipeline.
                            let worker_hint = hint.clone();
                            let parsed = timeout(
                                ROFL_PARSE_TIMEOUT,
                                tokio::task::spawn_blocking(move || {
                                    collect_replay_bundle(&worker_hint)
                                }),
                            )
                            .await;
                            match parsed {
                            Ok(Ok(Ok(Some(bundle)))) if !bundle.events.is_empty() => {
                                let event_count = bundle.events.len();
                                for payload in bundle.events {
                                    events.push(("match_rofl", payload));
                                }
                                self.rofl_sent_game_id = Some(game_id.clone());
                                self.diagnostic(format!(
                                    "ROFL Agent 부가 분석 완료: game_id={game_id} events={event_count} attempts={attempt}"
                                ));
                            }
                            Ok(Ok(Ok(Some(_)))) => self.diagnostic(format!(
                                "ROFL Agent 부가 분석 결과가 비어 있음: game_id={game_id} attempt={attempt}"
                            )),
                            Ok(Ok(Ok(None))) => self.diagnostic(format!(
                                "ROFL Agent 부가 분석 중 파일 재탐색 실패: game_id={game_id} attempt={attempt}"
                            )),
                            Ok(Ok(Err(error))) => self.diagnostic(format!(
                                "ROFL Agent 부가 분석 실패: game_id={game_id} attempt={attempt} error={error}"
                            )),
                            Ok(Err(error)) => self.diagnostic(format!(
                                "ROFL Agent 부가 분석 worker 실패: game_id={game_id} attempt={attempt} error={error}"
                            )),
                            Err(_) => self.diagnostic(format!(
                                "ROFL Agent 부가 분석 시간 초과: game_id={game_id} attempt={attempt}"
                            )),
                        }
                        }
                    }
                }

                if self
                    .rofl_recovery_started_at
                    .is_some_and(|started| started.elapsed() > ROFL_POSTGAME_RECOVERY_GRACE)
                    && self.rofl_sent_game_id.as_deref() != Some(hint.game_id.as_str())
                {
                    self.diagnostic(format!(
                        "ROFL 수집 시간 초과: game_id={} attempts={} grace_sec={}",
                        hint.game_id,
                        self.rofl_attempt_count,
                        ROFL_POSTGAME_RECOVERY_GRACE.as_secs()
                    ));
                    self.rofl_match_hint = None;
                    self.rofl_preflight_requested_game_id = None;
                    self.rofl_upload_authorized_game_id = None;
                    self.rofl_file_ready_game_id = None;
                    self.rofl_download_requested_game_id = None;
                    self.rofl_auto_download_owned_game_id = None;
                    self.rofl_recovery_started_at = None;
                    self.last_rofl_attempt = None;
                    self.rofl_attempt_count = 0;
                }
            }
        }

    }

    fn report_watch_unknown(&mut self, stage: &'static str, phase: Option<&str>, events: &mut Vec<(&'static str, Value)>) {
        if phase.is_some_and(replay_watch_phase_is_active) || live_spectator_watch_confirmed(phase) {
            return;
        }
        if self.last_watch_unknown_alert.is_some_and(|last| last.elapsed() < Duration::from_secs(60)) {
            return;
        }
        self.last_watch_unknown_alert = Some(Instant::now());
        events.push(("spectator_watch_unknown", json!({
            "stage": stage,
            "reason": if phase.is_some() { "empty_response" } else { "watch_unavailable" },
            "agent_version": env!("CARGO_PKG_VERSION"),
        })));
    }

    pub(crate) async fn poll(
        &mut self,
        config: &Config,
        poll_lcu: bool,
    ) -> Vec<(&'static str, Value)> {
        let mut events = Vec::new();

        if !config.share_league_online_status && self.online_presence_shared {
            self.online_presence_shared = false;
            self.last_online_presence = None;
            events.push(("league_presence_update", json!({"online": false})));
        }

        // Live Client Data is independent of the League Client lockfile. This is
        // especially important for spectators and PC cafes where LCU discovery or
        // gameflow may be unavailable while the local game API is still running.
        // One verified roster is sufficient for voice-guild discovery. Retry until
        // the first complete snapshot, but keep continuous polling for explicitly
        // subscribed live-game panels and stats.
        if should_collect_live_game(
            self.live_game_polling,
            self.custom_game_id.as_deref(),
            self.custom_discovery_sampled_game_id.as_deref(),
        ) {
            let should_poll = self
                .last_live_game_poll
                .is_none_or(|last| last.elapsed() >= LIVE_GAME_POLL_INTERVAL);
            if should_poll {
                self.last_live_game_poll = Some(Instant::now());
                match LcuClient::live_game_request(LIVE_GAME_DATA).await {
                    Ok(value) => {
                        self.observe_schema(
                            "live_client_data",
                            value.get("gameData").is_some_and(Value::is_object)
                                && value.get("allPlayers").is_some_and(Value::is_array),
                        );
                        if self.live_client_available != Some(true) {
                            self.diagnostic("Live Client Data API 연결됨 (127.0.0.1:2999)");
                        }
                        self.live_client_available = Some(true);
                        let live_events_response = match LcuClient::live_game_request(
                            LIVE_GAME_EVENTS,
                        )
                        .await
                        {
                            Ok(events) => {
                                if self.live_events_available != Some(true) {
                                    self.diagnostic(
                                        "Live Client Events API 연결됨 (127.0.0.1:2999)",
                                    );
                                }
                                self.live_events_available = Some(true);
                                Some(events)
                            }
                            Err(error) => {
                                if self.live_events_available != Some(false) {
                                    self.diagnostic(format!(
                                        "Live Client Events API 조회 실패; 기본 게임 데이터만 사용: {error}"
                                    ));
                                }
                                self.live_events_available = Some(false);
                                None
                            }
                        };
                        if let Some(mut payload) =
                            live_game_payload(&value, live_events_response.as_ref())
                        {
                            let spectator = payload.get("client_mode").and_then(Value::as_str) == Some("spectator");
                            let watch_phase = if spectator { self.live_replay_watch_phase(config).await } else { None };
                            let allow_live = !spectator || live_spectator_watch_confirmed(watch_phase.as_deref());
                            self.live_observer_unverified = !allow_live;
                            if spectator && allow_live {
                                payload["replay_mode"] = Value::Bool(false);
                                payload["replay_watch_phase"] = json!("None");
                            }
                            if !allow_live {
                                self.report_watch_unknown("live_game", watch_phase.as_deref(), &mut events);
                                self.live_game = None;
                                self.live_game_state = None;
                                self.live_clock = LiveGameClock::default();
                                self.live_stream_id = None;
                                self.live_seq = 0;
                                self.live_game_id = None;
                                self.live_respawn_samples.clear();
                            } else {
                                apply_authoritative_live_game_id(
                                    &mut payload,
                                    self.authoritative_game_id.as_deref(),
                                );
                                let game_id = json_scalar_id(payload.pointer("/game/id"))
                                    .unwrap_or_else(|| "unknown".into());
                                let supported_custom = self.custom_game_id.as_deref() == Some(game_id.as_str())
                                    && payload.get("client_mode").and_then(Value::as_str) == Some("player")
                                    && payload.get("replay_mode").and_then(Value::as_bool) != Some(true)
                                    && match (payload.pointer("/game/mode").and_then(Value::as_str),
                                              payload.pointer("/game/map_number").and_then(Value::as_i64)) {
                                        (Some("CLASSIC"), Some(11)) => true,
                                        (Some("ARAM" | "KIWI" | "ARAM_MAYHEM"), Some(12)) => true,
                                        _ => false,
                                    };
                                let custom_discovery = supported_custom;
                                if supported_custom {
                                    payload["game"]["game_type"] = json!("CUSTOM_GAME");
                                    if let Some(active) = value.get("activePlayer") {
                                        let riot = active.get("riotId").and_then(Value::as_str)
                                            .filter(|id| id.contains('#')).map(str::to_owned)
                                            .or_else(|| league_presence_riot_id(active))
                                            .or_else(|| payload.get("active_player_riot_id").and_then(Value::as_str).map(str::to_owned))
                                            .or_else(|| self.custom_active_riot_id.clone());
                                        if let Some(riot) = riot {
                                            payload["active_player_riot_id"] = json!(riot);
                                        }
                                    }
                                }
                                if custom_discovery {
                                    payload["custom_discovery"] = Value::Bool(true);
                                }
                                let partial = payload.get("participants").and_then(Value::as_array)
                                    .is_some_and(|rows| rows.len() != LIVE_GAME_PARTICIPANT_COUNT);
                                if (!partial && self.live_game_polling.unwrap_or(true)) || custom_discovery {

                                    if self.live_game_id.as_deref() != Some(game_id.as_str()) {
                                        self.live_game = None;
                                        self.live_game_state = None;
                                        self.live_clock = LiveGameClock::default();
                                        self.live_stream_id = None;
                                        self.live_seq = 0;
                                        self.live_respawn_samples.clear();
                                        self.diagnostic(format!(
                                            "관전 게임 감지: game_id={game_id}, 참가자={}명, 이벤트={}건",
                                            payload
                                                .get("participants")
                                                .and_then(Value::as_array)
                                                .map_or(0, Vec::len),
                                            payload
                                                .get("events")
                                                .and_then(Value::as_array)
                                                .map_or(0, Vec::len),
                                        ));
                                        self.live_game_id = Some(game_id.clone());
                                    }
                                    let discovery_complete = custom_discovery
                                        && valid_custom_discovery_roster(&payload);
                                    if !partial && game_id != "unknown" {
                                        let game_time = payload.pointer("/game/time_seconds").and_then(Value::as_f64);
                                        if let Some(paused) = self.live_clock.observe(&game_id, game_time, Instant::now()) {
                                            payload["game_paused"] = Value::Bool(paused);
                                        }
                                    } else {
                                        self.live_clock = LiveGameClock::default();
                                    }
                                    push_live_game_changed(
                                        &mut self.live_game,
                                        &mut self.live_game_state,
                                        &mut self.live_stream_id,
                                        &mut self.live_seq,
                                        self.live_game_delta_enabled,
                                        live_game_fingerprint(&payload, &mut self.live_respawn_samples),
                                        payload,
                                        &mut events,
                                    );
                                    if discovery_complete {
                                        self.custom_discovery_sampled_game_id = Some(game_id);
                                    }
                                }
                            }
                        } else {
                            self.live_game = None;
                            self.live_game_state = None;
                            self.live_clock = LiveGameClock::default();
                            self.live_stream_id = None;
                            self.live_seq = 0;
                            self.live_respawn_samples.clear();
                        }
                    }
                    Err(error) => {
                        if self.live_client_available != Some(false) {
                            self.diagnostic(format!("Live Client Data API 응답 없음: {error}"));
                        }
                        self.live_client_available = Some(false);
                        self.live_observer_unverified = false;
                        self.live_game_id = None;
                        self.live_game = None;
                        self.live_game_state = None;
                        self.live_clock = LiveGameClock::default();
                        self.live_stream_id = None;
                        self.live_seq = 0;
                    }
                }
            }
        }

        // The 1s worker tick exists to keep Live Client Data responsive. LCU
        // itself is event-driven through OnJsonApiEvent, with an 8s recovery
        // poll supplied by the supervisor in case an event is missed.
        if !poll_lcu {
            return events;
        }

        let should_refresh_lockfile = self
            .last_lockfile_discovery
            .is_none_or(|last| last.elapsed() >= LOCKFILE_DISCOVERY_INTERVAL);
        if should_refresh_lockfile {
            self.last_lockfile_discovery = Some(Instant::now());
            match discover_lockfile_nonblocking(config).await {
                Ok(discovery) => {
                    if self.lockfile_discovery_slow {
                        self.diagnostic("LCU lockfile 탐색 응답 정상화");
                    }
                    self.lockfile_discovery_slow = false;
                    self.cached_lockfile_discovery = Some(discovery);
                }
                Err(error) => {
                    if !self.lockfile_discovery_slow {
                        self.diagnostic(format!(
                            "LCU lockfile 탐색 실패 — 이번 주기는 건너뜀; Relay 처리는 계속함: {error}"
                        ));
                    }
                    self.lockfile_discovery_slow = true;
                }
            }
        }

        let Some(discovery) = self.cached_lockfile_discovery.clone() else {
            return events;
        };
        if self.last_lockfile_diagnostics != discovery.diagnostics {
            for message in &discovery.diagnostics {
                self.diagnostic(message.clone());
            }
            self.last_lockfile_diagnostics = discovery.diagnostics.clone();
        }
        let Some(path) = discovery.path else {
            if self.lockfile_available != Some(false) {
                self.diagnostic("LCU lockfile 없음 — 관전 API 독립 조회만 계속함");
            }
            self.lockfile_available = Some(false);
            self.mark_lcu_unavailable(&mut events, true);
            return events;
        };
        if discovery.legacy_fallback && self.lockfile_available != Some(true) {
            self.diagnostic("LCU lockfile 엄격 검증 실패 — 과거 파일 탐색 방식으로 fallback");
        }
        if self.lockfile_available != Some(true) {
            self.diagnostic(format!("LCU lockfile 발견: {}", path.display()));
        }
        self.lockfile_available = Some(true);
        let Ok(client) =
            LcuClient::from_lockfile(&path).or_else(|_| LcuClient::from_lockfile_legacy(&path))
        else {
            if self.lcu_available != Some(false) {
                self.diagnostic("LCU lockfile/PID 검증 실패 — 관전 API 독립 조회는 계속함");
            }
            self.mark_lcu_unavailable(&mut events, true);
            return events;
        };
        self.observe_connection(client.identity());

        let phase_value = match client.request(Method::GET, GAMEFLOW_PHASE, None).await {
            Ok(value) => value,
            Err(error) => {
                if self.lcu_available != Some(false) {
                    self.diagnostic(format!("LCU gameflow API 응답 실패: {error}"));
                }
                self.mark_lcu_unavailable(&mut events, false);
                return events;
            }
        };
        self.observe_schema("gameflow_phase", phase_value.is_string());
        let Some(phase) = phase_value.as_str().map(str::to_owned) else {
            if self.lcu_available != Some(false) {
                self.diagnostic("LCU gameflow API 응답 형식 오류");
            }
            self.mark_lcu_unavailable(&mut events, false);
            return events;
        };
        let lcu_became_available = self.lcu_available != Some(true);
        if lcu_became_available {
            self.diagnostic("LCU gameflow API 연결됨");
        }
        self.lcu_available = Some(true);
        if config.share_league_online_status && self.last_online_presence.is_none_or(|last| last.elapsed() >= Duration::from_secs(12)) {
            self.last_online_presence = Some(Instant::now());
            let riot_id = match timeout(Duration::from_secs(2), client.current_summoner()).await {
                Ok(Ok(value)) => league_presence_riot_id(&value),
                _ => None,
            };
            self.online_presence_shared = riot_id.is_some();
            events.push(("league_presence_update", json!({"online": riot_id.is_some(), "riot_id": riot_id})));
        }
        let watch_phase = client.gameflow_watch_phase().await.ok().flatten();
        if watch_phase.as_deref().is_some_and(replay_watch_phase_is_active)
            || (self.live_observer_unverified && !live_spectator_watch_confirmed(watch_phase.as_deref()))
        {
            self.report_watch_unknown("gameflow", watch_phase.as_deref(), &mut events);
            self.live_game = None;
            self.live_game_state = None;
            self.live_clock = LiveGameClock::default();
            self.live_stream_id = None;
            self.live_seq = 0;
            self.live_game_id = None;
            self.live_respawn_samples.clear();
            events.retain(|(kind, _)| *kind != "live_game_update");
            self.poll_pending_rofl(&client, &mut events).await;
            return events;
        }
        let previous_phase = self.gameflow.clone();
        if previous_phase.as_deref() != Some(phase.as_str()) {
            self.diagnostic(format!(
                "게임 단계 변경: {} -> {phase}",
                previous_phase.as_deref().unwrap_or("초기")
            ));
        }
        // Some custom games return InProgress -> Reconnect -> Lobby without
        // ever exposing an EOG phase. Capture the previous ID before clearing
        // the active identity; a reconnect alone is not proof of completion.
        if !self.eog_sent
            && self.eog_recovery_started_at.is_none()
            && skipped_eog_transition(previous_phase.as_deref(), &phase)
        {
            if let Some(game_id) = self.authoritative_game_id.clone().or_else(|| self.live_game_id.clone()) {
                self.eog_expected_game_id = Some(game_id);
                self.eog_recovery_started_at = Some(Instant::now());
                self.eog_attempt_count = 0;
                self.diagnostic("EOG 복구 시작: 종료 단계 생략 감지");
            }
        }
        if previous_phase.as_deref() != Some(phase.as_str())
            && matches!(
                phase.as_str(),
                "None" | "Lobby" | "Matchmaking" | "ReadyCheck"
            )
        {
            self.authoritative_game_id = None;
            self.custom_game_id = None;
            self.custom_active_riot_id = None;
        }
        push_gameflow_snapshot(
            &mut self.gameflow,
            &mut self.last_gameflow_emit,
            phase.clone(),
            json!({
                "phase": phase, "lcu_ready": true,
                "game_id": self.authoritative_game_id.as_deref(),
            }),
            &mut events,
        );
        let entering_game_identity_phase =
            matches!(phase.as_str(), "ChampSelect" | "GameStart" | "InProgress")
                && previous_phase.as_deref() != Some(phase.as_str());
        let mut active_gameflow_session = None;
        if matches!(phase.as_str(), "ChampSelect" | "GameStart" | "InProgress")
            && (entering_game_identity_phase || self.authoritative_game_id.is_none()
                || (self.custom_game_id.is_none()
                    && previous_phase.as_deref() != Some("InProgress")))
        {
            match client.request(Method::GET, GAMEFLOW_SESSION, None).await {
                Ok(session) => {
                    self.schema_warnings
                        .remove("live_gameflow_session_request_failed");
                    if let Some(game_id) = gameflow_session_game_id(&session) {
                        self.custom_game_id = gameflow_is_custom(&session).then(|| game_id.clone());
                        self.custom_active_riot_id = if self.custom_game_id.is_some() {
                            match timeout(Duration::from_secs(2), client.current_summoner()).await {
                                Ok(Ok(value)) => league_presence_riot_id(&value),
                                _ => None,
                            }
                        } else { None };
                        if self.authoritative_game_id.as_deref() != Some(game_id.as_str()) {
                            self.diagnostic(format!(
                                "게임 ID 확정(Gameflow): {} -> {game_id}",
                                self.authoritative_game_id.as_deref().unwrap_or("unknown")
                            ));
                            self.authoritative_game_id = Some(game_id);
                            self.force_live_game_resync();
                        }
                    }
                    active_gameflow_session = Some(session);
                }
                Err(error) => {
                    if self
                        .schema_warnings
                        .insert("live_gameflow_session_request_failed")
                    {
                        self.diagnostic(format!(
                            "게임 중 Gameflow session 조회 실패; Live Client 데이터만 사용: {error}"
                        ));
                    }
                }
            }
        }
        if lcu_became_available {
            let status =
                participant_status(&phase, &json!({"in_lobby": false, "riot_ids_in_party": []}));
            push_changed(
                &mut self.participant,
                fingerprint(&status),
                "participant_status_update",
                status,
                &mut events,
            );
        }
        if phase == "InProgress" && previous_phase.as_deref() != Some("InProgress") {
            self.eog_sent = false;
            // A genuinely new game supersedes any previous pending EOG. Do not
            // mix old-game history with the current game's result.
            self.clear_eog_recovery();
            // Replay collection has its own game-bound lifetime. Starting
            // another game must not cancel a pending previous-game upload.
            let pending_rofl = self.rofl_match_hint.as_ref().is_some_and(|hint|
                self.rofl_sent_game_id.as_deref() != Some(hint.game_id.as_str())
                    && self.rofl_recovery_started_at.is_some_and(|started|
                        started.elapsed() <= ROFL_POSTGAME_RECOVERY_GRACE));
            if !pending_rofl {
                self.rofl_match_hint = None;
                self.rofl_preflight_requested_game_id = None;
                self.rofl_preflight_resolved_game_id = None;
                self.rofl_upload_authorized_game_id = None;
                self.rofl_sent_game_id = None;
                self.rofl_file_ready_game_id = None;
                self.rofl_recovery_started_at = None;
                self.last_rofl_attempt = None;
                self.rofl_attempt_count = 0;
                self.rofl_download_requested_game_id = None;
                self.rofl_auto_download_owned_game_id = None;
            }
        }
        if is_eog_phase(&phase) && self.eog_recovery_started_at.is_none() {
            self.eog_recovery_started_at = Some(Instant::now());
            self.eog_attempt_count = 0;
            self.diagnostic(format!(
                "EOG 복구 시작: phase={phase} previous_phase={} live_game_id={}",
                previous_phase.as_deref().unwrap_or("none"),
                self.live_game_id.as_deref().unwrap_or("unknown")
            ));
        }

        if should_attempt_eog_recovery(
            &phase,
            previous_phase.as_deref(),
            self.eog_sent,
            self.last_eog_attempt,
            self.eog_recovery_started_at,
            self.eog_expected_game_id.as_deref(),
        ) {
            let attempt_started = Instant::now();
            self.last_eog_attempt = Some(attempt_started);
            self.eog_attempt_count = self.eog_attempt_count.saturating_add(1);
            let recovery_age_ms = self
                .eog_recovery_started_at
                .map(|started| started.elapsed().as_millis() as u64)
                .unwrap_or(0);
            let payload = eog_payload(
                &client,
                &phase,
                self.eog_expected_game_id.as_deref(),
                self.eog_attempt_count,
                recovery_age_ms,
            )
            .await;

            if self.eog_expected_game_id.is_none() {
                self.eog_expected_game_id = json_scalar_id(payload.get("gameId"));
            }
            // ROFL target discovery does not depend on EOG stats becoming complete. The
            // gameflow session usually exposes gameId before eog-stats-block is
            // populated, so start the server preflight as soon as that id is trustworthy.
            // The actual replay download remains blocked until the server authorizes it.
            if let Some(game_id) =
                json_scalar_id(payload.get("gameId")).or_else(|| self.eog_expected_game_id.clone())
            {
                let is_new_replay = self.rofl_preflight_resolved_game_id.as_deref()
                    != Some(game_id.as_str())
                    && self
                        .rofl_match_hint
                        .as_ref()
                        .is_none_or(|hint| hint.game_id != game_id);
                if is_new_replay {
                    let mut hint = RoflMatchHint::from_eog(game_id.clone(), &payload);
                    if let Ok(path_value) = client
                        .request(Method::GET, "/lol-replays/v1/rofls/path", None)
                        .await
                    {
                        if let Some(path) = path_value.as_str() {
                            hint.set_replay_dir(path);
                        }
                    }
                    self.rofl_match_hint = Some(hint);
                    self.rofl_preflight_requested_game_id = None;
                    self.rofl_preflight_resolved_game_id = None;
                    self.rofl_upload_authorized_game_id = None;
                    self.rofl_recovery_started_at = Some(Instant::now());
                    self.last_rofl_attempt = None;
                    self.rofl_attempt_count = 0;
                    self.rofl_download_requested_game_id = None;
                    self.rofl_auto_download_owned_game_id = None;
                    self.rofl_file_ready_game_id = None;
                    self.diagnostic(format!(
                        "ROFL 서버 필요 여부 확인 대기 시작: game_id={game_id}"
                    ));
                }
            }
            let evidence_source = eog_result_evidence_source(&payload);
            let complete_eog = has_complete_eog_result_participants(&payload);
            // A same-game recentMatch with a single player's win is useful
            // provisional evidence, not proof that EOG stats were collected.
            // Keep querying while this game is in the bounded recovery window.
            self.eog_sent = complete_eog;
            let diagnostics = payload.get("eogDiagnostics").and_then(Value::as_object);
            let eog_status = diagnostics
                .and_then(|value| value.get("eogRequestStatus"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let eog_error = diagnostics
                .and_then(|value| value.get("eogRequestError"))
                .and_then(Value::as_str)
                .unwrap_or("none");
            let recent_status = diagnostics
                .and_then(|value| value.get("recentMatchRequestStatus"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let recent_game_id = diagnostics
                .and_then(|value| value.get("recentMatchGameId"))
                .and_then(|value| json_scalar_id(Some(value)))
                .unwrap_or_else(|| "unknown".into());
            let participants = payload
                .get("participants")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let recent_participants = payload
                .pointer("/recentMatch/participants")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            self.diagnostic(format!(
                "EOG 시도 #{}: phase={} age_ms={} expected_game_id={} game_id={} eog_status={} eog_error={} participants={} recent_status={} recent_game_id={} recent_participants={} evidence={} elapsed_ms={}",
                self.eog_attempt_count,
                phase,
                recovery_age_ms,
                self.eog_expected_game_id.as_deref().unwrap_or("unknown"),
                json_scalar_id(payload.get("gameId")).as_deref().unwrap_or("unknown"),
                eog_status,
                eog_error,
                participants,
                recent_status,
                recent_game_id,
                recent_participants,
                evidence_source.unwrap_or("none"),
                attempt_started.elapsed().as_millis(),
            ));

            // Send the first hint for SSOT game-ID recovery immediately, but
            // never flood Relay with the same incomplete payload every 2 s.
            // Forward a complete EOG again when it finally becomes available.
            let first_usable_hint = evidence_source.is_some() && !self.eog_partial_sent;
            if first_usable_hint {
                self.eog_partial_sent = true;
            }
            if self.eog_attempt_count == 1
                || first_usable_hint
                || self.eog_sent
                || self.eog_attempt_count % 5 == 0
            {
                events.push(("match_eog", payload.clone()));
            }
            if first_usable_hint || self.eog_sent {
                events.push(("guild_match_eog", payload));
            }
        }

        if !self.eog_sent
            && self
                .eog_recovery_started_at
                .is_some_and(|started| started.elapsed() > EOG_POSTGAME_RECOVERY_GRACE)
        {
            if self.last_eog_attempt.take().is_some() {
                self.diagnostic(format!(
                    "EOG 복구 시간 초과: attempts={} expected_game_id={} phase={} grace_sec={} partial_sent={}",
                    self.eog_attempt_count,
                    self.eog_expected_game_id.as_deref().unwrap_or("unknown"),
                    phase,
                    EOG_POSTGAME_RECOVERY_GRACE.as_secs(),
                    self.eog_partial_sent
                ));
            }
            // Keep the expired recovery marker until a new game starts.
            // Clearing it here would start another 90-second cycle in EOG.
        } else if !self.eog_sent
            && matches!(phase.as_str(), "Matchmaking" | "GameStart")
            && self.eog_recovery_started_at.is_some()
        {
            self.diagnostic(format!(
                "새 게임 단계 진입으로 EOG 복구 종료: attempts={} expected_game_id={} phase={}",
                self.eog_attempt_count,
                self.eog_expected_game_id.as_deref().unwrap_or("unknown"),
                phase
            ));
            self.clear_eog_recovery();
        }

        self.poll_pending_rofl(&client, &mut events).await;

        let plan = phase_poll_plan(&phase);
        clear_inactive_phase_snapshots(self, &phase, plan, &mut events);

        if plan.ready_check {
            match client.request(Method::GET, READY_CHECK, None).await {
                Ok(value) => {
                    self.observe_schema(
                        "ready_check",
                        value.is_object()
                            && value.get("state").is_some_and(Value::is_string)
                            && value.get("playerResponse").is_some_and(Value::is_string),
                    );
                    let payload = ready_check_payload(&value);
                    push_changed(
                        &mut self.ready_check,
                        fingerprint(&payload),
                        "ready_check_update",
                        payload,
                        &mut events,
                    );
                }
                Err(error) => {
                    if !is_expected_missing_lcu_endpoint(&error) {
                        self.diagnostic(format!("LCU ready_check API 응답 실패: {error}"));
                    }
                }
            }
        }
        if plan.champ_select {
            match client.request(Method::GET, CHAMP_SELECT, None).await {
                Ok(value) => {
                    let observer = value.get("isSpectating").and_then(Value::as_bool) != Some(false);
                    if observer && !live_spectator_watch_confirmed(watch_phase.as_deref()) {
                        self.report_watch_unknown("champ_select", watch_phase.as_deref(), &mut events);
                        return events;
                    }
                    if let Some(game_id) = champ_select_game_id(&value) {
                        if self.authoritative_game_id.as_deref() != Some(game_id.as_str()) {
                            self.diagnostic(format!(
                                "게임 ID 확정(ChampSelect): {} -> {game_id}",
                                self.authoritative_game_id.as_deref().unwrap_or("unknown")
                            ));
                            self.authoritative_game_id = Some(game_id);
                        }
                    }
                    self.observe_schema(
                        "champ_select",
                        value.is_object()
                            && value.get("timer").is_some_and(Value::is_object)
                            && value.get("actions").is_some_and(Value::is_array),
                    );
                    let mut payload = champ_select_payload(&value);
                    if live_spectator_watch_confirmed(watch_phase.as_deref()) {
                        payload["replay_mode"] = Value::Bool(false);
                        payload["replay_watch_phase"] = json!("None");
                    }
                    if payload.get("is_spectating").and_then(Value::as_bool) == Some(true) {
                        let champ_select_picks = spectator_champ_select_picks(&value);
                        let gameflow_picks = if let Some(gameflow_session) =
                            active_gameflow_session.as_ref()
                        {
                            self.schema_warnings
                                .remove("spectator_gameflow_request_failed");
                            spectator_gameflow_picks(gameflow_session)
                        } else {
                            match client.request(Method::GET, GAMEFLOW_SESSION, None).await {
                                Ok(gameflow_session) => {
                                    self.schema_warnings
                                        .remove("spectator_gameflow_request_failed");
                                    spectator_gameflow_picks(&gameflow_session)
                                }
                                Err(error) => {
                                    if self
                                        .schema_warnings
                                        .insert("spectator_gameflow_request_failed")
                                    {
                                        self.diagnostic(format!(
                                            "관전 gameflow 상세 조회 실패; champ-select 정보만 사용: {error}"
                                        ));
                                    }
                                    None
                                }
                            }
                        };
                        if let Some(observer_picks) =
                            prefer_more_complete_picks(champ_select_picks, gameflow_picks)
                        {
                            payload["observer_picks"] = observer_picks;
                        }
                    }
                    push_changed(
                        &mut self.champ_select,
                        champ_select_fingerprint(&payload),
                        "champ_select_update",
                        payload,
                        &mut events,
                    );
                }
                Err(error) => {
                    if !is_expected_missing_lcu_endpoint(&error) {
                        self.diagnostic(format!("LCU champ_select API 응답 실패: {error}"));
                    }
                }
            }
        }
        if plan.lobby {
            match client.request(Method::GET, LOBBY, None).await {
                Ok(value) => {
                    self.observe_schema(
                        "lobby",
                        value.is_object() && value.get("members").is_some_and(Value::is_array),
                    );
                    let payload = party_payload(&value);
                    push_changed(
                        &mut self.party,
                        fingerprint(&payload),
                        "party_lobby_update",
                        payload.clone(),
                        &mut events,
                    );
                    let status = participant_status(&phase, &payload);
                    push_changed(
                        &mut self.participant,
                        fingerprint(&status),
                        "participant_status_update",
                        status,
                        &mut events,
                    );
                }
                Err(error) => {
                    if !is_expected_missing_lcu_endpoint(&error) {
                        self.diagnostic(format!("LCU lobby API 응답 실패: {error}"));
                    }
                }
            }
        }
        events
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PhasePollPlan {
    ready_check: bool,
    champ_select: bool,
    lobby: bool,
}

fn phase_poll_plan(phase: &str) -> PhasePollPlan {
    match phase {
        "Lobby" => PhasePollPlan {
            lobby: true,
            ..PhasePollPlan::default()
        },
        "Matchmaking" => PhasePollPlan {
            ready_check: true,
            lobby: true,
            ..PhasePollPlan::default()
        },
        // ChampSelect can become available a few milliseconds before the
        // gameflow phase event arrives, so probe it while ReadyCheck is active.
        // This is event/8s driven now, not a 1s 404 loop.
        "ReadyCheck" => PhasePollPlan {
            ready_check: true,
            champ_select: true,
            lobby: true,
        },
        "ChampSelect" | "GameStart" => PhasePollPlan {
            champ_select: true,
            ..PhasePollPlan::default()
        },
        _ => PhasePollPlan::default(),
    }
}

fn clear_inactive_phase_snapshots(
    poller: &mut LcuEventPoller,
    phase: &str,
    plan: PhasePollPlan,
    events: &mut Vec<(&'static str, Value)>,
) {
    if !plan.ready_check && poller.ready_check.take().is_some() {
        events.push((
            "ready_check_update",
            json!({"active": false, "state": "", "player_response": ""}),
        ));
    }
    if !plan.champ_select && poller.champ_select.take().is_some() {
        events.push(("champ_select_update", json!({"active": false})));
    }
    if !plan.lobby && poller.party.take().is_some() {
        events.push((
            "party_lobby_update",
            json!({"in_lobby": false, "riot_ids_in_party": []}),
        ));
    }

    // Participant status is primarily phase-derived. Keep it fresh even when
    // the lobby endpoint is intentionally not queried for the current phase.
    if !plan.lobby {
        let status =
            participant_status(phase, &json!({"in_lobby": false, "riot_ids_in_party": []}));
        push_changed(
            &mut poller.participant,
            fingerprint(&status),
            "participant_status_update",
            status,
            events,
        );
    }
}

fn live_spectator_watch_confirmed(phase: Option<&str>) -> bool {
    phase.is_some_and(|value| value.trim().eq_ignore_ascii_case("none"))
}

fn replay_watch_phase_is_active(phase: &str) -> bool {
    let normalized = phase.trim();
    !normalized.is_empty() && !normalized.eq_ignore_ascii_case("none")
}

fn is_expected_missing_lcu_endpoint(error: &AgentError) -> bool {
    matches!(
        error,
        AgentError::Lcu(message) if message.contains("HTTP 404 Not Found")
    )
}

async fn discover_lockfile_nonblocking(config: &Config) -> Result<LockfileDiscovery, String> {
    super::lockfile::discover_lockfile_nonblocking(config).await
}

async fn wait_for_socket_retry(stop: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = sleep(LCU_SOCKET_RETRY_DELAY) => !*stop.borrow(),
        changed = stop.changed() => changed.is_ok() && !*stop.borrow(),
    }
}

fn has_consistent_eog_result_participants(value: Option<&Value>) -> bool {
    let Some(rows) = value.and_then(Value::as_array) else {
        return false;
    };
    let mut valid_count = 0usize;
    let mut blue_result: Option<bool> = None;
    let mut red_result: Option<bool> = None;

    for row in rows {
        let Some(row) = row.as_object() else {
            continue;
        };
        let has_name = row
            .get("gameName")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
        let has_tag = row
            .get("tagLine")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
        let Some(team_id) = row.get("teamId").and_then(Value::as_i64) else {
            continue;
        };
        let Some(won) = row.get("won").and_then(Value::as_bool) else {
            continue;
        };
        if !has_name || !has_tag || (team_id != 100 && team_id != 200) {
            continue;
        }
        let slot = if team_id == 100 {
            &mut blue_result
        } else {
            &mut red_result
        };
        if let Some(existing) = *slot {
            if existing != won {
                return false;
            }
        }
        *slot = Some(won);
        valid_count += 1;
    }

    valid_count >= 9 && blue_result.is_some() && red_result.is_some() && blue_result != red_result
}

fn json_scalar_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) if !value.trim().is_empty() => Some(value.trim().to_string()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn champ_select_game_id(value: &Value) -> Option<String> {
    json_scalar_id(value.get("gameId")).or_else(|| json_scalar_id(value.get("game_id")))
}

fn gameflow_is_custom(value: &Value) -> bool {
    value.pointer("/gameData/isCustomGame").and_then(Value::as_bool) == Some(true)
        || value.pointer("/gameData/queue/isCustom").and_then(Value::as_bool) == Some(true)
        || value.pointer("/gameData/gameType").and_then(Value::as_str)
            .is_some_and(|kind| kind.eq_ignore_ascii_case("CUSTOM_GAME"))
}

fn gameflow_session_game_id(value: &Value) -> Option<String> {
    json_scalar_id(value.pointer("/gameData/gameId"))
        .or_else(|| json_scalar_id(value.pointer("/gameData/game_id")))
        .or_else(|| json_scalar_id(value.get("gameId")))
}

fn skipped_eog_transition(previous: Option<&str>, phase: &str) -> bool {
    matches!(previous, Some("InProgress") | Some("Reconnect"))
        && matches!(phase, "Lobby" | "None")
}

fn is_eog_phase(phase: &str) -> bool {
    matches!(phase, "PreEndOfGame" | "EndOfGame" | "WaitingForStats")
}

fn has_recent_match_winner_hint(value: Option<&Value>) -> bool {
    value.and_then(Value::as_array).is_some_and(|rows| {
        rows.iter().any(|row| {
            let Some(row) = row.as_object() else {
                return false;
            };
            let has_name = row
                .get("gameName")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty());
            let has_tag = row
                .get("tagLine")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty());
            let team_id = row.get("teamId").and_then(Value::as_i64);
            let won = row.get("won").and_then(Value::as_bool);
            has_name && has_tag && matches!(team_id, Some(100) | Some(200)) && won.is_some()
        })
    })
}

fn eog_stats_match_expected_game(eog: Option<&Value>, expected_game_id: Option<&str>) -> bool {
    match (eog, expected_game_id) {
        (None, _) | (_, None) => true,
        (Some(eog), Some(expected)) => {
            json_scalar_id(eog.get("gameId").or_else(|| eog.get("reportGameId"))).as_deref()
                == Some(expected)
        }
    }
}

fn eog_persistence_phase<'a>(
    observed_phase: &'a str,
    expected_game_id: Option<&str>,
    has_valid_result_evidence: bool,
) -> &'a str {
    // Only the EOG recovery for a known previous game may report completion
    // after the new League Client has already returned to Lobby / None.
    // Preserve the observed phase separately for diagnostics.
    if has_valid_result_evidence
        && expected_game_id.is_some()
        && matches!(observed_phase, "Lobby" | "None" | "ChampSelect")
    {
        "EndOfGame"
    } else {
        observed_phase
    }
}

fn eog_result_evidence_source(payload: &Value) -> Option<&'static str> {
    let expected_game_id = json_scalar_id(payload.get("expectedGameId"));
    let payload_game_id = json_scalar_id(payload.get("gameId"));
    let game_id_matches_expected = match (&expected_game_id, &payload_game_id) {
        (Some(expected), Some(actual)) => expected == actual,
        (Some(_), None) => false,
        (None, _) => true,
    };
    if game_id_matches_expected
        && has_consistent_eog_result_participants(payload.get("participants"))
    {
        return Some("eog_stats");
    }

    let recent = payload.get("recentMatch").and_then(Value::as_object)?;
    let authoritative_game_id = expected_game_id.or(payload_game_id)?;
    let recent_game_id = json_scalar_id(recent.get("gameId"))?;
    if authoritative_game_id != recent_game_id {
        return None;
    }
    if has_consistent_eog_result_participants(recent.get("participants")) {
        return Some("recent_match");
    }
    has_recent_match_winner_hint(recent.get("participants")).then_some("recent_match_game_id")
}

fn has_usable_eog_result_evidence(payload: &Value) -> bool {
    eog_result_evidence_source(payload).is_some()
}

fn should_attempt_eog_recovery(
    phase: &str,
    previous_phase: Option<&str>,
    eog_sent: bool,
    last_attempt: Option<Instant>,
    recovery_started_at: Option<Instant>,
    expected_game_id: Option<&str>,
) -> bool {
    if eog_sent {
        return false;
    }
    let recovery_age = recovery_started_at.map(|started| started.elapsed());
    if recovery_age.is_some_and(|age| age > EOG_POSTGAME_RECOVERY_GRACE) {
        return false;
    }
    let in_eog_phase = is_eog_phase(phase);
    let postgame_grace = matches!(phase, "Lobby" | "None" | "ChampSelect")
        && recovery_started_at
            .is_some_and(|started| started.elapsed() <= EOG_POSTGAME_RECOVERY_GRACE)
        && expected_game_id.is_some();
    if !in_eog_phase && !postgame_grace {
        return false;
    }
    if in_eog_phase
        && !matches!(
            previous_phase,
            None | Some("InProgress")
                | Some("PreEndOfGame")
                | Some("EndOfGame")
                | Some("WaitingForStats")
        )
        && recovery_started_at.is_none()
    {
        return false;
    }
    // EndOfGame is the strongest signal that eog-stats should now be ready.
    // Retry immediately on the transition even if WaitingForStats was queried moments ago.
    if phase == "EndOfGame" && previous_phase != Some("EndOfGame") {
        return true;
    }
    let retry_interval = if recovery_age.is_some_and(|age| age <= EOG_RECOVERY_EARLY_WINDOW) {
        EOG_RECOVERY_EARLY_RETRY_INTERVAL
    } else {
        EOG_RECOVERY_RETRY_INTERVAL
    };
    match last_attempt {
        None => true,
        Some(attempt) => Instant::now().duration_since(attempt) >= retry_interval,
    }
}

fn same_game_session_data<'a>(
    session: Option<&'a Value>,
    expected_game_id: Option<&str>,
) -> Option<&'a Value> {
    let expected = expected_game_id?;
    let game_data = session?.get("gameData")?;
    (json_scalar_id(game_data.get("gameId")).as_deref() == Some(expected)).then_some(game_data)
}

// EOG success means the whole game can be attributed, not just that a
// reporter's recent-match history revealed a single valid win/loss.
fn has_complete_eog_result_participants(payload: &Value) -> bool {
    let source = eog_result_evidence_source(payload);
    let rows = match source {
        Some("eog_stats") => payload.get("participants"),
        Some("recent_match") => payload.pointer("/recentMatch/participants"),
        _ => return false,
    };
    let Some(rows) = rows.and_then(Value::as_array) else {
        return false;
    };
    if rows.len() != LIVE_GAME_PARTICIPANT_COUNT
        || !has_consistent_eog_result_participants(Some(&Value::Array(rows.clone())))
    {
        return false;
    }
    let mut blue = 0usize;
    let mut red = 0usize;
    let mut unique_players = HashSet::new();
    for row in rows {
        let (Some(name), Some(tag), Some(side)) = (
            row.get("gameName").and_then(Value::as_str),
            row.get("tagLine").and_then(Value::as_str),
            row.get("teamId").and_then(Value::as_i64),
        ) else {
            return false;
        };
        if name.trim().is_empty()
            || tag.trim().is_empty()
            || !row.get("won").is_some_and(Value::is_boolean)
            || !unique_players.insert(format!(
                "{}#{}",
                name.trim().to_lowercase(),
                tag.trim().to_lowercase()
            ))
        {
            return false;
        }
        match side {
            100 => blue += 1,
            200 => red += 1,
            _ => return false,
        }
    }
    blue == 5 && red == 5
}

async fn eog_payload(
    client: &LcuClient,
    phase: &str,
    expected_game_id: Option<&str>,
    attempt: u32,
    recovery_age_ms: u64,
) -> Value {
    let mut none_reasons = Vec::new();
    // Some clients skip EndOfGame and jump straight from WaitingForStats to Lobby.
    // Keep polling eog-stats during the bounded post-game recovery window as long
    // as we already know which game we are recovering.
    let query_eog_stats =
        is_eog_phase(phase) || (matches!(phase, "Lobby" | "None") && expected_game_id.is_some());
    let (eog, eog_request_status, eog_request_error) = if query_eog_stats {
        match client.request(Method::GET, EOG_STATS, None).await {
            Ok(value) => (Some(value), "ok", None),
            Err(error) => {
                none_reasons.push("eog_stats_request_failed");
                (None, "error", Some(error.to_string()))
            }
        }
    } else {
        none_reasons.push("eog_stats_skipped_postgame_recovery");
        (None, "skipped", None)
    };

    let (session, session_request_status, session_request_error) =
        match client.request(Method::GET, GAMEFLOW_SESSION, None).await {
            Ok(value) => (Some(value), "ok", None),
            Err(error) => {
                none_reasons.push("gameflow_session_request_failed");
                (None, "error", Some(error.to_string()))
            }
        };

    let (recent_history, recent_request_status, recent_request_error) = match timeout(
        RECENT_MATCH_VERIFICATION_TIMEOUT,
        client.recent_match_verification(),
    )
    .await
    {
        Ok(Ok(value)) => (Some(value), "ok", None),
        Ok(Err(error)) => {
            none_reasons.push("recent_match_request_failed");
            (None, "error", Some(error.to_string()))
        }
        Err(_) => {
            none_reasons.push("recent_match_request_timeout");
            (
                None,
                "timeout",
                Some("recent match verification timeout".into()),
            )
        }
    };
    let recent_match = recent_history
        .as_ref()
        .and_then(|value| value.get("latest"))
        .cloned();
    let recent_matches = recent_history
        .as_ref()
        .and_then(|value| value.get("matches"))
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let recent_game_id = recent_match
        .as_ref()
        .and_then(|value| json_scalar_id(value.get("gameId")));

    let mut participants = Vec::new();
    let mut missing_name_count = 0;
    let mut missing_tag_count = 0;
    let teams = eog
        .as_ref()
        .and_then(|value| value.get("teams"))
        .and_then(Value::as_array);
    // A restarted client may return the *next* game's EOG while we are
    // recovering the previous game. Such participant rows must never be
    // attributed to the expected game ID. A matching recent-match history
    // entry can still be used by the separate, validated fallback below.
    let eog_matches_expected = eog_stats_match_expected_game(eog.as_ref(), expected_game_id);
    if let Some(teams) = teams.filter(|_| eog_matches_expected) {
        for team in teams {
            let winning = team.get("isWinningTeam").and_then(Value::as_bool);
            for player in team
                .get("players")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(name) = player
                    .get("riotIdGameName")
                    .or_else(|| player.get("summonerName"))
                    .and_then(Value::as_str)
                else {
                    missing_name_count += 1;
                    continue;
                };
                let tag = player
                    .get("riotIdTagline")
                    .or_else(|| player.get("riotIdTagLine"))
                    .and_then(Value::as_str);
                if tag.is_none() {
                    missing_tag_count += 1;
                }
                let mut participant = json!({
                    "gameName": name,
                    "tagLine": tag,
                    "teamId": player.get("teamId").cloned().unwrap_or(Value::Null),
                    "won": player.get("win").cloned().or_else(|| winning.map(Value::Bool)).unwrap_or(Value::Null),
                    "teamPosition": player.get("teamPosition").cloned().unwrap_or(Value::Null),
                    "individualPosition": player.get("individualPosition").cloned().unwrap_or(Value::Null),
                    "lane": player.get("lane").cloned().unwrap_or(Value::Null),
                    "role": player.get("role").cloned().unwrap_or(Value::Null)
                });
                for (name, stat) in [("kills", "CHAMPIONS_KILLED"), ("deaths", "NUM_DEATHS"), ("assists", "ASSISTS")] {
                    if let Some(value) = player.pointer(&format!("/stats/{stat}")).and_then(Value::as_u64)
                        .or_else(|| player.pointer(&format!("/stats/{name}")).and_then(Value::as_u64)) {
                        participant[name] = json!(value);
                    }
                }
                participants.push(participant);
            }
        }
    }
    if !eog_matches_expected {
        none_reasons.push("eog_stats_game_id_mismatch");
    } else if teams.is_none() {
        none_reasons.push("eog_stats_teams_missing");
    }
    if missing_name_count > 0 {
        none_reasons.push("participant_name_missing");
    }
    if missing_tag_count > 0 {
        none_reasons.push("participant_riot_tag_missing");
    }
    if participants.len() < 2 {
        none_reasons.push("participants_less_than_2");
    }

    // Keep only EOG fields Yummi consumes; detailed diagnostics are bounded strings/counts.
    // Riot's complete EOG/session objects are intentionally not forwarded.
    let eog_game_id = eog
        .as_ref()
        .and_then(|value| value.get("gameId").or_else(|| value.get("reportGameId")))
        .and_then(|value| json_scalar_id(Some(value)));
    let session_game_id = session
        .as_ref()
        .and_then(|value| value.pointer("/gameData/gameId"))
        .and_then(|value| json_scalar_id(Some(value)));
    let game_id = expected_game_id
        .map(str::to_owned)
        .or_else(|| eog_game_id.clone())
        .or_else(|| session_game_id.clone());
    let end_of_game_timestamp = eog
        .as_ref()
        .and_then(|value| value.get("endOfGameTimestamp"))
        .cloned()
        .unwrap_or(Value::Null);
    let captured_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    // A client can enter its next lobby while the previous EOG is recovering.
    // Never attach the next game's queue/type/map to the prior gameId.
    let game_data = same_game_session_data(session.as_ref(), game_id.as_deref());
    let game_queue = game_data.and_then(|data| data.get("queue"));
    let same_game_eog = eog.as_ref().filter(|_| eog_matches_expected);
    let queue_id = game_data
        .and_then(|data| data.get("queueId"))
        .or_else(|| game_queue.and_then(|queue| queue.get("id")))
        .or_else(|| same_game_eog.and_then(|data| data.get("queueId")))
        .cloned()
        .unwrap_or(Value::Null);
    let game_type = game_data
        .and_then(|data| data.get("gameType"))
        .or_else(|| same_game_eog.and_then(|data| data.get("gameType")))
        .cloned()
        .unwrap_or(Value::Null);
    let game_mode = game_data
        .and_then(|data| data.get("gameMode"))
        .or_else(|| same_game_eog.and_then(|data| data.get("gameMode")))
        .cloned()
        .unwrap_or(Value::Null);
    let map_id = game_data
        .and_then(|data| data.get("mapId"))
        .or_else(|| game_queue.and_then(|queue| queue.get("mapId")))
        .or_else(|| same_game_eog.and_then(|data| data.get("mapId")))
        .cloned()
        .unwrap_or(Value::Null);

    let mut payload = json!({
        "source":"lcu-agent",
        "gameflowPhase": phase,
        "capturedAt": captured_at_ms.to_string(),
        "capturedAtMs": captured_at_ms,
        "gameId": game_id,
        "expectedGameId": expected_game_id,
        "queueId": queue_id,
        "gameType": game_type,
        "gameMode": game_mode,
        "mapId": map_id,
        "participants": participants,
        "recentMatch": recent_match,
        "recentMatches": recent_matches,
        "eog_none_reason": (!none_reasons.is_empty()).then(|| none_reasons.join(",")),
        "eogStats": {
            "gameId": if eog_matches_expected { eog_game_id.clone() } else { None },
            "endOfGameTimestamp": if eog_matches_expected { end_of_game_timestamp } else { Value::Null }
        },
        "eogDiagnostics": {
            "attempt": attempt,
            "recoveryAgeMs": recovery_age_ms,
            "phase": phase,
            "endpoint": EOG_STATS,
            "eogRequestStatus": eog_request_status,
            "eogRequestError": eog_request_error,
            "sessionRequestStatus": session_request_status,
            "sessionRequestError": session_request_error,
            "recentMatchRequestStatus": recent_request_status,
            "recentMatchRequestError": recent_request_error,
            "expectedGameId": expected_game_id,
            "eogGameId": eog_game_id,
            "sessionGameId": session_game_id,
            "recentMatchGameId": recent_game_id,
            "teamCount": teams.map_or(0, Vec::len),
            "participantCount": participants.len(),
            "recentParticipantCount": recent_match
                .as_ref()
                .and_then(|value| value.get("participants"))
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
        }
    });
    let evidence_source = eog_result_evidence_source(&payload);
    // A valid game-bound result recovered after a League Client restart is
    // still an EOG event, regardless of the current client being in Lobby.
    // Without this normalization the Web API would skip result-pending
    // verification, then discard a one-participant recent-match fallback.
    let persistence_phase =
        eog_persistence_phase(phase, expected_game_id, evidence_source.is_some());
    if persistence_phase != phase {
        payload["gameflowPhase"] = json!(persistence_phase);
    }
    if let Some(diagnostics) = payload
        .get_mut("eogDiagnostics")
        .and_then(Value::as_object_mut)
    {
        diagnostics.insert("evidenceSource".into(), json!(evidence_source));
        diagnostics.insert("persistedPhase".into(), json!(persistence_phase));
        diagnostics.insert("usableEvidence".into(), json!(evidence_source.is_some()));
    }
    payload
}

fn is_lcu_event(text: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let Some(parts) = value.as_array() else {
        return false;
    };
    parts.first().and_then(Value::as_i64) == Some(8)
        && parts.get(1).and_then(Value::as_str) == Some("OnJsonApiEvent")
        && parts
            .get(2)
            .and_then(|payload| payload.get("uri"))
            .and_then(Value::as_str)
            .is_some_and(|uri| matches!(uri, GAMEFLOW_PHASE | READY_CHECK | CHAMP_SELECT | LOBBY))
}

fn push_gameflow_snapshot(
    previous: &mut Option<String>,
    last_emit: &mut Option<Instant>,
    next: String,
    payload: Value,
    events: &mut Vec<(&'static str, Value)>,
) {
    let now = Instant::now();
    let changed = previous.as_deref() != Some(next.as_str());
    let snapshot_due =
        last_emit.is_none_or(|last| now.duration_since(last) >= GAMEFLOW_SNAPSHOT_INTERVAL);
    *previous = Some(next);
    if changed || snapshot_due {
        *last_emit = Some(now);
        events.push(("gameflow_update", payload));
    }
}

fn push_changed(
    previous: &mut Option<String>,
    next: String,
    message_type: &'static str,
    payload: Value,
    events: &mut Vec<(&'static str, Value)>,
) {
    if previous.as_deref() != Some(&next) {
        *previous = Some(next);
        events.push((message_type, payload));
    }
}

fn fingerprint(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn delta_path(path: &[Value]) -> Value {
    Value::Array(path.to_vec())
}

fn push_set_delta(ops: &mut Vec<Value>, path: &[Value], value: &Value) {
    ops.push(json!(["s", delta_path(path), value]));
}

fn json_delta_ops(previous: &Value, next: &Value, path: &mut Vec<Value>, ops: &mut Vec<Value>) {
    if previous == next {
        return;
    }

    match (previous, next) {
        (Value::Object(previous), Value::Object(next)) => {
            let mut keys = previous
                .keys()
                .chain(next.keys())
                .cloned()
                .collect::<Vec<_>>();
            keys.sort();
            keys.dedup();

            for key in keys {
                path.push(Value::String(key.clone()));
                match (previous.get(&key), next.get(&key)) {
                    (Some(before), Some(after)) => json_delta_ops(before, after, path, ops),
                    (None, Some(after)) => push_set_delta(ops, path, after),
                    (Some(_), None) => ops.push(json!(["d", delta_path(path)])),
                    (None, None) => {}
                }
                path.pop();
            }
        }
        (Value::Array(previous), Value::Array(next)) => {
            if let Some(participant_index) = live_items_participant_index(path) {
                if push_live_item_delta_ops(participant_index, previous, next, ops) {
                    return;
                }
            }
            let common = previous.len().min(next.len());
            for index in 0..common {
                path.push(json!(index));
                json_delta_ops(&previous[index], &next[index], path, ops);
                path.pop();
            }
            if next.len() > previous.len() {
                ops.push(json!([
                    "a",
                    delta_path(path),
                    next[previous.len()..].to_vec()
                ]));
            } else if next.len() < previous.len() {
                ops.push(json!(["t", delta_path(path), next.len()]));
            }
        }
        _ => push_set_delta(ops, path, next),
    }
}

fn live_game_delta_frame(
    previous: Option<&Value>,
    payload: &Value,
    stream_id: &str,
    seq: u64,
) -> Value {
    let game_id = payload
        .pointer("/game/id")
        .cloned()
        .or_else(|| payload.pointer("/game/game_id").cloned())
        .unwrap_or(Value::Null);
    let captured_at_ms = payload
        .get("captured_at_ms")
        .cloned()
        .unwrap_or(Value::Null);

    let Some(previous) = previous else {
        return json!({
            "format": "live-delta-v1",
            "stream_id": stream_id,
            "seq": seq,
            "base_seq": 0,
            "kind": "full",
            "game_id": game_id,
            "captured_at_ms": captured_at_ms,
            "state": payload
        });
    };

    let mut ops = Vec::new();
    json_delta_ops(previous, payload, &mut Vec::new(), &mut ops);
    json!({
        "format": "live-delta-v1",
        "stream_id": stream_id,
        "seq": seq,
        "base_seq": seq.saturating_sub(1),
        "kind": "delta",
        "game_id": game_id,
        "captured_at_ms": captured_at_ms,
        "ops": ops
    })
}

// Pause is evidence from consecutive successful local Live Client reads,
// never inferred from a missing WebSocket packet or from a disconnected Agent.
#[derive(Default)]
struct LiveGameClock {
    game_id: Option<String>,
    clock: Option<f64>,
    last_sample: Option<Instant>,
    stationary_since: Option<Instant>,
}

impl LiveGameClock {
    fn observe(&mut self, game_id: &str, clock: Option<f64>, now: Instant) -> Option<bool> {
        let Some(clock) = clock.filter(|clock| clock.is_finite() && *clock >= 0.0) else {
            *self = Self::default();
            return None;
        };
        let continuous = self.game_id.as_deref() == Some(game_id)
            && self.last_sample.is_some_and(|last| now.saturating_duration_since(last) <= LIVE_GAME_PAUSE_MAX_SAMPLE_GAP);
        if !continuous || self.clock.is_none_or(|previous| (clock - previous).abs() > 0.05) {
            self.stationary_since = Some(now);
            self.clock = Some(clock);
        }
        self.game_id = Some(game_id.to_owned());
        self.last_sample = Some(now);
        Some(continuous && self.stationary_since.is_some_and(|since| now.saturating_duration_since(since) >= LIVE_GAME_PAUSE_CONFIRM))
    }
}

fn live_game_heartbeat_due(previous: Option<&Value>, next: &Value) -> bool {
    let Some(previous_ms) = previous.and_then(|value| value.get("captured_at_ms")).and_then(Value::as_u64) else {
        return false;
    };
    next.get("captured_at_ms").and_then(Value::as_u64)
        .is_some_and(|next_ms| next_ms.saturating_sub(previous_ms) >= LIVE_GAME_HEARTBEAT_MS)
}

fn push_live_game_changed(
    previous_fingerprint: &mut Option<String>,
    previous_state: &mut Option<Value>,
    stream_id: &mut Option<String>,
    seq: &mut u64,
    delta_enabled: bool,
    next_fingerprint: String,
    payload: Value,
    events: &mut Vec<(&'static str, Value)>,
) {
    if previous_fingerprint.as_deref() == Some(next_fingerprint.as_str())
        && !live_game_heartbeat_due(previous_state.as_ref(), &payload)
    {
        return;
    }

    let frame = if delta_enabled {
        if stream_id.is_none() {
            *stream_id = Some(Uuid::new_v4().to_string());
            *seq = 0;
        }
        *seq = seq.saturating_add(1);
        live_game_delta_frame(
            previous_state.as_ref(),
            &payload,
            stream_id.as_deref().expect("live stream id initialized"),
            *seq,
        )
    } else {
        *stream_id = None;
        *seq = 0;
        payload.clone()
    };
    *previous_fingerprint = Some(next_fingerprint);
    *previous_state = Some(payload);
    events.push(("live_game_update", frame));
}

fn champ_select_fingerprint(value: &Value) -> String {
    let mut stable = value.clone();
    if let Some(object) = stable.as_object_mut() {
        object.remove("timer_ms");
        if let Some(timer) = object.get_mut("timer").and_then(Value::as_object_mut) {
            timer.remove("remaining_ms");
            timer.remove("captured_at_ms");
        }
    }
    fingerprint(&stable)
}

fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn live_game_fingerprint(value: &Value, respawn_samples: &mut HashMap<String, u8>) -> String {
    let mut stable = value.clone();
    if let Some(object) = stable.as_object_mut() {
        // Wall-clock / continuously advancing game clock values must not make an
        // otherwise identical live state look changed. The original payload still
        // carries these timestamps when a meaningful state change is emitted.
        object.remove("captured_at_ms");
        object.remove("match_created_at_ms");

        if let Some(game) = object.get_mut("game").and_then(Value::as_object_mut) {
            game.remove("time_seconds");
        }

        if let Some(participants) = object.get_mut("participants").and_then(Value::as_array_mut) {
            let mut alive_keys = Vec::new();
            for (index, participant) in participants.iter_mut().enumerate() {
                let Some(row) = participant.as_object_mut() else {
                    continue;
                };
                let key = participant_fingerprint_key(row, index);
                let is_dead = row.get("is_dead").and_then(Value::as_bool).unwrap_or(false);

                // ward_score and creep_score remain in emitted payloads, but changes
                // to either value alone are too noisy to trigger a network update.
                // Keep slot positions meaningful so swaps emit compact item-slot ops.
                // Item display names are ignored for dedupe; id + count per slot drive changes.
                row.remove("ward_score");
                row.remove("creep_score");
                normalize_live_items(row);

                // respawn_timer is a continuously decreasing float. Preserve exactly
                // two post-death samples in the outgoing payload, but dedupe on a
                // bounded sample phase (1 -> 2 -> 2...) so the countdown itself does
                // not cause endless updates. is_dead still catches the actual revive.
                row.remove("respawn_timer");
                if is_dead {
                    let sample = respawn_samples.entry(key).or_insert(0);
                    *sample = (*sample + 1).min(2);
                    row.insert("respawn_sample_phase".to_string(), Value::from(*sample));
                } else {
                    alive_keys.push(key);
                }
            }
            for key in alive_keys {
                respawn_samples.remove(&key);
            }
        }
    }
    fingerprint(&stable)
}

fn participant_fingerprint_key(
    participant: &serde_json::Map<String, Value>,
    index: usize,
) -> String {
    for field in ["riot_id", "summoner_name", "riot_id_game_name"] {
        if let Some(value) = participant
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return format!("{field}:{value}");
        }
    }
    format!("index:{index}")
}

fn normalize_live_items(participant: &mut serde_json::Map<String, Value>) {
    let Some(items) = participant.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };

    // Keep the seven LCU inventory slots stable (0..=6) so slot swaps trigger
    // an item event. Ignore display-name metadata for dedupe; id + count are
    // enough to detect meaningful inventory changes.
    for item in items.iter_mut() {
        let Some(record) = item.as_object() else {
            continue;
        };
        let id = record.get("id").cloned().unwrap_or(Value::Null);
        let count = record
            .get("count")
            .cloned()
            .unwrap_or_else(|| Value::from(1));
        *item = json!({"id": id, "count": count});
    }
}

fn live_items_participant_index(path: &[Value]) -> Option<usize> {
    if path.len() != 3
        || path[0].as_str() != Some("participants")
        || path[2].as_str() != Some("items")
    {
        return None;
    }
    path[1]
        .as_u64()
        .filter(|index| *index < LIVE_GAME_PARTICIPANT_COUNT as u64)
        .map(|index| index as usize)
}

fn live_item_identity(value: &Value) -> Option<(&Value, Option<&str>)> {
    let row = value.as_object()?;
    Some((row.get("id")?, row.get("name").and_then(Value::as_str)))
}

fn live_item_count(value: &Value) -> Option<i64> {
    value.as_object()?.get("count").and_then(Value::as_i64)
}

fn push_live_item_delta_ops(
    participant_index: usize,
    previous: &[Value],
    next: &[Value],
    ops: &mut Vec<Value>,
) -> bool {
    if previous.len() != 7 || next.len() != 7 {
        return false;
    }

    let mut working = previous.to_vec();
    for slot in 0..7 {
        if working[slot] == next[slot] {
            continue;
        }

        // Prefer one swap/move op when the exact desired item currently lives in
        // another slot. Swapping with null also represents a move to an empty slot.
        if !next[slot].is_null() {
            if let Some(source_slot) = (0..7).find(|source_slot| {
                *source_slot != slot
                    && working[*source_slot] == next[slot]
                    && working[*source_slot] != next[*source_slot]
            }) {
                ops.push(json!(["is", participant_index, slot, source_slot]));
                working.swap(slot, source_slot);
                if working[slot] == next[slot] {
                    continue;
                }
            }
        }

        let same_identity = match (
            live_item_identity(&working[slot]),
            live_item_identity(&next[slot]),
        ) {
            (Some((before_id, before_name)), Some((after_id, after_name))) => {
                before_id == after_id && before_name == after_name
            }
            _ => false,
        };
        if same_identity {
            if let (Some(before_count), Some(after_count)) = (
                live_item_count(&working[slot]),
                live_item_count(&next[slot]),
            ) {
                let delta = after_count - before_count;
                if delta != 0 {
                    ops.push(json!(["ic", participant_index, slot, delta]));
                    working[slot] = next[slot].clone();
                    continue;
                }
            }
        }

        if next[slot].is_null() {
            ops.push(json!(["ir", participant_index, slot]));
            working[slot] = Value::Null;
            continue;
        }

        let Some(item) = next[slot].as_object() else {
            return false;
        };
        let Some(id) = item.get("id") else {
            return false;
        };
        let name = item.get("name").cloned().unwrap_or(Value::Null);
        let count = item.get("count").cloned().unwrap_or_else(|| Value::from(1));
        ops.push(json!(["ia", participant_index, slot, id, name, count]));
        working[slot] = next[slot].clone();
    }

    debug_assert_eq!(working, next);
    true
}

fn league_presence_riot_id(value: &Value) -> Option<String> {
    let name = value.get("gameName").or_else(|| value.get("riotIdGameName"))?.as_str()?.trim();
    let tag = value.get("tagLine").or_else(|| value.get("riotIdTagLine")).or_else(|| value.get("riotIdTagline"))?.as_str()?.trim();
    if name.is_empty() || tag.is_empty() || name.contains('#') || tag.contains('#') || name.chars().chain(tag.chars()).any(char::is_control) {
        return None;
    }
    let id = format!("{name}#{tag}");
    (id.len() <= 128).then_some(id)
}

fn ready_check_payload(value: &Value) -> Value {
    let state = value.get("state").and_then(Value::as_str).unwrap_or("");
    let player_response = value
        .get("playerResponse")
        .and_then(Value::as_str)
        .unwrap_or("");
    let active = matches!(state, "InProgress" | "Waiting")
        && matches!(player_response, "" | "None" | "Pending");
    json!({"active": active, "state": state, "player_response": player_response})
}

fn champ_select_payload(value: &Value) -> Value {
    let Some(session) = value.as_object() else {
        return json!({"active": false});
    };
    let local_cell_id = session
        .get("localPlayerCellId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let actions = session
        .get("actions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .map(|action| {
            json!({
                "id": action.get("id").cloned().unwrap_or(Value::Null),
                "type": action.get("type").cloned().unwrap_or(Value::String(String::new())),
                "champion_id": action.get("championId").cloned().unwrap_or(Value::from(0)),
                "completed": action.get("completed").and_then(Value::as_bool).unwrap_or(false),
                "is_ally_action": action.get("isAllyAction").and_then(Value::as_bool).unwrap_or(false),
                "is_in_progress": action.get("isInProgress").and_then(Value::as_bool).unwrap_or(false),
                "actor_cell_id": action.get("actorCellId").cloned().unwrap_or(Value::from(-1)),
            })
        })
        .collect::<Vec<_>>();
    let is_spectating = session
        .get("isSpectating")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let current_action = actions.iter().find(|action| {
        if action.get("is_in_progress").and_then(Value::as_bool) != Some(true) {
            return false;
        }
        if is_spectating {
            return true;
        }
        action.get("is_ally_action").and_then(Value::as_bool) == Some(true)
            && action
                .get("actor_cell_id")
                .and_then(Value::as_i64)
                .is_none_or(|cell| cell < 0 || cell == local_cell_id)
    });
    let timer = session.get("timer");
    let remaining_ms = timer
        .and_then(|timer| timer.get("adjustedTimeLeftInPhase"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let total_ms = timer
        .and_then(|timer| timer.get("totalTimeInPhase"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let captured_at_ms = wall_clock_ms();
    let phase_end_at_ms = timer
        .and_then(|timer| timer.get("phaseEndTimeInEpochMs"))
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .or_else(|| {
            timer
                .and_then(|timer| timer.get("internalNowInEpochMs"))
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
                .map(|now| now.saturating_add(remaining_ms as u64))
        });
    json!({
        "active": true,
        "game_id": champ_select_game_id(value),
        "phase": timer.and_then(|timer| timer.get("phase")).and_then(Value::as_str).unwrap_or(""),
        "timer_ms": remaining_ms,
        "timer": {
            "remaining_ms": remaining_ms,
            "total_ms": total_ms,
            "captured_at_ms": captured_at_ms,
            "phase_end_at_ms": phase_end_at_ms,
            "authoritative_epoch": phase_end_at_ms.is_some(),
        },
        "local_cell_id": local_cell_id,
        "is_spectating": is_spectating,
        "my_team": team_payload(session.get("myTeam")),
        "their_team": team_payload(session.get("theirTeam")),
        "actions": actions,
        "current_action": current_action.cloned().unwrap_or(Value::Null),
    })
}

fn spectator_member_side(member: &Value) -> Option<&'static str> {
    match member.get("team").and_then(Value::as_i64) {
        Some(1 | 100) => Some("blue"),
        Some(2 | 200) => Some("red"),
        _ => None,
    }
}

fn push_unique_pick(picks: &mut Vec<Value>, champion_id: u64) {
    if champion_id == 0
        || picks
            .iter()
            .any(|value| value.as_u64() == Some(champion_id))
    {
        return;
    }
    picks.push(Value::from(champion_id));
}

fn spectator_champ_select_picks(session: &Value) -> Option<Value> {
    let mut blue = Vec::new();
    let mut red = Vec::new();
    let mut cell_sides: Vec<(i64, &'static str)> = Vec::new();
    for team_key in ["myTeam", "theirTeam"] {
        for member in session
            .get(team_key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(side) = spectator_member_side(member) else {
                continue;
            };
            if let Some(cell_id) = member.get("cellId").and_then(Value::as_i64) {
                cell_sides.push((cell_id, side));
            }
            if let Some(champion_id) = positive_champion_id(member) {
                push_unique_pick(
                    if side == "blue" { &mut blue } else { &mut red },
                    champion_id,
                );
            }
        }
    }
    for action in session
        .get("actions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
    {
        if action.get("completed").and_then(Value::as_bool) != Some(true)
            || action.get("type").and_then(Value::as_str) != Some("pick")
        {
            continue;
        }
        let Some(champion_id) = positive_champion_id(action) else {
            continue;
        };
        let Some(actor_cell_id) = action.get("actorCellId").and_then(Value::as_i64) else {
            continue;
        };
        let Some((_, side)) = cell_sides
            .iter()
            .find(|(cell_id, _)| *cell_id == actor_cell_id)
        else {
            continue;
        };
        push_unique_pick(
            if *side == "blue" { &mut blue } else { &mut red },
            champion_id,
        );
    }
    if blue.is_empty() && red.is_empty() {
        return None;
    }
    Some(json!({"blue": blue, "red": red}))
}

fn prefer_more_complete_picks(primary: Option<Value>, fallback: Option<Value>) -> Option<Value> {
    if primary.is_none() {
        return fallback;
    }
    if fallback.is_none() {
        return primary;
    }
    let primary = primary.unwrap_or_default();
    let fallback = fallback.unwrap_or_default();
    let choose = |side: &str| {
        let first = primary
            .get(side)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let second = fallback
            .get(side)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if second.len() > first.len() {
            second
        } else {
            first
        }
    };
    let blue = choose("blue");
    let red = choose("red");
    if blue.is_empty() && red.is_empty() {
        None
    } else {
        Some(json!({"blue": blue, "red": red}))
    }
}

fn spectator_identity_keys(value: &Value) -> Vec<String> {
    let mut keys = Vec::new();
    for field in [
        "summonerInternalName",
        "puuid",
        "summonerId",
        "summonerName",
        "riotId",
        "riotIdGameName",
    ] {
        let Some(raw) = value.get(field) else {
            continue;
        };
        let text = match raw {
            Value::String(value) => value.trim().to_ascii_lowercase(),
            Value::Number(value) => value.to_string(),
            _ => String::new(),
        };
        if !text.is_empty() && !keys.contains(&text) {
            keys.push(text);
        }
    }
    keys
}

fn positive_champion_id(value: &Value) -> Option<u64> {
    value
        .get("championId")
        .and_then(Value::as_u64)
        .filter(|champion_id| *champion_id > 0)
}

fn spectator_team_picks(team: Option<&Value>, selections: &[Value]) -> Vec<Value> {
    let mut picks = Vec::new();
    for member in team.and_then(Value::as_array).into_iter().flatten() {
        let champion_id = positive_champion_id(member).or_else(|| {
            let member_keys = spectator_identity_keys(member);
            if member_keys.is_empty() {
                return None;
            }
            selections.iter().find_map(|selection| {
                let selection_keys = spectator_identity_keys(selection);
                if member_keys
                    .iter()
                    .any(|member_key| selection_keys.contains(member_key))
                {
                    positive_champion_id(selection)
                } else {
                    None
                }
            })
        });
        if let Some(champion_id) = champion_id {
            picks.push(Value::from(champion_id));
        }
    }
    picks
}

fn spectator_gameflow_picks(session: &Value) -> Option<Value> {
    let game_data = session.get("gameData")?;
    let selections = game_data
        .get("playerChampionSelections")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let blue = spectator_team_picks(game_data.get("teamOne"), &selections);
    let red = spectator_team_picks(game_data.get("teamTwo"), &selections);
    if blue.is_empty() && red.is_empty() {
        return None;
    }
    Some(json!({
        "blue": blue,
        "red": red,
    }))
}

fn team_payload(value: Option<&Value>) -> Vec<Value> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|member| json!({
            "cell_id": member.get("cellId").cloned().unwrap_or(Value::from(0)),
            "summoner_name": member.get("summonerName").cloned().unwrap_or(Value::String(String::new())),
            "assigned_position": member.get("assignedPosition").cloned().unwrap_or(Value::String(String::new())),
            "champion_id": member.get("championId").cloned().unwrap_or(Value::from(0)),
            "champion_pick_intent": member.get("championPickIntent").cloned().unwrap_or(Value::from(0)),
            "team": member.get("team").cloned().unwrap_or(Value::Null),
        }))
        .collect()
}

fn party_payload(value: &Value) -> Value {
    let members = value.get("members").and_then(Value::as_array);
    let in_lobby = value
        .pointer("/gameConfig/queueId")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        > 0
        || members.is_some_and(|members| !members.is_empty());
    let riot_ids_in_party = members
        .into_iter()
        .flatten()
        .filter_map(|member| {
            let name = member
                .get("riotIdGameName")
                .or_else(|| member.get("gameName"))?
                .as_str()?;
            let tag = member
                .get("riotIdTagLine")
                .or_else(|| member.get("riotIdTagline"))
                .or_else(|| member.get("gameTag"))?
                .as_str()?;
            Some(format!("{name}#{tag}"))
        })
        .collect::<Vec<_>>();
    json!({"in_lobby": in_lobby, "riot_ids_in_party": riot_ids_in_party})
}

fn participant_status(phase: &str, party: &Value) -> Value {
    let status = match phase {
        "InProgress" | "PreEndOfGame" => "in_game",
        "ChampSelect" => "champ_select",
        "Lobby" if party.get("in_lobby").and_then(Value::as_bool) == Some(true) => "lobby",
        _ => "waiting",
    };
    json!({"status": status, "phase": phase, "game_started_at_ms": Value::Null, "lcu_ready": true, "agent_online": true})
}

fn valid_custom_discovery_roster(data: &Value) -> bool {
    let Some(rows) = data.get("participants").and_then(Value::as_array) else {
        return false;
    };
    let Some(active) = data.get("active_player_riot_id").and_then(Value::as_str) else {
        return false;
    };
    let valid_id = |id: &str| id.split_once('#').is_some_and(|(name, tag)| {
        !name.trim().is_empty() && !tag.trim().is_empty()
    });
    if !valid_id(active) {
        return false;
    }
    let aram = data.pointer("/game/map_number").and_then(Value::as_i64) == Some(12);
    if (aram && (rows.is_empty() || rows.len() > 10)) || (!aram && rows.len() != 10) {
        return false;
    }
    let mut ids = HashSet::new();
    let (mut blue, mut red) = (0usize, 0usize);
    for player in rows {
        let riot = player.get("riot_id").and_then(Value::as_str)
            .filter(|id| valid_id(id))
            .map(str::to_owned)
            .or_else(|| {
                let name = player.get("riot_id_game_name").and_then(Value::as_str)?;
                let tag = player.get("riot_id_tag_line").and_then(Value::as_str)?;
                let id = format!("{}#{}", name.trim(), tag.trim());
                valid_id(&id).then_some(id)
            })
            .or_else(|| player.get("summoner_name").and_then(Value::as_str)
                .filter(|id| valid_id(id)).map(str::to_owned));
        let Some(riot) = riot else {
            // ARAM may have bots/anonymous slots; Web only requires the actor
            // identity and a bounded player list for an observation.
            if aram { continue; }
            return false;
        };
        if !ids.insert(riot.trim().to_lowercase()) && !aram {
            return false;
        }
        if !aram {
            if player.get("is_bot").and_then(Value::as_bool) == Some(true) {
                return false;
            }
            match player.get("team").and_then(Value::as_str) {
                Some("ORDER" | "BLUE" | "100") => blue += 1,
                Some("CHAOS" | "RED" | "200") => red += 1,
                _ => return false,
            }
        }
    }
    ids.contains(&active.trim().to_lowercase()) && (aram || (blue == 5 && red == 5))
}

fn should_collect_live_game(
    live_game_polling: Option<bool>,
    custom_game_id: Option<&str>,
    discovery_sampled_game_id: Option<&str>,
) -> bool {
    live_game_polling.unwrap_or(true)
        || custom_game_id.is_some_and(|id| Some(id) != discovery_sampled_game_id)
}

fn live_game_payload(value: &Value, events: Option<&Value>) -> Option<Value> {
    live_game_payload_at(value, events, unix_now_ms())
}

fn apply_authoritative_live_game_id(payload: &mut Value, game_id: Option<&str>) {
    let Some(game_id) = game_id else {
        return;
    };
    let Some(game) = payload.get_mut("game").and_then(Value::as_object_mut) else {
        return;
    };
    game.insert("id".into(), Value::String(game_id.to_owned()));
    game.insert("game_id".into(), Value::String(game_id.to_owned()));
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn rounded_live_number(value: Option<&Value>) -> Value {
    let Some(value) = value else {
        return Value::Null;
    };
    if value.as_i64().is_some() || value.as_u64().is_some() {
        return value.clone();
    }
    let Some(number) = value.as_f64() else {
        return value.clone();
    };
    if !number.is_finite() {
        return Value::Null;
    }
    let rounded = (number * 1_000.0).round() / 1_000.0;
    json!(rounded)
}

/// The Live Client API's activePlayer identifies the Agent owner, whereas
/// `allPlayers` contains every player. A unique name match is required when
/// the activePlayer block omits Riot ID; never guess from roster order.
fn live_active_player_riot_id(value: &Value, players: &[Value]) -> Option<String> {
    fn from_row(row: &Value) -> Option<String> {
        if let Some(id) = row.get("riotId").and_then(Value::as_str) {
            if id
                .split_once('#')
                .is_some_and(|(name, tag)| !name.trim().is_empty() && !tag.trim().is_empty())
            {
                return Some(id.trim().to_string());
            }
        }
        let game_name = row
            .get("riotIdGameName")
            .or_else(|| row.get("gameName"))
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty());
        let tag_line = row
            .get("riotIdTagLine")
            .or_else(|| row.get("tagLine"))
            .and_then(Value::as_str)
            .filter(|tag| !tag.trim().is_empty());
        if let (Some(name), Some(tag)) = (game_name, tag_line) {
            return Some(format!("{}#{}", name.trim(), tag.trim()));
        }
        row.get("summonerName")
            .and_then(Value::as_str)
            .filter(|name| {
                name.split_once('#')
                    .is_some_and(|(n, t)| !n.trim().is_empty() && !t.trim().is_empty())
            })
            .map(str::to_owned)
    }
    let active = value.get("activePlayer")?.as_object()?;
    let active = Value::Object(active.clone());
    if let Some(id) = from_row(&active) {
        return Some(id);
    }
    let active_name = active.get("summonerName")?.as_str()?.trim();
    if active_name.is_empty() {
        return None;
    }
    let matches = players
        .iter()
        .filter(|row| {
            row.get("summonerName")
                .and_then(Value::as_str)
                .is_some_and(|name| name.trim().eq_ignore_ascii_case(active_name))
        })
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return None;
    }
    from_row(matches[0])
}

fn live_game_payload_at(
    value: &Value,
    events: Option<&Value>,
    captured_at_ms: u64,
) -> Option<Value> {
    let game_data = value.get("gameData")?.as_object()?;
    let players = value
        .get("allPlayers")
        .or_else(|| value.get("players"))
        .and_then(Value::as_array)?;
    let aram = matches!(game_data.get("gameMode").and_then(Value::as_str), Some("ARAM" | "KIWI" | "ARAM_MAYHEM"))
        && game_data.get("mapNumber").and_then(Value::as_i64) == Some(12);
    if players.len() != LIVE_GAME_PARTICIPANT_COUNT
        && !(aram && !players.is_empty() && players.len() <= 10) {
        return None;
    }

    let participants = players.iter().map(live_player_payload).collect::<Vec<_>>();
    let match_created_at_ms = game_data
        .get("gameTime")
        .and_then(Value::as_f64)
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map(|seconds| captured_at_ms.saturating_sub((seconds * 1000.0).round() as u64));
    Some(json!({
        "source": "lcu-agent",
        "client_mode": live_client_mode(value.get("activePlayer")),
        // Only the local player's verified Riot ID; needed to assign standalone
        // FreeRank position without trusting a matching Discord display name.
        "active_player_riot_id": live_active_player_riot_id(value, players),
        "phase": "InProgress",
        "captured_at_ms": captured_at_ms,
        "match_created_at_ms": match_created_at_ms,
        "game": {
            "id": game_data.get("gameId").cloned().unwrap_or(Value::Null),
            "game_id": game_data.get("gameId").cloned().unwrap_or(Value::Null),
            "mode": game_data.get("gameMode").cloned().unwrap_or(Value::Null),
            "game_mode": game_data.get("gameMode").cloned().unwrap_or(Value::Null),
            "game_type": game_data.get("gameType").cloned().unwrap_or(Value::Null),
            "queue_id": game_data.get("queueId").cloned().unwrap_or(Value::Null),
            "map": game_data.get("mapName").cloned().unwrap_or(Value::Null),
            "map_name": game_data.get("mapName").cloned().unwrap_or(Value::Null),
            "map_number": game_data.get("mapNumber").cloned().unwrap_or(Value::Null),
            "terrain": game_data.get("mapTerrain").cloned().unwrap_or(Value::Null),
            "time_seconds": rounded_live_number(game_data.get("gameTime"))
        },
        "participants": participants,
        "events": live_events_payload(events),
    }))
}

fn live_client_mode(value: Option<&Value>) -> &'static str {
    let Some(player) = value.and_then(Value::as_object) else {
        return "spectator";
    };
    let has_identity = ["summonerName", "riotId", "riotIdGameName", "gameName"]
        .iter()
        .any(|key| {
            player
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
        });
    if has_identity {
        "player"
    } else {
        "spectator"
    }
}

fn insert_non_null(target: &mut serde_json::Map<String, Value>, key: &str, value: Option<&Value>) {
    if let Some(value) = value.filter(|value| !value.is_null()) {
        target.insert(key.to_string(), value.clone());
    }
}

fn live_events_payload(value: Option<&Value>) -> Vec<Value> {
    let Some(events) = value
        .and_then(|value| value.get("Events").or_else(|| value.get("events")))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    events
        .iter()
        .filter_map(|event| {
            let name = event
                .get("EventName")
                .or_else(|| event.get("eventName"))
                .and_then(Value::as_str)?;
            let assisters = event
                .get("Assisters")
                .or_else(|| event.get("assisters"))
                .and_then(Value::as_array)
                .map(|values| values.iter().filter_map(Value::as_str).collect::<Vec<_>>())
                .unwrap_or_default();

            let mut row = serde_json::Map::new();
            insert_non_null(
                &mut row,
                "id",
                event.get("EventID").or_else(|| event.get("eventId")),
            );
            row.insert("name".into(), Value::String(name.to_string()));
            let time_seconds =
                rounded_live_number(event.get("EventTime").or_else(|| event.get("eventTime")));
            if !time_seconds.is_null() {
                row.insert("time_seconds".into(), time_seconds);
            }
            insert_non_null(
                &mut row,
                "killer_name",
                event.get("KillerName").or_else(|| event.get("killerName")),
            );
            insert_non_null(
                &mut row,
                "victim_name",
                event.get("VictimName").or_else(|| event.get("victimName")),
            );
            insert_non_null(
                &mut row,
                "killer_team",
                event.get("KillerTeam").or_else(|| event.get("killerTeam")),
            );
            insert_non_null(
                &mut row,
                "victim_team",
                event.get("VictimTeam").or_else(|| event.get("victimTeam")),
            );
            insert_non_null(
                &mut row,
                "team",
                event.get("Team").or_else(|| event.get("team")),
            );
            insert_non_null(
                &mut row,
                "killer_champion",
                event
                    .get("KillerChampion")
                    .or_else(|| event.get("killerChampion")),
            );
            insert_non_null(
                &mut row,
                "victim_champion",
                event
                    .get("VictimChampion")
                    .or_else(|| event.get("victimChampion")),
            );
            insert_non_null(
                &mut row,
                "multi_kill",
                event
                    .get("MultiKill")
                    .or_else(|| event.get("multiKill"))
                    .or_else(|| event.get("Multikill")),
            );
            if !assisters.is_empty() {
                row.insert("assisters".into(), json!(assisters));
            }
            insert_non_null(
                &mut row,
                "dragon_type",
                event.get("DragonType").or_else(|| event.get("dragonType")),
            );
            insert_non_null(
                &mut row,
                "turret_killed",
                event
                    .get("TurretKilled")
                    .or_else(|| event.get("turretKilled")),
            );
            insert_non_null(
                &mut row,
                "inhibitor_killed",
                event
                    .get("InhibKilled")
                    .or_else(|| event.get("inhibKilled")),
            );
            insert_non_null(
                &mut row,
                "monster_type",
                event
                    .get("MonsterType")
                    .or_else(|| event.get("monsterType")),
            );
            Some(Value::Object(row))
        })
        .collect()
}

fn live_player_payload(player: &Value) -> Value {
    let scores = player.get("scores");
    let mut items = vec![Value::Null; 7];
    if let Some(raw_items) = player.get("items").and_then(Value::as_array) {
        for item in raw_items {
            let Some(slot) = item
                .get("slot")
                .and_then(Value::as_u64)
                .filter(|slot| *slot <= 6)
                .map(|slot| slot as usize)
            else {
                continue;
            };
            items[slot] = json!({
                "id": item.get("itemID").or_else(|| item.get("id")).cloned().unwrap_or(Value::Null),
                "name": item
                    .get("displayName")
                    .or_else(|| item.get("name"))
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
                "count": item.get("count").cloned().unwrap_or(Value::from(1))
            });
        }
    }
    json!({
        "summoner_name": player.get("summonerName").cloned().unwrap_or(Value::Null),
        "riot_id": player.get("riotId").or_else(|| player.get("riot_id")).cloned().unwrap_or(Value::Null),
        "riot_id_game_name": player.get("riotIdGameName").or_else(|| player.get("gameName")).cloned().unwrap_or(Value::Null),
        "riot_id_tag_line": player.get("riotIdTagLine").or_else(|| player.get("tagLine")).cloned().unwrap_or(Value::Null),
        "champion_name": player.get("championName").cloned().unwrap_or(Value::Null),
        "raw_champion_name": player.get("rawChampionName").cloned().unwrap_or(Value::Null),
        "team": player.get("team").cloned().unwrap_or(Value::Null),
        "position": player.get("position").cloned().unwrap_or(Value::Null),
        "is_bot": player.get("isBot").cloned().unwrap_or(Value::Bool(false)),
        "is_dead": player.get("isDead").cloned().unwrap_or(Value::Bool(false)),
        "respawn_timer": rounded_live_number(player.get("respawnTimer")),
        "level": player.get("level").cloned().unwrap_or(Value::Null),
        "skin_id": player.get("skinID").cloned().unwrap_or(Value::Null),
        "gold": rounded_live_number(player.get("gold").or_else(|| player.get("currentGold"))),
        "kills": scores.and_then(|value| value.get("kills")).cloned().unwrap_or(Value::from(0)),
        "deaths": scores.and_then(|value| value.get("deaths")).cloned().unwrap_or(Value::from(0)),
        "assists": scores.and_then(|value| value.get("assists")).cloned().unwrap_or(Value::from(0)),
        "creep_score": scores
            .map(|value| rounded_live_number(value.get("creepScore")))
            .unwrap_or(Value::from(0)),
        "ward_score": scores
            .map(|value| rounded_live_number(value.get("wardScore")))
            .unwrap_or(Value::from(0)),
        "runes": player.get("runes").cloned().unwrap_or(Value::Null),
        "items": items,
        "summoner_spells": player.get("summonerSpells").cloned().unwrap_or(Value::Null)
    })
}

#[cfg(test)]
mod tests {

    #[test]
    fn incomplete_custom_roster_remains_eligible_for_retry() {
        let rows = (0..10).map(|i| json!({
            "riot_id": format!("Player{i}#KR1"),
            "team": if i < 5 { "ORDER" } else { "CHAOS" },
        })).collect::<Vec<_>>();
        let valid = json!({"active_player_riot_id": "Player0#KR1",
            "game": {"map_number": 11}, "participants": rows});
        assert!(valid_custom_discovery_roster(&valid));
        let mut incomplete = valid.clone();
        incomplete["participants"][0]["riot_id"] = Value::Null;
        assert!(!valid_custom_discovery_roster(&incomplete));
        let mut duplicate = valid.clone();
        duplicate["participants"][1]["riot_id"] = json!("Player0#KR1");
        assert!(!valid_custom_discovery_roster(&duplicate));
        let mut incorrect_side = valid.clone();
        incorrect_side["participants"][0]["team"] = json!("CHAOS");
        assert!(!valid_custom_discovery_roster(&incorrect_side));
    }

    #[test]
    fn relay_resync_rearms_one_shot_discovery_after_reconnect() {
        let mut poller = LcuEventPoller::default();
        poller.custom_discovery_sampled_game_id = Some("game-1".to_owned());
        poller.force_live_game_resync();
        assert_eq!(poller.custom_discovery_sampled_game_id, None);
    }

    #[test]
    fn unobserved_custom_game_is_sampled_once_without_live_subscribers() {
        assert!(should_collect_live_game(Some(false), Some("game-1"), None));
        assert!(!should_collect_live_game(Some(false), Some("game-1"), Some("game-1")));
        assert!(should_collect_live_game(Some(false), Some("game-2"), Some("game-1")));
        assert!(!should_collect_live_game(Some(false), None, Some("game-1")));
        assert!(should_collect_live_game(Some(true), Some("game-1"), Some("game-1")));
        assert!(should_collect_live_game(None, None, None));
    }

    #[test]
    fn gameflow_mode_evidence_requires_the_same_actual_game_id() {
        let session = json!({"gameData": {
            "gameId": 8461234568_i64,
            "queueId": 420,
            "gameType": "MATCHED_GAME",
            "gameMode": "CLASSIC",
            "mapId": 11
        }});
        assert!(same_game_session_data(Some(&session), Some("8461234567")).is_none());
        assert!(same_game_session_data(Some(&session), None).is_none());
        let same = same_game_session_data(Some(&session), Some("8461234568")).unwrap();
        assert_eq!(same["queueId"], 420);
    }
    use super::*;

    #[test]
    fn gameflow_snapshot_reemits_unchanged_phase_after_interval() {
        let mut previous = Some("ChampSelect".to_string());
        let mut last_emit = Some(Instant::now() - GAMEFLOW_SNAPSHOT_INTERVAL);
        let mut events = Vec::new();

        push_gameflow_snapshot(
            &mut previous,
            &mut last_emit,
            "ChampSelect".to_string(),
            json!({"phase": "ChampSelect", "lcu_ready": true}),
            &mut events,
        );

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "gameflow_update");
        assert_eq!(events[0].1["phase"], "ChampSelect");

        events.clear();
        push_gameflow_snapshot(
            &mut previous,
            &mut last_emit,
            "ChampSelect".to_string(),
            json!({"phase": "ChampSelect", "lcu_ready": true}),
            &mut events,
        );
        assert!(events.is_empty());

        push_gameflow_snapshot(
            &mut previous,
            &mut last_emit,
            "InProgress".to_string(),
            json!({"phase": "InProgress", "lcu_ready": true}),
            &mut events,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].1["phase"], "InProgress");
    }

    #[test]
    fn eog_recovery_accepts_late_connection_and_retries_after_interval() {
        assert!(should_attempt_eog_recovery(
            "WaitingForStats",
            None,
            false,
            None,
            Some(Instant::now()),
            None,
        ));
        assert!(!should_attempt_eog_recovery(
            "WaitingForStats",
            Some("WaitingForStats"),
            false,
            Some(Instant::now()),
            Some(Instant::now()),
            Some("200"),
        ));
    }

    #[test]
    fn eog_recovery_polls_every_two_seconds_during_initial_end_transition() {
        let now = Instant::now();
        assert!(should_attempt_eog_recovery(
            "WaitingForStats",
            Some("WaitingForStats"),
            false,
            Some(now - Duration::from_secs(3)),
            Some(now - Duration::from_secs(10)),
            Some("8462495671"),
        ));
        assert!(!should_attempt_eog_recovery(
            "WaitingForStats",
            Some("WaitingForStats"),
            false,
            Some(now - Duration::from_secs(1)),
            Some(now - Duration::from_secs(10)),
            Some("8462495671"),
        ));
    }

    #[test]
    fn eog_recovery_backs_off_and_stops_after_grace_period() {
        let now = Instant::now();
        assert!(!should_attempt_eog_recovery(
            "EndOfGame",
            Some("EndOfGame"),
            false,
            Some(now - Duration::from_secs(3)),
            Some(now - Duration::from_secs(30)),
            Some("8462495671"),
        ));
        assert!(should_attempt_eog_recovery(
            "Lobby",
            Some("EndOfGame"),
            false,
            Some(now - Duration::from_secs(6)),
            Some(now - Duration::from_secs(30)),
            Some("8462495671"),
        ));
        assert!(!should_attempt_eog_recovery(
            "EndOfGame",
            Some("EndOfGame"),
            false,
            Some(now - Duration::from_secs(6)),
            Some(now - EOG_POSTGAME_RECOVERY_GRACE - Duration::from_secs(1)),
            Some("8462495671"),
        ));
    }

    #[test]
    fn one_recent_match_win_does_not_complete_eog_recovery() {
        let partial = json!({
            "gameId": "8462495671",
            "participants": [],
            "recentMatch": {
                "gameId": 8462495671_i64,
                "participants": [{
                    "gameName": "검의무희", "tagLine": "CARRY", "teamId": 200, "won": true
                }]
            }
        });
        assert_eq!(
            eog_result_evidence_source(&partial),
            Some("recent_match_game_id")
        );
        assert!(!has_complete_eog_result_participants(&partial));
        assert!(should_attempt_eog_recovery(
            "WaitingForStats",
            Some("WaitingForStats"),
            has_complete_eog_result_participants(&partial),
            Some(Instant::now() - Duration::from_secs(3)),
            Some(Instant::now() - Duration::from_secs(10)),
            Some("8462495671"),
        ));
    }

    #[test]
    fn complete_ten_player_eog_stops_polling_but_rejects_wrong_game_and_duplicates() {
        let participants = (0..10)
            .map(|i| {
                json!({
                    "gameName": format!("Player{i}"), "tagLine": "KR1",
                    "teamId": if i < 5 { 100 } else { 200 }, "won": i < 5
                })
            })
            .collect::<Vec<_>>();
        let payload = json!({"gameId": "8462495671", "expectedGameId": "8462495671", "participants": participants});
        assert!(has_complete_eog_result_participants(&payload));
        assert!(!should_attempt_eog_recovery(
            "EndOfGame",
            Some("WaitingForStats"),
            has_complete_eog_result_participants(&payload),
            None,
            Some(Instant::now()),
            Some("8462495671"),
        ));
        let mut bad = payload.clone();
        bad["participants"][9]["gameName"] = json!("Player8");
        assert!(!has_complete_eog_result_participants(&bad));
        bad = payload.clone();
        bad["expectedGameId"] = json!("different_game");
        assert!(!has_complete_eog_result_participants(&bad));
        bad = payload;
        bad["participants"][9]["teamId"] = json!(100);
        assert!(!has_complete_eog_result_participants(&bad));
    }

    #[test]
    fn partial_eog_upload_marker_survives_client_restart_without_stopping_retries() {
        let mut poller = LcuEventPoller::default();
        poller.observe_connection(LcuIdentity {
            process_id: 10,
            port: 5000,
        });
        poller.eog_expected_game_id = Some("8462495671".into());
        poller.eog_recovery_started_at = Some(Instant::now());
        poller.eog_partial_sent = true;
        poller.observe_disconnected();
        poller.observe_connection(LcuIdentity {
            process_id: 11,
            port: 5001,
        });
        assert!(poller.eog_partial_sent);
        assert!(!poller.eog_sent);
        assert_eq!(poller.eog_expected_game_id.as_deref(), Some("8462495671"));
        poller.clear_eog_recovery();
        assert!(!poller.eog_partial_sent);
    }

    #[test]
    fn skipped_eog_can_recover_previous_game_after_reconnect() {
        assert!(!skipped_eog_transition(Some("InProgress"), "Reconnect"));
        assert!(skipped_eog_transition(Some("Reconnect"), "Lobby"));
        assert!(skipped_eog_transition(Some("InProgress"), "None"));
        assert!(!skipped_eog_transition(Some("ChampSelect"), "Lobby"));
        let now = Instant::now();
        assert!(should_attempt_eog_recovery("Lobby", Some("Reconnect"), false, None, Some(now), Some("8480448429")));
        assert!(should_attempt_eog_recovery("ChampSelect", Some("Lobby"), false, None, Some(now), Some("8480448429")));
        assert!(!should_attempt_eog_recovery("ChampSelect", Some("Lobby"), false, None, Some(now), None));
    }

    #[test]
    fn eog_recovery_immediately_retries_when_end_of_game_arrives() {
        assert!(should_attempt_eog_recovery(
            "EndOfGame",
            Some("WaitingForStats"),
            false,
            Some(Instant::now()),
            Some(Instant::now()),
            Some("200"),
        ));
    }

    #[test]
    fn postgame_lobby_recovery_queries_eog_stats_when_game_id_is_known() {
        assert!(should_attempt_eog_recovery(
            "Lobby",
            Some("WaitingForStats"),
            false,
            None,
            Some(Instant::now()),
            Some("8409126446"),
        ));
    }

    fn eog_recovery_continues_into_lobby_with_known_game_id() {
        assert!(should_attempt_eog_recovery(
            "Lobby",
            Some("WaitingForStats"),
            false,
            None,
            Some(Instant::now()),
            Some("200"),
        ));
        assert!(!should_attempt_eog_recovery(
            "Lobby",
            Some("WaitingForStats"),
            false,
            None,
            Some(Instant::now()),
            None,
        ));
    }

    #[test]
    fn eog_recovery_retries_until_recent_match_matches_game_id() {
        let stale = json!({
            "gameId": 200,
            "participants": [],
            "recentMatch": {
                "gameId": 199,
                "participants": (0..10).map(|i| json!({
                    "gameName": format!("Player{i}"),
                    "tagLine": "KR1",
                    "teamId": if i < 5 { 100 } else { 200 },
                    "won": i < 5
                })).collect::<Vec<_>>()
            }
        });
        assert!(!has_usable_eog_result_evidence(&stale));

        let current = json!({
            "gameId": 200,
            "participants": [],
            "recentMatch": {
                "gameId": 200,
                "participants": (0..10).map(|i| json!({
                    "gameName": format!("Player{i}"),
                    "tagLine": "KR1",
                    "teamId": if i < 5 { 100 } else { 200 },
                    "won": i < 5
                })).collect::<Vec<_>>()
            }
        });
        assert!(has_usable_eog_result_evidence(&current));
        assert_eq!(eog_result_evidence_source(&current), Some("recent_match"));

        let single_participant_same_game = json!({
            "expectedGameId": 200,
            "gameId": 200,
            "participants": [],
            "recentMatch": {
                "gameId": 200,
                "participants": [{
                    "gameName": "OnlyReporter",
                    "tagLine": "KR1",
                    "teamId": 100,
                    "won": true
                }]
            }
        });
        assert!(has_usable_eog_result_evidence(
            &single_participant_same_game
        ));
        assert_eq!(
            eog_result_evidence_source(&single_participant_same_game),
            Some("recent_match_game_id")
        );

        let single_participant_wrong_game = json!({
            "expectedGameId": 200,
            "gameId": 200,
            "participants": [],
            "recentMatch": {
                "gameId": 199,
                "participants": [{
                    "gameName": "OnlyReporter",
                    "tagLine": "KR1",
                    "teamId": 100,
                    "won": true
                }]
            }
        });
        assert!(!has_usable_eog_result_evidence(
            &single_participant_wrong_game
        ));

        let unknown_game = json!({
            "participants": [],
            "recentMatch": current["recentMatch"].clone()
        });
        assert!(!has_usable_eog_result_evidence(&unknown_game));

        let mismatched_expected = json!({
            "expectedGameId": 201,
            "gameId": 200,
            "participants": (0..10).map(|i| json!({
                "gameName": format!("Player{i}"),
                "tagLine": "KR1",
                "teamId": if i < 5 { 100 } else { 200 },
                "won": i < 5
            })).collect::<Vec<_>>()
        });
        assert!(!has_usable_eog_result_evidence(&mismatched_expected));
    }

    #[test]
    fn rofl_preflight_needed_authorizes_download_without_marking_file_ready() {
        let mut poller = LcuEventPoller::default();
        poller.rofl_match_hint = Some(RoflMatchHint::from_eog(
            "8393991955".into(),
            &json!({"participants": []}),
        ));
        poller.rofl_preflight_requested_game_id = Some("8393991955".into());

        poller.set_rofl_upload_decision("8393991955", true);

        assert_eq!(
            poller.rofl_upload_authorized_game_id.as_deref(),
            Some("8393991955")
        );
        assert_eq!(
            poller.rofl_preflight_resolved_game_id.as_deref(),
            Some("8393991955")
        );
        assert!(poller.rofl_match_hint.is_some());
        assert!(poller.rofl_download_requested_game_id.is_none());
        assert!(poller.rofl_file_ready_game_id.is_none());
    }

    #[test]
    fn rofl_preflight_not_needed_stops_recovery_before_download() {
        let mut poller = LcuEventPoller::default();
        poller.rofl_match_hint = Some(RoflMatchHint::from_eog(
            "8393991955".into(),
            &json!({"participants": []}),
        ));
        poller.rofl_preflight_requested_game_id = Some("8393991955".into());
        poller.rofl_recovery_started_at = Some(Instant::now());

        poller.set_rofl_upload_decision("8393991955", false);

        assert_eq!(
            poller.rofl_preflight_resolved_game_id.as_deref(),
            Some("8393991955")
        );
        assert!(poller.rofl_match_hint.is_none());
        assert!(poller.rofl_upload_authorized_game_id.is_none());
        assert!(poller.rofl_download_requested_game_id.is_none());
        assert!(poller.rofl_recovery_started_at.is_none());
    }

    #[test]
    fn rofl_preflight_failure_reopens_server_check() {
        let mut poller = LcuEventPoller::default();
        poller.rofl_match_hint = Some(RoflMatchHint::from_eog(
            "8393991955".into(),
            &json!({"participants": []}),
        ));
        poller.rofl_preflight_requested_game_id = Some("8393991955".into());

        poller.retry_rofl_upload_check("8393991955");

        assert!(poller.rofl_preflight_requested_game_id.is_none());
        assert!(poller.rofl_upload_authorized_game_id.is_none());
    }

    #[test]
    fn connection_generation_resets_lcu_snapshots_on_identity_change() {
        let mut poller = LcuEventPoller::default();
        poller.gameflow = Some("Lobby".into());
        poller.ready_check = Some("pending".into());
        poller.eog_sent = true;

        poller.observe_connection(LcuIdentity {
            process_id: 10,
            port: 5000,
        });
        assert_eq!(poller.connection_generation, 1);
        assert!(poller.gameflow.is_none());
        assert!(poller.ready_check.is_none());
        assert!(!poller.eog_sent);

        poller.gameflow = Some("ChampSelect".into());
        poller.observe_connection(LcuIdentity {
            process_id: 10,
            port: 5000,
        });
        assert_eq!(poller.connection_generation, 1);
        assert_eq!(poller.gameflow.as_deref(), Some("ChampSelect"));

        poller.observe_connection(LcuIdentity {
            process_id: 11,
            port: 5001,
        });
        assert_eq!(poller.connection_generation, 2);
        assert!(poller.gameflow.is_none());
    }

    #[test]
    fn disconnect_forces_next_connection_to_get_a_fresh_generation() {
        let mut poller = LcuEventPoller::default();
        let identity = LcuIdentity {
            process_id: 10,
            port: 5000,
        };
        poller.observe_connection(identity);
        poller.gameflow = Some("Lobby".into());
        poller.observe_disconnected();
        assert_eq!(poller.connection_generation, 2);
        assert!(poller.connection_identity.is_none());
        assert!(poller.gameflow.is_none());

        poller.observe_connection(identity);
        assert_eq!(poller.connection_generation, 3);
    }

    #[test]
    fn recovered_postgame_eog_is_verified_as_result_pending() {
        assert_eq!(
            eog_persistence_phase("Lobby", Some("8452448851"), true),
            "EndOfGame"
        );
        assert_eq!(
            eog_persistence_phase("None", Some("8452448851"), true),
            "EndOfGame"
        );
        assert_eq!(
            eog_persistence_phase("Lobby", Some("8452448851"), false),
            "Lobby"
        );
        assert_eq!(eog_persistence_phase("Lobby", None, true), "Lobby");
        assert_eq!(
            eog_persistence_phase("ChampSelect", Some("8452448851"), true),
            "EndOfGame"
        );
    }

    #[test]
    fn eog_stats_from_other_game_cannot_steal_recovery_identity() {
        let previous = json!({"gameId": "8452448851"});
        let next = json!({"gameId": "8452522149"});
        let unknown = json!({"teams": [{"players": []}]});
        assert!(eog_stats_match_expected_game(
            Some(&previous),
            Some("8452448851")
        ));
        assert!(!eog_stats_match_expected_game(
            Some(&next),
            Some("8452448851")
        ));
        assert!(!eog_stats_match_expected_game(
            Some(&unknown),
            Some("8452448851")
        ));
        assert!(eog_stats_match_expected_game(None, Some("8452448851")));
        assert!(eog_stats_match_expected_game(Some(&next), None));
    }

    #[test]
    fn unfinished_eog_recovery_survives_client_restart_and_retries_in_lobby() {
        let mut poller = LcuEventPoller::default();
        let initial = LcuIdentity {
            process_id: 10,
            port: 5000,
        };
        poller.observe_connection(initial);
        let started = Instant::now() - Duration::from_secs(15);
        poller.eog_recovery_started_at = Some(started);
        poller.last_eog_attempt = Some(Instant::now() - Duration::from_secs(6));
        poller.eog_attempt_count = 1;
        poller.eog_expected_game_id = Some("8452448851".into());
        poller.gameflow = Some("EndOfGame".into());

        poller.observe_disconnected();
        assert!(poller.gameflow.is_none());
        assert_eq!(poller.eog_expected_game_id.as_deref(), Some("8452448851"));
        assert_eq!(poller.eog_attempt_count, 1);
        assert_eq!(poller.eog_recovery_started_at, Some(started));

        poller.observe_connection(LcuIdentity {
            process_id: 11,
            port: 5001,
        });
        assert_eq!(poller.eog_expected_game_id.as_deref(), Some("8452448851"));
        assert!(should_attempt_eog_recovery(
            "Lobby",
            None,
            poller.eog_sent,
            poller.last_eog_attempt,
            poller.eog_recovery_started_at,
            poller.eog_expected_game_id.as_deref(),
        ));
    }

    #[test]
    fn eog_recovery_does_not_leak_past_grace_or_to_next_game() {
        let mut poller = LcuEventPoller::default();
        poller.observe_connection(LcuIdentity {
            process_id: 10,
            port: 5000,
        });
        poller.eog_recovery_started_at =
            Some(Instant::now() - EOG_POSTGAME_RECOVERY_GRACE - Duration::from_secs(1));
        poller.eog_expected_game_id = Some("old-game".into());
        poller.observe_disconnected();
        assert!(poller.eog_recovery_started_at.is_none());
        assert!(poller.eog_expected_game_id.is_none());

        poller.eog_recovery_started_at = Some(Instant::now());
        poller.eog_expected_game_id = Some("old-game".into());
        poller.eog_sent = true;
        poller.observe_connection(LcuIdentity {
            process_id: 11,
            port: 5001,
        });
        assert!(poller.eog_recovery_started_at.is_none());
        assert!(poller.eog_expected_game_id.is_none());

        // An actual new match supersedes unfinished recovery, and its own EOG
        // cannot inherit the old game ID.
        poller.eog_recovery_started_at = Some(Instant::now());
        poller.eog_expected_game_id = Some("old-game".into());
        poller.eog_sent = false;
        poller.clear_eog_recovery();
        assert!(poller.eog_expected_game_id.is_none());
    }

    #[test]
    fn lcu_unavailable_emits_connected_agent_status_once() {
        let mut poller = LcuEventPoller::default();
        poller.observe_connection(LcuIdentity {
            process_id: 10,
            port: 5000,
        });
        poller.lcu_available = Some(true);
        let mut events = Vec::new();

        poller.mark_lcu_unavailable(&mut events, true);

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "participant_status_update");
        assert_eq!(events[0].1["status"], "waiting");
        assert_eq!(events[0].1["phase"], "None");
        assert_eq!(events[0].1["lcu_ready"], false);
        assert_eq!(events[0].1["agent_online"], true);
        assert!(poller.connection_identity.is_none());
        assert_eq!(poller.lcu_available, Some(false));

        poller.mark_lcu_unavailable(&mut events, true);
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn schema_canary_reports_drift_once_and_recovery_once() {
        let mut poller = LcuEventPoller::default();
        poller.observe_schema("champ_select", false);
        poller.observe_schema("champ_select", false);
        assert_eq!(poller.take_diagnostics().len(), 1);
        poller.observe_schema("champ_select", true);
        let recovered = poller.take_diagnostics();
        assert_eq!(recovered.len(), 1);
        assert!(recovered[0].contains("복구"));
    }

    #[test]
    fn league_presence_requires_complete_current_account_identity() {
        assert_eq!(league_presence_riot_id(&json!({"gameName":"한 글","tagLine":"KR1"})).as_deref(), Some("한 글#KR1"));
        assert!(league_presence_riot_id(&json!({"displayName":"OldName"})).is_none());
        assert!(league_presence_riot_id(&json!({"gameName":"A","tagLine":""})).is_none());
        assert!(league_presence_riot_id(&json!({"gameName":"A#B","tagLine":"KR1"})).is_none());
    }

    #[test]
    fn ready_check_matches_legacy_active_rule() {
        assert_eq!(
            ready_check_payload(&json!({"state":"InProgress","playerResponse":"Pending"}))
                ["active"],
            true
        );
        assert_eq!(
            ready_check_payload(&json!({"state":"Accepted","playerResponse":"Accepted"}))["active"],
            false
        );
    }

    #[test]
    fn champ_select_payload_preserves_relay_keys() {
        let payload = champ_select_payload(
            &json!({"gameId": 123, "localPlayerCellId": 1, "timer":{"phase":"BAN_PICK","adjustedTimeLeftInPhase":12000}, "actions":[[{"id":7,"type":"pick","championId":10,"isAllyAction":true,"isInProgress":true,"actorCellId":1}]]}),
        );
        assert_eq!(payload["active"], true);
        assert_eq!(payload["game_id"], "123");
        assert_eq!(payload["is_spectating"], false);
        assert_eq!(payload["actions"][0]["champion_id"], 10);
        assert_eq!(payload["current_action"]["id"], 7);
        assert_eq!(payload["timer"]["remaining_ms"], 12000);
        assert!(payload["timer"]["captured_at_ms"].as_u64().is_some());
    }

    #[test]
    fn spectator_champ_select_uses_any_in_progress_action_as_current() {
        let payload = champ_select_payload(&json!({
            "isSpectating": true,
            "localPlayerCellId": -1,
            "actions": [[
                {
                    "id": 11,
                    "type": "ban",
                    "championId": 103,
                    "completed": false,
                    "isAllyAction": false,
                    "isInProgress": true,
                    "actorCellId": 7
                }
            ]],
            "timer": {
                "phase": "BAN_PICK",
                "adjustedTimeLeftInPhase": 12000,
                "totalTimeInPhase": 30000
            },
            "myTeam": [],
            "theirTeam": []
        }));

        assert_eq!(payload["is_spectating"], true);
        assert_eq!(payload["current_action"]["id"], 11);
        assert_eq!(payload["current_action"]["type"], "ban");
        assert_eq!(payload["current_action"]["actor_cell_id"], 7);
    }

    #[test]
    fn spectator_champ_select_picks_uses_member_team_and_actions() {
        let picks = spectator_champ_select_picks(&json!({
            "myTeam": [
                {"cellId": 1, "team": 1, "championId": 103},
                {"cellId": 2, "team": 1, "championId": 0}
            ],
            "theirTeam": [
                {"cellId": 6, "team": 2, "championId": 86}
            ],
            "actions": [[
                {"actorCellId": 2, "type": "pick", "completed": true, "championId": 22}
            ]]
        }))
        .unwrap();
        assert_eq!(picks["blue"], json!([103, 22]));
        assert_eq!(picks["red"], json!([86]));
    }

    #[test]
    fn spectator_gameflow_picks_maps_both_teams() {
        let picks = spectator_gameflow_picks(&json!({
            "gameData": {
                "teamOne": [
                    {"summonerInternalName": "blue-1"},
                    {"summonerInternalName": "blue-2", "championId": 22}
                ],
                "teamTwo": [
                    {"summonerInternalName": "red-1"}
                ],
                "playerChampionSelections": [
                    {"summonerInternalName": "blue-1", "championId": 103},
                    {"summonerInternalName": "red-1", "championId": 86}
                ]
            }
        }))
        .unwrap();
        assert_eq!(picks["blue"], json!([103, 22]));
        assert_eq!(picks["red"], json!([86]));
    }

    #[test]
    fn spectator_pick_fallback_prefers_more_complete_side() {
        let picks = prefer_more_complete_picks(
            Some(json!({"blue": [103], "red": [86, 51]})),
            Some(json!({"blue": [103, 22, 13], "red": [86]})),
        )
        .unwrap();
        assert_eq!(picks["blue"], json!([103, 22, 13]));
        assert_eq!(picks["red"], json!([86, 51]));
    }

    #[test]
    fn champ_select_timer_uses_lcu_epoch_when_available() {
        let payload = champ_select_payload(&json!({
            "localPlayerCellId": 1,
            "timer": {
                "phase": "BAN_PICK",
                "adjustedTimeLeftInPhase": 5000,
                "internalNowInEpochMs": 100000
            },
            "actions": []
        }));
        assert_eq!(payload["timer"]["phase_end_at_ms"], 105000);
        assert_eq!(payload["timer"]["authoritative_epoch"], true);
    }

    #[test]
    fn gameflow_session_game_id_reads_the_in_progress_id() {
        assert_eq!(
            gameflow_session_game_id(&json!({"gameData": {"gameId": 8370018689_i64}})).as_deref(),
            Some("8370018689")
        );
    }

    #[test]
    fn authoritative_game_id_fills_live_client_payload_when_live_data_has_no_id() {
        let mut payload = live_game_payload(
            &json!({
                "gameData": {"gameMode": "CLASSIC", "gameTime": 120.5},
                "allPlayers": [
                    {"summonerName":"P1"},{"summonerName":"P2"},{"summonerName":"P3"},{"summonerName":"P4"},{"summonerName":"P5"},
                    {"summonerName":"P6"},{"summonerName":"P7"},{"summonerName":"P8"},{"summonerName":"P9"},{"summonerName":"P10"}
                ]
            }),
            None,
        )
        .unwrap();
        assert!(payload["game"]["id"].is_null());

        apply_authoritative_live_game_id(&mut payload, Some("8370018689"));
        assert_eq!(payload["game"]["id"], "8370018689");
        assert_eq!(payload["game"]["game_id"], "8370018689");
    }

    #[test]
    fn live_game_payload_includes_participant_kda_and_items_without_raw_objects() {
        let payload = live_game_payload_at(&json!({
            "gameData": {"gameId": 42, "gameMode": "CLASSIC", "gameTime": 120.123456789, "futureSecret": "do-not-forward"},
            "activePlayer": {"summonerName": "Me", "scores": {"kills": 2, "deaths": 1, "assists": 3}, "futureSecret": "do-not-forward"},
            "allPlayers": [{
                "summonerName": "Me", "riotId": "Me#KR1", "riotIdGameName": "Me", "riotIdTagLine": "KR1",
                "championName": "Ahri", "rawChampionName": "game_character_displayname_Ahri", "team": "ORDER",
                "position": "MIDDLE", "respawnTimer": 12.3456789, "skinID": 123, "runes": {"keystone": {"id": 8112}},
                "currentGold": 1525.69970703125,
                "scores": {"kills": 2, "deaths": 1, "assists": 3, "creepScore": 80.123456, "wardScore": 0.3717992901802063},
                "items": [
                    {"itemID": 1056, "displayName": "Doran's Ring", "count": 1, "slot": 0, "canUse": true, "futureSecret": "do-not-forward"},
                    {"itemID": 3340, "displayName": "Warding Totem", "count": 1, "slot": 6}
                ],
                "futureSecret": "do-not-forward"
            },
            {"summonerName":"P2"},{"summonerName":"P3"},{"summonerName":"P4"},{"summonerName":"P5"},
            {"summonerName":"P6"},{"summonerName":"P7"},{"summonerName":"P8"},{"summonerName":"P9"},{"summonerName":"P10"}]
        }), None, 1_000_000)
        .unwrap();
        assert_eq!(payload["client_mode"], "player");
        assert_eq!(payload["active_player_riot_id"], "Me#KR1");
        assert_eq!(payload["game"]["id"], 42);
        assert_eq!(payload["captured_at_ms"], 1_000_000);
        assert_eq!(payload["match_created_at_ms"], 879_877);
        assert_eq!(payload["game"]["time_seconds"], 120.123);
        assert!(payload["game"].get("game_time").is_none());
        assert_eq!(payload["participants"][0]["respawn_timer"], 12.346);
        assert_eq!(payload["participants"][0]["gold"], 1525.7);
        assert_eq!(payload["participants"][0]["creep_score"], 80.123);
        assert_eq!(payload["participants"][0]["ward_score"], 0.372);
        assert_eq!(payload["participants"][0]["kills"], 2);
        assert_eq!(payload["participants"][0]["deaths"], 1);
        assert_eq!(payload["participants"][0]["assists"], 3);
        assert_eq!(
            payload["participants"][0]["items"]
                .as_array()
                .unwrap()
                .len(),
            7
        );
        assert_eq!(payload["participants"][0]["items"][0]["id"], 1056);
        assert_eq!(
            payload["participants"][0]["items"][0]["name"],
            "Doran's Ring"
        );
        assert_eq!(payload["participants"][0]["items"][0]["count"], 1);
        assert_eq!(
            payload["participants"][0]["items"][0]
                .as_object()
                .unwrap()
                .len(),
            3
        );
        assert!(payload["participants"][0]["items"][1].is_null());
        assert_eq!(payload["participants"][0]["items"][6]["id"], 3340);
        assert_eq!(
            payload["participants"][0]["items"][6]["name"],
            "Warding Totem"
        );
        assert_eq!(payload["participants"][0]["items"][6]["count"], 1);
        assert_eq!(payload["participants"][0]["riot_id"], "Me#KR1");
        assert_eq!(payload["participants"][0]["position"], "MIDDLE");
        assert!(payload["game"].get("raw").is_none());
        assert!(payload["participants"][0].get("raw").is_none());
        assert!(payload["participants"][0]["items"][0].get("raw").is_none());
        assert!(payload["participants"][0].get("futureSecret").is_none());
    }

    #[test]
    fn live_active_player_id_requires_unique_roster_identity() {
        let players = vec![
            json!({"summonerName": "Me", "riotId": "Me#KR1"}),
            json!({"summonerName": "Other", "riotId": "Other#KR1"}),
        ];
        assert_eq!(
            live_active_player_riot_id(&json!({"activePlayer": {"summonerName": "Me"}}), &players),
            Some("Me#KR1".to_owned())
        );
        assert_eq!(
            live_active_player_riot_id(
                &json!({"activePlayer": {"riotId": "Explicit#KR1"}}),
                &players
            ),
            Some("Explicit#KR1".to_owned())
        );
        assert_eq!(
            live_active_player_riot_id(
                &json!({"activePlayer": {"summonerName": "Unknown"}}),
                &players
            ),
            None
        );
        let duplicates = vec![
            json!({"summonerName": "Me", "riotId": "Me#KR1"}),
            json!({"summonerName": "Me", "riotId": "Alt#KR1"}),
        ];
        assert_eq!(
            live_active_player_riot_id(
                &json!({"activePlayer": {"summonerName": "Me"}}),
                &duplicates
            ),
            None
        );
    }

    #[test]
    fn live_game_payload_includes_kill_and_objective_events_without_raw_event() {
        let payload = live_game_payload(
            &json!({
                "gameData": {"gameId": 42, "gameTime": 120.5},
                "allPlayers": [
                    {"summonerName": "Me", "team": "ORDER"},
                    {"summonerName":"P2"},{"summonerName":"P3"},{"summonerName":"P4"},{"summonerName":"P5"},
                    {"summonerName":"P6"},{"summonerName":"P7"},{"summonerName":"P8"},{"summonerName":"P9"},{"summonerName":"P10"}
                ]
            }),
            Some(&json!({"Events": [
                {"EventID": 1, "EventName": "ChampionKill", "EventTime": 61.2, "KillerName": "Me", "VictimName": "Enemy", "MultiKill": 2, "Assisters": ["Ally"], "futureSecret": "do-not-forward"},
                {"EventID": 2, "EventName": "DragonKill", "EventTime": 90.123456789, "DragonType": "EarthDragon"}
            ]})),
        )
        .unwrap();
        assert_eq!(payload["events"][0]["killer_name"], "Me");
        assert_eq!(payload["events"][0]["victim_name"], "Enemy");
        assert_eq!(payload["events"][0]["multi_kill"], 2);
        assert!(payload["events"][0].get("team").is_none());
        assert!(payload["events"][0].get("dragon_type").is_none());
        assert!(payload["events"][0].get("raw").is_none());
        assert!(payload["events"][0].get("futureSecret").is_none());
        assert_eq!(payload["events"][1]["dragon_type"], "EarthDragon");
        assert_eq!(payload["events"][1]["time_seconds"], 90.123);
    }

    #[test]
    fn phase_poll_plan_queries_only_relevant_endpoints() {
        assert_eq!(phase_poll_plan("None"), PhasePollPlan::default());
        assert_eq!(
            phase_poll_plan("Lobby"),
            PhasePollPlan {
                lobby: true,
                ..PhasePollPlan::default()
            }
        );
        assert_eq!(
            phase_poll_plan("Matchmaking"),
            PhasePollPlan {
                ready_check: true,
                lobby: true,
                ..PhasePollPlan::default()
            }
        );
        assert_eq!(
            phase_poll_plan("ReadyCheck"),
            PhasePollPlan {
                ready_check: true,
                champ_select: true,
                lobby: true,
            }
        );
        assert_eq!(
            phase_poll_plan("ChampSelect"),
            PhasePollPlan {
                champ_select: true,
                ..PhasePollPlan::default()
            }
        );
        assert_eq!(phase_poll_plan("InProgress"), PhasePollPlan::default());
    }

    #[test]
    fn inactive_phase_snapshots_are_cleared_once() {
        let mut poller = LcuEventPoller {
            ready_check: Some("ready".into()),
            champ_select: Some("champ".into()),
            party: Some("party".into()),
            participant: Some("participant".into()),
            ..LcuEventPoller::default()
        };
        let mut events = Vec::new();

        clear_inactive_phase_snapshots(
            &mut poller,
            "InProgress",
            PhasePollPlan::default(),
            &mut events,
        );

        assert!(poller.ready_check.is_none());
        assert!(poller.champ_select.is_none());
        assert!(poller.party.is_none());
        assert_eq!(
            events
                .iter()
                .filter(|(kind, _)| *kind == "ready_check_update")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|(kind, _)| *kind == "champ_select_update")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|(kind, _)| *kind == "party_lobby_update")
                .count(),
            1
        );
        assert!(events.iter().any(|(kind, payload)| {
            *kind == "participant_status_update" && payload["status"] == "in_game"
        }));
    }

    #[test]
    fn replay_watch_phase_requires_non_none_value() {
        assert!(!replay_watch_phase_is_active(""));
        assert!(!replay_watch_phase_is_active("None"));
        assert!(!replay_watch_phase_is_active(" none "));
        assert!(replay_watch_phase_is_active("WatchInProgress"));
        assert!(live_spectator_watch_confirmed(Some("None")));
        assert!(!live_spectator_watch_confirmed(Some("WatchInProgress")));
        assert!(!live_spectator_watch_confirmed(None));
        assert!(!live_spectator_watch_confirmed(Some("")));
    }

    #[test]
    fn spectator_live_game_payload_omits_active_player() {
        let payload = live_game_payload(
            &json!({
                "gameData": {"gameId": 84, "gameMode": "CLASSIC", "gameTime": 300.0},
                "allPlayers": [
                    {"summonerName": "Blue", "championName": "Ahri", "team": "ORDER"},
                    {"summonerName": "Red", "championName": "Garen", "team": "CHAOS"},
                    {"summonerName":"P3"},{"summonerName":"P4"},{"summonerName":"P5"},{"summonerName":"P6"},
                    {"summonerName":"P7"},{"summonerName":"P8"},{"summonerName":"P9"},{"summonerName":"P10"}
                ]
            }),
            None,
        )
        .unwrap();

        assert_eq!(payload["client_mode"], "spectator");
        assert_eq!(payload["game"]["id"], 84);
        assert!(payload.get("active_player").is_none());
        assert_eq!(payload["participants"].as_array().unwrap().len(), 10);
    }

    #[test]
    fn live_game_payload_rejects_partial_participant_lists() {
        assert!(live_game_payload(
            &json!({
                "gameData": {"gameId": 42, "gameTime": 1.0},
                "allPlayers": [{"summonerName": "OnlyOne"}]
            }),
            None,
        )
        .is_none());
    }

    #[test]
    fn live_game_delta_frame_uses_full_base_then_only_changed_paths() {
        let stream = "123e4567-e89b-42d3-a456-426614174000";
        let first = json!({
            "captured_at_ms": 1_000,
            "game": {"id": 42, "time_seconds": 10.0},
            "participants": [{"kills": 0, "items": []}],
            "events": [{"id": 1}]
        });
        let full = live_game_delta_frame(None, &first, stream, 1);
        assert_eq!(full["format"], "live-delta-v1");
        assert_eq!(full["stream_id"], stream);
        assert_eq!(full["seq"], 1);
        assert_eq!(full["base_seq"], 0);
        assert_eq!(full["kind"], "full");
        assert_eq!(full["state"], first);

        let second = json!({
            "captured_at_ms": 2_000,
            "game": {"id": 42, "time_seconds": 11.0},
            "participants": [{"kills": 1, "items": [{"id": 2003, "count": 1}]}],
            "events": [{"id": 1}, {"id": 2}]
        });
        let delta = live_game_delta_frame(Some(&first), &second, stream, 2);
        assert_eq!(delta["seq"], 2);
        assert_eq!(delta["base_seq"], 1);
        assert_eq!(delta["kind"], "delta");
        let ops = delta["ops"].as_array().unwrap();
        assert!(ops
            .iter()
            .any(|op| op == &json!(["s", ["participants", 0, "kills"], 1])));
        assert!(ops.iter().any(|op| {
            op == &json!(["a", ["participants", 0, "items"], [{"id": 2003, "count": 1}]])
        }));
        assert!(ops
            .iter()
            .any(|op| op == &json!(["a", ["events"], [{"id": 2}]])));
    }

    #[test]
    fn live_game_delta_frame_uses_zero_based_item_slot_events() {
        let empty = || vec![Value::Null; 7];
        let item = |id, name: &str, count| json!({"id": id, "name": name, "count": count});

        let mut previous_participants = Vec::new();
        let mut next_participants = Vec::new();

        let p0_before = empty();
        let mut p0_after = empty();
        p0_after[1] = item(2003, "Health Potion", 2);
        previous_participants.push(json!({"items": p0_before}));
        next_participants.push(json!({"items": p0_after}));

        let mut p1_before = empty();
        p1_before[2] = item(2003, "Health Potion", 2);
        let mut p1_after = p1_before.clone();
        p1_after[2] = item(2003, "Health Potion", 1);
        previous_participants.push(json!({"items": p1_before}));
        next_participants.push(json!({"items": p1_after}));

        let mut p2_before = empty();
        p2_before[0] = item(1056, "Doran's Ring", 1);
        p2_before[3] = item(1001, "Boots", 1);
        let mut p2_after = p2_before.clone();
        p2_after.swap(0, 3);
        previous_participants.push(json!({"items": p2_before}));
        next_participants.push(json!({"items": p2_after}));

        let mut p3_before = empty();
        p3_before[5] = item(2055, "Control Ward", 1);
        let p3_after = empty();
        previous_participants.push(json!({"items": p3_before}));
        next_participants.push(json!({"items": p3_after}));

        let previous = json!({"game": {"id": 42}, "participants": previous_participants});
        let next = json!({"game": {"id": 42}, "participants": next_participants});
        let frame = live_game_delta_frame(
            Some(&previous),
            &next,
            "123e4567-e89b-42d3-a456-426614174000",
            2,
        );
        let ops = frame["ops"].as_array().unwrap();

        assert!(ops.contains(&json!(["ia", 0, 1, 2003, "Health Potion", 2])));
        assert!(ops.contains(&json!(["ic", 1, 2, -1])));
        assert!(ops.contains(&json!(["is", 2, 0, 3])));
        assert!(ops.contains(&json!(["ir", 3, 5])));
        assert!(ops
            .iter()
            .all(|op| { op.get(1) != Some(&json!(["participants", 0, "items"])) }));
    }

    #[test]
    fn live_clock_detects_pause_resume_and_resets_on_missing_samples() {
        let mut clock = LiveGameClock::default();
        let start = Instant::now();
        assert_eq!(clock.observe("42", Some(3.189), start), Some(false));
        for second in 1..3 {
            assert_eq!(clock.observe("42", Some(3.189), start + Duration::from_secs(second)), Some(false));
        }
        assert_eq!(clock.observe("42", Some(3.189), start + Duration::from_secs(3)), Some(true));
        assert_eq!(clock.observe("42", Some(3.903), start + Duration::from_secs(4)), Some(false));
        assert_eq!(clock.observe("42", Some(3.903), start + Duration::from_secs(20)), Some(false));
        assert_eq!(clock.observe("42", None, start + Duration::from_secs(21)), None);
        assert_eq!(clock.observe("43", Some(0.0), start + Duration::from_secs(22)), Some(false));
    }

    #[test]
    fn unchanged_live_state_emits_periodic_heartbeat_without_duplicate_events() {
        let mut fingerprint = None;
        let mut state = None;
        let mut stream = None;
        let mut seq = 0;
        let mut events = Vec::new();
        for captured in [1_000, 2_000, 10_999, 11_000] {
            let data = json!({"captured_at_ms": captured, "game": {"id": 42, "time_seconds": 3.189}, "game_paused": true});
            push_live_game_changed(&mut fingerprint, &mut state, &mut stream, &mut seq, true,
                "same".to_owned(), data, &mut events);
        }
        assert_eq!(seq, 2);
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].1["kind"], "delta");
        assert_eq!(events[1].1["captured_at_ms"], 11_000);
    }

    #[test]
    fn live_game_fingerprint_ignores_only_advancing_clock_fields() {
        let first = json!({
            "captured_at_ms": 1_000,
            "match_created_at_ms": 500,
            "game": {"id": 42, "time_seconds": 500.1},
            "participants": [{"kills": 1, "deaths": 0, "assists": 2, "gold": 4200}],
            "events": [{"id": 7, "name": "ChampionKill", "time_seconds": 499.9}]
        });
        let second = json!({
            "captured_at_ms": 2_000,
            "match_created_at_ms": 501,
            "game": {"id": 42, "time_seconds": 501.1},
            "participants": [{"kills": 1, "deaths": 0, "assists": 2, "gold": 4200}],
            "events": [{"id": 7, "name": "ChampionKill", "time_seconds": 499.9}]
        });
        assert_eq!(
            live_game_fingerprint(&first, &mut HashMap::new()),
            live_game_fingerprint(&second, &mut HashMap::new())
        );
    }

    #[test]
    fn live_game_fingerprint_changes_for_meaningful_state_updates() {
        let baseline = json!({
            "captured_at_ms": 1_000,
            "game": {"id": 42, "time_seconds": 500.1},
            "participants": [{"kills": 1, "deaths": 0, "assists": 2, "gold": 4200}],
            "events": []
        });
        let kda_changed = json!({
            "captured_at_ms": 2_000,
            "game": {"id": 42, "time_seconds": 501.1},
            "participants": [{"kills": 2, "deaths": 0, "assists": 2, "gold": 4200}],
            "events": []
        });
        let event_changed = json!({
            "captured_at_ms": 2_000,
            "game": {"id": 42, "time_seconds": 501.1},
            "participants": [{"kills": 1, "deaths": 0, "assists": 2, "gold": 4200}],
            "events": [{"id": 8, "name": "ChampionKill", "time_seconds": 500.8}]
        });
        assert_ne!(
            live_game_fingerprint(&baseline, &mut HashMap::new()),
            live_game_fingerprint(&kda_changed, &mut HashMap::new())
        );
        assert_ne!(
            live_game_fingerprint(&baseline, &mut HashMap::new()),
            live_game_fingerprint(&event_changed, &mut HashMap::new())
        );
    }
    #[test]
    fn live_game_fingerprint_ignores_ward_score_changes() {
        let first = json!({
            "game": {"id": 42},
            "participants": [{
                "riot_id": "Player#KR1",
                "ward_score": 1.25,
                "creep_score": 40
            }]
        });
        let second = json!({
            "game": {"id": 42},
            "participants": [{
                "riot_id": "Player#KR1",
                "ward_score": 99.75,
                "creep_score": 40
            }]
        });

        assert_eq!(
            live_game_fingerprint(&first, &mut HashMap::new()),
            live_game_fingerprint(&second, &mut HashMap::new())
        );
    }

    #[test]
    fn live_game_fingerprint_ignores_creep_score_changes() {
        let first = json!({
            "game": {"id": 42},
            "participants": [{
                "riot_id": "Player#KR1",
                "creep_score": 40,
                "kills": 1
            }]
        });
        let second = json!({
            "game": {"id": 42},
            "participants": [{
                "riot_id": "Player#KR1",
                "creep_score": 130,
                "kills": 1
            }]
        });

        assert_eq!(
            live_game_fingerprint(&first, &mut HashMap::new()),
            live_game_fingerprint(&second, &mut HashMap::new())
        );
    }

    #[test]
    fn live_game_fingerprint_ignores_item_metadata_but_keeps_slot_order() {
        let first = json!({
            "game": {"id": 42},
            "participants": [{
                "riot_id": "Player#KR1",
                "items": [
                    {"id": 1056, "item_id": 1056, "count": 1, "slot": 0, "name": "A", "price": 400, "can_use": false},
                    {"id": 2003, "item_id": 2003, "count": 2, "slot": 1, "name": "Potion", "price": 50, "can_use": true}
                ]
            }]
        });
        let metadata_changed = json!({
            "game": {"id": 42},
            "participants": [{
                "riot_id": "Player#KR1",
                "items": [
                    {"id": 1056, "item_id": 9999, "count": 1, "slot": 5, "name": "Changed", "price": 0, "can_use": true},
                    {"id": 2003, "item_id": 9999, "count": 2, "slot": 3, "name": "Changed", "price": 999, "can_use": false}
                ]
            }]
        });
        let swapped = json!({
            "game": {"id": 42},
            "participants": [{
                "riot_id": "Player#KR1",
                "items": [
                    {"id": 2003, "item_id": 2003, "count": 2, "slot": 0},
                    {"id": 1056, "item_id": 1056, "count": 1, "slot": 1}
                ]
            }]
        });

        assert_eq!(
            live_game_fingerprint(&first, &mut HashMap::new()),
            live_game_fingerprint(&metadata_changed, &mut HashMap::new())
        );
        assert_ne!(
            live_game_fingerprint(&first, &mut HashMap::new()),
            live_game_fingerprint(&swapped, &mut HashMap::new())
        );
    }

    #[test]
    fn live_game_fingerprint_detects_item_id_or_count_changes() {
        let baseline = json!({
            "game": {"id": 42},
            "participants": [{
                "riot_id": "Player#KR1",
                "items": [{"id": 1056, "item_id": 1056, "count": 1, "slot": 0}]
            }]
        });
        let id_changed = json!({
            "game": {"id": 42},
            "participants": [{
                "riot_id": "Player#KR1",
                "items": [{"id": 1052, "item_id": 1052, "count": 1, "slot": 0}]
            }]
        });
        let count_changed = json!({
            "game": {"id": 42},
            "participants": [{
                "riot_id": "Player#KR1",
                "items": [{"id": 1056, "item_id": 1056, "count": 2, "slot": 0}]
            }]
        });

        let baseline_fp = live_game_fingerprint(&baseline, &mut HashMap::new());
        assert_ne!(
            baseline_fp,
            live_game_fingerprint(&id_changed, &mut HashMap::new())
        );
        assert_ne!(
            baseline_fp,
            live_game_fingerprint(&count_changed, &mut HashMap::new())
        );
    }

    #[test]
    fn live_game_fingerprint_sends_two_respawn_samples_then_ignores_countdown() {
        let mut samples = HashMap::new();
        let dead = |timer| {
            json!({
                "game": {"id": 42},
                "participants": [{
                    "riot_id": "Player#KR1",
                    "is_dead": true,
                    "deaths": 1,
                    "respawn_timer": timer
                }],
                "events": []
            })
        };

        let first = live_game_fingerprint(&dead(30.5), &mut samples);
        let second = live_game_fingerprint(&dead(29.5), &mut samples);
        let third = live_game_fingerprint(&dead(28.5), &mut samples);
        let fourth = live_game_fingerprint(&dead(27.5), &mut samples);

        assert_ne!(first, second);
        assert_eq!(second, third);
        assert_eq!(third, fourth);
    }

    #[test]
    fn live_game_fingerprint_revive_resets_respawn_sampling() {
        let mut samples = HashMap::new();
        let dead = |timer, deaths| {
            json!({
                "game": {"id": 42},
                "participants": [{
                    "riot_id": "Player#KR1",
                    "is_dead": true,
                    "deaths": deaths,
                    "respawn_timer": timer
                }]
            })
        };
        let alive = json!({
            "game": {"id": 42},
            "participants": [{
                "riot_id": "Player#KR1",
                "is_dead": false,
                "deaths": 1,
                "respawn_timer": 0
            }]
        });

        let _ = live_game_fingerprint(&dead(30.0, 1), &mut samples);
        let second_dead = live_game_fingerprint(&dead(29.0, 1), &mut samples);
        let revived = live_game_fingerprint(&alive, &mut samples);
        assert_ne!(second_dead, revived);

        let next_death_first = live_game_fingerprint(&dead(35.0, 2), &mut samples);
        let next_death_second = live_game_fingerprint(&dead(34.0, 2), &mut samples);
        assert_ne!(next_death_first, next_death_second);
    }
}

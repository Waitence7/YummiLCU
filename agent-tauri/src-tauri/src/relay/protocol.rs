use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

fn empty_object() -> Value {
    json!({})
}

pub(crate) const MAX_RELAY_MESSAGE_BYTES: usize = 256 * 1024;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "type")]
pub(crate) enum IncomingMessage {
    #[serde(rename = "command")]
    Command {
        action: String,
        request_id: String,
        #[serde(default = "empty_object")]
        payload: Value,
    },
    #[serde(rename = "session_bound")]
    SessionBound {
        discord_id: Option<u64>,
        discord_name: Option<String>,
        username: Option<String>,
        discord_avatar: Option<String>,
        avatar_url: Option<String>,
        trust_level: Option<String>,
        refresh_token: Option<String>,
    },
    #[serde(rename = "pong")]
    Pong,
    #[serde(rename = "force_reconnect")]
    ForceReconnect {
        #[serde(default)]
        reason: Option<String>,
    },
    #[serde(rename = "rofl_backfill_request")]
    RoflBackfillRequest { game_id: String },
    #[serde(rename = "live_game_polling")]
    LiveGamePolling { enabled: bool },
    #[serde(rename = "live_preview_control")]
    LivePreviewControl {
        enabled: bool,
        #[serde(default)]
        ttl_ms: Option<u64>,
    },
    #[serde(rename = "live_sfu_control")]
    LiveSfuControl {
        enabled: bool,
        #[serde(default)]
        ttl_ms: Option<u64>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        room: Option<String>,
        #[serde(default)]
        token: Option<String>,
        #[serde(default)]
        codec: Option<String>,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
        #[serde(default)]
        fps: Option<u32>,
        #[serde(default)]
        bitrate: Option<u64>,
    },
    #[serde(rename = "server_hello")]
    ServerHello {
        protocol_version: u32,
        #[serde(default)]
        capabilities: BTreeMap<String, bool>,
    },
    #[serde(rename = "device_challenge")]
    DeviceChallenge { challenge_id: String, nonce: String },
    #[serde(rename = "event_ack")]
    EventAck { event_id: String },
    #[serde(rename = "live_delta_resend")]
    LiveDeltaResend {
        stream_id: String,
        from_seq: u64,
        to_seq: u64,
    },
    #[serde(rename = "live_delta_resync")]
    LiveDeltaResync { stream_id: String },
    #[serde(rename = "discord_join_request_resolved")]
    DiscordJoinRequestResolved {
        requester_discord_id: u64,
        riot_id: Option<String>,
        status: String,
    },
    #[serde(rename = "discord_presence_context")]
    DiscordPresenceContext {
        active: bool,
        status: String,
        invite_code: Option<String>,
        discord_guild_id: Option<String>,
    },
    #[serde(rename = "discord_voice_chat_message")]
    DiscordVoiceChatMessage {
        guild_id: u64,
        channel_id: u64,
        message_id: u64,
        author_id: u64,
        author_name: String,
        avatar_url: Option<String>,
        content: String,
        timestamp_ms: u64,
    },
    #[serde(rename = "discord_voice_chat_clear")]
    DiscordVoiceChatClear,
    #[serde(other)]
    Unknown,
}

impl IncomingMessage {
    pub(crate) fn parse(text: &str) -> Result<Self, &'static str> {
        if text.len() > MAX_RELAY_MESSAGE_BYTES {
            return Err("Relay message too large");
        }
        let message: Self = serde_json::from_str(text).map_err(|_| "invalid Relay message")?;
        match &message {
            Self::Command {
                action,
                request_id,
                payload,
            } if action.is_empty()
                || action.len() > 64
                || request_id.is_empty()
                || request_id.len() > 128
                || !payload.is_object() =>
            {
                Err("invalid Relay command")
            }
            Self::RoflBackfillRequest { game_id }
                if !(7..=15).contains(&game_id.len())
                    || !game_id.bytes().all(|value| value.is_ascii_digit()) =>
            {
                Err("invalid ROFL backfill game id")
            }
            Self::EventAck { event_id } if Uuid::parse_str(event_id).is_err() => {
                Err("invalid Relay event ack")
            }
            Self::LiveDeltaResend {
                stream_id,
                from_seq,
                to_seq,
            } if Uuid::parse_str(stream_id).is_err()
                || *from_seq == 0
                || *to_seq < *from_seq
                || to_seq.saturating_sub(*from_seq) > 1024 =>
            {
                Err("invalid live delta resend request")
            }
            Self::LiveDeltaResync { stream_id } if Uuid::parse_str(stream_id).is_err() => {
                Err("invalid live delta resync request")
            }
            Self::DiscordJoinRequestResolved {
                requester_discord_id,
                riot_id,
                status,
            } if *requester_discord_id == 0
                || status.is_empty()
                || status.len() > 64
                || riot_id
                    .as_ref()
                    .is_some_and(|value| value.is_empty() || value.len() > 128) =>
            {
                Err("invalid Discord join resolution")
            }
            Self::DiscordPresenceContext {
                active,
                status,
                invite_code,
                discord_guild_id,
            } if status.is_empty()
                || status.len() > 64
                || invite_code
                    .as_ref()
                    .is_some_and(|value| value.is_empty() || value.len() > 64)
                || discord_guild_id.as_ref().is_some_and(|value| {
                    value.is_empty()
                        || value.len() > 32
                        || !value.chars().all(|character| character.is_ascii_digit())
                })
                || (*active && (invite_code.is_none() || discord_guild_id.is_none())) =>
            {
                Err("invalid Discord presence context")
            }
            Self::DiscordVoiceChatMessage {
                guild_id,
                channel_id,
                message_id,
                author_id,
                author_name,
                avatar_url,
                content,
                timestamp_ms,
            } if *guild_id == 0
                || *channel_id == 0
                || *message_id == 0
                || *author_id == 0
                || *timestamp_ms == 0
                || author_name.is_empty()
                || author_name.chars().count() > 128
                || content.is_empty()
                || content.chars().count() > 800
                || avatar_url
                    .as_ref()
                    .is_some_and(|value| value.is_empty() || value.len() > 2_048) =>
            {
                Err("invalid Discord voice chat message")
            }
            Self::LivePreviewControl { ttl_ms, .. }
                if ttl_ms.is_some_and(|value| !(500..=10_000).contains(&value)) =>
            {
                Err("invalid live preview control")
            }
            Self::LiveSfuControl {
                enabled,
                ttl_ms,
                url,
                room,
                token,
                codec,
                width,
                height,
                fps,
                bitrate,
            } if ttl_ms.is_some_and(|value| !(1_000..=30_000).contains(&value))
                || width.is_some_and(|value| !(640..=2560).contains(&value) || value % 2 != 0)
                || height.is_some_and(|value| !(360..=1440).contains(&value) || value % 2 != 0)
                || fps.is_some_and(|value| !(10..=60).contains(&value))
                || bitrate.is_some_and(|value| !(500_000..=20_000_000).contains(&value))
                || (*enabled
                    && (url
                        .as_deref()
                        .is_none_or(|value| value.is_empty() || value.len() > 2_048)
                        || room
                            .as_deref()
                            .is_none_or(|value| value.is_empty() || value.len() > 128)
                        || token.as_deref().is_none_or(|value| {
                            value.len() < 32 || value.len() > 8_192 || !value.is_ascii()
                        })
                        || codec
                            .as_deref()
                            .is_some_and(|value| !matches!(value, "h264" | "av1")))) =>
            {
                Err("invalid live SFU control")
            }
            Self::ServerHello { capabilities, .. }
                if capabilities.len() > 64
                    || capabilities
                        .keys()
                        .any(|key| key.is_empty() || key.len() > 64) =>
            {
                Err("invalid Relay server hello")
            }
            Self::DeviceChallenge {
                challenge_id,
                nonce,
            } if Uuid::parse_str(challenge_id).is_err()
                || nonce.len() < 32
                || nonce.len() > 256
                || !nonce.is_ascii() =>
            {
                Err("invalid device challenge")
            }
            Self::SessionBound {
                discord_id,
                discord_name,
                username,
                discord_avatar,
                avatar_url,
                trust_level,
                refresh_token,
            } if discord_id.is_some_and(|value| value == 0)
                || [discord_name, username]
                    .into_iter()
                    .flatten()
                    .any(|value| value.len() > 128)
                || [discord_avatar, avatar_url]
                    .into_iter()
                    .flatten()
                    .any(|value| value.len() > 2_048)
                || trust_level
                    .as_deref()
                    .is_some_and(|value| !matches!(value, "trusted" | "new_device"))
                || refresh_token.as_ref().is_some_and(|value| {
                    !(32..=256).contains(&value.len())
                        || !value.chars().all(|character| character.is_ascii_graphic())
                }) =>
            {
                Err("invalid Relay session metadata")
            }
            _ => Ok(message),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Action {
    Ping,
    AcceptMatch,
    DeclineMatch,
    Reconnect,
    Dodge,
    QueueStart,
    QueueCancel,
    LeaveLobby,
    PartyReady,
    ChampReroll,
    ChampSelect,
    SetSummonerSpells,
    ListRunePages,
    SetRunePage,
    GetCurrentRunePage,
    UpdateRunePage,
    QuitClient,
    SetStatus,
    ResetStatus,
    ClaimAllRewards,
    LaunchClient,
    CreateRankedLobby,
    CreateNormalLobby,
    PlayRankedSolo,
    PlayNormalDraft,
    InvitePartyMembers,
    CheckPartyMembers,
    AddMatchFriend,
    MatchFriendPresence,
    ResolveRiotIdentity,
    KickPartyMember,
    WebInput,
}

impl Action {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "ping" => Self::Ping,
            "accept_match" => Self::AcceptMatch,
            "decline_match" => Self::DeclineMatch,
            "reconnect" => Self::Reconnect,
            "dodge" => Self::Dodge,
            "queue_start" => Self::QueueStart,
            "queue_cancel" => Self::QueueCancel,
            "leave_lobby" => Self::LeaveLobby,
            "party_ready" => Self::PartyReady,
            "champ_reroll" => Self::ChampReroll,
            "champ_select_action" => Self::ChampSelect,
            "set_summoner_spells" => Self::SetSummonerSpells,
            "list_rune_pages" => Self::ListRunePages,
            "set_rune_page" => Self::SetRunePage,
            "get_current_rune_page" => Self::GetCurrentRunePage,
            "update_rune_page" => Self::UpdateRunePage,
            "quit_client" => Self::QuitClient,
            "set_status" => Self::SetStatus,
            "reset_status" => Self::ResetStatus,
            "claim_all_rewards" => Self::ClaimAllRewards,
            "launch_client" => Self::LaunchClient,
            "create_ranked_lobby" => Self::CreateRankedLobby,
            "create_normal_lobby" => Self::CreateNormalLobby,
            "play_ranked_solo" => Self::PlayRankedSolo,
            "play_normal_draft" => Self::PlayNormalDraft,
            "invite_party_members" => Self::InvitePartyMembers,
            "check_party_members" => Self::CheckPartyMembers,
            "add_match_friend" => Self::AddMatchFriend,
            "match_friend_presence" => Self::MatchFriendPresence,
            "resolve_riot_identity" => Self::ResolveRiotIdentity,
            "kick_party_member" => Self::KickPartyMember,
            "web_input" => Self::WebInput,
            _ => return None,
        })
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Ping => "ping",
            Self::AcceptMatch => "accept_match",
            Self::DeclineMatch => "decline_match",
            Self::Reconnect => "reconnect",
            Self::Dodge => "dodge",
            Self::QueueStart => "queue_start",
            Self::QueueCancel => "queue_cancel",
            Self::LeaveLobby => "leave_lobby",
            Self::PartyReady => "party_ready",
            Self::ChampReroll => "champ_reroll",
            Self::ChampSelect => "champ_select_action",
            Self::SetSummonerSpells => "set_summoner_spells",
            Self::ListRunePages => "list_rune_pages",
            Self::SetRunePage => "set_rune_page",
            Self::GetCurrentRunePage => "get_current_rune_page",
            Self::UpdateRunePage => "update_rune_page",
            Self::QuitClient => "quit_client",
            Self::SetStatus => "set_status",
            Self::ResetStatus => "reset_status",
            Self::ClaimAllRewards => "claim_all_rewards",
            Self::LaunchClient => "launch_client",
            Self::CreateRankedLobby => "create_ranked_lobby",
            Self::CreateNormalLobby => "create_normal_lobby",
            Self::PlayRankedSolo => "play_ranked_solo",
            Self::PlayNormalDraft => "play_normal_draft",
            Self::InvitePartyMembers => "invite_party_members",
            Self::CheckPartyMembers => "check_party_members",
            Self::AddMatchFriend => "add_match_friend",
            Self::MatchFriendPresence => "match_friend_presence",
            Self::ResolveRiotIdentity => "resolve_riot_identity",
            Self::KickPartyMember => "kick_party_member",
            Self::WebInput => "web_input",
        }
    }

    pub(crate) const fn is_background(self) -> bool {
        matches!(self, Self::CheckPartyMembers | Self::MatchFriendPresence)
    }

    pub(crate) const fn allowed_on_new_device(self) -> bool {
        matches!(
            self,
            Self::Ping
                | Self::AcceptMatch
                | Self::LeaveLobby
                | Self::CreateRankedLobby
                | Self::CreateNormalLobby
                | Self::InvitePartyMembers
                | Self::CheckPartyMembers
                | Self::KickPartyMember
        )
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct CommandResult {
    #[serde(rename = "type")]
    message_type: &'static str,
    request_id: String,
    ok: bool,
    message: String,
    data: Value,
}

impl CommandResult {
    pub(crate) const fn is_ok(&self) -> bool {
        self.ok
    }

    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    pub(crate) fn from_parts(
        request_id: String,
        ok: bool,
        message: impl Into<String>,
        data: Value,
    ) -> Self {
        Self {
            message_type: "command_result",
            request_id,
            ok,
            message: message.into(),
            data,
        }
    }

    pub(crate) fn success(request_id: String, message: impl Into<String>, data: Value) -> Self {
        Self::from_parts(request_id, true, message, data)
    }

    pub(crate) fn failure(request_id: String, message: impl Into<String>) -> Self {
        Self::from_parts(request_id, false, message, empty_object())
    }
}

#[derive(Serialize)]
pub(crate) struct AuthMessage<'a> {
    #[serde(rename = "type")]
    message_type: &'static str,
    ws_token: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<&'a str>,
    connection_id: &'a str,
    device_proof_version: u8,
    device_id: &'a str,
    device_public_key: &'a str,
}

impl<'a> AuthMessage<'a> {
    pub(crate) fn new(
        ws_token: &'a str,
        refresh_token: Option<&'a str>,
        connection_id: &'a str,
        device_id: &'a str,
        device_public_key: &'a str,
    ) -> Self {
        Self {
            message_type: "auth",
            ws_token,
            refresh_token,
            connection_id,
            device_proof_version: 1,
            device_id,
            device_public_key,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct DeviceProofMessage<'a> {
    #[serde(rename = "type")]
    message_type: &'static str,
    challenge_id: &'a str,
    device_id: &'a str,
    device_public_key: &'a str,
    signature: String,
}

impl<'a> DeviceProofMessage<'a> {
    pub(crate) fn new(
        challenge_id: &'a str,
        device_id: &'a str,
        device_public_key: &'a str,
        signature: String,
    ) -> Self {
        Self {
            message_type: "device_proof",
            challenge_id,
            device_id,
            device_public_key,
            signature,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AgentCapabilities {
    command_result_v2: bool,
    heartbeat: bool,
    relay_reconnect: bool,
    event_ack: bool,
    durable_event_replay: bool,
    runes: bool,
    rewards: bool,
    party_invite: bool,
    party_lookup: bool,
    add_match_friend_v1: bool,
    match_friend_presence_v1: bool,
    resolve_riot_identity_v1: bool,
    summoner_spells: bool,
    dodge: bool,
    launch_client: bool,
    update_progress: bool,
    gameflow_events: bool,
    ready_check_events: bool,
    champ_select_events: bool,
    party_events: bool,
    eog_events: bool,
    rofl_events: bool,
    live_game_events: bool,
    live_game_delta_v1: bool,
    unexpected_error_reports: bool,
    update_diagnostics: bool,
    diagnostic_reports: bool,
    diagnostic_log_chunks: bool,
    live_sfu_h264_v1: bool,
}

impl AgentCapabilities {
    const fn current() -> Self {
        Self {
            command_result_v2: true,
            heartbeat: true,
            relay_reconnect: true,
            event_ack: true,
            durable_event_replay: true,
            runes: true,
            rewards: true,
            party_invite: true,
            party_lookup: true,
            add_match_friend_v1: true,
            match_friend_presence_v1: true,
            resolve_riot_identity_v1: true,
            summoner_spells: true,
            dodge: true,
            launch_client: true,
            update_progress: true,
            gameflow_events: true,
            ready_check_events: true,
            champ_select_events: true,
            party_events: true,
            eog_events: true,
            rofl_events: true,
            live_game_events: true,
            live_game_delta_v1: true,
            unexpected_error_reports: true,
            update_diagnostics: true,
            diagnostic_reports: true,
            diagnostic_log_chunks: true,
            live_sfu_h264_v1: true,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct UnexpectedErrorReport {
    #[serde(rename = "type")]
    message_type: &'static str,
    report_id: String,
    occurred_at_ms: u64,
    component: &'static str,
    code: &'static str,
    summary: String,
    app_version: &'static str,
    release_label: &'static str,
    release_channel: &'static str,
    build_id: &'static str,
    git_commit: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AgentDiagnosticReport {
    #[serde(rename = "type")]
    message_type: &'static str,
    report_id: String,
    occurred_at_ms: u64,
    category: &'static str,
    code: &'static str,
    detail: String,
    app_version: &'static str,
    release_label: &'static str,
    release_channel: &'static str,
    build_id: &'static str,
    git_commit: &'static str,
}

impl AgentDiagnosticReport {
    pub(crate) fn category(&self) -> &'static str {
        self.category
    }

    pub(crate) fn new(category: &'static str, code: &'static str, detail: String) -> Self {
        let occurred_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Self {
            message_type: "agent_diagnostic_report",
            report_id: Uuid::new_v4().to_string(),
            occurred_at_ms,
            category,
            code,
            detail,
            app_version: env!("CARGO_PKG_VERSION"),
            release_label: option_env!("YUMMI_AGENT_RELEASE_LABEL")
                .unwrap_or(env!("CARGO_PKG_VERSION")),
            release_channel: option_env!("YUMMI_AGENT_RELEASE_CHANNEL").unwrap_or("stable"),
            build_id: option_env!("YUMMI_AGENT_BUILD_ID").unwrap_or("local"),
            git_commit: option_env!("YUMMI_AGENT_GIT_COMMIT").unwrap_or("unknown"),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AgentLogChunk {
    #[serde(rename = "type")]
    message_type: &'static str,
    batch_id: String,
    occurred_at_ms: u64,
    source: &'static str,
    chunk_index: u32,
    chunk_count: u32,
    content: String,
    app_version: &'static str,
    release_label: &'static str,
    release_channel: &'static str,
    build_id: &'static str,
    git_commit: &'static str,
}

impl AgentLogChunk {
    pub(crate) fn new(
        batch_id: String,
        source: &'static str,
        chunk_index: u32,
        chunk_count: u32,
        content: String,
    ) -> Self {
        let occurred_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Self {
            message_type: "agent_log_chunk",
            batch_id,
            occurred_at_ms,
            source,
            chunk_index,
            chunk_count,
            content,
            app_version: env!("CARGO_PKG_VERSION"),
            release_label: option_env!("YUMMI_AGENT_RELEASE_LABEL")
                .unwrap_or(env!("CARGO_PKG_VERSION")),
            release_channel: option_env!("YUMMI_AGENT_RELEASE_CHANNEL").unwrap_or("stable"),
            build_id: option_env!("YUMMI_AGENT_BUILD_ID").unwrap_or("local"),
            git_commit: option_env!("YUMMI_AGENT_GIT_COMMIT").unwrap_or("unknown"),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct UpdateDiagnosticReport {
    #[serde(rename = "type")]
    message_type: &'static str,
    report_id: String,
    occurred_at_ms: u64,
    stage: &'static str,
    detail: String,
    target_version: Option<String>,
    app_version: &'static str,
    release_label: &'static str,
    release_channel: &'static str,
    build_id: &'static str,
    git_commit: &'static str,
}

impl UpdateDiagnosticReport {
    pub(crate) fn new(stage: &'static str, detail: String, target_version: Option<String>) -> Self {
        let occurred_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Self {
            message_type: "agent_update_report",
            report_id: Uuid::new_v4().to_string(),
            occurred_at_ms,
            stage,
            detail,
            target_version,
            app_version: env!("CARGO_PKG_VERSION"),
            release_label: option_env!("YUMMI_AGENT_RELEASE_LABEL")
                .unwrap_or(env!("CARGO_PKG_VERSION")),
            release_channel: option_env!("YUMMI_AGENT_RELEASE_CHANNEL").unwrap_or("stable"),
            build_id: option_env!("YUMMI_AGENT_BUILD_ID").unwrap_or("local"),
            git_commit: option_env!("YUMMI_AGENT_GIT_COMMIT").unwrap_or("unknown"),
        }
    }
}

impl UnexpectedErrorReport {
    pub(crate) fn new(component: &'static str, code: &'static str, summary: String) -> Self {
        let occurred_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Self {
            message_type: "agent_error_report",
            report_id: Uuid::new_v4().to_string(),
            occurred_at_ms,
            component,
            code,
            summary,
            app_version: env!("CARGO_PKG_VERSION"),
            release_label: option_env!("YUMMI_AGENT_RELEASE_LABEL")
                .unwrap_or(env!("CARGO_PKG_VERSION")),
            release_channel: option_env!("YUMMI_AGENT_RELEASE_CHANNEL").unwrap_or("stable"),
            build_id: option_env!("YUMMI_AGENT_BUILD_ID").unwrap_or("local"),
            git_commit: option_env!("YUMMI_AGENT_GIT_COMMIT").unwrap_or("unknown"),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AgentHelloMessage {
    #[serde(rename = "type")]
    message_type: &'static str,
    version: &'static str,
    os: &'static str,
    lcu_ready: bool,
    protocol_version: u32,
    capabilities: AgentCapabilities,
    #[serde(skip_serializing_if = "Option::is_none")]
    bound_discord_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    puuid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    riot_id: Option<String>,
}

impl AgentHelloMessage {
    pub(crate) fn new(
        lcu_ready: bool,
        bound_discord_id: Option<u64>,
        puuid: Option<String>,
        riot_id: Option<String>,
    ) -> Self {
        Self {
            message_type: "agent_hello",
            version: env!("CARGO_PKG_VERSION"),
            os: "windows",
            lcu_ready,
            protocol_version: 1,
            capabilities: AgentCapabilities::current(),
            bound_discord_id,
            puuid: puuid.filter(|value| !value.is_empty() && value.len() <= 256),
            riot_id: riot_id.filter(|value| !value.is_empty() && value.len() <= 128),
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct AgentEventMessage {
    #[serde(rename = "type")]
    message_type: &'static str,
    event_id: String,
    data: Value,
}

impl AgentEventMessage {
    pub(crate) fn new(message_type: &'static str, data: Value) -> Self {
        Self {
            message_type,
            event_id: Uuid::new_v4().to_string(),
            data,
        }
    }

    pub(crate) fn event_id(&self) -> &str {
        &self.event_id
    }
}

#[derive(Serialize)]
pub(crate) struct OAuthCodeMessage<'a> {
    #[serde(rename = "type")]
    message_type: &'static str,
    code: &'a str,
}

impl<'a> OAuthCodeMessage<'a> {
    pub(crate) fn new(code: &'a str) -> Self {
        Self {
            message_type: "complete_oauth_link",
            code,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct PongMessage {
    #[serde(rename = "type")]
    message_type: &'static str,
}

impl PongMessage {
    pub(crate) const fn new() -> Self {
        Self {
            message_type: "pong",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_command_deserializes() {
        let message = IncomingMessage::parse(
            r#"{"type":"command","action":"play_normal_draft","request_id":"request-42","payload":{"source":"discord"}}"#,
        )
        .unwrap();

        assert_eq!(
            message,
            IncomingMessage::Command {
                action: "play_normal_draft".into(),
                request_id: "request-42".into(),
                payload: json!({"source": "discord"}),
            }
        );
    }

    #[test]
    fn rofl_backfill_request_requires_valid_game_id() {
        assert_eq!(
            IncomingMessage::parse(r#"{"type":"rofl_backfill_request","game_id":"8474323735"}"#).unwrap(),
            IncomingMessage::RoflBackfillRequest { game_id: "8474323735".into() },
        );
        assert!(IncomingMessage::parse(r#"{"type":"rofl_backfill_request","game_id":"../oops"}"#).is_err());
        assert!(IncomingMessage::parse(r#"{"type":"rofl_backfill_request","game_id":"0"}"#).is_err());
    }

    #[test]
    fn oversized_or_malformed_commands_are_rejected() {
        let oversized = "x".repeat(MAX_RELAY_MESSAGE_BYTES + 1);
        assert_eq!(
            IncomingMessage::parse(&oversized),
            Err("Relay message too large")
        );
        assert!(IncomingMessage::parse(
            r#"{"type":"command","action":"ping","request_id":"","payload":{}}"#
        )
        .is_err());
        assert!(IncomingMessage::parse(
            r#"{"type":"command","action":"ping","request_id":"id","payload":[]}"#
        )
        .is_err());
    }

    #[test]
    fn discord_join_resolution_deserializes() {
        assert_eq!(
            IncomingMessage::parse(
                r#"{"type":"discord_join_request_resolved","requester_discord_id":42,"riot_id":"Player#KR1","status":"resolved"}"#
            )
            .unwrap(),
            IncomingMessage::DiscordJoinRequestResolved {
                requester_discord_id: 42,
                riot_id: Some("Player#KR1".into()),
                status: "resolved".into(),
            }
        );
        assert!(IncomingMessage::parse(
            r#"{"type":"discord_join_request_resolved","requester_discord_id":0,"riot_id":null,"status":"nickname_missing"}"#
        )
        .is_err());
    }

    #[test]
    fn discord_presence_context_deserializes() {
        assert_eq!(
            IncomingMessage::parse(
                r#"{"type":"discord_presence_context","active":true,"status":"IN_GAME","invite_code":"ABCDE","discord_guild_id":"123456789"}"#
            )
            .unwrap(),
            IncomingMessage::DiscordPresenceContext {
                active: true,
                status: "IN_GAME".into(),
                invite_code: Some("ABCDE".into()),
                discord_guild_id: Some("123456789".into()),
            }
        );
        assert!(IncomingMessage::parse(
            r#"{"type":"discord_presence_context","active":true,"status":"IN_GAME","invite_code":null,"discord_guild_id":null}"#
        )
        .is_err());
    }

    #[test]
    fn unknown_message_types_are_safely_ignored() {
        assert_eq!(
            IncomingMessage::parse(r#"{"type":"future_message","data":{}}"#).unwrap(),
            IncomingMessage::Unknown
        );
    }

    #[test]
    fn server_hello_and_event_ack_deserialize() {
        let hello = IncomingMessage::parse(
            r#"{"type":"server_hello","protocol_version":1,"capabilities":{"event_ack":true,"durable_event_replay":true}}"#,
        )
        .unwrap();
        assert!(matches!(
            hello,
            IncomingMessage::ServerHello {
                protocol_version: 1,
                ..
            }
        ));
        let event_id = Uuid::new_v4().to_string();
        assert_eq!(
            IncomingMessage::parse(&format!(
                r#"{{"type":"event_ack","event_id":"{event_id}"}}"#
            ))
            .unwrap(),
            IncomingMessage::EventAck { event_id }
        );
    }

    #[test]
    fn live_delta_retransmit_controls_deserialize() {
        let stream_id = Uuid::new_v4().to_string();
        assert_eq!(
            IncomingMessage::parse(&format!(
                r#"{{"type":"live_delta_resend","stream_id":"{stream_id}","from_seq":20,"to_seq":21}}"#
            ))
            .unwrap(),
            IncomingMessage::LiveDeltaResend {
                stream_id: stream_id.clone(),
                from_seq: 20,
                to_seq: 21,
            }
        );
        assert_eq!(
            IncomingMessage::parse(&format!(
                r#"{{"type":"live_delta_resync","stream_id":"{stream_id}"}}"#
            ))
            .unwrap(),
            IncomingMessage::LiveDeltaResync { stream_id }
        );
    }

    #[test]
    fn live_sfu_control_deserializes_and_bounds_lease() {
        assert_eq!(
            IncomingMessage::parse(
                r#"{"type":"live_sfu_control","enabled":true,"ttl_ms":15000,"url":"wss://live.example","room":"yummi-live-42","token":"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789","codec":"h264","width":1920,"height":1080,"fps":30,"bitrate":7000000}"#
            )
            .unwrap(),
            IncomingMessage::LiveSfuControl {
                enabled: true,
                ttl_ms: Some(15_000),
                url: Some("wss://live.example".into()),
                room: Some("yummi-live-42".into()),
                token: Some("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789".into()),
                codec: Some("h264".into()),
                width: Some(1920),
                height: Some(1080),
                fps: Some(30),
                bitrate: Some(7_000_000),
            }
        );
        assert!(IncomingMessage::parse(
            r#"{"type":"live_sfu_control","enabled":true,"ttl_ms":999,"url":"wss://live.example","room":"r","token":"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"}"#
        )
        .is_err());
    }

    #[test]
    fn live_game_polling_control_deserializes() {
        assert_eq!(
            IncomingMessage::parse(r#"{"type":"live_game_polling","enabled":false}"#).unwrap(),
            IncomingMessage::LiveGamePolling { enabled: false }
        );
    }

    #[test]
    fn command_result_serializes_with_flat_relay_shape() {
        let value = serde_json::to_value(CommandResult::success(
            "request-42".into(),
            "일반(비공개) 매칭 시작",
            json!({}),
        ))
        .unwrap();

        assert_eq!(value["type"], "command_result");
        assert_eq!(value["request_id"], "request-42");
        assert_eq!(value["ok"], true);
        assert_eq!(value["message"], "일반(비공개) 매칭 시작");
        assert_eq!(value["data"], json!({}));
        assert!(value.get("result").is_none());
    }

    #[test]
    fn command_result_keeps_rune_and_party_data_at_top_level() {
        let value = serde_json::to_value(CommandResult::from_parts(
            "request-data".into(),
            true,
            "현재 룬 페이지",
            json!({"id": 42, "members": [{"riot_id": "Player#KR1"}]}),
        ))
        .unwrap();

        assert_eq!(value["data"]["id"], 42);
        assert_eq!(value["data"]["members"][0]["riot_id"], "Player#KR1");
        assert!(value.get("result").is_none());
    }

    #[test]
    fn agent_event_has_unique_relay_event_id() {
        let first = serde_json::to_value(AgentEventMessage::new(
            "gameflow_update",
            json!({"phase": "Lobby"}),
        ))
        .unwrap();
        let second = serde_json::to_value(AgentEventMessage::new(
            "gameflow_update",
            json!({"phase": "Lobby"}),
        ))
        .unwrap();
        let first_id = first["event_id"].as_str().unwrap();
        let second_id = second["event_id"].as_str().unwrap();
        assert!(Uuid::parse_str(first_id).is_ok());
        assert_ne!(first_id, second_id);
    }

    #[test]
    fn agent_hello_serializes_current_capabilities() {
        let value = serde_json::to_value(AgentHelloMessage::new(
            true,
            Some(42),
            Some("puuid".into()),
            Some("name#tag".into()),
        ))
        .unwrap();

        assert_eq!(value["type"], "agent_hello");
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(value["os"], "windows");
        assert_eq!(value["lcu_ready"], true);
        assert_eq!(value["protocol_version"], 1);
        assert_eq!(value["capabilities"]["command_result_v2"], true);
        assert_eq!(value["capabilities"]["resolve_riot_identity_v1"], true);
        assert_eq!(value["capabilities"]["event_ack"], true);
        assert_eq!(value["capabilities"]["durable_event_replay"], true);
        assert_eq!(value["capabilities"]["runes"], true);
        assert_eq!(value["capabilities"]["gameflow_events"], true);
        assert_eq!(value["capabilities"]["party_events"], true);
        assert_eq!(value["capabilities"]["live_game_events"], true);
        assert_eq!(value["capabilities"]["live_game_delta_v1"], true);
        assert_eq!(value["capabilities"]["unexpected_error_reports"], true);
        assert_eq!(value["capabilities"]["update_diagnostics"], true);
        assert_eq!(value["capabilities"]["diagnostic_reports"], true);
        assert_eq!(value["capabilities"]["diagnostic_log_chunks"], true);
        assert_eq!(value["capabilities"]["live_sfu_h264_v1"], true);
    }

    #[test]
    fn agent_log_chunk_contains_source_and_chunk_metadata() {
        let value = serde_json::to_value(AgentLogChunk::new(
            "123e4567-e89b-42d3-a456-426614174000".into(),
            "runtime_trace",
            1,
            3,
            "reader branch active".into(),
        ))
        .unwrap();
        assert_eq!(value["type"], "agent_log_chunk");
        assert_eq!(value["source"], "runtime_trace");
        assert_eq!(value["chunk_index"], 1);
        assert_eq!(value["chunk_count"], 3);
        assert_eq!(value["content"], "reader branch active");
    }

    #[test]
    fn update_diagnostic_report_contains_bounded_stage_metadata() {
        let value = serde_json::to_value(UpdateDiagnosticReport::new(
            "blocked",
            "gameflow_phase=WaitingForStats".into(),
            Some("0.7.6".into()),
        ))
        .unwrap();
        assert_eq!(value["type"], "agent_update_report");
        assert_eq!(value["stage"], "blocked");
        assert_eq!(value["target_version"], "0.7.6");
        assert_eq!(value["app_version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn unexpected_error_report_contains_only_bounded_metadata() {
        let value = serde_json::to_value(UnexpectedErrorReport::new(
            "updater",
            "apply_failed",
            "update failed".into(),
        ))
        .unwrap();

        assert_eq!(value["type"], "agent_error_report");
        assert_eq!(value["component"], "updater");
        assert_eq!(value["code"], "apply_failed");
        assert_eq!(value["summary"], "update failed");
        assert!(Uuid::parse_str(value["report_id"].as_str().unwrap()).is_ok());
        assert!(value.get("logs").is_none());
        assert!(value.get("discord_id").is_none());
    }

    #[test]
    fn unknown_action_is_rejected_without_changing_known_names() {
        let relay_actions = [
            "ping",
            "accept_match",
            "decline_match",
            "reconnect",
            "dodge",
            "queue_start",
            "queue_cancel",
            "leave_lobby",
            "party_ready",
            "champ_reroll",
            "champ_select_action",
            "set_summoner_spells",
            "list_rune_pages",
            "set_rune_page",
            "get_current_rune_page",
            "update_rune_page",
            "quit_client",
            "set_status",
            "reset_status",
            "claim_all_rewards",
            "launch_client",
            "play_ranked_solo",
            "play_normal_draft",
            "create_ranked_lobby",
            "create_normal_lobby",
            "invite_party_members",
            "check_party_members",
            "resolve_riot_identity",
            "match_friend_presence",
            "add_match_friend",
            "kick_party_member",
            "web_input",
        ];
        for action_name in relay_actions {
            let action = Action::parse(action_name).expect("Relay action must remain supported");
            assert_eq!(action.as_str(), action_name);
        }
        assert_eq!(Action::parse("arbitrary_http"), None);
    }

    #[test]
    fn new_device_actions_are_explicitly_limited() {
        for action_name in [
            "ping",
            "accept_match",
            "leave_lobby",
            "create_ranked_lobby",
            "create_normal_lobby",
            "invite_party_members",
            "check_party_members",
            "kick_party_member",
        ] {
            let action = Action::parse(action_name).unwrap();
            assert!(action.allowed_on_new_device(), "{action_name}");
        }
        for action_name in ["queue_start", "champ_select_action", "dodge", "set_status", "resolve_riot_identity"] {
            let action = Action::parse(action_name).unwrap();
            assert!(!action.allowed_on_new_device(), "{action_name}");
        }
    }

    #[test]
    fn discord_voice_chat_message_is_validated() {
        let parsed = IncomingMessage::parse(
            r#"{"type":"discord_voice_chat_message","guild_id":1,"channel_id":2,"message_id":3,"author_id":4,"author_name":"Yummi","avatar_url":"https://cdn.discordapp.com/avatars/4/a.png","content":"안녕","timestamp_ms":123456}"#,
        )
        .unwrap();
        assert!(matches!(
            parsed,
            IncomingMessage::DiscordVoiceChatMessage {
                channel_id: 2,
                message_id: 3,
                ref content,
                ..
            } if content == "안녕"
        ));
        assert!(IncomingMessage::parse(
            r#"{"type":"discord_voice_chat_message","guild_id":1,"channel_id":2,"message_id":3,"author_id":4,"author_name":"Yummi","content":"","timestamp_ms":123456}"#
        )
        .is_err());
        assert!(matches!(
            IncomingMessage::parse(r#"{"type":"discord_voice_chat_clear"}"#).unwrap(),
            IncomingMessage::DiscordVoiceChatClear
        ));
    }

    #[test]
    fn session_bound_accepts_only_known_trust_levels() {
        let parsed = IncomingMessage::parse(
            r#"{"type":"session_bound","discord_id":42,"trust_level":"new_device"}"#,
        )
        .unwrap();
        assert!(matches!(
            parsed,
            IncomingMessage::SessionBound {
                discord_id: Some(42),
                trust_level: Some(ref level),
                ..
            } if level == "new_device"
        ));
        assert!(IncomingMessage::parse(
            r#"{"type":"session_bound","discord_id":42,"trust_level":"root"}"#
        )
        .is_err());
    }
}

use serde::{Deserialize, Serialize};

fn enabled_by_default() -> bool { true }

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    pub lcu_recovery_poll_secs: u64,
    pub reconnect_max_secs: u64,
    pub health_snapshot_enabled: bool,
    pub diagnostic_log_sync_enabled: bool,
    pub update_diagnostics_enabled: bool,
    #[serde(default = "enabled_by_default")]
    pub auto_update_enabled: bool,
    #[serde(default = "enabled_by_default")]
    pub downgrade_protection_enabled: bool,
    #[serde(default = "enabled_by_default")]
    pub legacy_stable_migration_enabled: bool,
    pub login_reminder_enabled: bool,
    pub login_reminder_interval_hours: u64,
    pub beta_overlay_tutorial_reset_enabled: bool,
    pub beta_overlay_onboarding_reset_enabled: bool,
    pub recording_enabled: bool,
    pub recording_prefer_hevc: bool,
    pub recording_max_width: u64,
    pub recording_max_height: u64,
    pub recording_fps: u64,
    pub recording_hevc_bitrate: u64,
    pub recording_h264_bitrate: u64,
    pub auto_recording_enabled: bool,
    pub clip_buffer_enabled: bool,
    pub live_sharing_enabled: bool,
    pub overlay_enabled: bool,
    pub overlay_removal_requested: bool,
    pub live_preview_enabled: bool,
    pub live_sfu_enabled: bool,
    pub discord_voice_overlay_enabled: bool,
    pub discord_presence_context_enabled: bool,
    pub rofl_backfill_enabled: bool,
    pub rofl_recovery_enabled: bool,
    pub lcu_ping_enabled: bool,
    pub lcu_accept_match_enabled: bool,
    pub lcu_decline_match_enabled: bool,
    pub lcu_reconnect_enabled: bool,
    pub lcu_dodge_enabled: bool,
    pub lcu_queue_start_enabled: bool,
    pub lcu_queue_cancel_enabled: bool,
    pub lcu_leave_lobby_enabled: bool,
    pub lcu_party_ready_enabled: bool,
    pub lcu_champ_reroll_enabled: bool,
    pub lcu_champ_select_action_enabled: bool,
    pub lcu_set_summoner_spells_enabled: bool,
    pub lcu_list_rune_pages_enabled: bool,
    pub lcu_set_rune_page_enabled: bool,
    pub lcu_get_current_rune_page_enabled: bool,
    pub lcu_update_rune_page_enabled: bool,
    pub lcu_quit_client_enabled: bool,
    pub lcu_set_status_enabled: bool,
    pub lcu_reset_status_enabled: bool,
    pub lcu_claim_all_rewards_enabled: bool,
    pub lcu_launch_client_enabled: bool,
    pub lcu_play_ranked_solo_enabled: bool,
    pub lcu_play_normal_draft_enabled: bool,
    pub lcu_create_ranked_lobby_enabled: bool,
    pub lcu_create_normal_lobby_enabled: bool,
    pub lcu_invite_party_members_enabled: bool,
    pub lcu_check_party_members_enabled: bool,
    pub lcu_resolve_riot_identity_enabled: bool,
    pub lcu_add_match_friend_enabled: bool,
    pub lcu_match_friend_presence_enabled: bool,
    pub lcu_kick_party_member_enabled: bool,
    pub lcu_web_input_enabled: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self { lcu_recovery_poll_secs: 8, reconnect_max_secs: 30,
            health_snapshot_enabled: true, diagnostic_log_sync_enabled: true,
            update_diagnostics_enabled: true, login_reminder_enabled: true,
            auto_update_enabled: true, downgrade_protection_enabled: true, legacy_stable_migration_enabled: true,
            login_reminder_interval_hours: 24,
            beta_overlay_tutorial_reset_enabled: true,
            beta_overlay_onboarding_reset_enabled: true,
            recording_enabled: true,
            recording_prefer_hevc: true,
            recording_max_width: 1920,
            recording_max_height: 1080,
            recording_fps: 60,
            recording_hevc_bitrate: 6_000_000,
            recording_h264_bitrate: 8_000_000,
            auto_recording_enabled: true,
            clip_buffer_enabled: true,
            live_sharing_enabled: true,
            overlay_enabled: true,
            overlay_removal_requested: false,
            live_preview_enabled: true,
            live_sfu_enabled: true,
            discord_voice_overlay_enabled: true,
            discord_presence_context_enabled: true,
            rofl_backfill_enabled: true,
            rofl_recovery_enabled: true,
            lcu_ping_enabled: true,
            lcu_accept_match_enabled: true,
            lcu_decline_match_enabled: true,
            lcu_reconnect_enabled: true,
            lcu_dodge_enabled: true,
            lcu_queue_start_enabled: true,
            lcu_queue_cancel_enabled: true,
            lcu_leave_lobby_enabled: true,
            lcu_party_ready_enabled: true,
            lcu_champ_reroll_enabled: true,
            lcu_champ_select_action_enabled: true,
            lcu_set_summoner_spells_enabled: true,
            lcu_list_rune_pages_enabled: true,
            lcu_set_rune_page_enabled: true,
            lcu_get_current_rune_page_enabled: true,
            lcu_update_rune_page_enabled: true,
            lcu_quit_client_enabled: true,
            lcu_set_status_enabled: true,
            lcu_reset_status_enabled: true,
            lcu_claim_all_rewards_enabled: true,
            lcu_launch_client_enabled: true,
            lcu_play_ranked_solo_enabled: true,
            lcu_play_normal_draft_enabled: true,
            lcu_create_ranked_lobby_enabled: true,
            lcu_create_normal_lobby_enabled: true,
            lcu_invite_party_members_enabled: true,
            lcu_check_party_members_enabled: true,
            lcu_resolve_riot_identity_enabled: true,
            lcu_add_match_friend_enabled: true,
            lcu_match_friend_presence_enabled: true,
            lcu_kick_party_member_enabled: true,
            lcu_web_input_enabled: true, }
    }
}
impl Settings {
    pub(crate) fn action_enabled(&self, action: &str) -> bool {
        match action {
            "ping" => self.lcu_ping_enabled,
            "accept_match" => self.lcu_accept_match_enabled,
            "decline_match" => self.lcu_decline_match_enabled,
            "reconnect" => self.lcu_reconnect_enabled,
            "dodge" => self.lcu_dodge_enabled,
            "queue_start" => self.lcu_queue_start_enabled,
            "queue_cancel" => self.lcu_queue_cancel_enabled,
            "leave_lobby" => self.lcu_leave_lobby_enabled,
            "party_ready" => self.lcu_party_ready_enabled,
            "champ_reroll" => self.lcu_champ_reroll_enabled,
            "champ_select_action" => self.lcu_champ_select_action_enabled,
            "set_summoner_spells" => self.lcu_set_summoner_spells_enabled,
            "list_rune_pages" => self.lcu_list_rune_pages_enabled,
            "set_rune_page" => self.lcu_set_rune_page_enabled,
            "get_current_rune_page" => self.lcu_get_current_rune_page_enabled,
            "update_rune_page" => self.lcu_update_rune_page_enabled,
            "quit_client" => self.lcu_quit_client_enabled,
            "set_status" => self.lcu_set_status_enabled,
            "reset_status" => self.lcu_reset_status_enabled,
            "claim_all_rewards" => self.lcu_claim_all_rewards_enabled,
            "launch_client" => self.lcu_launch_client_enabled,
            "play_ranked_solo" => self.lcu_play_ranked_solo_enabled,
            "play_normal_draft" => self.lcu_play_normal_draft_enabled,
            "create_ranked_lobby" => self.lcu_create_ranked_lobby_enabled,
            "create_normal_lobby" => self.lcu_create_normal_lobby_enabled,
            "invite_party_members" => self.lcu_invite_party_members_enabled,
            "check_party_members" => self.lcu_check_party_members_enabled,
            "resolve_riot_identity" => self.lcu_resolve_riot_identity_enabled,
            "add_match_friend" => self.lcu_add_match_friend_enabled,
            "match_friend_presence" => self.lcu_match_friend_presence_enabled,
            "kick_party_member" => self.lcu_kick_party_member_enabled,
            "web_input" => self.lcu_web_input_enabled,
            _ => false,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RuntimeConfig {
    pub revision: u64,
    pub(crate) received: bool,
    pub settings: Settings,
}
impl RuntimeConfig {
    pub(crate) fn apply(&mut self, schema: u32, revision: u64, settings: &serde_json::Value) -> bool {
        if schema != 1 || revision > 9_007_199_254_740_991 || revision < self.revision {
            return false;
        }
        let Ok(settings) = serde_json::from_value::<Settings>(settings.clone()) else { return false; };
        if !(5..=30).contains(&settings.lcu_recovery_poll_secs)
            || !(5..=30).contains(&settings.reconnect_max_secs)
            || !(6..=168).contains(&settings.login_reminder_interval_hours)
            || !(640..=3840).contains(&settings.recording_max_width)
            || !(360..=2160).contains(&settings.recording_max_height)
            || settings.recording_max_width % 2 != 0 || settings.recording_max_height % 2 != 0
            || !(15..=60).contains(&settings.recording_fps)
            || !(1_000_000..=30_000_000).contains(&settings.recording_hevc_bitrate)
            || !(1_000_000..=30_000_000).contains(&settings.recording_h264_bitrate) {
            return false;
        }
        *self = Self { revision, settings, received: true };
        true
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flags_are_independent() {
        let mut config = RuntimeConfig::default();
        let mut settings = serde_json::to_value(config.settings).unwrap();
        settings["lcu_dodge_enabled"] = false.into();
        settings["beta_overlay_tutorial_reset_enabled"] = false.into();
        assert!(config.apply(1, 1, &settings));
        assert!(!config.settings.action_enabled("dodge"));
        assert!(config.settings.action_enabled("accept_match"));
        assert!(!config.settings.action_enabled("unknown"));
        assert!(!config.settings.beta_overlay_tutorial_reset_enabled);
        assert!(config.settings.beta_overlay_onboarding_reset_enabled);
    }
    #[test]
    fn old_relay_defaults_and_new_policy_are_compatible() {
        let mut state = RuntimeConfig::default();
        assert!(!state.received);
        let mut value = serde_json::to_value(Settings::default()).unwrap();
        let obj = value.as_object_mut().unwrap();
        for key in ["auto_update_enabled", "downgrade_protection_enabled", "legacy_stable_migration_enabled"] {
            obj.remove(key);
        }
        assert!(state.apply(1, 0, &value));
        assert!(state.received);
        assert!(state.settings.auto_update_enabled);
        assert!(state.settings.downgrade_protection_enabled);
        assert!(state.settings.legacy_stable_migration_enabled);
        value["auto_update_enabled"] = false.into();
        value["downgrade_protection_enabled"] = false.into();
        value["legacy_stable_migration_enabled"] = false.into();
        assert!(state.apply(1, 1, &value));
        assert!(!state.settings.auto_update_enabled);
        assert!(!state.settings.downgrade_protection_enabled);
        assert!(!state.settings.legacy_stable_migration_enabled);
    }

    #[test]
    fn rejects_invalid_or_stale_config_without_mutating() {
        let mut state = RuntimeConfig::default();
        let mut value = serde_json::to_value(Settings::default()).unwrap();
        value["lcu_recovery_poll_secs"] = 12.into();
        assert!(state.apply(1, 2, &value));
        assert_eq!(state.settings.lcu_recovery_poll_secs, 12);
        value["lcu_recovery_poll_secs"] = 0.into();
        assert!(!state.apply(1, 3, &value));
        assert!(!state.apply(2, 3, &value));
        assert!(!state.apply(1, 1, &serde_json::to_value(Settings::default()).unwrap()));
        assert_eq!(state.revision, 2);
    }
}

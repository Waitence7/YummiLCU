//! Keep the Discord timer tied to a match, not to individual LCU poll jitter.
#[derive(Default, Debug)]
pub(super) struct PresenceGameClock {
    pub(super) game_id: Option<String>,
    started_at_ms: Option<u64>,
}

impl PresenceGameClock {
    pub(super) fn observe(
        &mut self,
        game_id: Option<&str>,
        estimated_start: Option<u64>,
    ) -> Option<u64> {
        let known_change = matches!((&self.game_id, game_id), (Some(old), Some(new)) if old != new);
        // Without gameId, distinguish a genuinely new game from poll jitter.
        let unknown_change = (self.game_id.is_none() || game_id.is_none())
            && self
                .started_at_ms
                .zip(estimated_start)
                .is_some_and(|(old, new)| old.abs_diff(new) > 120_000);
        if known_change || unknown_change {
            self.game_id = None;
            self.started_at_ms = None;
        }
        if let Some(id) = game_id {
            self.game_id = Some(id.to_owned());
        }
        if self.started_at_ms.is_none() {
            self.started_at_ms = estimated_start;
        }
        self.started_at_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jitter_and_reconnect_keep_the_same_game_clock() {
        let mut clock = PresenceGameClock::default();
        assert_eq!(clock.observe(Some("123"), Some(1_000_000)), Some(1_000_000));
        assert_eq!(clock.observe(Some("123"), Some(1_000_071)), Some(1_000_000));
        assert_eq!(clock.observe(None, None), Some(1_000_000));
        assert_eq!(clock.observe(None, Some(999_842)), Some(1_000_000));
        assert_eq!(clock.observe(Some("123"), Some(1_000_200)), Some(1_000_000));
        assert_eq!(clock.observe(Some("124"), Some(1_010_000)), Some(1_010_000));
    }
    #[test]
    fn fallback_recovers_identity_and_detects_new_game_without_lcu() {
        let mut clock = PresenceGameClock::default();
        assert_eq!(clock.observe(None, Some(1_000_000)), Some(1_000_000));
        assert_eq!(clock.observe(Some("123"), Some(1_000_029)), Some(1_000_000));
        assert_eq!(clock.observe(None, Some(1_300_000)), Some(1_300_000));
        assert_eq!(clock.game_id, None);
        assert_eq!(clock.observe(Some("124"), Some(1_300_100)), Some(1_300_000));
    }
    #[test]
    fn known_new_game_without_timestamp_does_not_inherit_old_timer() {
        let mut clock = PresenceGameClock::default();
        clock.observe(Some("123"), Some(1_000_000));
        assert_eq!(clock.observe(Some("124"), None), None);
        assert_eq!(clock.observe(Some("124"), Some(1_300_000)), Some(1_300_000));
    }
}

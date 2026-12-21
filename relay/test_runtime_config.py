import json
import re
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from fastapi import HTTPException
from relay import runtime_config as rc
from relay.actions import ALLOWED_ACTIONS
from relay.app import InternalCommandBody, internal_command, _handle_agent_message

class RuntimeConfigTests(unittest.IsolatedAsyncioTestCase):
    def test_channel_and_command_flags(self):
        document = rc.validate_document({"global": {"lcu_dodge_enabled": False},
            "channels": {"beta": {"lcu_accept_match_enabled": False, "live_sfu_enabled": False}}})
        stable = rc.effective(1, document, "stable")["settings"]
        beta = rc.effective(1, document, "beta")["settings"]
        self.assertFalse(rc.action_enabled(stable, "dodge"))
        self.assertTrue(rc.action_enabled(stable, "accept_match"))
        self.assertFalse(rc.action_enabled(beta, "accept_match"))
        self.assertFalse(beta["live_sfu_enabled"])
        self.assertTrue(stable["live_sfu_enabled"])
        self.assertFalse(rc.action_enabled(beta, "unknown"))
        self.assertNotIn("login_reminder_stats_enabled", rc.DEFAULTS)
        self.assertTrue(all(rc.action_enabled(rc.DEFAULTS, action) for action in ALLOWED_ACTIONS))

    def test_targeted_overlay_safety_and_capture_channels(self):
        uid = "123456789012345678"
        doc = rc.validate_document({
            "channels": {"stable": {"recording_enabled": False, "live_sharing_enabled": False}},
            "overlay_safety": {uid: "request_remove"},
        })
        target = rc.effective(3, doc, "beta", int(uid))["settings"]
        other = rc.effective(3, doc, "beta", 42)["settings"]
        guest = rc.effective(3, doc, "beta")["settings"]
        self.assertFalse(target["overlay_enabled"])
        self.assertTrue(target["overlay_removal_requested"])
        self.assertTrue(other["overlay_enabled"])
        self.assertTrue(guest["overlay_enabled"])
        self.assertTrue(target["recording_enabled"])
        self.assertFalse(rc.effective(3, doc, "stable")["settings"]["live_sharing_enabled"])
        with self.assertRaises(ValueError):
            rc.validate_document({"global": {"overlay_removal_requested": True}})
        with self.assertRaises(ValueError):
            rc.validate_document({"overlay_safety": {uid: "arbitrary_command"}})

    def test_recording_encoding_defaults_and_validation(self):
        self.assertTrue(rc.DEFAULTS["recording_prefer_hevc"])
        self.assertEqual(rc.DEFAULTS["recording_hevc_bitrate"], 6_000_000)
        self.assertEqual(rc.DEFAULTS["recording_h264_bitrate"], 8_000_000)
        doc = rc.validate_document({"channels": {"beta": {"recording_fps": 30, "recording_max_width": 1280, "recording_max_height": 720, "recording_prefer_hevc": False}}})
        beta = rc.effective(1, doc, "beta")["settings"]
        self.assertEqual(beta["recording_fps"], 30)
        self.assertFalse(beta["recording_prefer_hevc"])
        self.assertEqual(rc.effective(1, doc, "stable")["settings"]["recording_fps"], 60)
        for invalid in ({"recording_max_width": 1921}, {"recording_max_height": 361}, {"recording_fps": 61}, {"recording_hevc_bitrate": 0}, {"recording_h264_bitrate": True}, {"recording_prefer_hevc": "hevc"}):
            with self.assertRaises(ValueError):
                rc.validate_patch(invalid)

    def test_update_policy_defaults_and_channel_overrides(self):
        keys = rc.UPDATE_POLICY_KEYS
        self.assertEqual(keys, {"auto_update_enabled", "downgrade_protection_enabled", "legacy_stable_migration_enabled"})
        self.assertTrue(all(rc.DEFAULTS[k] is True for k in keys))
        doc = rc.validate_document({"global": {"auto_update_enabled": False},
            "channels": {"beta": {"auto_update_enabled": True, "downgrade_protection_enabled": False},
                         "stable": {"legacy_stable_migration_enabled": False}}})
        stable = rc.effective(1, doc, "stable")["settings"]
        beta = rc.effective(1, doc, "beta")["settings"]
        self.assertFalse(stable["auto_update_enabled"])
        self.assertTrue(stable["downgrade_protection_enabled"])
        self.assertFalse(stable["legacy_stable_migration_enabled"])
        self.assertTrue(beta["auto_update_enabled"])
        self.assertFalse(beta["downgrade_protection_enabled"])
        for key in keys:
            with self.assertRaises(ValueError):
                rc.validate_patch({key: 1})

    def test_invalid(self):
        for patch_data in ({"lcu_dodge_enabled": 1}, {"unknown": True},
                           {"lcu_recovery_poll_secs": 0}, {"login_reminder_stats_enabled": False}):
            with self.assertRaises(ValueError):
                rc.validate_patch(patch_data)

    def test_rust_schema_parity(self):
        root = Path(__file__).resolve().parents[1]
        path = root / "agent-tauri/src-tauri/src/relay/runtime_config.rs"
        if not path.exists():
            self.skipTest("Agent source not included in Relay image")
        source = path.read_text()
        fields = set(re.findall(r"pub (\w+): (?:bool|u64),", source)) - {"revision"}
        self.assertEqual(fields, set(rc.DEFAULTS))
        mapped_actions = set(re.findall(r'"([a-z_]+)" => self\.lcu_', source))
        self.assertEqual(mapped_actions, ALLOWED_ACTIONS)

    async def test_verified_config_request(self):
        conn = SimpleNamespace(device_fingerprint_for_ws=Mock(return_value="verified"),
            discord_id_for_ws=Mock(return_value=None),
            agent_info_for_ws=Mock(return_value={"release_channel": "beta", "capabilities": {"runtime_config_v1": True}}))
        redis = SimpleNamespace(hgetall=AsyncMock(return_value={"revision": "2", "document": '{"channels":{"beta":{"lcu_dodge_enabled":false}}}'}))
        ws = SimpleNamespace(app=SimpleNamespace(state=SimpleNamespace(redis=redis)), send_json=AsyncMock())
        await _handle_agent_message(ws, conn, json.dumps({"type": "runtime_config_request"}))
        packet = ws.send_json.await_args.args[0]
        self.assertEqual(packet["revision"], 2)
        self.assertFalse(packet["account_bound"])
        self.assertFalse(packet["settings"]["lcu_dodge_enabled"])
        self.assertTrue(rc.UPDATE_POLICY_KEYS.isdisjoint(packet["settings"]))
        conn.agent_info_for_ws.return_value["capabilities"]["runtime_update_policy_v1"] = True
        await _handle_agent_message(ws, conn, json.dumps({"type": "runtime_config_request"}))
        self.assertTrue(rc.UPDATE_POLICY_KEYS.issubset(ws.send_json.await_args.args[0]["settings"]))
        conn.device_fingerprint_for_ws.return_value = None
        ws.send_json.reset_mock()
        await _handle_agent_message(ws, conn, json.dumps({"type": "runtime_config_request"}))
        ws.send_json.assert_not_awaited()

    async def test_relay_rejects_disabled_legacy_agent_command(self):
        conn = SimpleNamespace(is_online=Mock(return_value=True), agent_info=Mock(return_value={}),
                               trust_level_for_discord=Mock(return_value="trusted"), send_command=AsyncMock())
        redis = SimpleNamespace(hgetall=AsyncMock(return_value={"revision": "1", "document": '{"global":{"lcu_dodge_enabled":false}}'}))
        req = SimpleNamespace(app=SimpleNamespace(state=SimpleNamespace(redis=redis, connections=conn)))
        with patch("relay.app._verify_internal_secret", new_callable=AsyncMock):
            with self.assertRaises(HTTPException) as err:
                await internal_command(req, InternalCommandBody(discord_id=1, action="dodge"), "test")
        self.assertEqual(err.exception.status_code, 403)
        conn.send_command.assert_not_awaited()

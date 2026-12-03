import time
import unittest
import uuid
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

from relay import login_reminder_stats as stats
from relay.app import _handle_agent_message
import json


class LoginReminderStatsTests(unittest.IsolatedAsyncioTestCase):
    def event(self, **overrides):
        return {"type": "login_reminder_stat", "event_id": str(uuid.uuid4()), "action": "shown", "occurred_at": int(time.time()), **overrides}

    def test_validation(self):
        self.assertIsNotNone(stats.validated_event(self.event()))
        for item in (self.event(action="unknown"), self.event(event_id="bad"), self.event(occurred_at=True), self.event(occurred_at=0)):
            self.assertIsNone(stats.validated_event(item))

    async def test_record_only_uses_event_id_and_counters(self):
        redis = SimpleNamespace(eval=AsyncMock(return_value=1))
        event = stats.validated_event(self.event())
        self.assertTrue(await stats.record(redis, event))
        args = redis.eval.await_args.args
        self.assertEqual(args[1], 3)
        self.assertEqual(args[2], f"{stats.PREFIX}:event:{event[0]}")
        self.assertEqual(args[3], f"{stats.PREFIX}:total")
        self.assertEqual(args[4], f"{stats.PREFIX}:day:{event[2]}")

    async def test_unbound_verified_device_is_acked_without_account_audit(self):
        conn = SimpleNamespace(device_fingerprint_for_ws=lambda ws: "verified")
        ws = SimpleNamespace(state=SimpleNamespace(), app=SimpleNamespace(state=SimpleNamespace(redis=object())), send_json=AsyncMock())
        data = self.event()
        with patch("relay.login_reminder_stats.record", new_callable=AsyncMock) as record:
            await _handle_agent_message(ws, conn, json.dumps(data))
        record.assert_awaited_once()
        ws.send_json.assert_awaited_once_with({"type":"event_ack", "event_id":data["event_id"]})

    async def test_no_device_proof_no_storage_or_ack(self):
        conn = SimpleNamespace(device_fingerprint_for_ws=lambda ws: None)
        ws = SimpleNamespace(send_json=AsyncMock())
        with patch("relay.login_reminder_stats.record", new_callable=AsyncMock) as record:
            await _handle_agent_message(ws, conn, json.dumps(self.event()))
        record.assert_not_awaited()
        ws.send_json.assert_not_awaited()

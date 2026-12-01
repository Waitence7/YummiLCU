from __future__ import annotations

import json
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

from relay.app import _handle_agent_message, _handle_bot_message
from relay.connections import ConnectionManager
from relay.durable_failures import (
    ALERT_OUTBOX, ALERT_SENT_PREFIX, IngestFailure, ack_alert, alert_failure,
    already_quarantined, finish_failure, flush_alerts,
)

EVENT = "123e4567-e89b-42d3-a456-426614174090"
PAYLOAD = {"gameId": "123", "kind": "summary", "participants": [{"name": "private"}, {}]}


class Store:
    def __init__(self):
        self.values = {}
        self.hashes = {}
        self.fail_outbox = False
        self.fail_quarantine = False
        self.ttls = {}

    async def get(self, key):
        return self.values.get(key)

    async def set(self, key, value, *, nx=False, ex=None):
        if self.fail_quarantine and key.startswith("relay:rejected_event:"):
            raise OSError("disk unavailable")
        if nx and key in self.values:
            return False
        self.values[key] = value
        self.ttls[key] = ex
        return True

    async def hsetnx(self, key, field, value):
        if self.fail_outbox:
            raise OSError("outbox unavailable")
        h = self.hashes.setdefault(key, {})
        if field in h:
            return False
        h[field] = value
        return True

    async def hget(self, key, field):
        return self.hashes.get(key, {}).get(field)

    async def hdel(self, key, field):
        self.hashes.get(key, {}).pop(field, None)

    async def hscan(self, key, *, cursor, count):
        return 0, dict(self.hashes.get(key, {}))

    def pipeline(self, transaction=True):
        return Pipe(self)


class Pipe:
    def __init__(self, store):
        self.store = store
        self.commands = []

    def set(self, *args, **kwargs):
        self.commands.append((self.store.set, args, kwargs))

    def hdel(self, *args, **kwargs):
        self.commands.append((self.store.hdel, args, kwargs))

    async def execute(self):
        for fn, args, kwargs in self.commands:
            await fn(*args, **kwargs)


class Ws:
    def __init__(self, store):
        self.app = SimpleNamespace(state=SimpleNamespace(redis=store, http=object()))
        self.payloads = []

    async def send_json(self, payload):
        self.payloads.append(payload)

    async def close(self, **kwargs):
        pass


class DurableFailuresTests(unittest.IsolatedAsyncioTestCase):
    async def test_terminal_rejection_preserves_payload_and_stops_retry(self):
        r = Store()
        conn = ConnectionManager()
        agent = Ws(r)
        await conn.attach_session("session-1", agent, "token")
        self.assertTrue(await conn.bind_discord("session-1", 42))
        message = json.dumps({"type": "match_rofl", "event_id": EVENT, "data": PAYLOAD})
        failure = IngestFailure(400, "summary requires exactly 10 participants")
        with patch("relay.app._forward_match_rofl", new=AsyncMock(return_value=failure)) as forward:
            await _handle_agent_message(agent, conn, message)
            await _handle_agent_message(agent, conn, message)
        self.assertEqual(forward.await_count, 1)
        self.assertEqual([p for p in agent.payloads if p.get("type") == "event_ack"], [
            {"type": "event_ack", "event_id": EVENT}, {"type": "event_ack", "event_id": EVENT}])
        record = json.loads(r.values[f"relay:rejected_event:v1:42:match_rofl:{EVENT}"])
        self.assertEqual(record["payload"], PAYLOAD)
        self.assertEqual(len(r.hashes[ALERT_OUTBOX]), 1)
        self.assertNotIn("private", next(iter(r.hashes[ALERT_OUTBOX].values())))

    async def test_transient_failure_retains_ack_and_coalesces_alert(self):
        r = Store()
        for status in (401, 403, 429, 500, 503, None):
            self.assertFalse(await finish_failure(r, None, 42, "match_rofl", EVENT, PAYLOAD, IngestFailure(status, "temporary")))
        self.assertFalse(any(k.startswith("relay:rejected_event:") for k in r.values))
        size = len(r.hashes[ALERT_OUTBOX])
        await finish_failure(r, None, 42, "match_rofl", EVENT, PAYLOAD, IngestFailure(500, "temporary"))
        self.assertEqual(len(r.hashes[ALERT_OUTBOX]), size)

    async def test_quarantine_failure_never_acks(self):
        r = Store()
        r.fail_quarantine = True
        with self.assertLogs("yummi_lcu.relay.durable_failures", level="ERROR"):
            self.assertFalse(await finish_failure(r, None, 42, "match_rofl", EVENT, PAYLOAD, IngestFailure(400, "invalid")))

    async def test_outbox_failure_recovered_on_duplicate(self):
        r = Store()
        r.fail_outbox = True
        with self.assertLogs("yummi_lcu.relay.durable_failures", level="ERROR"):
            self.assertFalse(await finish_failure(r, None, 42, "match_rofl", EVENT, PAYLOAD, IngestFailure(400, "invalid")))
        r.fail_outbox = False
        self.assertTrue(await already_quarantined(r, None, 42, "match_rofl", EVENT))
        self.assertEqual(len(r.hashes[ALERT_OUTBOX]), 1)

    async def test_offline_outbox_retries_and_only_removes_after_bot_delivery(self):
        r = Store()
        conn = ConnectionManager()
        await finish_failure(r, conn, 42, "match_rofl", EVENT, PAYLOAD, IngestFailure(400, "invalid"))
        alert_id = next(iter(r.hashes[ALERT_OUTBOX]))
        await flush_alerts(r, conn)
        self.assertIn(alert_id, r.hashes[ALERT_OUTBOX])
        bot = Ws(r)
        await conn.register_bot_ws(bot)
        await flush_alerts(r, conn)
        self.assertEqual(bot.payloads[-1]["type"], "relay_ingest_failure")
        self.assertIn(alert_id, r.hashes[ALERT_OUTBOX])
        await _handle_bot_message(conn, r, json.dumps({"type": "relay_ingest_failure_delivered", "alert_id": alert_id}))
        self.assertNotIn(alert_id, r.hashes[ALERT_OUTBOX])
        self.assertIsNone(r.ttls[ALERT_SENT_PREFIX + alert_id])
        self.assertTrue(await already_quarantined(r, conn, 42, "match_rofl", EVENT))
        self.assertFalse(r.hashes[ALERT_OUTBOX])

    async def test_transient_alert_delivery_sets_cooldown(self):
        r = Store()
        await alert_failure(r, None, 42, "match_eog", EVENT, PAYLOAD, IngestFailure(503, "maintenance"), quarantined=False)
        alert_id = next(iter(r.hashes[ALERT_OUTBOX]))
        await ack_alert(r, alert_id)
        self.assertEqual(r.ttls[ALERT_SENT_PREFIX + alert_id], 300)
        await alert_failure(r, None, 42, "match_eog", EVENT, PAYLOAD, IngestFailure(503, "maintenance"), quarantined=False)
        self.assertFalse(r.hashes[ALERT_OUTBOX])

    async def test_ordered_live_failure_is_not_quarantined_or_acked(self):
        r = Store()
        self.assertFalse(await finish_failure(r, None, 42, "live_game_update", EVENT, PAYLOAD, IngestFailure(400, "bad frame"), allow_quarantine=False))
        self.assertFalse(any(k.startswith("relay:rejected_event:") for k in r.values))
        self.assertEqual(len(r.hashes[ALERT_OUTBOX]), 1)

    async def test_guild_eog_normal_unmatched_archive_does_not_alert(self):
        r = Store()
        conn = ConnectionManager()
        agent = Ws(r)
        await conn.attach_session("session-1", agent, "token")
        self.assertTrue(await conn.bind_discord("session-1", 42))
        message = json.dumps({"type": "guild_match_eog", "event_id": EVENT, "data": PAYLOAD})
        with patch("relay.app._forward_guild_match_eog", new=AsyncMock(return_value=False)), patch("relay.app._forward_match_eog", new=AsyncMock(return_value=True)):
            await _handle_agent_message(agent, conn, message)
        self.assertIn({"type": "event_ack", "event_id": EVENT}, agent.payloads)
        self.assertFalse(r.hashes.get(ALERT_OUTBOX))

    async def test_backoff_respects_retry_after_and_clears_on_success(self):
        from relay.durable_failures import defer_retry, retry_ready, clear_retry, retry_after_seconds
        r = Store()
        wait = await defer_retry(r, 42, "match_rofl", EVENT, IngestFailure(429, "rate limited", 180))
        self.assertGreaterEqual(wait, 180)
        self.assertFalse(await retry_ready(r, 42, "match_rofl", EVENT))
        self.assertEqual(retry_after_seconds({"Retry-After": "120"}), 120)
        self.assertEqual(retry_after_seconds({"Retry-After": "invalid"}), 0)
        self.assertFalse(IngestFailure(400, "legacy API", retryable_override=True).permanent)

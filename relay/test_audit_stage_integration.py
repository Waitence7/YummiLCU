"""Run with YUMMI_TEST_REDIS_SOCKET pointing to a disposable Unix-socket Redis."""
from __future__ import annotations

import asyncio
import os
import unittest
import uuid

import redis.asyncio as redis

from relay.lcu_audit import AuditBatcher, agent_event_stats_map, agent_state_map, _STAGE_PREFIX, _state_key, _event_stats_key, LCU_AGENT_AUDIT_USERS_KEY


@unittest.skipUnless(os.getenv("YUMMI_TEST_REDIS_SOCKET"), "isolated Redis socket not supplied")
class DurableAuditStageTests(unittest.IsolatedAsyncioTestCase):
    async def test_process_restart_and_concurrent_drain(self):
        client = redis.Redis(unix_socket_path=os.environ["YUMMI_TEST_REDIS_SOCKET"], decode_responses=True)
        uid = uuid.uuid4().int % (10**15) + 1
        try:
            batch = AuditBatcher(client)
            await asyncio.gather(*(batch.record(uid, "gameflow_update", 1700000000000 + i, 100, "session", "connection") for i in range(100)))
            # Old Relay process disappears without flushing the staged counters.
            restored = AuditBatcher(client)
            await restored.flush()
            await restored.flush()
            self.assertEqual((await agent_event_stats_map(client, [uid]))[uid]["gameflow_update"], {
                "count": 100, "bytes": 10000, "first_at_ms": 1700000000000, "last_at_ms": 1700000000099,
            })
            await asyncio.gather(restored.record(uid, "gameflow_update", 1700000000100, 99, None, None), restored.flush())
            await restored.flush()
            self.assertEqual((await agent_event_stats_map(client, [uid]))[uid]["gameflow_update"]["count"], 101)
            self.assertEqual((await agent_state_map(client, [uid]))[uid]["last_event_at_ms"], "1700000000100")
            self.assertFalse(await client.exists(f"{_STAGE_PREFIX}{uid}"))
        finally:
            await client.delete(f"{_STAGE_PREFIX}{uid}", _state_key(uid), _event_stats_key(uid))
            await client.srem(LCU_AGENT_AUDIT_USERS_KEY, str(uid))
            await client.aclose()

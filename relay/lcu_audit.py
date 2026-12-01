"""Durable per-user LCU/Agent audit state stored in Redis AOF.

These keys intentionally have no TTL. Production Redis is configured with AOF
and a persistent volume, so lifecycle metadata survives relay/container deploys.
Raw diagnostics/log chunks are persisted by relay.app; this module keeps a small
query-friendly state plus an append-only lifecycle history.
"""

from __future__ import annotations

import asyncio
import json
import logging
import time
import uuid
from collections import OrderedDict
from typing import Any

import redis.asyncio as redis

from relay.audit_archive import append_archive_record

LCU_AGENT_AUDIT_USERS_KEY = "lcu:agent_audit_users:v1"
LCU_AGENT_STATE_KEY = "lcu:agent_state:v1:{discord_id}"
LCU_AGENT_HISTORY_KEY = "lcu:agent_history:v1:{discord_id}"
LCU_AGENT_EVENT_STATS_KEY = "lcu:agent_event_stats:v1:{discord_id}"


def _state_key(discord_id: int) -> str:
    return LCU_AGENT_STATE_KEY.format(discord_id=int(discord_id))


def _history_key(discord_id: int) -> str:
    return LCU_AGENT_HISTORY_KEY.format(discord_id=int(discord_id))


def _event_stats_key(discord_id: int) -> str:
    return LCU_AGENT_EVENT_STATS_KEY.format(discord_id=int(discord_id))


def _event_name(value: str) -> str:
    raw = str(value or "unknown")[:96]
    return "".join(ch if ch.isalnum() or ch in "_:-" else "_" for ch in raw) or "unknown"


def _clean_value(value: Any) -> str:
    if value is None:
        return ""
    if isinstance(value, bool):
        return "1" if value else "0"
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return str(value)
    if isinstance(value, (dict, list, tuple)):
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))[:4096]
    return str(value)[:4096]


async def remember_agent_state(r: redis.Redis, discord_id: int, **fields: Any) -> None:
    uid = int(discord_id)
    if uid <= 0:
        return
    mapping = {str(key)[:128]: _clean_value(value) for key, value in fields.items() if value is not None}
    if not mapping:
        return
    # Some unit/integration stubs intentionally expose no Redis mutation API.
    # Audit storage must never break the live LCU path if the auxiliary store is unavailable.
    if not all(hasattr(r, name) for name in ("sadd", "hset")):
        return
    if _batcher is None or _batcher.redis is not r or uid not in _batcher.registered:
        await r.sadd(LCU_AGENT_AUDIT_USERS_KEY, str(uid))
        if _batcher is not None and _batcher.redis is r:
            _batcher.registered.add(uid)
    await r.hset(_state_key(uid), mapping=mapping)


async def append_agent_history(
    r: redis.Redis,
    discord_id: int,
    event: str,
    *,
    occurred_at_ms: int | None = None,
    **fields: Any,
) -> None:
    uid = int(discord_id)
    if uid <= 0:
        return
    when = int(occurred_at_ms if occurred_at_ms is not None else time.time() * 1000)
    payload: dict[str, Any] = {
        "occurred_at_ms": when,
        "event": str(event or "unknown")[:128],
    }
    for key, value in fields.items():
        if value is None:
            continue
        if isinstance(value, (bool, int, float)):
            payload[str(key)[:128]] = value
        elif isinstance(value, (dict, list, tuple)):
            payload[str(key)[:128]] = json.loads(_clean_value(value))
        else:
            payload[str(key)[:128]] = str(value)[:4096]
    if not should_record_history(uid, payload):
        return
    encoded = json.dumps(payload, ensure_ascii=False, separators=(",", ":"))
    await append_archive_record(uid, "lifecycle", payload, occurred_at_ms=when)
    if not all(hasattr(r, name) for name in ("sadd", "rpush")):
        return
    if _batcher is None or _batcher.redis is not r or uid not in _batcher.registered:
        await r.sadd(LCU_AGENT_AUDIT_USERS_KEY, str(uid))
        if _batcher is not None and _batcher.redis is r:
            _batcher.registered.add(uid)
    # Append-only by design: no EXPIRE/LTRIM. Redis AOF + persistent volume is the archive.
    await r.rpush(_history_key(uid), encoded)


async def observe_agent_event(
    r: redis.Redis,
    discord_id: int,
    event: str,
    *,
    occurred_at_ms: int | None = None,
    message_bytes: int | None = None,
    session_id: str | None = None,
    connection_id: str | None = None,
) -> None:
    """Persist compact per-event counters/timestamps without retaining raw payloads.

    High-frequency frames such as live-game deltas are counted here instead of
    being appended one-by-one to the permanent lifecycle list. Redis AOF rewrites
    compact these counters, keeping long-running sessions bounded.
    """
    uid = int(discord_id)
    if uid <= 0:
        return
    name = _event_name(event)
    when = int(occurred_at_ms if occurred_at_ms is not None else time.time() * 1000)
    byte_count = max(0, int(message_bytes or 0))
    if _batcher is not None and _batcher.redis is r:
        try:
            await _batcher.record(uid, name, when, byte_count, session_id, connection_id)
        except Exception:
            _audit_logger.exception("agent event batch record failed; falling back to immediate write")
        else:
            return
    if not hasattr(r, "pipeline"):
        return
    pipe = r.pipeline()
    required = ("sadd", "hincrby", "hsetnx", "hset")
    if not all(hasattr(pipe, method) for method in required):
        return
    stats_key = _event_stats_key(uid)
    state_key = _state_key(uid)
    pipe.sadd(LCU_AGENT_AUDIT_USERS_KEY, str(uid))
    pipe.hincrby(stats_key, f"{name}.count", 1)
    pipe.hsetnx(stats_key, f"{name}.first_at_ms", str(when))
    pipe.hset(stats_key, f"{name}.last_at_ms", str(when))
    if byte_count:
        pipe.hincrby(stats_key, f"{name}.bytes", byte_count)
    pipe.hset(state_key, "last_event_type", name)
    pipe.hset(state_key, "last_event_at_ms", str(when))
    if session_id is not None:
        pipe.hset(state_key, "last_event_session_id", str(session_id)[:128])
    if connection_id is not None:
        pipe.hset(state_key, "last_event_connection_id", str(connection_id)[:128])
    await pipe.execute()


async def agent_event_stats_map(
    r: redis.Redis, discord_ids: list[int]
) -> dict[int, dict[str, dict[str, int]]]:
    ids = sorted({int(value) for value in discord_ids if int(value) > 0})
    if not ids or not hasattr(r, "pipeline"):
        return {uid: {} for uid in ids}
    pipe = r.pipeline()
    for uid in ids:
        pipe.hgetall(_event_stats_key(uid))
    rows = await pipe.execute()
    result: dict[int, dict[str, dict[str, int]]] = {}
    for uid, row in zip(ids, rows, strict=True):
        parsed: dict[str, dict[str, int]] = {}
        for raw_key, raw_value in dict(row or {}).items():
            key = raw_key.decode("utf-8", errors="ignore") if isinstance(raw_key, bytes) else str(raw_key)
            value = raw_value.decode("utf-8", errors="ignore") if isinstance(raw_value, bytes) else str(raw_value)
            if "." not in key:
                continue
            name, metric = key.rsplit(".", 1)
            if metric not in {"count", "first_at_ms", "last_at_ms", "bytes"}:
                continue
            try:
                numeric = int(value)
            except (TypeError, ValueError):
                continue
            parsed.setdefault(name, {})[metric] = numeric
        result[uid] = parsed
    return result


async def agent_state_map(r: redis.Redis, discord_ids: list[int]) -> dict[int, dict[str, str]]:
    ids = sorted({int(value) for value in discord_ids if int(value) > 0})
    if not ids:
        return {}
    if not hasattr(r, "pipeline"):
        return {uid: {} for uid in ids}
    pipe = r.pipeline()
    for uid in ids:
        pipe.hgetall(_state_key(uid))
    rows = await pipe.execute()
    return {uid: dict(row or {}) for uid, row in zip(ids, rows, strict=True)}


# Batching is scoped to the live Redis client. Tests and standalone helpers keep
# their original immediate-write behavior. Reuse batch IDs after ambiguous
# network failures so increment commands cannot be applied twice.
_audit_logger = logging.getLogger("yummi_lcu.relay.audit_batch")
_BATCH_INTERVAL = 30
_BATCH_MAX_EVENTS = 4096
_BATCH_LUA = """
if tonumber(redis.call('GET', KEYS[1]) or '0') >= tonumber(ARGV[4]) then return 0 end
local records = cjson.decode(ARGV[1])
local latest = cjson.decode(ARGV[2])
redis.call('SADD', KEYS[2], ARGV[3])
for name, row in pairs(records) do
  local prefix = name .. '.'
  redis.call('HINCRBY', KEYS[3], prefix .. 'count', row[1])
  if row[2] > 0 then redis.call('HINCRBY', KEYS[3], prefix .. 'bytes', row[2]) end
  local first = tonumber(redis.call('HGET', KEYS[3], prefix .. 'first_at_ms') or '0')
  local last = tonumber(redis.call('HGET', KEYS[3], prefix .. 'last_at_ms') or '0')
  if first == 0 or row[3] < first then redis.call('HSET', KEYS[3], prefix .. 'first_at_ms', row[3]) end
  if row[4] > last then redis.call('HSET', KEYS[3], prefix .. 'last_at_ms', row[4]) end
end
local state_last = tonumber(redis.call('HGET', KEYS[4], 'last_event_at_ms') or '0')
if latest[2] >= state_last then
  redis.call('HSET', KEYS[4], 'last_event_type', latest[1], 'last_event_at_ms', latest[2])
  if latest[3] ~= cjson.null then redis.call('HSET', KEYS[4], 'last_event_session_id', latest[3]) end
  if latest[4] ~= cjson.null then redis.call('HSET', KEYS[4], 'last_event_connection_id', latest[4]) end
end
redis.call('SET', KEYS[1], ARGV[4], 'EX', 86400)
return 1
"""


class AuditBatcher:
    def __init__(self, r: redis.Redis):
        self.redis = r
        self.pending: dict[int, dict[str, list[int]]] = {}
        self.latest: dict[int, tuple] = {}
        self.inflight: list[tuple[int, int, dict, tuple]] = []
        self.worker_id = uuid.uuid4().hex
        self.batch_seq = 0
        self.registered: set[int] = set()
        self.lock = asyncio.Lock()
        self.size = 0

    async def record(self, uid: int, name: str, when: int, byte_count: int, session_id: str | None, connection_id: str | None):
        rows = self.pending.get(uid)
        if rows is None or name not in rows:
            if self.size >= _BATCH_MAX_EVENTS:
                # Keep the live Relay path available. Flush under backpressure
                # rather than dropping compact counters silently.
                await self.flush()
            rows = self.pending.setdefault(uid, {})
        if name not in rows:
            rows[name] = [0, 0, when, when]
            self.size += 1
        row = rows[name]
        row[0] += 1
        row[1] += byte_count
        row[2] = min(row[2], when)
        row[3] = max(row[3], when)
        if uid not in self.latest or when >= self.latest[uid][1]:
            self.latest[uid] = (name, when, str(session_id)[:128] if session_id is not None else None, str(connection_id)[:128] if connection_id is not None else None)

    async def flush(self):
        async with self.lock:
            if self.pending:
                self.batch_seq += 1
                self.inflight.extend((uid, self.batch_seq, records, self.latest[uid]) for uid, records in self.pending.items())
                self.pending, self.latest, self.size = {}, {}, 0
            while self.inflight:
                batch = self.inflight[:64]
                pipe = self.redis.pipeline(transaction=False)
                for uid, batch_id, records, latest in batch:
                    pipe.eval(_BATCH_LUA, 4, f"lcu:agent_audit_batch:v1:{self.worker_id}:{uid}", LCU_AGENT_AUDIT_USERS_KEY, _event_stats_key(uid), _state_key(uid), json.dumps(records), json.dumps(latest), str(uid), str(batch_id))
                await pipe.execute()
                del self.inflight[:len(batch)]

    async def run(self):
        while True:
            await asyncio.sleep(_BATCH_INTERVAL)
            try:
                await self.flush()
            except Exception:
                _audit_logger.exception("agent audit batch flush failed; retaining pending counters")


_batcher: AuditBatcher | None = None


def start_audit_batching(r: redis.Redis):
    global _batcher
    _batcher = AuditBatcher(r)
    return asyncio.create_task(_batcher.run(), name="lcu-audit-batch")


async def stop_audit_batching(r: redis.Redis):
    global _batcher
    if _batcher is not None and _batcher.redis is r:
        try:
            await _batcher.flush()
        except Exception:
            _audit_logger.exception("final audit batch flush failed")
        finally:
            _batcher = None


# Only high-volume routine data is sampled. Errors and lifecycle transitions
# remain in the existing permanent archive, and actual game events are untouched.
_history_cache: OrderedDict = OrderedDict()
_diagnostic_cache: OrderedDict = OrderedDict()


def _sample(cache: OrderedDict, key: tuple, value: str, interval: float | None) -> bool:
    now = time.monotonic()
    previous = cache.get(key)
    if previous is not None and previous[0] == value and (interval is None or now - previous[1] < interval):
        return False
    cache[key] = (value, now)
    cache.move_to_end(key)
    while len(cache) > 8192:
        cache.popitem(last=False)
    return True


def should_record_history(uid: int, payload: dict[str, Any]) -> bool:
    event = payload.get("event")
    if event in {"gameflow", "participant_status", "party_lobby", "ready_check", "champ_select"}:
        stable = {k: v for k, v in payload.items() if k not in {"occurred_at_ms", "timer_ms"}}
        return _sample(_history_cache, (uid, event), json.dumps(stable, sort_keys=True), None)
    if event == "update" and payload.get("stage") == "update_check":
        return _sample(_history_cache, (uid, event, "update_check"), str(payload.get("app_version")), 300)
    if event == "diagnostic":
        return should_record_diagnostic(uid, payload, cache=_history_cache)
    return True


def should_record_diagnostic(uid: int, report: dict[str, Any], *, cache: OrderedDict | None = None) -> bool:
    category, code = report.get("category"), report.get("code")
    detail = str(report.get("detail") or "")
    if code == "discord_presence_set_activity_slow":
        signature = detail.split(" elapsed_ms=", 1)[0]
        interval = 60
    elif code == "update_check":
        signature, interval = str(report.get("app_version")), 300
    elif code == "poll" and not any(term in detail.lower() for term in ("error", "fail", "timeout", "실패", "오류", "시간 초과")):
        signature, interval = detail, 60
    else:
        return True
    return _sample(_diagnostic_cache if cache is None else cache, (uid, category, code), signature, interval)

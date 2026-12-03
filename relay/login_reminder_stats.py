"""Anonymous reminder funnel counts, independent of LCU account audit records."""
from __future__ import annotations

import time
import uuid
from datetime import datetime, timedelta, timezone
from typing import Any

ACTIONS = frozenset({"shown", "login_clicked", "later", "closed", "opt_out", "login_succeeded"})
PREFIX = "relay:login_reminder_stats:v1"
KST = timezone(timedelta(hours=9))
MAX_EVENT_AGE = 30 * 86400
DEDUPE_TTL = 31 * 86400
DAILY_TTL = 365 * 86400
# Retry dedup and aggregate increments are atomic. Only random event IDs and counters are stored.
RECORD_SCRIPT = """
if redis.call('EXISTS', KEYS[1]) == 1 then return 0 end
redis.call('HINCRBY', KEYS[2], ARGV[1], 1)
redis.call('HINCRBY', KEYS[3], ARGV[1], 1)
redis.call('EXPIRE', KEYS[3], ARGV[3])
redis.call('SET', KEYS[1], '1', 'EX', ARGV[2])
return 1
"""


def validated_event(data: dict[str, Any], now: int | None = None) -> tuple[str, str, str] | None:
    raw_id = data.get("event_id")
    action = data.get("action")
    occurred = data.get("occurred_at")
    if not isinstance(raw_id, str) or len(raw_id) != 36 or not isinstance(action, str) or action not in ACTIONS:
        return None
    if type(occurred) is not int:
        return None
    now = int(time.time()) if now is None else now
    if not now - MAX_EVENT_AGE <= occurred <= now + 300:
        return None
    try:
        event_id = uuid.UUID(raw_id)
    except ValueError:
        return None
    if event_id.version != 4:
        return None
    day = datetime.fromtimestamp(min(occurred, now), KST).date().isoformat()
    return str(event_id), action, day


async def record(r: Any, event: tuple[str, str, str]) -> bool:
    event_id, action, day = event
    return bool(await r.eval(RECORD_SCRIPT, 3, f"{PREFIX}:event:{event_id}", f"{PREFIX}:total", f"{PREFIX}:day:{day}", action, DEDUPE_TTL, DAILY_TTL))


def counts(values: dict[str, Any]) -> dict[str, int]:
    return {action: int(values.get(action, 0)) for action in sorted(ACTIONS)}


async def report(r: Any, days: int) -> dict[str, Any]:
    today = datetime.now(KST).date()
    dates = [(today - timedelta(days=i)).isoformat() for i in range(days - 1, -1, -1)]
    async with r.pipeline(transaction=False) as pipe:
        pipe.hgetall(f"{PREFIX}:total")
        for day in dates:
            pipe.hgetall(f"{PREFIX}:day:{day}")
        total, *daily = await pipe.execute()
    return {"timezone": "Asia/Seoul", "total": counts(total), "daily": [{"date": day, **counts(values)} for day, values in zip(dates, daily, strict=True)]}

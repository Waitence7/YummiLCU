"""Classify failed durable ingests and retain rejected evidence and alert outbox."""
from __future__ import annotations

import asyncio
import hashlib
import json
import logging
import re
import time
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
from dataclasses import dataclass
from typing import Any

from relay.logging_safety import redact_log_text

logger = logging.getLogger("yummi_lcu.relay.durable_failures")
TERMINAL_HTTP = frozenset({400, 413, 415, 422})
ALERT_OUTBOX = "relay:failure_alert_pending:v1"
ALERT_SENT_PREFIX = "relay:failure_alert_sent:v1:"
ALERT_COOLDOWN_SEC = 300


@dataclass(frozen=True)
class IngestFailure:
    status: int | None
    detail: str
    retry_after: int = 0
    retryable_override: bool = False

    def __bool__(self) -> bool:
        return False

    @property
    def permanent(self) -> bool:
        return not self.retryable_override and self.status in TERMINAL_HTTP


def _key(uid: int, kind: str, event_id: str) -> str:
    return f"relay:rejected_event:v1:{uid}:{kind}:{event_id}"


async def already_quarantined(r: Any, conn: Any, uid: int, kind: str, event_id: str | None) -> bool:
    if not event_id or not hasattr(r, "get"):
        return False
    try:
        raw = await r.get(_key(uid, kind, event_id))
        if raw is None:
            return False
        record = json.loads(raw)
        # Recover from a crash between writing the evidence and queuing its alert.
        return await alert_failure(r, conn, uid, kind, event_id, record["payload"],
                                   IngestFailure(record["status"], record["detail"]), quarantined=True)
    except Exception:
        logger.warning("rejected event lookup failed kind=%s event_id=%s", kind, event_id)
        return False


async def quarantine(r: Any, uid: int, kind: str, event_id: str | None,
                     payload: dict[str, Any], failure: IngestFailure) -> bool:
    if not event_id or not hasattr(r, "set"):
        return False
    try:
        record = json.dumps({"event_id": event_id, "discord_id": uid, "event_type": kind,
                             "status": failure.status, "detail": redact_log_text(failure.detail),
                             "received_at_ms": int(time.time()*1000), "payload": payload},
                            ensure_ascii=False, separators=(",", ":"), allow_nan=False)
        key = _key(uid, kind, event_id)
        if await r.set(key, record, nx=True):
            return True
        return await r.get(key) is not None
    except Exception:
        logger.exception("rejected event quarantine failed kind=%s event_id=%s", kind, event_id)
        return False


async def alert_failure(r: Any, conn: Any, uid: int, kind: str, event_id: str | None,
                        payload: dict[str, Any], failure: IngestFailure, *, quarantined: bool) -> bool:
    """Queue compact metadata durably. Transient failures coalesce by user/game/status."""
    if not hasattr(r, "hsetnx"):
        return False
    metadata = payload.get("state") if isinstance(payload.get("state"), dict) else payload
    game = metadata.get("gameId")
    if game is None and isinstance(metadata.get("game"), dict):
        game = metadata["game"].get("id") or metadata["game"].get("game_id")
    game_id = str(game or "unknown")[:64]
    scope = event_id if quarantined and event_id else game_id
    fingerprint = hashlib.sha256(f"{uid}|{kind}|{scope}|{failure.status}|{quarantined}".encode()).hexdigest()
    participants = metadata.get("participants", metadata.get("players"))
    data = {"alert_id": fingerprint, "event_type": kind, "discord_id": uid,
            "event_id": event_id or "unknown", "game_id": redact_log_text(game_id),
            "status": failure.status, "detail": redact_log_text(failure.detail)[:512],
            "quarantined": quarantined,
            "participant_count": len(participants) if isinstance(participants, list) else None}
    try:
        if await r.get(ALERT_SENT_PREFIX + fingerprint) is not None:
            return True
        await r.hsetnx(ALERT_OUTBOX, fingerprint, json.dumps(data, ensure_ascii=False, separators=(",", ":")))
        return True
    except Exception:
        # Do not lose original data or ACK a permanent rejection if the alert cannot be queued.
        logger.error("relay_ingest_failure alert queue unavailable kind=%s discord_id=%s event_id=%s status=%s",
                     kind, uid, event_id, failure.status)
        return False


async def ack_alert(r: Any, alert_id: Any) -> None:
    if not isinstance(alert_id, str) or not re.fullmatch(r"[a-f0-9]{64}", alert_id):
        return
    raw = await r.hget(ALERT_OUTBOX, alert_id)
    if raw is None:
        return
    data = json.loads(raw)
    # Terminal event alerts never repeat after confirmed delivery; transient failures
    # can alert again after the cooldown if the underlying problem persists.
    pipe = r.pipeline(transaction=True)
    if data.get("quarantined") is True:
        pipe.set(ALERT_SENT_PREFIX + alert_id, "1")
    else:
        pipe.set(ALERT_SENT_PREFIX + alert_id, "1", ex=ALERT_COOLDOWN_SEC)
    pipe.hdel(ALERT_OUTBOX, alert_id)
    await pipe.execute()


async def flush_alerts(r: Any, conn: Any, *, cursor: int = 0) -> int:
    if not conn.bot_ws_connected():
        return cursor
    cursor, records = await r.hscan(ALERT_OUTBOX, cursor=cursor, count=8)
    # Process the complete returned page; compact hashes can return all entries.
    for alert_id, raw in records.items():
        if await r.get(ALERT_SENT_PREFIX + alert_id) is not None:
            await r.hdel(ALERT_OUTBOX, alert_id)
            continue
        try:
            data = json.loads(raw)
        except (ValueError, TypeError):
            logger.error("invalid ingest alert outbox record alert_id=%s", alert_id)
            continue
        if not await conn.send_bot_event({"type": "relay_ingest_failure", "data": data}):
            break
    return cursor


async def alert_worker(r: Any, conn: Any) -> None:
    cursor = 0
    while True:
        try:
            cursor = await flush_alerts(r, conn, cursor=cursor)
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.warning("relay ingest alert outbox dispatch failed", exc_info=True)
        await asyncio.sleep(15)


async def finish_failure(r: Any, conn: Any, uid: int, kind: str, event_id: str | None,
                         payload: dict[str, Any], result: Any, *, allow_quarantine: bool = True) -> bool:
    failure = result if isinstance(result, IngestFailure) else IngestFailure(None, "storage not confirmed")
    saved = False
    if allow_quarantine and failure.permanent:
        saved = await quarantine(r, uid, kind, event_id, payload, failure)
    queued = await alert_failure(r, conn, uid, kind, event_id, payload, failure, quarantined=saved)
    return saved and queued


def retry_after_seconds(headers: Any) -> int:
    raw = headers.get("Retry-After") if headers is not None else None
    if raw is None:
        return 0
    try:
        seconds = int(raw)
    except (ValueError, TypeError):
        try:
            dt = parsedate_to_datetime(str(raw))
            seconds = int((dt - datetime.now(timezone.utc)).total_seconds()) + 1
        except (ValueError, TypeError, OverflowError):
            return 0
    return min(86400, max(0, seconds))


def _retry_key(uid: int, kind: str, event_id: str) -> str:
    return f"relay:ingest_retry:v1:{uid}:{kind}:{event_id}"


async def retry_ready(r: Any, uid: int, kind: str, event_id: str | None) -> bool:
    if not event_id or not hasattr(r, "get"):
        return True
    try:
        raw = await r.get(_retry_key(uid, kind, event_id))
        return raw is None or time.time() >= json.loads(raw)["next_at"]
    except Exception:
        return True


async def defer_retry(r: Any, uid: int, kind: str, event_id: str | None, result: Any) -> int:
    if not event_id or not hasattr(r, "get") or not hasattr(r, "set"):
        return 30
    try:
        key = _retry_key(uid, kind, event_id)
        raw = await r.get(key)
        attempts = min(8, (json.loads(raw)["attempts"] if raw else 0) + 1)
        wait = min(900, 30 * 2 ** (attempts - 1))
        if isinstance(result, IngestFailure):
            wait = max(wait, result.retry_after)
        wait += int(hashlib.sha256(event_id.encode()).hexdigest()[:4], 16) % 11
        await r.set(key, json.dumps({"attempts": attempts, "next_at": time.time() + wait}), ex=max(86400, wait + 3600))
        return wait
    except Exception:
        logger.warning("durable retry backoff update failed kind=%s", kind)
        return 30


async def clear_retry(r: Any, uid: int, kind: str, event_id: str | None) -> None:
    if event_id and hasattr(r, "delete"):
        try:
            await r.delete(_retry_key(uid, kind, event_id))
        except Exception:
            logger.warning("durable retry backoff clear failed kind=%s", kind)

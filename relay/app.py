# region [Imports]
"""
LCU Relay FastAPI — OAuth, 에이전트 WebSocket, 봇 internal HTTP.

실행: uv run yummi-lcu-relay
"""

from __future__ import annotations

import asyncio
import base64
import binascii
import hashlib
import hmac
import html
import ipaddress
import json
import logging
import re
import secrets
import time
import uuid
import zlib
from collections import deque
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any

import aiohttp
import redis.asyncio as redis
from fastapi import FastAPI, Header, HTTPException, Query, Request, WebSocket, WebSocketDisconnect
from fastapi.responses import HTMLResponse, JSONResponse, RedirectResponse, Response, StreamingResponse
from pydantic import BaseModel, Field
from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey

from relay import auth, config, livekit_sfu, runtime_config, login_reminder_stats
from relay.audit_archive import append_archive_record
from relay.actions import ALLOWED_ACTIONS, action_policy, validate_riot_identity_payload, validate_match_friend_presence_payload, validate_web_input_payload
from relay.connections import (
    AGENT_HEARTBEAT_STALE_SEC,
    AGENT_WS_SEND_TIMEOUT_SEC,
    ConnectionManager,
    log_champ_select_receipt,
    _is_replay_live_game,
    _is_unverified_live_spectator,
)
from relay.http_diagnostics import upstream_error_detail
from relay.durable_failures import (alert_failure, IngestFailure, ack_alert, alert_worker, already_quarantined, finish_failure, retry_ready, clear_retry, defer_retry, retry_after_seconds)
from relay.lcu_linked import (
    is_lcu_linked,
    lcu_agent_version_map,
    lcu_last_connected_map,
    lcu_linked_map,
    mark_lcu_agent_version,
    mark_lcu_linked,
)
from relay.lcu_recent import mark_recent_lcu_data, recent_lcu_data, recent_lcu_data_map
from relay.lcu_audit import (
    agent_event_stats_map,
    agent_state_map,
    append_agent_history,
    observe_agent_event,
    remember_agent_state, start_audit_batching, stop_audit_batching, should_record_diagnostic,
)
from relay.logging_safety import redact_log_text

logger = logging.getLogger("yummi_lcu.relay")
# endregion

SESSION_KEY = "relay:session:{session_id}"
SESSION_STATUS_KEY = "relay:session_status:{session_id}"
WS_TOKEN_KEY = "relay:ws_token:{session_id}"
REFRESH_TOKEN_KEY = "relay:refresh_token:{token_hash}"
SESSION_REFRESH_TOKEN_HASH_KEY = "relay:session_refresh_token_hash:{session_id}"
OAUTH_LINK_PENDING_KEY = "relay:oauth_link_pending:{session_id}"
DISCORD_PROFILE_KEY = "relay:discord_profile:{session_id}"
DISCORD_USER_PROFILE_KEY = "relay:discord_user_profile:{discord_id}"
SESSION_AUTH_SOURCE_KEY = "relay:session_auth_source:{session_id}"
SESSION_DEVICE_FINGERPRINT_KEY = "relay:session_device_fingerprint:{session_id}"
DEVICE_SEEN_KEY = "relay:device_seen:{discord_id}:{device_key}"
DEVICE_TRUSTED_KEY = "relay:device_trusted:{discord_id}:{device_key}"
NEW_DEVICE_NOTICE_KEY = "relay:new_device_notice:{discord_id}:{device_key}"
NEW_DEVICE_NOTICE_TTL_SEC = 30 * 24 * 60 * 60
DEVICE_ID_FINGERPRINT_KEY = "relay:device_id_fingerprint:{discord_id}:{device_id}"
OAUTH_STATE_KEY = "relay:oauth_state:{oauth_state}"
OAUTH_STATE_TTL_SEC = 600
OAUTH_LINK_CODE_TTL_SEC = 600
WS_AUTH_TIMEOUT_SEC = 15.0
AGENT_HEARTBEAT_CHECK_SEC = 15.0
MAX_WS_AUTH_MESSAGE_BYTES = 4 * 1024
MAX_AGENT_MESSAGE_BYTES = 256 * 1024
TOURNAMENT_BROADCAST_QUEUE_MAX = 64
TOURNAMENT_BROADCAST_WORKERS = 4
TOURNAMENT_BROADCAST_TIMEOUT_SEC = 3.0
MAX_REPLAY_UPLOAD_BYTES = 128 * 1024 * 1024
MAX_LIVE_PREVIEW_BYTES = 512 * 1024
MAX_LIVE_STREAM_BYTES = 2 * 1024 * 1024
LIVE_STREAM_BOUNDARY = "yummi-live-frame"
BOT_EOG_PERSIST_ACK_TIMEOUT_SEC = 8.0
LIVE_DELTA_STATE_TTL_SEC = 2 * 60 * 60
LIVE_DELTA_API_BLOCK_TTL_SEC = 30
LIVE_OWNER_TTL_SEC = 24 * 60 * 60
LIVE_OWNER_KEY = "relay:live_owner:{discord_id}"
MAX_LIVE_DELTA_OPS = 4096
MAX_LIVE_DELTA_PATH_DEPTH = 24
_SERVER_PROTOCOL_VERSION = 1
class RefreshSessionRevokeBody(BaseModel):
    session_id: str = Field(min_length=36, max_length=36)
    refresh_token: str = Field(min_length=32, max_length=256)


class LiveControlBody(BaseModel):
    enabled: bool
    profile: str = Field(default="balanced", min_length=1, max_length=16)
    fps: int | None = Field(default=None, ge=15, le=60)


_LCU_DATA_MESSAGE_TYPES = frozenset({
    "party_lobby_update",
    "ready_check_update",
    "champ_select_update",
    "gameflow_update",
    "live_game_update",
    "participant_status_update",
    "guild_match_eog",
    "match_eog",
    "match_rofl",
})
_SERVER_CAPABILITIES = frozenset({
    "command_result_v2",
    "resolve_riot_identity_v1",
    "match_friend_presence_v1",
    "add_match_friend_v1",
    "heartbeat",
    "relay_reconnect",
    "event_ack",
    "runtime_config_v1",
    "runtime_update_policy_v1",
    "login_reminder_stats_v1",
    "durable_event_replay",
    "gameflow_events",
    "ready_check_events",
    "champ_select_events",
    "party_events",
    "eog_events",
    "rofl_events",
    "live_game_events",
    "live_game_delta_v1",
    "unexpected_error_reports",
    "update_diagnostics",
    "diagnostic_reports",
    "diagnostic_log_chunks",
    "live_sfu_h264_v1",
})

_AGENT_ERROR_COMPONENTS = frozenset({
    "updater",
    "lcu_watcher",
    "discord_presence",
    "relay",
    "ui",
    "startup",
    "config",
    "session",
    "window",
})
_AGENT_ERROR_CODES = frozenset({
    "task_panicked",
    "startup_failed",
    "manifest_url_invalid",
    "manifest_url_rejected",
    "http_client_build_failed",
    "manifest_verification_failed",
    "apply_failed",
    "windows_startup_registration_failed",
    "save_failed",
    "restart_after_config_failed",
    "window_creation_failed",
    "window_unminimize_failed",
    "window_taskbar_restore_failed",
    "window_show_failed",
    "window_focus_failed",
    "window_taskbar_hide_failed",
    "window_hide_failed",
    "tray_hide_event_emit_failed",
    "window_destroy_failed",
    "window_pointer_restore_failed",
    "command_failed",
    "ui_stall",
    "uncaught_error",
    "unhandled_rejection",
})
_AGENT_DIAGNOSTIC_CATEGORIES = frozenset({
    "lcu",
    "relay",
    "relay_network",
    "command",
    "live_delta",
    "lifecycle",
    "session",
    "updater",
    "recording",
    "replay",
})
_AGENT_DIAGNOSTIC_TTL_SEC = 30 * 24 * 60 * 60
_AGENT_DIAGNOSTIC_MAX_ENTRIES = 2000
_AGENT_LOG_TTL_SEC = 30 * 24 * 60 * 60
_AGENT_LOG_MAX_ENTRIES = 5000
_AGENT_LOG_MAX_CONTENT_BYTES = 32 * 1024
_AGENT_LOG_MAX_CHUNKS = 16
_AGENT_LOG_SOURCES = frozenset({
    "ui",
    "flight_memory",
    "bootstrap",
    "persistent_flight",
    "runtime_trace",
})

_AGENT_ERROR_MIN_INTERVAL_SEC = 30.0
_AGENT_ERROR_DUPLICATE_COOLDOWN_SEC = 5 * 60.0
_agent_error_last_by_discord: dict[int, float] = {}
_agent_error_recent: dict[str, float] = {}

_INTERNAL_AUTH_MAX_FAILS = 20
_INTERNAL_AUTH_WINDOW_SEC = 60.0
_INTERNAL_AUTH_REDIS_KEY = "relay:internal_auth_fail:{ip}"

# OAuth 6자리 링크 코드 brute-force 방어: 세션별 실패 N회 시 코드 폐기/잠금
OAUTH_LINK_MAX_ATTEMPTS = 5
_OAUTH_LINK_ATTEMPT_REDIS_KEY = "relay:oauth_link_attempt:{session_id}"



def _agent_diagnostics_redis_key(discord_id: int) -> str:
    return f"relay:agent_diagnostics:{discord_id}"


def _agent_logs_redis_key(discord_id: int) -> str:
    return f"relay:agent_logs:{discord_id}"


def _agent_failure_counter_redis_key(discord_id: int) -> str:
    return f"relay:agent_failures:{discord_id}"


def _agent_failure_events_redis_key(discord_id: int) -> str:
    return f"relay:agent_failure_events:{discord_id}"


def _party_lobby_redis_key(discord_id: int) -> str:
    return f"relay:party_lobby:{discord_id}"


async def _increment_agent_failure(r: redis.Redis, discord_id: int, kind: str) -> None:
    safe = re.sub(r"[^a-z0-9_]+", "_", str(kind).lower())[:64].strip("_") or "unknown"
    key = _agent_failure_counter_redis_key(discord_id)
    events_key = _agent_failure_events_redis_key(discord_id)
    now_ms = int(time.time() * 1000)
    event = f"{safe}|{now_ms}|{uuid.uuid4()}"
    pipe = r.pipeline()
    pipe.hincrby(key, safe, 1)
    pipe.hset(key, f"last_{safe}_at_ms", now_ms)
    # Failure counters/events are permanent operational audit records.
    pipe.zadd(events_key, {event: now_ms})
    await pipe.execute()


async def _read_agent_failure_counters(r: redis.Redis, discord_id: int) -> dict[str, Any]:
    raw = await r.hgetall(_agent_failure_counter_redis_key(discord_id))
    totals: dict[str, Any] = {}
    for key, value in (raw or {}).items():
        key = str(key)
        try:
            totals[key] = int(value)
        except (TypeError, ValueError):
            totals[key] = value

    now_ms = int(time.time() * 1000)
    seven_days_ago = now_ms - 7 * 24 * 60 * 60 * 1000
    thirty_days_ago = now_ms - 30 * 24 * 60 * 60 * 1000
    raw_events = await r.zrangebyscore(
        _agent_failure_events_redis_key(discord_id),
        thirty_days_ago,
        "+inf",
        withscores=True,
    )
    windows: dict[str, dict[str, int]] = {"24h": {}, "7d": {}, "30d": {}}
    day_ago = now_ms - 24 * 60 * 60 * 1000
    for member, score in raw_events or []:
        text = member.decode("utf-8", errors="ignore") if isinstance(member, bytes) else str(member)
        kind = text.split("|", 1)[0]
        try:
            when = int(float(score))
        except (TypeError, ValueError):
            continue
        windows["30d"][kind] = windows["30d"].get(kind, 0) + 1
        if when >= seven_days_ago:
            windows["7d"][kind] = windows["7d"].get(kind, 0) + 1
        if when >= day_ago:
            windows["24h"][kind] = windows["24h"].get(kind, 0) + 1
    return {"totals": totals, "windows": windows}

def _legacy_update_notice_redis_key(discord_id: int, version: str) -> str:
    safe_version = version.replace(":", "_")
    return f"relay:legacy_update_notice:{safe_version}:{discord_id}"


def _safe_compare_digest(left: str, right: str) -> bool:
    try:
        return secrets.compare_digest(left, right)
    except TypeError:
        return False


def _session_redis_key(session_id: str) -> str:
    return SESSION_KEY.format(session_id=session_id)


def _status_redis_key(session_id: str) -> str:
    return SESSION_STATUS_KEY.format(session_id=session_id)


def _oauth_state_redis_key(oauth_state: str) -> str:
    return OAUTH_STATE_KEY.format(oauth_state=oauth_state)


def _ws_token_redis_key(session_id: str) -> str:
    return WS_TOKEN_KEY.format(session_id=session_id)


def _refresh_token_redis_key(token_hash: str) -> str:
    return REFRESH_TOKEN_KEY.format(token_hash=token_hash)


def _session_refresh_token_hash_redis_key(session_id: str) -> str:
    return SESSION_REFRESH_TOKEN_HASH_KEY.format(session_id=session_id)


def _refresh_token_hash(token: str) -> str:
    return hashlib.sha256(token.encode("utf-8")).hexdigest()


def _oauth_link_pending_redis_key(session_id: str) -> str:
    return OAUTH_LINK_PENDING_KEY.format(session_id=session_id)


def _discord_profile_redis_key(session_id: str) -> str:
    return DISCORD_PROFILE_KEY.format(session_id=session_id)


def _discord_user_profile_redis_key(discord_id: int) -> str:
    return DISCORD_USER_PROFILE_KEY.format(discord_id=int(discord_id))


def _session_auth_source_redis_key(session_id: str) -> str:
    return SESSION_AUTH_SOURCE_KEY.format(session_id=session_id)


def _session_device_fingerprint_redis_key(session_id: str) -> str:
    return SESSION_DEVICE_FINGERPRINT_KEY.format(session_id=session_id)


def _device_seen_redis_key(discord_id: int, device_key: str) -> str:
    return DEVICE_SEEN_KEY.format(discord_id=int(discord_id), device_key=device_key)


def _device_trusted_redis_key(discord_id: int, device_key: str) -> str:
    return DEVICE_TRUSTED_KEY.format(discord_id=int(discord_id), device_key=device_key)


def _new_device_notice_redis_key(discord_id: int, device_key: str) -> str:
    return NEW_DEVICE_NOTICE_KEY.format(discord_id=int(discord_id), device_key=device_key)


def _device_id_fingerprint_redis_key(discord_id: int, device_id: str) -> str:
    return DEVICE_ID_FINGERPRINT_KEY.format(discord_id=int(discord_id), device_id=device_id)


def _trusted_proxy_client_ip(websocket: WebSocket) -> str | None:
    """Return the public client IP only when proxy headers came from a private/loopback peer."""
    peer = websocket.client.host if websocket.client else ""
    try:
        peer_ip = ipaddress.ip_address(peer)
        trusted_peer = peer_ip.is_private or peer_ip.is_loopback
    except ValueError:
        trusted_peer = False
    candidate = None
    if trusted_peer:
        forwarded = websocket.headers.get("x-forwarded-for")
        if forwarded:
            candidate = forwarded.split(",", 1)[0].strip()
        if not candidate:
            candidate = websocket.headers.get("x-real-ip")
    if not candidate:
        candidate = peer
    try:
        parsed = ipaddress.ip_address(candidate)
    except ValueError:
        return None
    if parsed.is_private or parsed.is_loopback or parsed.is_link_local:
        return None
    return str(parsed)


def _mask_ip(ip: str | None) -> str | None:
    if not ip:
        return None
    try:
        parsed = ipaddress.ip_address(ip)
    except ValueError:
        return None
    if parsed.version == 4:
        return str(ipaddress.ip_network(f"{parsed}/24", strict=False).network_address) + "/24"
    return str(ipaddress.ip_network(f"{parsed}/56", strict=False).network_address) + "/56"


async def _lookup_ip_geo(http: aiohttp.ClientSession, ip: str | None) -> dict[str, str | None]:
    result: dict[str, str | None] = {"region": None, "city": None, "isp": None, "asn": None}
    if not ip:
        return result
    try:
        async with http.get(f"https://ipwho.is/{ip}", timeout=aiohttp.ClientTimeout(total=2.5)) as res:
            if res.status != 200:
                return result
            payload = await res.json(content_type=None)
    except Exception:
        return result
    if not isinstance(payload, dict) or payload.get("success") is False:
        return result
    connection = payload.get("connection") if isinstance(payload.get("connection"), dict) else {}
    for key in ("region", "city"):
        value = payload.get(key)
        if isinstance(value, str) and value.strip():
            result[key] = value.strip()[:80]
    isp = connection.get("isp")
    asn = connection.get("asn")
    if isinstance(isp, str) and isp.strip():
        result["isp"] = isp.strip()[:120]
    if isinstance(asn, int):
        result["asn"] = f"AS{asn}"
    elif isinstance(asn, str) and asn.strip():
        result["asn"] = asn.strip()[:32]
    return result


async def _session_device_key(r: redis.Redis, session_id: str) -> str:
    fingerprint = await r.get(_session_device_fingerprint_redis_key(session_id))
    if isinstance(fingerprint, bytes):
        fingerprint = fingerprint.decode("ascii", errors="ignore")
    if isinstance(fingerprint, str) and re.fullmatch(r"[0-9a-f]{64}", fingerprint):
        return fingerprint
    # Backward compatibility for pre-device-key Agents. Existing Redis trust keys
    # were keyed directly by session UUID, so preserve that namespace until old
    # clients age out.
    return session_id


async def _mark_device_trusted(r: redis.Redis, discord_id: int, session_id: str) -> None:
    now_ms = str(int(time.time() * 1000))
    device_key = await _session_device_key(r, session_id)
    # These keys are independent markers; avoid requiring Redis pipeline support
    # so lightweight test doubles and degraded clients can use the same path.
    await r.set(_device_seen_redis_key(discord_id, device_key), now_ms)
    await r.set(_device_trusted_redis_key(discord_id, device_key), now_ms)


async def _session_trust_level(r: redis.Redis, discord_id: int, session_id: str) -> str:
    device_key = await _session_device_key(r, session_id)
    if await r.exists(_device_trusted_redis_key(discord_id, device_key)):
        return "trusted"
    if device_key != session_id and await r.exists(
        _device_trusted_redis_key(discord_id, session_id)
    ):
        await _mark_device_trusted(r, discord_id, session_id)
        return "trusted"
    source = await r.get(_session_auth_source_redis_key(session_id))
    if isinstance(source, bytes):
        source = source.decode("utf-8", errors="ignore")
    if source == "auto":
        return "new_device"
    # OAuth and pre-feature sessions are already ownership-authenticated. When a
    # device-key capable Agent first upgrades, enroll its verified fingerprint so
    # future session rotation no longer defines device identity.
    if device_key != session_id:
        await _mark_device_trusted(r, discord_id, session_id)
    return "trusted"


def _discord_profile(user: dict[str, Any], discord_id: int) -> dict[str, str]:
    """Tauri UI에 표시할 공개 Discord 프로필만 보관한다. 토큰은 저장하지 않는다."""
    name = str(user.get("global_name") or user.get("username") or "Discord 사용자").strip()[:64]
    profile = {"name": name or "Discord 사용자"}
    avatar = user.get("avatar")
    if isinstance(avatar, str) and avatar:
        ext = "gif" if avatar.startswith("a_") else "png"
        profile["avatar"] = f"https://cdn.discordapp.com/avatars/{discord_id}/{avatar}.{ext}?size=128"
    return profile


def _oauth_link_attempt_redis_key(session_id: str) -> str:
    return _OAUTH_LINK_ATTEMPT_REDIS_KEY.format(session_id=session_id)


def _internal_auth_redis_key(ip: str) -> str:
    return _INTERNAL_AUTH_REDIS_KEY.format(ip=ip)


def _generate_link_code() -> str:
    return "".join(secrets.choice("0123456789") for _ in range(6))


async def _claim_or_verify_ws_token(r: redis.Redis, session_id: str, ws_token: str) -> bool:
    """첫 WS 연결이 ws_token 을 선점. 이후 동일 session_id 는 같은 토큰만 허용."""
    key = _ws_token_redis_key(session_id)
    stored = await r.get(key)
    ttl = config.relay_session_ttl_sec()
    if stored is None:
        return bool(await r.set(key, ws_token, ex=ttl, nx=True))
    return _safe_compare_digest(stored, ws_token)


async def _refresh_session_ttl(r: redis.Redis, session_id: str) -> None:
    """연결 중인 에이전트 세션 Redis TTL 연장."""
    ttl = config.relay_session_ttl_sec()
    pipe = r.pipeline()
    pipe.expire(_session_redis_key(session_id), ttl)
    pipe.expire(_status_redis_key(session_id), ttl)
    pipe.expire(_ws_token_redis_key(session_id), ttl)
    pipe.expire(_session_auth_source_redis_key(session_id), ttl)
    pipe.expire(_session_device_fingerprint_redis_key(session_id), ttl)
    await pipe.execute()


async def _issue_refresh_token(
    r: redis.Redis, session_id: str, discord_id: int, device_fingerprint: str
) -> str:
    """Issue a non-expiring Yummi refresh credential; Redis stores only its hash."""
    token = secrets.token_urlsafe(48)
    token_hash = _refresh_token_hash(token)
    mapping_key = _session_refresh_token_hash_redis_key(session_id)
    old_hash = await r.get(mapping_key)
    if isinstance(old_hash, bytes):
        old_hash = old_hash.decode("ascii", errors="ignore")
    if isinstance(old_hash, str) and re.fullmatch(r"[0-9a-f]{64}", old_hash):
        await r.delete(_refresh_token_redis_key(old_hash))
    record = json.dumps(
        {
            "v": 1,
            "session_id": session_id,
            "discord_id": int(discord_id),
            "device_fingerprint": device_fingerprint,
            "created_at_ms": int(time.time() * 1000),
        },
        separators=(",", ":"),
    )
    # Intentionally no expiry: revocation/rotation removes these keys explicitly.
    await r.set(_refresh_token_redis_key(token_hash), record)
    await r.set(mapping_key, token_hash)
    return token


async def _ensure_refresh_token(
    conn: ConnectionManager,
    r: redis.Redis,
    session_id: str,
    discord_id: int,
    trust_level: str,
) -> str | None:
    """Provision/migrate the long-lived refresh credential for a trusted device."""
    if trust_level != "trusted":
        return None
    refresh_hash_getter = getattr(conn, "session_refresh_token_hash", None)
    if not callable(refresh_hash_getter):
        # Compatibility with pre-refresh connection managers/test doubles.
        return None
    fingerprint = await _session_device_key(r, session_id)
    if not re.fullmatch(r"[0-9a-f]{64}", fingerprint):
        return None
    presented_hash = refresh_hash_getter(session_id)
    stored_hash = await r.get(_session_refresh_token_hash_redis_key(session_id))
    if isinstance(stored_hash, bytes):
        stored_hash = stored_hash.decode("ascii", errors="ignore")
    if (
        presented_hash
        and isinstance(stored_hash, str)
        and _safe_compare_digest(presented_hash, stored_hash)
    ):
        return None
    # Missing/legacy/corrupt local refresh state while the short session is still
    # authenticated: rotate to a fresh credential and deliver it in session_bound.
    token = await _issue_refresh_token(r, session_id, discord_id, fingerprint)
    setter = getattr(conn, "set_session_refresh_token_hash", None)
    if callable(setter):
        setter(session_id, _refresh_token_hash(token))
    return token


async def _restore_session_from_refresh(
    conn: ConnectionManager,
    r: redis.Redis,
    session_id: str,
    device_fingerprint: str,
) -> int | None:
    """Restore an expired short Relay session using refresh token + device proof."""
    presented_hash = conn.session_refresh_token_hash(session_id)
    if not presented_hash or not re.fullmatch(r"[0-9a-f]{64}", presented_hash):
        return None
    active_hash = await r.get(_session_refresh_token_hash_redis_key(session_id))
    if isinstance(active_hash, bytes):
        active_hash = active_hash.decode("ascii", errors="ignore")
    if not isinstance(active_hash, str) or not _safe_compare_digest(active_hash, presented_hash):
        return None
    raw_record = await r.get(_refresh_token_redis_key(presented_hash))
    if isinstance(raw_record, bytes):
        raw_record = raw_record.decode("utf-8", errors="ignore")
    try:
        record = json.loads(raw_record) if isinstance(raw_record, str) else None
    except json.JSONDecodeError:
        return None
    if not isinstance(record, dict):
        return None
    if record.get("session_id") != session_id:
        return None
    if record.get("device_fingerprint") != device_fingerprint:
        return None
    try:
        discord_id = int(record.get("discord_id"))
    except (TypeError, ValueError):
        return None
    if discord_id <= 0:
        return None

    ttl = config.relay_session_ttl_sec()
    await r.set(_session_redis_key(session_id), str(discord_id), ex=ttl)
    await r.set(_session_auth_source_redis_key(session_id), "refresh", ex=ttl)
    await r.set(_status_redis_key(session_id), "ok", ex=ttl)
    raw_profile = await r.get(_discord_user_profile_redis_key(discord_id))
    if raw_profile:
        await r.set(_discord_profile_redis_key(session_id), raw_profile, ex=ttl)
    await _mark_device_trusted(r, discord_id, session_id)
    logger.info(
        "장기 refresh 세션 복구 discord_id=%s session=%s fingerprint=%s",
        discord_id,
        session_id[:8],
        device_fingerprint[:16],
    )
    return discord_id


async def _revoke_refresh_token(
    r: redis.Redis, session_id: str, refresh_token: str
) -> bool:
    """Revoke the persistent credential and its short-lived Relay session state."""
    token_hash = _refresh_token_hash(refresh_token)
    active_hash = await r.get(_session_refresh_token_hash_redis_key(session_id))
    if isinstance(active_hash, bytes):
        active_hash = active_hash.decode("ascii", errors="ignore")
    if not isinstance(active_hash, str) or not _safe_compare_digest(active_hash, token_hash):
        return False
    await r.delete(
        _refresh_token_redis_key(token_hash),
        _session_refresh_token_hash_redis_key(session_id),
        _session_redis_key(session_id),
        _status_redis_key(session_id),
        _ws_token_redis_key(session_id),
        _session_auth_source_redis_key(session_id),
        _session_device_fingerprint_redis_key(session_id),
        _discord_profile_redis_key(session_id),
        _oauth_link_pending_redis_key(session_id),
    )
    return True


async def _complete_oauth_link(
    conn: ConnectionManager,
    r: redis.Redis,
    websocket: WebSocket,
    code: str,
) -> bool:
    """브라우저 OAuth 후 에이전트에 입력한 6자리 코드로 discord_id 바인딩."""
    session_id = conn.ws_session_id(websocket)
    if not session_id:
        return False
    # brute-force 방어: 세션별 시도 횟수 초과 시 코드 폐기 후 거부(재-OAuth 필요)
    if await _oauth_link_attempts_exceeded(r, session_id):
        await r.delete(_oauth_link_pending_redis_key(session_id))
        logger.warning("OAuth 링크 코드 시도 횟수 초과 — 세션 잠금 session=%s", session_id[:8])
        return False
    raw_pending = await r.get(_oauth_link_pending_redis_key(session_id))
    if not raw_pending:
        return False
    try:
        pending = json.loads(raw_pending)
    except json.JSONDecodeError:
        return False
    if not isinstance(pending, dict):
        return False
    expected = str(pending.get("code") or "").strip()
    submitted = code.strip().replace(" ", "")
    if not expected or not _safe_compare_digest(expected, submitted):
        count = await _record_oauth_link_failure(r, session_id)
        if count >= OAUTH_LINK_MAX_ATTEMPTS:
            await r.delete(_oauth_link_pending_redis_key(session_id))
            logger.warning("OAuth 링크 코드 %d회 실패 — 코드 폐기 session=%s", count, session_id[:8])
        return False
    # 성공: 시도 카운터 정리
    await r.delete(_oauth_link_attempt_redis_key(session_id))
    try:
        discord_id = int(pending["discord_id"])
    except (KeyError, TypeError, ValueError):
        return False
    if discord_id <= 0:
        return False

    ttl = config.relay_session_ttl_sec()
    await r.set(_session_redis_key(session_id), str(discord_id), ex=ttl)
    await r.set(_session_auth_source_redis_key(session_id), "oauth", ex=ttl)
    await _mark_device_trusted(r, discord_id, session_id)
    profile = pending.get("profile") if isinstance(pending.get("profile"), dict) else {}
    encoded_profile = json.dumps(profile)
    await r.set(_discord_profile_redis_key(session_id), encoded_profile, ex=ttl)
    if profile:
        await r.set(_discord_user_profile_redis_key(discord_id), encoded_profile)
    await r.set(_status_redis_key(session_id), "ok", ex=ttl)
    await r.delete(_oauth_link_pending_redis_key(session_id))
    bound = await _try_bind_discord(conn, r, session_id, discord_id, allow_takeover=True)
    logger.info("OAuth 링크 코드 확인 discord_id=%s session=%s bound_ws=%s", discord_id, session_id[:8], bound)
    return bound


async def _try_bind_discord(
    conn: ConnectionManager,
    r: redis.Redis,
    session_id: str,
    discord_id: int,
    *,
    allow_takeover: bool = False,
    trust_level: str = "trusted",
) -> bool:
    """검증된 세션만 discord_id에 바인딩하고 기기 신뢰 등급을 함께 고정한다."""
    ws_token = conn.session_ws_token(session_id)
    if not ws_token:
        return False
    stored = await r.get(_ws_token_redis_key(session_id))
    if not stored or not _safe_compare_digest(stored, ws_token):
        return False
    profile: dict[str, str] = {}
    raw_profile = await r.get(_discord_profile_redis_key(session_id))
    if not raw_profile:
        raw_profile = await r.get(_discord_user_profile_redis_key(discord_id))
    if raw_profile:
        try:
            parsed = json.loads(raw_profile)
            if isinstance(parsed, dict):
                profile = {
                    key: str(value)[:512]
                    for key, value in parsed.items()
                    if key in {"name", "avatar"} and isinstance(value, str)
                }
        except json.JSONDecodeError as exc:
            logger.warning(
                "Discord profile cache JSON 파싱 실패 session=%s discord_id=%s error=%s",
                session_id[:8],
                discord_id,
                type(exc).__name__,
            )
    if profile:
        # Keep a Discord-id keyed copy so Relay restarts/new sessions can restore
        # display metadata without requiring another OAuth round-trip.
        await r.set(_discord_user_profile_redis_key(discord_id), json.dumps(profile))
    refresh_token = await _ensure_refresh_token(
        conn, r, session_id, discord_id, trust_level
    )
    bound = await conn.bind_discord(
        session_id,
        discord_id,
        profile,
        allow_takeover=allow_takeover,
        trust_level=trust_level,
        refresh_token=refresh_token,
    )
    if bound:
        await mark_lcu_linked(r, discord_id)
        agent = conn.agent_info(discord_id) or {}
        version = str(agent.get("version") or "").strip()
        if version:
            await mark_lcu_agent_version(r, discord_id, version)
    return bound


async def _remember_recent_lcu_data(r: redis.Redis, discord_id: int) -> None:
    try:
        await mark_recent_lcu_data(r, discord_id)
    except Exception:
        # 최근 사용 이력은 UI 판정용 보조 근거다. Redis 장애가 실제 LCU 이벤트
        # 처리(EOG/ROFL 포함)를 막아서는 안 된다.
        logger.exception("최근 LCU 데이터 시각 저장 실패 discord_id=%s", discord_id)


async def _forward_participant_status(
    conn: ConnectionManager,
    r: redis.Redis,
    discord_id: int,
    data: dict[str, Any],
) -> None:
    payload = dict(data)
    if payload.get("agent_online"):
        await mark_lcu_linked(r, discord_id)
    payload["lcu_linked"] = await is_lcu_linked(r, discord_id)
    payload.update(await recent_lcu_data(r, discord_id))
    await conn.forward_participant_status_update(discord_id, payload)


def _client_ip(request: Request) -> str:
    # nginx 가 설정한 X-Real-IP 우선 (클라이언트 X-Forwarded-For 스푸핑 완화)
    real_ip = request.headers.get("x-real-ip")
    if real_ip:
        return real_ip.strip()
    forwarded = request.headers.get("x-forwarded-for")
    if forwarded:
        return forwarded.split(",")[0].strip()
    if request.client:
        return request.client.host
    return "unknown"


async def _record_internal_auth_failure(r: redis.Redis, ip: str) -> None:
    key = _internal_auth_redis_key(ip)
    count = await r.incr(key)
    if count == 1:
        await r.expire(key, int(_INTERNAL_AUTH_WINDOW_SEC))


async def _is_internal_auth_rate_limited(r: redis.Redis, ip: str) -> bool:
    raw = await r.get(_internal_auth_redis_key(ip))
    if raw is None:
        return False
    try:
        return int(raw) >= _INTERNAL_AUTH_MAX_FAILS
    except ValueError:
        return False


async def _record_oauth_link_failure(r: redis.Redis, session_id: str) -> int:
    key = _oauth_link_attempt_redis_key(session_id)
    count = await r.incr(key)
    if count == 1:
        await r.expire(key, OAUTH_LINK_CODE_TTL_SEC)
    return count


async def _oauth_link_attempts_exceeded(r: redis.Redis, session_id: str) -> bool:
    raw = await r.get(_oauth_link_attempt_redis_key(session_id))
    if raw is None:
        return False
    try:
        return int(raw) >= OAUTH_LINK_MAX_ATTEMPTS
    except ValueError:
        return False


async def _read_ws_auth_payload(websocket: WebSocket) -> dict[str, Any] | None:
    """첫 WebSocket 메시지에서 auth JSON 파싱 (쿼리 시크릿 미사용)."""
    try:
        msg = await asyncio.wait_for(websocket.receive_text(), timeout=WS_AUTH_TIMEOUT_SEC)
    except (asyncio.TimeoutError, WebSocketDisconnect):
        return None
    if msg == "ping":
        await websocket.send_json({"type": "pong"})
        try:
            msg = await asyncio.wait_for(websocket.receive_text(), timeout=WS_AUTH_TIMEOUT_SEC)
        except (asyncio.TimeoutError, WebSocketDisconnect):
            return None
    if len(msg.encode("utf-8")) > MAX_WS_AUTH_MESSAGE_BYTES:
        return None
    try:
        data = json.loads(msg)
    except (json.JSONDecodeError, RecursionError, ValueError):
        return None
    return data if isinstance(data, dict) and isinstance(data.get("type"), str) else None


@asynccontextmanager
async def _lifespan(app: FastAPI):
    try:
        config.relay_public_base_url_must_be_https()
    except RuntimeError as e:
        logger.error("%s", e)
        raise
    if not config.oauth_configured():
        logger.warning("Discord OAuth 미설정 — /login 동작하지 않습니다 (.env 확인)")
    if not config.relay_internal_secret():
        logger.warning("RELAY_INTERNAL_SECRET 미설정 — /internal/command 비활성에 가깝습니다")
    timeout = aiohttp.ClientTimeout(total=30)
    app.state.http = aiohttp.ClientSession(timeout=timeout)
    app.state.redis = redis.from_url(config.redis_url(), decode_responses=True)
    app.state.connections = ConnectionManager()
    app.state.livekit_profiles: dict[int, str] = {}
    # The one-off bridge publishes only finished games without a stored ROFL.
    app.state.oneoff_rofl_backfill_task = asyncio.create_task(
        _one_off_rofl_backfill_loop(app), name="one-off-rofl-backfill",
    )
    app.state.tournament_broadcast_queue = asyncio.Queue(maxsize=TOURNAMENT_BROADCAST_QUEUE_MAX)
    app.state.tournament_broadcast_workers = [
        asyncio.create_task(
            _tournament_broadcast_worker(app, worker_index),
            name=f"tournament-broadcast-{worker_index}",
        )
        for worker_index in range(TOURNAMENT_BROADCAST_WORKERS)
    ]
    try:
        await app.state.redis.ping()
        logger.info("Redis 연결 OK")
    except Exception as e:
        logger.error("Redis 연결 실패: %s", e)
    audit_task = start_audit_batching(app.state.redis)
    ingest_alert_task = asyncio.create_task(
        alert_worker(app.state.redis, app.state.connections), name="relay-ingest-alert-outbox"
    )
    yield
    app.state.oneoff_rofl_backfill_task.cancel()
    await asyncio.gather(app.state.oneoff_rofl_backfill_task, return_exceptions=True)
    workers = [*app.state.tournament_broadcast_workers, ingest_alert_task, audit_task]
    for worker in workers:
        worker.cancel()
    if workers:
        await asyncio.gather(*workers, return_exceptions=True)
    await stop_audit_batching(app.state.redis)
    await app.state.http.close()
    await app.state.redis.aclose()


app = FastAPI(title="YummiLcu Relay", lifespan=_lifespan)


# * ========================================================
# * # OAuth · 세션 파트 #
# * ========================================================


@app.get("/health")
async def health() -> dict[str, str]:
    """공개 헬스체크 — 설정 노출 최소화."""
    return {"status": "ok"}


_AGENT_RELEASE_REPOSITORY = "Waitence7/YummiLCU"
_AGENT_RELEASE_BASE = f"https://github.com/{_AGENT_RELEASE_REPOSITORY}/releases/download"
_AGENT_CHANNEL_TAG_CACHE_TTL_SEC = 300.0
_agent_channel_tag_cache: dict[str, tuple[float, str]] = {}
_AGENT_VERSION_RE = r"[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?"
_AGENT_PROXY_ALLOWED_HOSTS = frozenset({
    "github.com",
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
})
_AGENT_TRACKED_DOWNLOAD_MAX_TTL_SEC = 7 * 24 * 60 * 60


def _agent_tracked_download_signature(secret: str, discord_id: int, expires: int) -> str:
    message = f"agent-download-v1:{int(discord_id)}:{int(expires)}".encode("utf-8")
    return hmac.new(secret.encode("utf-8"), message, hashlib.sha256).hexdigest()


def _agent_release_asset(path: str) -> tuple[str, str, str | None] | None:
    """Map legacy/public Agent URLs to GitHub Release assets.

    The desktop updater deliberately disables redirects, so the relay must
    return the final asset body itself rather than a 30x response.
    """
    if path in {"/agent/version.json", "/agent/latest.json"}:
        return (
            f"https://github.com/{_AGENT_RELEASE_REPOSITORY}/releases/latest/download/agent-version.json",
            "application/json",
            None,
        )
    if path in {"/agent/setup.exe", "/agent/latest", "/agent/releases/tauri/latest-setup.exe"}:
        return (
            f"https://github.com/{_AGENT_RELEASE_REPOSITORY}/releases/latest/download/Yummi-LCU-Agent-latest-setup.exe",
            "application/octet-stream",
            'attachment; filename="Yummi-LCU-Agent-latest-setup.exe"',
        )
    if path == "/agent/YummiLcuTauri.zip":
        return (
            "latest-archive://stable",
            "application/zip",
            'attachment; filename="YummiLcuTauri.zip"',
        )

    manifest = re.fullmatch(r"/agent/releases/tauri/(beta|dev)/version\.json", path)
    if manifest:
        channel = manifest.group(1)
        return (f"channel://{channel}/agent-version.json", "application/json", None)

    latest_installer = re.fullmatch(r"/agent/releases/tauri/(beta|dev)/latest-setup\.exe", path)
    if latest_installer:
        channel = latest_installer.group(1)
        return (
            f"channel://{channel}/Yummi-LCU-Agent-latest-setup.exe",
            "application/octet-stream",
            f'attachment; filename="Yummi-LCU-Agent-{channel}-latest-setup.exe"',
        )

    archive = re.fullmatch(
        rf"/agent/releases/tauri/(?:(beta|dev)/)?tauri-({_AGENT_VERSION_RE})\.zip",
        path,
    )
    if archive:
        channel = archive.group(1) or "stable"
        version = archive.group(2)
        upstream = (
            f"{_AGENT_RELEASE_BASE}/v{version}/tauri-{version}.zip"
            if channel == "stable"
            else f"channel://{channel}/tauri-{version}.zip"
        )
        return (
            upstream,
            "application/zip",
            f'attachment; filename="tauri-{version}.zip"',
        )

    installer = re.fullmatch(
        rf"/agent/releases/tauri/(?:(beta|dev)/)?Yummi-LCU-Agent-({_AGENT_VERSION_RE})-setup\.exe",
        path,
    )
    if installer:
        channel = installer.group(1) or "stable"
        version = installer.group(2)
        upstream = (
            f"{_AGENT_RELEASE_BASE}/v{version}/Yummi-LCU-Agent-{version}-setup.exe"
            if channel == "stable"
            else f"channel://{channel}/Yummi-LCU-Agent-{version}-setup.exe"
        )
        return (
            upstream,
            "application/octet-stream",
            f'attachment; filename="Yummi-LCU-Agent-{version}-setup.exe"',
        )
    return None


async def _agent_latest_prerelease_tag(request: Request, channel: str) -> str:
    now = time.monotonic()
    cached = _agent_channel_tag_cache.get(channel)
    if cached and now - cached[0] < _AGENT_CHANNEL_TAG_CACHE_TTL_SEC:
        return cached[1]

    http: aiohttp.ClientSession = request.app.state.http
    api_url = f"https://api.github.com/repos/{_AGENT_RELEASE_REPOSITORY}/releases?per_page=30"
    try:
        async with http.get(
            api_url,
            headers={
                "Accept": "application/vnd.github+json",
                "User-Agent": "Yummi-LCU-Relay/1.0",
            },
            allow_redirects=False,
        ) as response:
            if response.status != 200:
                logger.warning("Agent release index 조회 실패 status=%s detail=%s", response.status, await upstream_error_detail(response))
                raise HTTPException(502, "agent release index unavailable")
            releases = await response.json()
    except aiohttp.ClientError as exc:
        logger.warning("Agent release index 요청 실패 error=%s", type(exc).__name__)
        raise HTTPException(502, "agent release index unavailable") from exc

    pattern = re.compile(rf"^v{_AGENT_VERSION_RE}-{re.escape(channel)}\.[0-9]+$")
    for release in releases if isinstance(releases, list) else []:
        tag = str(release.get("tag_name") or "")
        if release.get("prerelease") is True and pattern.fullmatch(tag):
            _agent_channel_tag_cache[channel] = (now, tag)
            return tag
    raise HTTPException(404, f"{channel} agent release not published")


async def _agent_resolve_upstream(request: Request, upstream: str) -> str:
    if upstream == "latest-archive://stable":
        http: aiohttp.ClientSession = request.app.state.http
        manifest_url = f"https://github.com/{_AGENT_RELEASE_REPOSITORY}/releases/latest/download/agent-version.json"
        try:
            async with http.get(manifest_url, allow_redirects=True) as response:
                if response.status != 200:
                    logger.warning("Agent stable manifest 조회 실패 status=%s detail=%s", response.status, await upstream_error_detail(response))
                    raise HTTPException(502, "agent stable manifest unavailable")
                data = await response.json(content_type=None)
        except aiohttp.ClientError as exc:
            logger.warning("Agent stable manifest 요청 실패 error=%s", type(exc).__name__)
            raise HTTPException(502, "agent stable manifest unavailable") from exc
        version = str(data.get("version") or "") if isinstance(data, dict) else ""
        if not re.fullmatch(_AGENT_VERSION_RE, version):
            raise HTTPException(502, "agent stable manifest invalid")
        return f"{_AGENT_RELEASE_BASE}/v{version}/tauri-{version}.zip"
    if not upstream.startswith("channel://"):
        return upstream
    _, remainder = upstream.split("channel://", 1)
    channel, asset_name = remainder.split("/", 1)
    if channel not in {"beta", "dev"}:
        raise HTTPException(404, "agent channel not found")
    tag = await _agent_latest_prerelease_tag(request, channel)
    return f"{_AGENT_RELEASE_BASE}/{tag}/{asset_name}"


async def _agent_proxy_response(
    request: Request,
    path: str,
    *,
    audit_discord_id: int | None = None,
    audit_started_at_ms: int | None = None,
) -> Response:
    asset = _agent_release_asset(path)
    if asset is None:
        raise HTTPException(404, "agent asset not found")
    upstream_url, media_type, disposition = asset
    upstream_url = await _agent_resolve_upstream(request, upstream_url)
    http: aiohttp.ClientSession = request.app.state.http
    try:
        upstream = await http.request(request.method, upstream_url, allow_redirects=True)
    except aiohttp.ClientError as exc:
        logger.warning("Agent release proxy upstream failed: %s", exc)
        raise HTTPException(502, "agent release upstream unavailable") from exc

    final_host = upstream.url.host or ""
    if final_host not in _AGENT_PROXY_ALLOWED_HOSTS:
        upstream.close()
        logger.error("Agent release proxy rejected redirect host: %s", final_host)
        raise HTTPException(502, "agent release upstream rejected")
    if upstream.status == 404:
        upstream.close()
        raise HTTPException(404, "agent asset not published")
    if upstream.status != 200:
        status = upstream.status
        upstream.close()
        logger.warning("Agent release proxy returned HTTP %s for %s", status, path)
        raise HTTPException(502, "agent release upstream failed")

    headers = {"Cache-Control": "no-cache" if media_type == "application/json" else "public, max-age=300"}
    length = upstream.headers.get("Content-Length")
    if length:
        headers["Content-Length"] = length
    if disposition:
        headers["Content-Disposition"] = disposition

    if request.method == "HEAD":
        upstream.close()
        return Response(status_code=200, media_type=media_type, headers=headers)

    async def body():
        sent_bytes = 0
        completed = False
        try:
            async for chunk in upstream.content.iter_chunked(256 * 1024):
                sent_bytes += len(chunk)
                yield chunk
            completed = True
        finally:
            upstream.close()
            if audit_discord_id is not None:
                completed_at_ms = int(time.time() * 1000)
                event_name = "download_http_completed" if completed else "download_http_interrupted"
                try:
                    await observe_agent_event(
                        request.app.state.redis,
                        audit_discord_id,
                        event_name,
                        occurred_at_ms=completed_at_ms,
                        message_bytes=sent_bytes,
                    )
                    await remember_agent_state(
                        request.app.state.redis,
                        audit_discord_id,
                        last_download_event=event_name,
                        last_download_at_ms=completed_at_ms,
                        last_download_bytes=sent_bytes,
                    )
                    await append_agent_history(
                        request.app.state.redis,
                        audit_discord_id,
                        event_name,
                        occurred_at_ms=completed_at_ms,
                        bytes=sent_bytes,
                        expected_bytes=int(length) if length and length.isdigit() else None,
                        elapsed_ms=max(
                            0, completed_at_ms - int(audit_started_at_ms or completed_at_ms)
                        ),
                        asset_path=path,
                    )
                except Exception:
                    logger.exception(
                        "tracked Agent download completion audit failed discord_id=%s",
                        audit_discord_id,
                    )

    return StreamingResponse(body(), media_type=media_type, headers=headers)


@app.get("/agent/tracked-download")
async def tracked_agent_download(
    request: Request,
    uid: int = Query(..., gt=0),
    expires: int = Query(..., gt=0),
    sig: str = Query(..., min_length=64, max_length=64),
) -> Response:
    """Per-user signed installer URL used to audit actual HTTP transfer."""
    now_sec = int(time.time())
    if expires < now_sec or expires > now_sec + _AGENT_TRACKED_DOWNLOAD_MAX_TTL_SEC:
        raise HTTPException(403, "download link expired")
    secret = config.relay_internal_secret()
    expected = _agent_tracked_download_signature(secret, uid, expires) if secret else ""
    if not expected or not hmac.compare_digest(sig, expected):
        raise HTTPException(403, "invalid download link")

    started_at_ms = int(time.time() * 1000)
    user_agent = request.headers.get("user-agent", "")[:256]
    try:
        await observe_agent_event(
            request.app.state.redis,
            uid,
            "download_http_requested",
            occurred_at_ms=started_at_ms,
        )
        await remember_agent_state(
            request.app.state.redis,
            uid,
            last_download_event="download_http_requested",
            last_download_at_ms=started_at_ms,
            last_download_user_agent=user_agent,
        )
        await append_agent_history(
            request.app.state.redis,
            uid,
            "download_http_requested",
            occurred_at_ms=started_at_ms,
            user_agent=user_agent,
            asset_path="/agent/releases/tauri/latest-setup.exe",
        )
    except Exception:
        logger.exception("tracked Agent download request audit failed discord_id=%s", uid)

    return await _agent_proxy_response(
        request,
        "/agent/releases/tauri/latest-setup.exe",
        audit_discord_id=uid,
        audit_started_at_ms=started_at_ms,
    )


@app.api_route("/agent/{asset_path:path}", methods=["GET", "HEAD"])
async def agent_release_proxy(request: Request, asset_path: str) -> Response:
    return await _agent_proxy_response(request, f"/agent/{asset_path}")


@app.post("/session/revoke")
async def revoke_refresh_session(
    request: Request, body: RefreshSessionRevokeBody
) -> JSONResponse:
    """Explicit Agent logout. The endpoint is idempotent and never exposes token validity."""
    try:
        uuid.UUID(body.session_id)
    except ValueError as exc:
        raise HTTPException(400, "invalid session_id") from exc
    token = body.refresh_token
    if not token.isascii() or not all(
        character.isprintable() and not character.isspace() for character in token
    ):
        raise HTTPException(400, "invalid refresh token")
    revoked = await _revoke_refresh_token(
        request.app.state.redis, body.session_id, token
    )
    if revoked:
        logger.info("장기 refresh 세션 폐기 session=%s", body.session_id[:8])
    return JSONResponse({"ok": True})


@app.get("/login")
async def login(
    request: Request,
    session_id: str = Query(..., min_length=8, max_length=64),
) -> RedirectResponse:
    """에이전트가 연 브라우저용 Discord OAuth 시작 (에이전트 WS 선연결 필수)."""
    if not config.oauth_configured():
        raise HTTPException(503, "OAuth not configured")
    try:
        uuid.UUID(session_id)
    except ValueError as e:
        raise HTTPException(400, "invalid session_id") from e
    conn: ConnectionManager = request.app.state.connections
    if not conn.has_active_session_ws(session_id):
        raise HTTPException(400, "에이전트를 먼저 연결해 주세요.")
    oauth_state = secrets.token_urlsafe(32)
    r: redis.Redis = request.app.state.redis
    await r.set(_oauth_state_redis_key(oauth_state), session_id, ex=OAUTH_STATE_TTL_SEC)
    return RedirectResponse(auth.build_login_url(oauth_state), status_code=302)


@app.get("/auth/callback")
@app.get("/auth/discord/callback")
async def auth_callback(
    request: Request,
    code: str | None = None,
    state: str | None = None,
    error: str | None = None,
) -> HTMLResponse:
    """Discord redirect — 일회성 state로 Agent session을 찾아 Discord 계정을 자동 바인딩."""
    if error:
        safe = html.escape(error, quote=True)
        return HTMLResponse(f"<h1>로그인 취소됨</h1><p>{safe}</p>", status_code=400)
    if not code or not state:
        raise HTTPException(400, "missing code or state")
    r: redis.Redis = request.app.state.redis
    session_id = await r.getdel(_oauth_state_redis_key(state))
    if not session_id:
        return HTMLResponse("<h1>로그인 세션 만료</h1><p>에이전트에서 다시 연결해 주세요.</p>", status_code=400)
    conn: ConnectionManager = request.app.state.connections
    http: aiohttp.ClientSession = request.app.state.http

    token_data = await auth.exchange_code(http, code)
    if not token_data:
        return HTMLResponse("<h1>토큰 교환 실패</h1>", status_code=502)
    access = token_data.get("access_token")
    if not access:
        return HTMLResponse("<h1>access_token 없음</h1>", status_code=502)

    user = await auth.fetch_discord_user(http, access)
    discord_id = auth.parse_discord_id(user or {})
    if discord_id is None:
        return HTMLResponse("<h1>Discord 사용자 ID 조회 실패</h1>", status_code=502)

    ttl = config.relay_session_ttl_sec()
    profile = _discord_profile(user or {}, discord_id)
    await r.set(_session_redis_key(session_id), str(discord_id), ex=ttl)
    await r.set(_session_auth_source_redis_key(session_id), "oauth", ex=ttl)
    await _mark_device_trusted(r, discord_id, session_id)
    encoded_profile = json.dumps(profile)
    await r.set(_discord_profile_redis_key(session_id), encoded_profile, ex=ttl)
    if profile:
        await r.set(_discord_user_profile_redis_key(discord_id), encoded_profile)
    await r.set(_status_redis_key(session_id), "ok", ex=ttl)
    # 이전 수동 링크 코드가 남아 있더라도 자동 바인딩 성공 이후에는 재사용할 수 없게 정리한다.
    await r.delete(
        _oauth_link_pending_redis_key(session_id),
        _oauth_link_attempt_redis_key(session_id),
    )
    bound = await _try_bind_discord(conn, r, session_id, discord_id, allow_takeover=True)
    logger.info(
        "OAuth 자동 연결 완료 discord_id=%s session=%s bound_ws=%s",
        discord_id,
        session_id[:8],
        bound,
    )
    connection_message = (
        "Yummi LCU Agent에 자동으로 연결했습니다."
        if bound
        else "Discord 로그인은 완료되었습니다. Agent가 다시 연결되면 자동으로 적용됩니다."
    )
    return HTMLResponse(
        "<!doctype html><html lang='ko'><head><meta charset='utf-8'>"
        "<meta name='viewport' content='width=device-width,initial-scale=1'>"
        "<title>Yummi Discord 로그인 완료</title></head>"
        "<body style='font-family:system-ui,-apple-system,sans-serif;max-width:520px;"
        "margin:64px auto;padding:0 20px;color:#1e293b'>"
        "<h1 style='font-size:1.5rem'>Discord 로그인 완료</h1>"
        f"<p>{connection_message}</p>"
        "<p style='color:#64748b'>이 창을 닫고 앱으로 돌아가세요.</p>"
        "</body></html>",
        status_code=200,
    )


async def _runtime_live_allowed(request: Request, discord_id: int, feature: str | None = None) -> bool:
    try:
        revision, document = await runtime_config.read(request.app.state.redis)
        conn = request.app.state.connections
        channel = (conn.agent_info(discord_id) or {}).get("release_channel")
        settings = runtime_config.effective(revision, document, channel, discord_id)["settings"]
        return bool(settings["live_sharing_enabled"] and (feature is None or settings[feature]))
    except Exception:
        logger.warning("runtime live policy unavailable", exc_info=True)
        return False


def _live_owner_redis_key(discord_id: int) -> str:
    return LIVE_OWNER_KEY.format(discord_id=int(discord_id))


async def _live_owner_state(r: redis.Redis, discord_id: int) -> dict[str, Any] | None:
    raw = await r.get(_live_owner_redis_key(discord_id))
    if not raw:
        return None
    try:
        value = json.loads(raw)
    except (json.JSONDecodeError, TypeError, ValueError):
        return None
    if not isinstance(value, dict) or value.get("enabled") is not True:
        return None
    return value


def _live_owner_quality(state: dict[str, Any]) -> livekit_sfu.LiveStreamProfile:
    profile = state.get("profile") if isinstance(state.get("profile"), str) else "balanced"
    raw_fps = state.get("fps")
    fps: int | None = None
    if raw_fps is not None:
        try:
            fps = int(raw_fps)
        except (TypeError, ValueError):
            fps = None
    try:
        return livekit_sfu.stream_profile(profile, fps)
    except ValueError:
        try:
            return livekit_sfu.stream_profile(profile)
        except ValueError:
            return livekit_sfu.stream_profile("balanced")


async def _mint_live_share(http: aiohttp.ClientSession, discord_id: int, profile: str) -> dict[str, Any]:
    token = config.tournament_bot_internal_token()
    if not token:
        raise HTTPException(503, "live share token service unavailable")
    url = f"{config.tournament_api_base_url()}/api/internal/lcu/live-share-token"
    try:
        async with http.post(
            url,
            headers={"x-internal-bot-token": token, "content-type": "application/json"},
            json={"discordUserId": str(discord_id), "profile": profile},
            timeout=aiohttp.ClientTimeout(total=8),
        ) as response:
            body = await response.json(content_type=None)
            if response.status >= 400 or not isinstance(body, dict):
                raise HTTPException(503, "live share token service unavailable")
    except HTTPException:
        raise
    except (aiohttp.ClientError, asyncio.TimeoutError, ValueError) as exc:
        raise HTTPException(503, "live share token service unavailable") from exc
    share_url = body.get("shareUrl")
    share_token = body.get("token")
    expires_at = body.get("expiresAt")
    if (
        not isinstance(share_url, str)
        or not share_url.startswith("https://")
        or not isinstance(share_token, str)
        or not share_token
        or len(share_token) > 768
        or not isinstance(expires_at, int)
    ):
        raise HTTPException(503, "invalid live share response")
    return {"share_url": share_url, "share_token": share_token, "expires_at": expires_at}


async def _authenticate_agent_http(request: Request, session_id: str) -> int:
    try:
        uuid.UUID(session_id)
    except ValueError as exc:
        raise HTTPException(400, "invalid session_id") from exc
    token = request.headers.get("x-yummi-ws-token", "")
    if not token or len(token) > 128 or not token.isascii():
        raise HTTPException(401, "invalid agent token")
    r: redis.Redis = request.app.state.redis
    stored = await r.get(_ws_token_redis_key(session_id))
    if not stored or not _safe_compare_digest(stored, token):
        raise HTTPException(401, "invalid agent token")
    conn: ConnectionManager = request.app.state.connections
    if not conn.has_active_session_ws(session_id):
        raise HTTPException(409, "agent session is not active")
    raw_discord_id = await r.get(_session_redis_key(session_id))
    try:
        discord_id = int(raw_discord_id or "")
    except ValueError as exc:
        raise HTTPException(401, "agent session is not bound") from exc
    if discord_id <= 0:
        raise HTTPException(401, "agent session is not bound")
    await _refresh_session_ttl(r, session_id)
    return discord_id


async def _broadcast_replay_target(http: aiohttp.ClientSession, discord_id: int) -> dict[str, Any]:
    token = config.tournament_bot_internal_token()
    if not token:
        return {"upload": False}
    url = f"{config.tournament_api_base_url()}/api/bot/tournaments/lcu-broadcast/replay-target"
    headers = {
        "x-internal-bot-token": token,
        "x-actor-discord-user-id": str(discord_id),
    }
    try:
        async with http.get(url, headers=headers) as res:
            if res.status >= 400:
                logger.warning("대회 ROFL target 조회 실패 discord_id=%s status=%s detail=%s", discord_id, res.status, await upstream_error_detail(res))
                return {"upload": False}
            body = await res.json(content_type=None)
            return body if isinstance(body, dict) else {"upload": False}
    except Exception:
        logger.exception("대회 ROFL target 조회 예외 discord_id=%s", discord_id)
        return {"upload": False}


async def _guild_match_replay_target(
    http: aiohttp.ClientSession,
    discord_id: int,
    game_id: str,
) -> dict[str, Any]:
    token = config.tournament_bot_internal_token()
    if not token:
        return {"upload": False}
    url = f"{config.tournament_api_base_url()}/api/bot/guild-match/replay-target"
    headers = {
        "x-internal-bot-token": token,
        "x-actor-discord-user-id": str(discord_id),
    }
    try:
        async with http.get(url, headers=headers, params={"gameId": game_id}) as res:
            if res.status >= 400:
                logger.warning(
                    "내전 ROFL target 조회 실패 discord_id=%s game_id=%s status=%s detail=%s",
                    discord_id,
                    game_id,
                    res.status,
                    await upstream_error_detail(res),
                )
                return {"upload": False}
            body = await res.json(content_type=None)
            return body if isinstance(body, dict) else {"upload": False}
    except Exception:
        logger.exception(
            "내전 ROFL target 조회 예외 discord_id=%s game_id=%s",
            discord_id,
            game_id,
        )
        return {"upload": False}


# This one-off session is already identified by its durable Redis game list.
# Do not make the regular Agent download depend on asynchronous Web game
# linkage, which can be delayed past the only postgame ROFL preflight.
ONE_OFF_SCRIM_REPLAY_KEY = (
    "yummibot:one_off_lcu_scrim:1485856315661226109:1528021033230270607"
)
ONE_OFF_SCRIM_GUILD_ID = "1485856315661226109"
ONE_OFF_SCRIM_SOURCE_ID = 229144663720853504


async def _one_off_scrim_replay_target(
    r: redis.Redis, discord_id: int, game_id: str,
) -> dict[str, Any]:
    """Allow exactly a recorded one-off game from its verified LCU source.

    The Riot replay's identity/filename is still validated by the existing
    upload endpoint. Unrelated user/game/expired sessions remain ineligible.
    """
    if not re.fullmatch(r"(?:KR-)?[0-9]{7,15}", game_id):
        return {"upload": False}
    try:
        raw = await r.get(ONE_OFF_SCRIM_REPLAY_KEY)
        if not raw:
            return {"upload": False}
        session = json.loads(raw)
        if not isinstance(session, dict):
            return {"upload": False}
        now = time.time()
        if (str(session.get("guild_id")) != ONE_OFF_SCRIM_GUILD_ID
            or not isinstance(session.get("created_at"), int)
            or not isinstance(session.get("expires_at"), int)
            or session["created_at"] > now
            or session["expires_at"] <= now):
            return {"upload": False}
        known_games = session.get("games")
        if not isinstance(known_games, list) or len(known_games) > 40:
            return {"upload": False}
        normalized_id = game_id.removeprefix("KR-")
        for game in known_games:
            if not isinstance(game, dict):
                continue
            if str(game.get("game_id", "")).removeprefix("KR-") != normalized_id:
                continue
            observed = {str(v) for v in (game.get("rofl_sources") or [])}
            # The host's LCU source was verified for the initial round before
            # per-game rofl_sources was added to the panel session schema.
            host_source = (discord_id == ONE_OFF_SCRIM_SOURCE_ID
                           and discord_id in (session.get("source_user_ids") or []))
            if str(discord_id) not in observed and not host_source:
                return {"upload": False}
            first_seen = game.get("first_seen_at")
            if not isinstance(first_seen, int) or not session["created_at"] - 120 <= first_seen <= now + 30:
                return {"upload": False}
            logger.info("one-off ROFL download authorized game_id=%s discord_id=%s", normalized_id, discord_id)
            return {"upload": True, "targetKind": "guild_match",
                    "matchId": game.get("potg_match_id"), "evidence": "one_off_redis_game"}
    except (ValueError, TypeError, AttributeError, redis.RedisError):
        logger.warning("one-off ROFL session invalid or unavailable game_id=%s", game_id)
    return {"upload": False}


ONE_OFF_SCRIM_MISSING_KEY = ONE_OFF_SCRIM_REPLAY_KEY + ":rofl_missing"


async def _one_off_rofl_backfill_tick(r: redis.Redis, conn: ConnectionManager) -> int:
    """Ask a verified online Agent to recover genuinely missing finished ROFLs.

    Redis is merely the bridge's missing-file signal, never the authorization:
    each game/user must also pass the authoritative one-off session check.
    """
    if not conn.is_online(ONE_OFF_SCRIM_SOURCE_ID):
        return 0
    if conn.trust_level_for_discord(ONE_OFF_SCRIM_SOURCE_ID) == "new_device":
        return 0
    raw = await r.get(ONE_OFF_SCRIM_MISSING_KEY)
    if not raw:
        return 0
    try:
        missing = json.loads(raw)
    except (ValueError, TypeError):
        return 0
    if not isinstance(missing, list) or len(missing) > 40:
        return 0
    sent = 0
    for game_id in missing:
        if not isinstance(game_id, str) or not re.fullmatch(r"[0-9]{7,15}", game_id):
            continue
        authorized = await _one_off_scrim_replay_target(r, ONE_OFF_SCRIM_SOURCE_ID, game_id)
        if authorized.get("upload") is not True:
            continue
        throttle = f"{ONE_OFF_SCRIM_MISSING_KEY}:retry:{game_id}"
        if not await r.set(throttle, "1", ex=240, nx=True):
            continue
        if await conn.send_command(ONE_OFF_SCRIM_SOURCE_ID, {
            "type": "rofl_backfill_request", "game_id": game_id,
        }):
            logger.info("one-off ROFL retroactive download requested game_id=%s", game_id)
            sent += 1
        else:
            await r.delete(throttle)
    return sent


async def _one_off_rofl_backfill_loop(app: FastAPI) -> None:
    while True:
        await asyncio.sleep(20)
        try:
            await _one_off_rofl_backfill_tick(app.state.redis, app.state.connections)
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("one-off ROFL backfill tick failed")


async def _replay_upload_target(
    http: aiohttp.ClientSession,
    discord_id: int,
    game_id: str,
    r: redis.Redis | None = None,
) -> dict[str, Any]:
    broadcast = await _broadcast_replay_target(http, discord_id)
    if broadcast.get("upload") is True:
        return {**broadcast, "targetKind": "tournament_broadcast"}

    guild_match = await _guild_match_replay_target(http, discord_id, game_id)
    if guild_match.get("upload") is True:
        return {**guild_match, "targetKind": "guild_match"}

    if r is not None:
        return await _one_off_scrim_replay_target(r, discord_id, game_id)
    return {"upload": False}


@app.get("/lcu/live-control")
async def get_agent_live_control(
    request: Request,
    session_id: str = Query(..., min_length=8, max_length=64),
) -> JSONResponse:
    discord_id = await _authenticate_agent_http(request, session_id)
    state = await _live_owner_state(request.app.state.redis, discord_id) if await _runtime_live_allowed(request, discord_id) else None
    if not state:
        return JSONResponse({"enabled": False, "profile": "balanced", "fps": 30, "shareUrl": None, "expiresAt": None})
    quality = _live_owner_quality(state)
    return JSONResponse({
        "enabled": True,
        "profile": quality.name,
        "fps": quality.fps,
        "shareUrl": state.get("share_url"),
        "expiresAt": state.get("expires_at"),
    }, headers={"Cache-Control": "no-store"})


@app.post("/lcu/live-control")
async def set_agent_live_control(
    request: Request,
    body: LiveControlBody,
    session_id: str = Query(..., min_length=8, max_length=64),
) -> JSONResponse:
    discord_id = await _authenticate_agent_http(request, session_id)
    r: redis.Redis = request.app.state.redis
    conn: ConnectionManager = request.app.state.connections
    try:
        quality = livekit_sfu.stream_profile(body.profile, body.fps)
    except ValueError as exc:
        raise HTTPException(400, str(exc)) from exc
    if not body.enabled:
        await r.delete(_live_owner_redis_key(discord_id))
        request.app.state.livekit_profiles.pop(discord_id, None)
        await conn.send_command(discord_id, {"type": "live_sfu_control", "enabled": False, "ttl_ms": 1000})
        return JSONResponse({"enabled": False, "profile": quality.name, "fps": quality.fps, "shareUrl": None, "expiresAt": None})

    if not await _runtime_live_allowed(request, discord_id):
        raise HTTPException(403, "live sharing disabled by runtime config")
    share = await _mint_live_share(request.app.state.http, discord_id, quality.name)
    state = {
        "enabled": True,
        "profile": quality.name,
        "fps": quality.fps,
        "share_url": share["share_url"],
        "expires_at": share["expires_at"],
        "share_token_hash": hashlib.sha256(share["share_token"].encode("utf-8")).hexdigest(),
        "session_id": session_id,
    }
    ttl = max(60, min(LIVE_OWNER_TTL_SEC, int(share["expires_at"]) - int(time.time())))
    await r.set(_live_owner_redis_key(discord_id), json.dumps(state, separators=(",", ":")), ex=ttl)
    request.app.state.livekit_profiles[discord_id] = quality.name
    return JSONResponse({
        "enabled": True,
        "profile": quality.name,
        "fps": quality.fps,
        "shareUrl": share["share_url"],
        "expiresAt": share["expires_at"],
    }, headers={"Cache-Control": "no-store"})


@app.post("/agent/live-preview")
@app.post("/lcu/live-preview")
async def agent_live_preview(
    request: Request,
    session_id: str = Query(..., min_length=8, max_length=64),
) -> JSONResponse:
    discord_id = await _authenticate_agent_http(request, session_id)
    if not await _runtime_live_allowed(request, discord_id, "live_preview_enabled"):
        raise HTTPException(403, "live preview disabled by runtime config")
    content_type = (request.headers.get("content-type") or "").split(";", 1)[0].strip().lower()
    if content_type != "image/jpeg":
        raise HTTPException(415, "image/jpeg required")
    raw_length = request.headers.get("content-length")
    if raw_length:
        try:
            content_length = int(raw_length)
        except ValueError as exc:
            raise HTTPException(400, "invalid content-length") from exc
        if content_length <= 0 or content_length > MAX_LIVE_PREVIEW_BYTES:
            raise HTTPException(413, "live preview frame too large")
    body = await request.body()
    if not body or len(body) > MAX_LIVE_PREVIEW_BYTES:
        raise HTTPException(413, "live preview frame too large")
    if not body.startswith(b"\xff\xd8") or not body.endswith(b"\xff\xd9"):
        raise HTTPException(400, "invalid jpeg")

    def parse_header(name: str, *, minimum: int, maximum: int) -> int:
        raw = request.headers.get(name, "")
        try:
            value = int(raw)
        except ValueError as exc:
            raise HTTPException(400, f"invalid {name}") from exc
        if value < minimum or value > maximum:
            raise HTTPException(400, f"invalid {name}")
        return value

    sequence = parse_header("x-yummi-preview-sequence", minimum=1, maximum=2**63 - 1)
    captured_at_ms = parse_header("x-yummi-preview-captured-at", minimum=1, maximum=2**63 - 1)
    width = parse_header("x-yummi-preview-width", minimum=1, maximum=4096)
    height = parse_header("x-yummi-preview-height", minimum=1, maximum=4096)
    conn: ConnectionManager = request.app.state.connections
    conn.set_live_preview(
        discord_id,
        sequence=sequence,
        captured_at_ms=captured_at_ms,
        width=width,
        height=height,
        jpeg=body,
    )
    return JSONResponse({"ok": True, "sequence": sequence})


@app.get("/agent/replay-recovery-targets")
@app.get("/lcu/replay-recovery-targets")
async def agent_replay_recovery_targets(
    request: Request,
    session_id: str = Query(..., min_length=8, max_length=64),
) -> JSONResponse:
    discord_id = await _authenticate_agent_http(request, session_id)
    token = config.tournament_bot_internal_token()
    if not token:
        raise HTTPException(503, "recovery unavailable")
    url = f"{config.tournament_api_base_url()}/api/bot/guild-match/replay-recovery-targets"
    headers = {"x-internal-bot-token": token, "x-actor-discord-user-id": str(discord_id)}
    async with request.app.state.http.get(url, headers=headers) as response:
        if response.status != 200:
            raise HTTPException(502, "recovery target lookup failed")
        body = await response.json(content_type=None)
    rows = body.get("gameIds", []) if isinstance(body, dict) else []
    return JSONResponse({"gameIds": [
        value for value in rows[:5] if isinstance(value, str) and re.fullmatch(r"[0-9]{6,16}", value)
    ] if isinstance(rows, list) else []})


@app.get("/agent/replay-upload-target")
@app.get("/lcu/replay-upload-target")
async def agent_replay_upload_target(
    request: Request,
    session_id: str = Query(..., min_length=8, max_length=64),
    game_id: str | None = Query(None, min_length=1, max_length=64),
) -> JSONResponse:
    discord_id = await _authenticate_agent_http(request, session_id)
    if game_id is None:
        # Backward compatibility for older Agents: tournament replay upload
        # target lookup existed before game_id was sent by the client.
        target = await _broadcast_replay_target(request.app.state.http, discord_id)
        if target.get("upload") is True:
            target = {**target, "targetKind": "tournament_broadcast"}
    else:
        if not re.fullmatch(r"[A-Za-z0-9_-]+", game_id):
            raise HTTPException(400, "invalid game_id")
        target = await _replay_upload_target(
            request.app.state.http, discord_id, game_id, request.app.state.redis
        )
    return JSONResponse({
        "upload": target.get("upload") is True,
        "targetKind": target.get("targetKind") if isinstance(target.get("targetKind"), str) else None,
        "code": target.get("code") if isinstance(target.get("code"), str) else None,
        "matchId": target.get("matchId") if isinstance(target.get("matchId"), str) else None,
        "inviteCode": target.get("inviteCode") if isinstance(target.get("inviteCode"), str) else None,
    })


@app.post("/agent/replay-upload")
@app.post("/lcu/replay-upload")
async def agent_replay_upload(
    request: Request,
    session_id: str = Query(..., min_length=8, max_length=64),
    game_id: str = Query(..., min_length=1, max_length=64),
) -> JSONResponse:
    discord_id = await _authenticate_agent_http(request, session_id)
    if not re.fullmatch(r"[A-Za-z0-9_-]+", game_id):
        raise HTTPException(400, "invalid game_id")
    target = await _replay_upload_target(
        request.app.state.http, discord_id, game_id, request.app.state.redis
    )
    if target.get("upload") is not True:
        return JSONResponse({"uploaded": False, "reason": "not_yummi_match"}, status_code=409)
    content_type = (request.headers.get("content-type") or "").split(";", 1)[0].strip().lower()
    if content_type != "application/octet-stream":
        raise HTTPException(415, "application/octet-stream required")
    raw_length = request.headers.get("content-length")
    if raw_length:
        try:
            content_length = int(raw_length)
        except ValueError as exc:
            raise HTTPException(400, "invalid content-length") from exc
        if content_length <= 0 or content_length > MAX_REPLAY_UPLOAD_BYTES:
            raise HTTPException(413, "replay file too large")
    file_name = request.headers.get("x-replay-file-name", f"{game_id}.rofl")[:160]
    api_token = config.tournament_bot_internal_token()
    if not api_token:
        raise HTTPException(503, "tournament api unavailable")
    headers = {
        "content-type": "application/octet-stream",
        "x-internal-bot-token": api_token,
        "x-actor-discord-user-id": str(discord_id),
        "x-replay-game-id": game_id,
        "x-replay-file-name": file_name,
    }
    # The API enforces the size while streaming. Do not forward Content-Length
    # with an async iterator because aiohttp may otherwise conflict with chunked framing.
    url = f"{config.tournament_api_base_url()}/api/bot/lcu/replays/file-ingest"
    try:
        async with request.app.state.http.post(url, headers=headers, data=request.stream()) as res:
            if res.status >= 400:
                logger.warning(
                    "ROFL 원본 전달 실패 discord_id=%s game_id=%s target=%s status=%s detail=%s",
                    discord_id, game_id, target.get("targetKind"), res.status,
                    await upstream_error_detail(res),
                )
                raise HTTPException(res.status, "replay upstream rejected")
            raw = await res.read()
            try:
                body = json.loads(raw.decode("utf-8"))
            except Exception as exc:
                logger.warning(
                    "ROFL 원본 전달 응답 JSON 파싱 실패 discord_id=%s game_id=%s status=%s error=%s",
                    discord_id,
                    game_id,
                    res.status,
                    type(exc).__name__,
                )
                body = {}
            logger.info(
                "ROFL 원본 전달 완료 discord_id=%s game_id=%s target=%s bytes=%s",
                discord_id, game_id, target.get("targetKind"), raw_length or "chunked"
            )
            return JSONResponse({
                "uploaded": True,
                "gameId": game_id,
                "targetKind": target.get("targetKind"),
                "broadcast": body.get("broadcast") if isinstance(body, dict) else None,
                "guildMatch": body.get("guildMatch") if isinstance(body, dict) else None,
            })
    except HTTPException:
        raise
    except Exception as exc:
        logger.exception("ROFL 원본 전달 예외 discord_id=%s game_id=%s", discord_id, game_id)
        raise HTTPException(502, "replay upload failed") from exc


def _agent_rofl_analysis_headers(discord_id: int) -> dict[str, str]:
    api_token = config.tournament_bot_internal_token()
    if not api_token:
        raise HTTPException(503, "tournament api unavailable")
    return {
        "x-internal-bot-token": api_token,
        "x-actor-discord-user-id": str(discord_id),
    }


async def _proxy_agent_rofl_analysis_get(
    request: Request,
    discord_id: int,
    upstream_path: str,
) -> Response:
    url = f"{config.tournament_api_base_url()}{upstream_path}"
    try:
        async with request.app.state.http.get(
            url,
            headers=_agent_rofl_analysis_headers(discord_id),
        ) as res:
            raw = await res.read()
            content_type = res.headers.get("content-type", "application/json")
            return Response(content=raw, status_code=res.status, media_type=content_type.split(";", 1)[0])
    except HTTPException:
        raise
    except Exception as exc:
        logger.exception("ROFL 분석 조회 예외 discord_id=%s path=%s", discord_id, upstream_path)
        raise HTTPException(502, "replay analysis upstream failed") from exc


@app.post("/agent/replay-analysis")
@app.post("/lcu/replay-analysis")
async def agent_replay_analysis(
    request: Request,
    session_id: str = Query(..., min_length=8, max_length=64),
    game_id: str = Query(..., min_length=1, max_length=64),
) -> Response:
    discord_id = await _authenticate_agent_http(request, session_id)
    if not re.fullmatch(r"[A-Za-z0-9_-]+", game_id):
        raise HTTPException(400, "invalid game_id")
    content_type = (request.headers.get("content-type") or "").split(";", 1)[0].strip().lower()
    if content_type != "application/octet-stream":
        raise HTTPException(415, "application/octet-stream required")
    raw_length = request.headers.get("content-length")
    if raw_length:
        try:
            content_length = int(raw_length)
        except ValueError as exc:
            raise HTTPException(400, "invalid content-length") from exc
        if content_length <= 0 or content_length > MAX_REPLAY_UPLOAD_BYTES:
            raise HTTPException(413, "replay file too large")
    file_name = request.headers.get("x-replay-file-name", f"{game_id}.rofl")[:160]
    headers = {
        **_agent_rofl_analysis_headers(discord_id),
        "content-type": "application/octet-stream",
        "x-replay-game-id": game_id,
        "x-replay-file-name": file_name,
    }
    url = f"{config.tournament_api_base_url()}/api/bot/lcu/replays/analyze"
    try:
        async with request.app.state.http.post(url, headers=headers, data=request.stream()) as res:
            raw = await res.read()
            response_type = res.headers.get("content-type", "application/json")
            if res.status >= 400:
                logger.warning(
                    "ROFL 임시 분석 제출 실패 discord_id=%s game_id=%s status=%s",
                    discord_id,
                    game_id,
                    res.status,
                )
            return Response(
                content=raw,
                status_code=res.status,
                media_type=response_type.split(";", 1)[0],
            )
    except HTTPException:
        raise
    except Exception as exc:
        logger.exception("ROFL 임시 분석 제출 예외 discord_id=%s game_id=%s", discord_id, game_id)
        raise HTTPException(502, "replay analysis submit failed") from exc


@app.get("/agent/replay-analysis-job")
@app.get("/lcu/replay-analysis-job")
async def agent_replay_analysis_job(
    request: Request,
    session_id: str = Query(..., min_length=8, max_length=64),
    job_id: str = Query(..., min_length=8, max_length=64),
) -> Response:
    discord_id = await _authenticate_agent_http(request, session_id)
    try:
        uuid.UUID(job_id)
    except ValueError as exc:
        raise HTTPException(400, "invalid job_id") from exc
    return await _proxy_agent_rofl_analysis_get(
        request,
        discord_id,
        f"/api/bot/lcu/replays/analysis-jobs/{job_id}",
    )


@app.get("/agent/custom-games")
@app.get("/lcu/custom-games")
async def agent_custom_games(
    request: Request, session_id: str = Query(..., min_length=8, max_length=64),
) -> Response:
    discord_id = await _authenticate_agent_http(request, session_id)
    response = await _proxy_agent_rofl_analysis_get(request, discord_id, "/api/me/custom-games")
    response.headers["Cache-Control"] = "private, no-store"
    return response


@app.get("/agent/recording-context")
@app.get("/lcu/recording-context")
async def agent_recording_context(
    request: Request,
    session_id: str = Query(..., min_length=8, max_length=64),
    game_id: str = Query(..., min_length=1, max_length=64),
) -> Response:
    discord_id = await _authenticate_agent_http(request, session_id)
    if not re.fullmatch(r"[A-Za-z0-9_-]+", game_id):
        raise HTTPException(400, "invalid game_id")
    return await _proxy_agent_rofl_analysis_get(
        request,
        discord_id,
        f"/api/bot/lcu/recordings/context/{game_id}",
    )


@app.get("/agent/replay-analysis-viewer")
@app.get("/lcu/replay-analysis-viewer")
async def agent_replay_analysis_viewer(
    request: Request,
    session_id: str = Query(..., min_length=8, max_length=64),
    job_id: str = Query(..., min_length=8, max_length=64),
) -> Response:
    discord_id = await _authenticate_agent_http(request, session_id)
    try:
        uuid.UUID(job_id)
    except ValueError as exc:
        raise HTTPException(400, "invalid job_id") from exc
    return await _proxy_agent_rofl_analysis_get(
        request,
        discord_id,
        f"/api/bot/lcu/replays/analysis-jobs/{job_id}/viewer",
    )


@app.get("/auth/status")
async def auth_status(request: Request, session_id: str = Query(..., min_length=8, max_length=64)) -> JSONResponse:
    """에이전트 폴링 — pending | link_pending | ok | expired."""
    try:
        uuid.UUID(session_id)
    except ValueError as e:
        raise HTTPException(400, "invalid session_id") from e
    r: redis.Redis = request.app.state.redis
    conn: ConnectionManager = request.app.state.connections
    st = await r.get(_status_redis_key(session_id))
    if st == "expired":
        return JSONResponse({"status": "expired"})
    if st == "link_pending":
        return JSONResponse({"status": "link_pending"})
    raw = await r.get(_session_redis_key(session_id))
    if raw is None:
        return JSONResponse({"status": "pending"})
    try:
        discord_id = int(raw)
    except ValueError:
        return JSONResponse({"status": "pending"})
    if not conn.has_active_session_ws(session_id):
        return JSONResponse({"status": "pending"})
    # WS가 아직 없을 수 있음 — ws_token 검증 후 bind 시도
    trust_level = await _session_trust_level(r, discord_id, session_id)
    await _try_bind_discord(conn, r, session_id, discord_id, trust_level=trust_level)
    await _refresh_session_ttl(r, session_id)
    return JSONResponse({"status": "ok"})


# * ========================================================
# * # WebSocket (에이전트) 파트 #
# * ========================================================


async def _tournament_broadcast_worker(app: FastAPI, worker_index: int) -> None:
    queue: asyncio.Queue[tuple[int, str, dict[str, Any]]] = app.state.tournament_broadcast_queue
    while True:
        discord_id, kind, payload = await queue.get()
        started = time.monotonic()
        try:
            await _forward_tournament_broadcast_lcu(app.state.http, discord_id, kind, payload)
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception(
                "대회 중계 LCU background worker 예외 worker=%s discord_id=%s kind=%s",
                worker_index,
                discord_id,
                kind,
            )
        finally:
            queue.task_done()
            elapsed_ms = max(0, int((time.monotonic() - started) * 1000))
            if elapsed_ms >= 1_000:
                logger.warning(
                    "Tournament broadcast slow worker=%s discord_id=%s kind=%s elapsed_ms=%s queue=%s",
                    worker_index,
                    discord_id,
                    kind,
                    elapsed_ms,
                    queue.qsize(),
                )


def _enqueue_tournament_broadcast_lcu(
    app: FastAPI,
    discord_id: int,
    kind: str,
    payload: dict[str, Any],
) -> None:
    queue = getattr(app.state, "tournament_broadcast_queue", None)
    if queue is None:
        return
    try:
        queue.put_nowait((int(discord_id), kind, dict(payload)))
    except asyncio.QueueFull:
        logger.warning(
            "Tournament broadcast queue full; dropping discord_id=%s kind=%s queue=%s",
            discord_id,
            kind,
            queue.qsize(),
        )


async def _forward_tournament_broadcast_lcu(
    http: aiohttp.ClientSession,
    discord_id: int,
    kind: str,
    payload: dict[str, Any],
) -> bool:
    """Forward broadcaster LCU snapshots to the active tournament broadcast page.

    The Tournament API only accepts a reporter while an authorized broadcast page
    is actively heartbeating, so ordinary Agent traffic is ignored server-side.
    """
    if kind not in {"gameflow", "champ_select", "live_game"}:
        return False
    api_base = config.tournament_api_base_url()
    token = config.tournament_bot_internal_token()
    if not token:
        return False

    url = f"{api_base}/api/bot/tournaments/lcu-broadcast"
    headers = {
        "content-type": "application/json",
        "x-internal-bot-token": token,
        "x-actor-discord-user-id": str(discord_id),
    }
    try:
        async with http.post(
            url,
            headers=headers,
            json={"kind": kind, "data": payload},
            timeout=aiohttp.ClientTimeout(total=TOURNAMENT_BROADCAST_TIMEOUT_SEC),
        ) as res:
            if res.status >= 400:
                logger.warning(
                    "대회 중계 LCU 전달 실패 discord_id=%s kind=%s status=%s detail=%s",
                    discord_id,
                    kind,
                    res.status,
                    await upstream_error_detail(res),
                )
                return False
            try:
                body = await res.json(content_type=None)
            except Exception as exc:
                logger.warning(
                    "대회 중계 LCU 응답 JSON 파싱 실패 discord_id=%s kind=%s status=%s error=%s",
                    discord_id,
                    kind,
                    res.status,
                    type(exc).__name__,
                )
                body = None
            matched = isinstance(body, dict) and body.get("matched") is True
            if matched:
                logger.debug(
                    "대회 중계 LCU 전달 OK discord_id=%s kind=%s code=%s phase=%s",
                    discord_id,
                    kind,
                    body.get("code"),
                    body.get("phase"),
                )
            return matched
    except Exception:
        logger.exception(
            "대회 중계 LCU 전달 예외 discord_id=%s kind=%s",
            discord_id,
            kind,
        )
        return False


async def _resolve_discord_presence_match_context(
    http: aiohttp.ClientSession,
    discord_id: int,
) -> dict[str, Any]:
    """Resolve whether the Presence owner is in an active guild match from team selection onward."""
    api_base = config.tournament_api_base_url()
    token = config.tournament_bot_internal_token()
    if not token:
        return {"active": False, "status": "lookup_unavailable"}

    url = f"{api_base}/api/bot/guild-match/active-presence/{discord_id}"
    headers = {"x-internal-bot-token": token}
    try:
        async with http.get(url, headers=headers) as res:
            if res.status >= 400:
                logger.warning(
                    "Discord Presence 내전 조회 실패 discord_id=%s status=%s detail=%s",
                    discord_id,
                    res.status,
                    await upstream_error_detail(res),
                )
                return {"active": False, "status": "lookup_failed"}
            try:
                body = await res.json(content_type=None)
            except Exception as exc:
                logger.warning(
                    "Discord Presence 내전 조회 응답 JSON 파싱 실패 discord_id=%s status=%s error=%s",
                    discord_id,
                    res.status,
                    type(exc).__name__,
                )
                return {"active": False, "status": "lookup_failed"}
    except Exception:
        logger.exception("Discord Presence 내전 조회 예외 discord_id=%s", discord_id)
        return {"active": False, "status": "lookup_failed"}

    if not isinstance(body, dict) or body.get("active") is not True:
        return {"active": False, "status": "inactive"}

    invite_code = body.get("inviteCode")
    guild_id = body.get("discordGuildId")
    match_status = body.get("status")
    if (
        not isinstance(invite_code, str)
        or not invite_code.strip()
        or len(invite_code.strip()) > 64
        or not isinstance(guild_id, str)
        or not guild_id.isdigit()
        or len(guild_id) > 32
        or not isinstance(match_status, str)
        or len(match_status) > 64
    ):
        return {"active": False, "status": "invalid_response"}

    return {
        "active": True,
        "status": match_status,
        "invite_code": invite_code.strip().upper(),
        "discord_guild_id": guild_id,
    }


async def _resolve_lcu_auto_login_identity(
    http: aiohttp.ClientSession,
    *,
    puuid: str | None,
    riot_id: str | None,
) -> tuple[int, str | None, str] | None:
    """Resolve LCU identity through the internal API; ambiguous identities fail closed."""
    if not puuid and not riot_id:
        return None
    token = config.tournament_bot_internal_token()
    if not token:
        logger.warning("YUMMI_BOT_INTERNAL_TOKEN 미설정 — LCU 자동 로그인 조회 불가")
        return None
    url = f"{config.tournament_api_base_url()}/api/bot/lcu/resolve-identity"
    body: dict[str, str] = {}
    if puuid:
        body["puuid"] = puuid
    if riot_id:
        body["riotId"] = riot_id
    try:
        async with http.post(
            url,
            headers={"x-internal-bot-token": token},
            json=body,
        ) as res:
            if res.status >= 400:
                logger.warning(
                    "LCU 자동 로그인 identity 조회 실패 status=%s detail=%s",
                    res.status,
                    await upstream_error_detail(res),
                )
                return None
            try:
                payload = await res.json(content_type=None)
            except Exception as exc:
                logger.warning(
                    "LCU 자동 로그인 identity 응답 JSON 파싱 실패 error=%s",
                    type(exc).__name__,
                )
                return None
    except Exception:
        logger.exception("LCU 자동 로그인 identity 조회 예외")
        return None
    if not isinstance(payload, dict) or payload.get("status") != "resolved":
        return None
    raw_discord_id = payload.get("discordUserId")
    try:
        discord_id = int(raw_discord_id)
    except (TypeError, ValueError):
        return None
    if discord_id <= 0:
        return None
    resolved_riot_id = payload.get("riotId")
    if not isinstance(resolved_riot_id, str) or not resolved_riot_id.strip():
        resolved_riot_id = riot_id
    source = payload.get("source")
    source = source if source in {"puuid", "riot_id"} else "unknown"
    return discord_id, resolved_riot_id.strip()[:128] if isinstance(resolved_riot_id, str) else None, source


async def _claim_new_device_notice(
    r: redis.Redis, discord_id: int, session_id: str, device_key: str
) -> tuple[str, tuple[str, ...]] | None:
    """Reserve the notification once across hello, reconnect, and concurrent sessions.

    The session alias survives the short-lived fingerprint cache and keeps a
    reconnected bot from treating a known session as another new device.
    The fingerprint marker deduplicates different sessions on the same device.
    Reserve *before* handing the event to the bot: a post-DM ACK alone cannot
    prevent concurrent handlers or lost ACKs from sending duplicate DMs.
    """
    session_key = _new_device_notice_redis_key(discord_id, session_id)
    fingerprint_key = _new_device_notice_redis_key(discord_id, device_key)
    token = f"queued:{uuid.uuid4()}"
    if not await r.set(session_key, token, ex=NEW_DEVICE_NOTICE_TTL_SEC, nx=True):
        return None
    if fingerprint_key != session_key:
        if not await r.set(fingerprint_key, token, ex=NEW_DEVICE_NOTICE_TTL_SEC, nx=True):
            existing = await r.get(fingerprint_key)
            if isinstance(existing, bytes):
                existing = existing.decode("ascii", errors="ignore")
            if existing == "1":
                # A previous successful dispatch covers this session, too.
                await r.set(session_key, "1", ex=NEW_DEVICE_NOTICE_TTL_SEC)
            else:
                # The first session is only in flight and may fail; don't
                # suppress a legitimate retry from this session if it does.
                await _release_new_device_notice_claim(r, token, (session_key,))
            return None
    keys = (session_key, fingerprint_key) if session_key != fingerprint_key else (session_key,)
    return token, keys


async def _release_new_device_notice_claim(r: redis.Redis, token: str, keys: tuple[str, ...]) -> None:
    """Allow a reconnect retry if the relay could not deliver to the bot."""
    for key in keys:
        value = await r.get(key)
        if isinstance(value, bytes):
            value = value.decode("ascii", errors="ignore")
        if value == token:
            await r.delete(key)


async def _send_new_device_login_notice(
    conn: ConnectionManager,
    r: redis.Redis,
    *,
    http: aiohttp.ClientSession,
    websocket: WebSocket | None,
    discord_id: int,
    session_id: str,
    riot_id: str | None,
    source: str,
) -> None:
    device_key = await _session_device_key(r, session_id)
    # Prefer the cryptographically verified in-memory identity when the 10-minute
    # Redis session cache expired. This also covers bot reconnects (no Agent WS
    # object passed here) without creating a new device identity.
    fingerprint = (
        conn.device_fingerprint_for_ws(websocket)
        if websocket is not None else conn.device_fingerprint_for_discord(discord_id)
    )
    if (
        device_key == session_id
        and isinstance(fingerprint, str)
        and re.fullmatch(r"[0-9a-f]{64}", fingerprint)
    ):
        device_key = fingerprint
        await r.set(
            _session_device_fingerprint_redis_key(session_id),
            fingerprint,
            ex=config.relay_session_ttl_sec(),
        )
    claim = await _claim_new_device_notice(r, discord_id, session_id, device_key)
    if claim is None:
        logger.info("LCU 신규 기기 재접속 알림 생략 discord_id=%s session=%s fingerprint=%s reason=already_dispatched", discord_id, session_id[:8], device_key[:16])
        return
    ip = _trusted_proxy_client_ip(websocket) if websocket is not None else None
    try:
        geo = await _lookup_ip_geo(http, ip)
    except Exception:
        await _release_new_device_notice_claim(r, *claim)
        raise
    device_id = conn.device_id_for_ws(websocket) if websocket is not None else None
    mismatch = False
    if device_id and fingerprint:
        id_key = _device_id_fingerprint_redis_key(discord_id, device_id)
        previous = await r.get(id_key)
        if isinstance(previous, bytes):
            previous = previous.decode("ascii", errors="ignore")
        mismatch = isinstance(previous, str) and bool(previous) and previous != fingerprint
        await r.set(id_key, fingerprint)
    audit = {
        "session": session_id[:8],
        "fingerprint": fingerprint[:16] if fingerprint else None,
        "device_id": device_id[:8] if device_id else None,
        "masked_ip": _mask_ip(ip),
        "region": geo.get("region"),
        "city": geo.get("city"),
        "isp": geo.get("isp"),
        "asn": geo.get("asn"),
        "device_id_fingerprint_mismatch": mismatch,
        "reason": "first_notice_for_untrusted_fingerprint",
    }
    await append_archive_record(discord_id, "new_device_login", audit)
    logger.info(
        "LCU 신규 기기 판정 discord_id=%s session=%s fingerprint=%s ip=%s region=%s city=%s isp=%s mismatch=%s",
        discord_id, session_id[:8], (fingerprint or "-")[:16], _mask_ip(ip) or "-", geo.get("region") or "-", geo.get("city") or "-", geo.get("isp") or "-", mismatch,
    )
    try:
        accepted = await conn.send_bot_event(
            {
                "type": "new_device_login",
                "discord_id": int(discord_id),
                "riot_id": riot_id[:128] if isinstance(riot_id, str) else None,
                "os": "windows",
                "auth_source": source,
                "logged_in_at_ms": int(time.time() * 1000),
                "device_session_id": session_id,
                "device_fingerprint": device_key if device_key != session_id else None,
                "approx_region": geo.get("region"),
                "approx_city": geo.get("city"),
                "isp": geo.get("isp"),
                "asn": geo.get("asn"),
            }
        )
    except Exception:
        await _release_new_device_notice_claim(r, *claim)
        raise
    if not accepted:
        await _release_new_device_notice_claim(r, *claim)
        logger.warning("LCU 신규 기기 알림 전달 보류 discord_id=%s session=%s reason=bot_disconnected", discord_id, session_id[:8])


async def _resolve_discord_join_riot_id(
    http: aiohttp.ClientSession,
    requester_discord_id: int,
) -> tuple[str, str | None]:
    """Resolve a Discord user to the Riot ID stored in Yummi without exposing it publicly."""
    api_base = config.tournament_api_base_url()
    token = config.tournament_bot_internal_token()
    if not token:
        logger.warning("YUMMI_BOT_INTERNAL_TOKEN 미설정 — Discord 참가 요청 닉네임 조회 불가")
        return "lookup_unavailable", None

    url = f"{api_base}/api/bot/nicknames/{requester_discord_id}"
    headers = {
        "x-internal-bot-token": token,
    }
    try:
        async with http.get(url, headers=headers) as res:
            if res.status == 404:
                return "nickname_missing", None
            if res.status >= 400:
                logger.warning(
                    "Discord 참가 요청 닉네임 조회 실패 requester_discord_id=%s status=%s detail=%s",
                    requester_discord_id,
                    res.status,
                    await upstream_error_detail(res),
                )
                return "lookup_failed", None
            try:
                body = await res.json(content_type=None)
            except Exception as exc:
                logger.warning(
                    "Discord 참가 요청 닉네임 응답 JSON 파싱 실패 requester_discord_id=%s status=%s error=%s",
                    requester_discord_id,
                    res.status,
                    type(exc).__name__,
                )
                return "lookup_failed", None
    except Exception:
        logger.exception(
            "Discord 참가 요청 닉네임 조회 예외 requester_discord_id=%s",
            requester_discord_id,
        )
        return "lookup_failed", None

    riot_id = body.get("riotId") if isinstance(body, dict) else None
    if (
        not isinstance(riot_id, str)
        or not riot_id.strip()
        or len(riot_id.strip()) > 128
        or "#" not in riot_id
    ):
        return "nickname_missing", None
    return "resolved", riot_id.strip()


def _eog_log_context(payload: dict[str, Any], event_id: str | None = None) -> dict[str, Any]:
    diagnostics = payload.get("eogDiagnostics")
    if not isinstance(diagnostics, dict):
        diagnostics = {}
    participants = payload.get("participants")
    recent_match = payload.get("recentMatch")
    recent_participants = recent_match.get("participants") if isinstance(recent_match, dict) else None
    return {
        "event_id": event_id,
        "phase": payload.get("gameflowPhase"),
        "game_id": payload.get("gameId"),
        "expected_game_id": payload.get("expectedGameId"),
        "attempt": diagnostics.get("attempt"),
        "recovery_age_ms": diagnostics.get("recoveryAgeMs"),
        "eog_status": diagnostics.get("eogRequestStatus"),
        "eog_error": diagnostics.get("eogRequestError"),
        "session_status": diagnostics.get("sessionRequestStatus"),
        "recent_status": diagnostics.get("recentMatchRequestStatus"),
        "recent_error": diagnostics.get("recentMatchRequestError"),
        "recent_game_id": diagnostics.get("recentMatchGameId"),
        "participants": len(participants) if isinstance(participants, list) else 0,
        "recent_participants": len(recent_participants) if isinstance(recent_participants, list) else 0,
        "evidence": diagnostics.get("evidenceSource"),
        "usable": diagnostics.get("usableEvidence"),
        "none_reason": payload.get("eog_none_reason"),
    }


def _eog_log_json(payload: dict[str, Any], event_id: str | None = None) -> str:
    return json.dumps(
        _eog_log_context(payload, event_id),
        ensure_ascii=False,
        separators=(",", ":"),
        default=str,
    )


async def _forward_guild_match_eog(
    http: aiohttp.ClientSession,
    discord_id: int,
    payload: dict[str, Any],
    event_id: str | None = None,
) -> bool:
    api_base = config.tournament_api_base_url()
    token = config.tournament_bot_internal_token()
    if not token:
        logger.warning(
            "TOURNAMENT_BOT_INTERNAL_TOKEN 미설정 — 내전 LCU 전송 생략 discord_id=%s context=%s",
            discord_id,
            _eog_log_json(payload, event_id),
        )
        return False

    url = f"{api_base}/api/bot/guild-match/lcu-ingest"
    headers = {
        "content-type": "application/json",
        "x-internal-bot-token": token,
        "x-actor-discord-user-id": str(discord_id),
    }
    body = {"rawData": payload, "eventId": event_id}
    try:
        async with http.post(url, headers=headers, json=body) as res:
            if res.status >= 400:
                logger.warning(
                    "내전 LCU ingest 실패 discord_id=%s status=%s detail=%s context=%s",
                    discord_id,
                    res.status,
                    await upstream_error_detail(res),
                    _eog_log_json(payload, event_id),
                )
                return False
            try:
                outcome = await res.json(content_type=None)
            except Exception as exc:
                logger.warning(
                    "내전 LCU ingest 응답 JSON 파싱 실패 discord_id=%s status=%s error=%s",
                    discord_id,
                    res.status,
                    type(exc).__name__,
                )
                outcome = None
            matched = isinstance(outcome, dict) and (outcome.get("matched") is True or outcome.get("archived") is True)
            if not matched:
                reason = outcome.get("reason") if isinstance(outcome, dict) else "invalid_response"
                logger.warning(
                    "내전 LCU ingest 미매칭 — ACK 보류 discord_id=%s reason=%s outcome_match_id=%s context=%s",
                    discord_id,
                    reason,
                    outcome.get("matchId") if isinstance(outcome, dict) else None,
                    _eog_log_json(payload, event_id),
                )
                return False
            logger.info(
                "내전 LCU ingest OK discord_id=%s match_id=%s context=%s",
                discord_id,
                outcome.get("matchId") if isinstance(outcome, dict) else None,
                _eog_log_json(payload, event_id),
            )
            return True
    except Exception:
        logger.exception(
            "내전 LCU ingest 요청 실패 discord_id=%s context=%s",
            discord_id,
            _eog_log_json(payload, event_id),
        )
        return False


def _guild_match_live_ingest_matched(outcome: Any) -> bool:
    return isinstance(outcome, dict) and outcome.get("matched") is True


async def _deliver_guild_match_live(
    http: aiohttp.ClientSession,
    discord_id: int,
    payload: dict[str, Any],
    event_id: str | None = None,
    *,
    canonical_out: dict[str, Any] | None = None,
    relay_received_at_ms: int | None = None,
) -> tuple[bool | IngestFailure, bool]:
    """Return (handled, matched). A valid 2xx unmatched response is terminal/handled."""
    api_base = config.tournament_api_base_url()
    token = config.tournament_bot_internal_token()
    if not token:
        return IngestFailure(None, "internal API token not configured"), False
    url = f"{api_base}/api/bot/guild-match/lcu-live-ingest"
    headers = {
        "content-type": "application/json",
        "x-internal-bot-token": token,
        "x-actor-discord-user-id": str(discord_id),
    }
    try:
        async with http.post(
            url, headers=headers, json={"rawData": payload, "eventId": event_id,
                                        **({"relayReceivedAtMs": relay_received_at_ms}
                                           if relay_received_at_ms is not None else {})}
        ) as res:
            if not 200 <= res.status < 300:
                detail = await upstream_error_detail(res)
                logger.warning(
                    "내전 라이브 LCU ingest 실패 discord_id=%s status=%s detail=%s",
                    discord_id,
                    res.status,
                    detail,
                )
                return IngestFailure(res.status, detail, retry_after_seconds(getattr(res, "headers", None))), False
            try:
                outcome = await res.json(content_type=None)
            except Exception as exc:
                logger.warning(
                    "내전 라이브 LCU ingest 응답 JSON 파싱 실패 discord_id=%s status=%s error=%s",
                    discord_id,
                    res.status,
                    type(exc).__name__,
                )
                outcome = None
            if not isinstance(outcome, dict):
                logger.warning(
                    "내전 라이브 LCU ingest 응답 형식 오류 discord_id=%s",
                    discord_id,
                )
                return IngestFailure(None, "invalid live ingest response"), False
            if not _guild_match_live_ingest_matched(outcome):
                logger.warning(
                    "내전 라이브 LCU ingest 미매칭 terminal discord_id=%s reason=%s",
                    discord_id,
                    outcome.get("reason") or "unmatched",
                )
                return True, False
            confirmed = outcome.get("canonicalLive")
            if canonical_out is not None and isinstance(confirmed, dict):
                snapshot = confirmed.get("data")
                version = confirmed.get("version")
                game_id = confirmed.get("gameId")
                match_id = outcome.get("matchId")
                if (
                    isinstance(snapshot, dict)
                    and isinstance(game_id, str) and game_id
                    and isinstance(match_id, str) and match_id
                    and type(version) is int and version > 0
                ):
                    canonical_out.update({
                        "matchId": match_id,
                        "gameId": game_id,
                        "version": version,
                        "data": snapshot,
                    })
            logger.info(
                "내전 라이브 LCU ingest OK discord_id=%s match_id=%s overlap=%s promoted=%s",
                discord_id,
                outcome.get("matchId"),
                outcome.get("overlap"),
                outcome.get("promotedFromLive") is True,
            )
            return True, True
    except Exception as exc:
        logger.warning("내전 라이브 LCU ingest 요청 실패 discord_id=%s", discord_id)
        return IngestFailure(None, f"transport failure: {type(exc).__name__}"), False


async def _forward_guild_match_live(
    http: aiohttp.ClientSession,
    discord_id: int,
    payload: dict[str, Any],
    event_id: str | None = None,
) -> bool:
    """Compatibility helper used by tests/callers that only care about matching."""
    _, matched = await _deliver_guild_match_live(http, discord_id, payload, event_id)
    return matched


async def _forward_match_eog(
    http: aiohttp.ClientSession,
    discord_id: int,
    payload: dict[str, Any],
    event_id: str | None = None,
) -> bool | IngestFailure:
    api_base = config.tournament_api_base_url()
    token = config.tournament_bot_internal_token()
    if not token:
        logger.warning(
            "TOURNAMENT_BOT_INTERNAL_TOKEN 미설정 — LCU 종료 매치 저장 생략 discord_id=%s context=%s",
            discord_id,
            _eog_log_json(payload, event_id),
        )
        return IngestFailure(None, "internal API token not configured")

    url = f"{api_base}/api/bot/lcu/matches/eog-ingest"
    headers = {
        "content-type": "application/json",
        "x-internal-bot-token": token,
        "x-actor-discord-user-id": str(discord_id),
    }
    body = {"rawData": payload, "eventId": event_id}
    try:
        async with http.post(url, headers=headers, json=body) as res:
            if not 200 <= res.status < 300:
                detail = await upstream_error_detail(res)
                logger.warning(
                    "LCU 종료 매치 저장 실패 discord_id=%s status=%s detail=%s context=%s",
                    discord_id,
                    res.status,
                    detail,
                    _eog_log_json(payload, event_id),
                )
                return IngestFailure(res.status, detail, retry_after_seconds(getattr(res, "headers", None)))
            logger.info(
                "LCU 종료 매치 저장 OK discord_id=%s context=%s",
                discord_id,
                _eog_log_json(payload, event_id),
            )
            return True
    except Exception as exc:
        logger.warning(
            "LCU 종료 매치 저장 요청 실패 discord_id=%s context=%s",
            discord_id,
            _eog_log_json(payload, event_id),
        )
        return IngestFailure(None, f"transport failure: {type(exc).__name__}")



async def _forward_match_rofl(
    http: aiohttp.ClientSession,
    discord_id: int,
    payload: dict[str, Any],
    event_id: str | None = None,
) -> bool | IngestFailure:
    api_base = config.tournament_api_base_url()
    token = config.tournament_bot_internal_token()
    if not token:
        logger.warning(
            "TOURNAMENT_BOT_INTERNAL_TOKEN 미설정 — ROFL 저장 생략 discord_id=%s event_id=%s",
            discord_id,
            event_id,
        )
        return IngestFailure(None, "internal API token not configured")

    url = f"{api_base}/api/bot/lcu/replays/ingest"
    headers = {
        "content-type": "application/json",
        "x-internal-bot-token": token,
        "x-actor-discord-user-id": str(discord_id),
    }
    body = {"rawData": payload, "eventId": event_id}
    try:
        async with http.post(url, headers=headers, json=body) as res:
            if not 200 <= res.status < 300:
                detail = await upstream_error_detail(res)
                logger.warning(
                    "ROFL 저장 실패 discord_id=%s status=%s detail=%s game_id=%s kind=%s event_id=%s participants=%s",
                    discord_id,
                    res.status,
                    detail,
                    payload.get("gameId"),
                    payload.get("kind"),
                    event_id,
                    len(payload.get("participants")) if isinstance(payload.get("participants"), list) else None,
                )
                # During rolling deployment the legacy API rejects real non-10-player
                # rosters. Preserve and retry these until the generic archive route
                # is upgraded, instead of permanently quarantining valid evidence.
                roster = payload.get("participants") if payload.get("kind") == "summary" else payload.get("players")
                legacy_roster = (res.status == 400 and
                    ("summary requires exactly 10 participants" in detail or "movement requires exactly 10 players" in detail)
                    and isinstance(roster, list) and 1 <= len(roster) <= 32
                    and all(isinstance(row, dict) for row in roster))
                return IngestFailure(res.status, detail, retry_after_seconds(getattr(res, "headers", None)), legacy_roster)
            logger.info(
                "ROFL 저장 OK discord_id=%s game_id=%s kind=%s part=%s event_id=%s",
                discord_id,
                payload.get("gameId"),
                payload.get("kind"),
                payload.get("part"),
                event_id,
            )
            return True
    except Exception as exc:
        logger.warning(
            "ROFL 저장 요청 실패 discord_id=%s game_id=%s kind=%s event_id=%s",
            discord_id,
            payload.get("gameId"),
            payload.get("kind"),
            event_id,
        )
        return IngestFailure(None, f"transport failure: {type(exc).__name__}")

def _release_identity_fields(data: dict[str, Any]) -> dict[str, str]:
    source = data.get("release_identity_source")
    if source not in ("installed", "embedded"):
        return {}
    result = {"release_identity_source": source}
    for field in ("release_label", "release_channel", "build_id", "git_commit"):
        value = data.get(field)
        if not isinstance(value, str) or not re.fullmatch(r"[a-zA-Z0-9.+_-]{1,128}", value):
            return {}
        result[field] = value
    if result["release_channel"] not in ("stable", "beta", "dev"):
        return {}
    return result


def _reported_identity_source(data: dict[str, Any]) -> str:
    return _release_identity_fields(data).get("release_identity_source", "legacy")


def _agent_hello_info(data: dict[str, Any]) -> dict[str, Any]:
    """Legacy hello와 capability handshake를 안전한 세션 metadata로 정규화한다."""
    version = data.get("version")
    os_name = data.get("os")
    lcu_ready = data.get("lcu_ready")
    protocol_version = data.get("protocol_version", 0)
    raw_capabilities = data.get("capabilities", {})
    raw_puuid = data.get("puuid")
    raw_riot_id = data.get("riot_id")
    raw_bound_discord_id = data.get("bound_discord_id")
    puuid = (
        raw_puuid.strip()[:256]
        if isinstance(raw_puuid, str) and raw_puuid.strip()
        else None
    )
    riot_id = (
        raw_riot_id.strip()[:128]
        if isinstance(raw_riot_id, str)
        and raw_riot_id.strip()
        and "#" in raw_riot_id
        else None
    )
    bound_discord_id = (
        int(raw_bound_discord_id)
        if isinstance(raw_bound_discord_id, int)
        and not isinstance(raw_bound_discord_id, bool)
        and raw_bound_discord_id > 0
        else None
    )
    has_invalid_fields = (
        not isinstance(version, str)
        or not isinstance(os_name, str)
        or not isinstance(lcu_ready, bool)
        or isinstance(protocol_version, bool)
        or not isinstance(protocol_version, int)
        or protocol_version < 0
        or not isinstance(raw_capabilities, dict)
    )
    if has_invalid_fields:
        logger.warning("agent_hello 필드가 없거나 형식이 올바르지 않아 기본값을 사용합니다")

    capabilities: dict[str, bool] = {}
    if isinstance(raw_capabilities, dict):
        for key, value in raw_capabilities.items():
            if (
                len(capabilities) < 64
                and isinstance(key, str)
                and len(key) <= 64
                and isinstance(value, bool)
            ):
                capabilities[key] = value
            else:
                logger.warning("agent_hello의 잘못된 capability를 무시합니다")

    return {
        "version": version[:64] if isinstance(version, str) else "",
        "os": os_name[:32] if isinstance(os_name, str) else "",
        "lcu_ready": lcu_ready if isinstance(lcu_ready, bool) else False,
        "protocol_version": protocol_version
        if isinstance(protocol_version, int)
        and not isinstance(protocol_version, bool)
        and protocol_version >= 0
        else 0,
        "capabilities": capabilities,
        "puuid": puuid,
        "riot_id": riot_id,
        "bound_discord_id": bound_discord_id,
        **_release_identity_fields(data),
    }


def _server_hello(info: dict[str, Any]) -> dict[str, Any]:
    agent_protocol = info.get("protocol_version", 0)
    protocol_version = min(
        _SERVER_PROTOCOL_VERSION,
        agent_protocol if isinstance(agent_protocol, int) and agent_protocol >= 0 else 0,
    )
    advertised = info.get("capabilities")
    if not isinstance(advertised, dict):
        advertised = {}
    negotiated = {
        name: True
        for name in sorted(_SERVER_CAPABILITIES)
        if advertised.get(name) is True
    }
    return {
        "type": "server_hello",
        "protocol_version": protocol_version,
        "capabilities": negotiated,
    }


def _live_delta_state_key(discord_id: int, stream_id: str) -> str:
    return f"relay:live_delta:{int(discord_id)}:{stream_id}"


def _live_delta_api_block_key(discord_id: int, stream_id: str) -> str:
    return f"relay:live_delta_api_block:{int(discord_id)}:{stream_id}"


async def _first_live_received_at_ms(
    r: redis.Redis, discord_id: int, event_id: str | None,
    *, stream_id: str | None = None, seq: int | None = None,
) -> int:
    """Server-authored first receipt; retransmissions must not refresh stale evidence."""
    now_ms = int(time.time() * 1000)
    if event_id is None and not (stream_id and isinstance(seq, int) and seq > 0):
        return now_ms
    identity = event_id or f"{stream_id}:{seq}"
    key = f"relay:live_event_received:{int(discord_id)}:{identity}"
    if await r.set(key, str(now_ms), ex=LIVE_DELTA_STATE_TTL_SEC, nx=True):
        return now_ms
    existing = await r.get(key)
    try:
        return int(existing)
    except (TypeError, ValueError):
        return now_ms


async def _request_live_delta_resend(
    websocket: WebSocket,
    r: redis.Redis,
    discord_id: int,
    stream_id: str,
    from_seq: int,
    to_seq: int,
) -> bool:
    # API가 막혀 expected seq를 저장하지 못한 상태에서 higher seq마다 replay를
    # 요청하면 pending 전체를 반복 재전송하는 증폭 루프가 생긴다. 막힌 seq는
    # Agent의 30초 durable replay가 재시도하므로 그동안 gap request를 억제한다.
    if await r.get(_live_delta_api_block_key(discord_id, stream_id)) is not None:
        return False
    await websocket.send_json(
        {
            "type": "live_delta_resend",
            "stream_id": stream_id,
            "from_seq": from_seq,
            "to_seq": to_seq,
        }
    )
    return True


def _validated_live_delta_frame(payload: dict[str, Any]) -> dict[str, Any] | None:
    if payload.get("format") != "live-delta-v1":
        return None

    stream_id = payload.get("stream_id")
    seq = payload.get("seq")
    base_seq = payload.get("base_seq")
    kind = payload.get("kind")
    if (
        not isinstance(stream_id, str)
        or len(stream_id) > 64
        or not isinstance(seq, int)
        or isinstance(seq, bool)
        or seq <= 0
        or not isinstance(base_seq, int)
        or isinstance(base_seq, bool)
        or base_seq < 0
        or kind not in {"full", "delta"}
    ):
        raise ValueError("invalid live delta frame")
    try:
        stream_id = str(uuid.UUID(stream_id))
    except ValueError as error:
        raise ValueError("invalid live delta stream") from error

    if kind == "full":
        state = payload.get("state")
        if base_seq != 0 or not isinstance(state, dict):
            raise ValueError("invalid live delta full frame")
        return {
            "kind": kind,
            "stream_id": stream_id,
            "seq": seq,
            "base_seq": base_seq,
            "state": state,
        }

    ops = payload.get("ops")
    if (
        base_seq <= 0
        or seq != base_seq + 1
        or not isinstance(ops, list)
        or len(ops) > MAX_LIVE_DELTA_OPS
    ):
        raise ValueError("invalid live delta operation frame")
    return {
        "kind": kind,
        "stream_id": stream_id,
        "seq": seq,
        "base_seq": base_seq,
        "ops": ops,
    }


def _live_delta_path(raw: Any) -> list[str | int]:
    if not isinstance(raw, list) or len(raw) > MAX_LIVE_DELTA_PATH_DEPTH:
        raise ValueError("invalid live delta path")
    path: list[str | int] = []
    for part in raw:
        if isinstance(part, bool):
            raise ValueError("invalid live delta path segment")
        if isinstance(part, int):
            if part < 0 or part > 4096:
                raise ValueError("invalid live delta array index")
            path.append(part)
        elif isinstance(part, str):
            if not part or len(part) > 128:
                raise ValueError("invalid live delta object key")
            path.append(part)
        else:
            raise ValueError("invalid live delta path segment")
    return path


def _live_delta_parent(root: Any, path: list[str | int]) -> tuple[Any, str | int]:
    if not path:
        raise ValueError("root operation has no parent")
    current = root
    for segment in path[:-1]:
        if isinstance(segment, int):
            if not isinstance(current, list) or segment >= len(current):
                raise ValueError("invalid live delta array path")
            current = current[segment]
        else:
            if not isinstance(current, dict) or segment not in current:
                raise ValueError("invalid live delta object path")
            current = current[segment]
    return current, path[-1]


def _live_delta_target(root: Any, path: list[str | int]) -> Any:
    current = root
    for segment in path:
        if isinstance(segment, int):
            if not isinstance(current, list) or segment >= len(current):
                raise ValueError("invalid live delta array target")
            current = current[segment]
        else:
            if not isinstance(current, dict) or segment not in current:
                raise ValueError("invalid live delta object target")
            current = current[segment]
    return current


def _live_item_index(value: Any, *, maximum: int, label: str) -> int:
    if not isinstance(value, int) or isinstance(value, bool) or value < 0 or value > maximum:
        raise ValueError(f"invalid live item {label}")
    return value


def _live_item_slots(root: Any, participant_index: int) -> list[Any]:
    if not isinstance(root, dict):
        raise ValueError("invalid live item root")
    participants = root.get("participants")
    if not isinstance(participants, list) or participant_index >= len(participants):
        raise ValueError("invalid live item participant")
    participant = participants[participant_index]
    if not isinstance(participant, dict):
        raise ValueError("invalid live item participant state")
    items = participant.get("items")
    if not isinstance(items, list) or len(items) != 7:
        raise ValueError("invalid live item slot state")
    return items


def _apply_live_item_op(root: Any, raw_op: list[Any]) -> bool:
    kind = raw_op[0] if raw_op else None
    if kind not in {"ia", "ic", "is", "ir"}:
        return False

    if kind == "ia":
        if len(raw_op) != 6:
            raise ValueError("invalid live item add")
        participant_index = _live_item_index(raw_op[1], maximum=9, label="participant")
        slot = _live_item_index(raw_op[2], maximum=6, label="slot")
        item_id, name, count = raw_op[3], raw_op[4], raw_op[5]
        if (
            not isinstance(item_id, int)
            or isinstance(item_id, bool)
            or item_id <= 0
            or item_id > 1_000_000
            or not isinstance(name, str)
            or len(name) > 256
            or not isinstance(count, int)
            or isinstance(count, bool)
            or count <= 0
            or count > 999
        ):
            raise ValueError("invalid live item add payload")
        items = _live_item_slots(root, participant_index)
        items[slot] = {"id": item_id, "name": name, "count": count}
        return True

    if kind == "ic":
        if len(raw_op) != 4:
            raise ValueError("invalid live item count")
        participant_index = _live_item_index(raw_op[1], maximum=9, label="participant")
        slot = _live_item_index(raw_op[2], maximum=6, label="slot")
        delta = raw_op[3]
        if (
            not isinstance(delta, int)
            or isinstance(delta, bool)
            or delta == 0
            or abs(delta) > 999
        ):
            raise ValueError("invalid live item count delta")
        items = _live_item_slots(root, participant_index)
        item = items[slot]
        if not isinstance(item, dict):
            raise ValueError("live item count target is empty")
        count = item.get("count")
        if not isinstance(count, int) or isinstance(count, bool):
            raise ValueError("invalid live item count state")
        next_count = count + delta
        if next_count <= 0 or next_count > 999:
            raise ValueError("invalid live item resulting count")
        item["count"] = next_count
        return True

    if kind == "is":
        if len(raw_op) != 4:
            raise ValueError("invalid live item swap")
        participant_index = _live_item_index(raw_op[1], maximum=9, label="participant")
        left = _live_item_index(raw_op[2], maximum=6, label="slot")
        right = _live_item_index(raw_op[3], maximum=6, label="slot")
        if left == right:
            raise ValueError("live item swap slots must differ")
        items = _live_item_slots(root, participant_index)
        items[left], items[right] = items[right], items[left]
        return True

    if len(raw_op) != 3:
        raise ValueError("invalid live item remove")
    participant_index = _live_item_index(raw_op[1], maximum=9, label="participant")
    slot = _live_item_index(raw_op[2], maximum=6, label="slot")
    items = _live_item_slots(root, participant_index)
    items[slot] = None
    return True


def _apply_live_delta_ops(base: dict[str, Any], ops: list[Any]) -> dict[str, Any]:
    root: Any = json.loads(json.dumps(base))
    for raw_op in ops:
        if not isinstance(raw_op, list) or len(raw_op) < 2:
            raise ValueError("invalid live delta op")
        kind = raw_op[0]

        if _apply_live_item_op(root, raw_op):
            continue

        path = _live_delta_path(raw_op[1])
        if kind == "s":
            if len(raw_op) != 3:
                raise ValueError("invalid live delta set")
            value = json.loads(json.dumps(raw_op[2]))
            if not path:
                if not isinstance(value, dict):
                    raise ValueError("live root state must stay an object")
                root = value
                continue
            parent, key = _live_delta_parent(root, path)
            if isinstance(key, int):
                if not isinstance(parent, list) or key >= len(parent):
                    raise ValueError("invalid live delta set index")
                parent[key] = value
            else:
                if not isinstance(parent, dict):
                    raise ValueError("invalid live delta set object")
                parent[key] = value
            continue

        if kind == "d":
            if len(raw_op) != 2 or not path:
                raise ValueError("invalid live delta delete")
            parent, key = _live_delta_parent(root, path)
            if isinstance(key, int):
                if not isinstance(parent, list) or key >= len(parent):
                    raise ValueError("invalid live delta delete index")
                del parent[key]
            else:
                if not isinstance(parent, dict) or key not in parent:
                    raise ValueError("invalid live delta delete key")
                del parent[key]
            continue

        if kind == "a":
            if len(raw_op) != 3 or not isinstance(raw_op[2], list):
                raise ValueError("invalid live delta append")
            target = _live_delta_target(root, path)
            if not isinstance(target, list):
                raise ValueError("invalid live delta append target")
            target.extend(json.loads(json.dumps(raw_op[2])))
            continue

        if kind == "t":
            if (
                len(raw_op) != 3
                or not isinstance(raw_op[2], int)
                or isinstance(raw_op[2], bool)
                or raw_op[2] < 0
            ):
                raise ValueError("invalid live delta truncate")
            target = _live_delta_target(root, path)
            if not isinstance(target, list) or raw_op[2] > len(target):
                raise ValueError("invalid live delta truncate target")
            del target[raw_op[2]:]
            continue

        raise ValueError("unknown live delta operation")

    if not isinstance(root, dict):
        raise ValueError("live delta result must be an object")
    return root


async def _load_live_delta_state(
    r: redis.Redis,
    discord_id: int,
    stream_id: str,
) -> tuple[int, dict[str, Any]] | None:
    raw = await r.get(_live_delta_state_key(discord_id, stream_id))
    if raw is None:
        return None
    try:
        decoded = json.loads(raw)
    except (TypeError, json.JSONDecodeError):
        return None
    if not isinstance(decoded, dict):
        return None
    seq = decoded.get("seq")
    state = decoded.get("state")
    if (
        not isinstance(seq, int)
        or isinstance(seq, bool)
        or seq <= 0
        or not isinstance(state, dict)
    ):
        return None
    return seq, state


async def _commit_live_delta_state(
    r: redis.Redis,
    discord_id: int,
    stream_id: str,
    seq: int,
    state: dict[str, Any],
) -> None:
    await r.set(
        _live_delta_state_key(discord_id, stream_id),
        json.dumps({"seq": seq, "state": state}, separators=(",", ":")),
        ex=LIVE_DELTA_STATE_TTL_SEC,
    )


async def _prepare_live_game_frame(
    r: redis.Redis,
    discord_id: int,
    payload: dict[str, Any],
) -> dict[str, Any]:
    frame = _validated_live_delta_frame(payload)
    if frame is None:
        return {"status": "ready", "state": payload, "legacy": True}

    stream_id = frame["stream_id"]
    seq = frame["seq"]
    stored = await _load_live_delta_state(r, discord_id, stream_id)

    if frame["kind"] == "full":
        if stored is not None and seq <= stored[0]:
            return {
                "status": "duplicate",
                "stream_id": stream_id,
                "seq": seq,
            }
        return {
            "status": "ready",
            "state": frame["state"],
            "stream_id": stream_id,
            "seq": seq,
            "legacy": False,
        }

    if stored is None:
        if seq <= 1024:
            return {
                "status": "gap",
                "stream_id": stream_id,
                "from_seq": 1,
                "to_seq": seq,
            }
        return {
            "status": "resync",
            "stream_id": stream_id,
            "seq": seq,
        }

    current_seq, current_state = stored
    if seq <= current_seq:
        return {
            "status": "duplicate",
            "stream_id": stream_id,
            "seq": seq,
        }

    expected_seq = current_seq + 1
    if frame["base_seq"] != current_seq or seq != expected_seq:
        return {
            "status": "gap",
            "stream_id": stream_id,
            "from_seq": expected_seq,
            "to_seq": seq,
        }

    state = _apply_live_delta_ops(current_state, frame["ops"])
    return {
        "status": "ready",
        "state": state,
        "stream_id": stream_id,
        "seq": seq,
        "legacy": False,
    }


async def _ack_agent_event(websocket: WebSocket, event_id: str | None) -> None:
    if event_id is not None:
        await websocket.send_json({"type": "event_ack", "event_id": event_id})


def _relay_event_id(data: dict[str, Any]) -> str | None:
    raw = data.get("event_id")
    if not isinstance(raw, str) or len(raw) > 64:
        return None
    try:
        return str(uuid.UUID(raw))
    except ValueError:
        return None


def _agent_error_report(data: dict[str, Any]) -> dict[str, Any] | None:
    report_id = data.get("report_id")
    occurred_at_ms = data.get("occurred_at_ms")
    component = data.get("component")
    code = data.get("code")
    summary = data.get("summary")
    metadata_limits = {
        "app_version": 64,
        "release_label": 128,
        "release_channel": 32,
        "build_id": 128,
        "git_commit": 128,
    }
    if (
        not isinstance(report_id, str)
        or not isinstance(occurred_at_ms, int)
        or isinstance(occurred_at_ms, bool)
        or occurred_at_ms <= 0
        or component not in _AGENT_ERROR_COMPONENTS
        or code not in _AGENT_ERROR_CODES
        or not isinstance(summary, str)
        or not summary.strip()
        or len(summary) > 512
    ):
        return None
    try:
        report_id = str(uuid.UUID(report_id))
    except ValueError:
        return None

    metadata: dict[str, str] = {}
    for field, limit in metadata_limits.items():
        value = data.get(field)
        if (
            not isinstance(value, str)
            or not value
            or len(value) > limit
            or not value.isascii()
            or not all(character.isalnum() or character in ".+-_" for character in value)
        ):
            return None
        metadata[field] = value

    return {
        "report_id": report_id,
        "occurred_at_ms": occurred_at_ms,
        "component": component,
        "code": code,
        "summary": redact_log_text(" ".join(summary.split())),
        **metadata,
        "release_identity_source": _reported_identity_source(data),
    }


def _agent_diagnostic_report(data: dict[str, Any]) -> dict[str, Any] | None:
    report_id = data.get("report_id")
    occurred_at_ms = data.get("occurred_at_ms")
    category = data.get("category")
    code = data.get("code")
    detail = data.get("detail")
    if (
        not isinstance(report_id, str)
        or not isinstance(occurred_at_ms, int)
        or isinstance(occurred_at_ms, bool)
        or occurred_at_ms <= 0
        or category not in _AGENT_DIAGNOSTIC_CATEGORIES
        or not isinstance(code, str)
        or not re.fullmatch(r"[a-z0-9_.-]{1,64}", code)
        or not isinstance(detail, str)
        or not detail.strip()
        or len(detail) > 512
    ):
        return None
    try:
        report_id = str(uuid.UUID(report_id))
    except ValueError:
        return None
    metadata = {}
    for field, limit in {
        "app_version": 64,
        "release_label": 128,
        "release_channel": 32,
        "build_id": 128,
        "git_commit": 128,
    }.items():
        value = data.get(field)
        if not isinstance(value, str) or not value or len(value) > limit or not value.isascii():
            return None
        metadata[field] = value
    return {
        "report_id": report_id,
        "occurred_at_ms": occurred_at_ms,
        "category": category,
        "code": code,
        "detail": redact_log_text(" ".join(detail.split())),
        **metadata,
        "release_identity_source": _reported_identity_source(data),
    }


async def _remember_agent_diagnostic(
    r: redis.Redis,
    discord_id: int,
    report: dict[str, Any],
) -> None:
    key = _agent_diagnostics_redis_key(discord_id)
    if not should_record_diagnostic(discord_id, report):
        return
    encoded = json.dumps(report, ensure_ascii=False, separators=(",", ":"))
    await append_archive_record(discord_id, "diagnostic", report, occurred_at_ms=report.get("occurred_at_ms"))
    if not hasattr(r, "lpush"):
        return
    pipe = r.pipeline()
    pipe.lpush(key, encoded)
    pipe.ltrim(key, 0, _AGENT_DIAGNOSTIC_MAX_ENTRIES - 1)
    pipe.expire(key, _AGENT_DIAGNOSTIC_TTL_SEC)
    await pipe.execute()


def _agent_log_chunk(data: dict[str, Any]) -> dict[str, Any] | None:
    batch_id = data.get("batch_id")
    occurred_at_ms = data.get("occurred_at_ms")
    source = data.get("source")
    chunk_index = data.get("chunk_index")
    chunk_count = data.get("chunk_count")
    content = data.get("content")
    if (
        not isinstance(batch_id, str)
        or not isinstance(occurred_at_ms, int)
        or isinstance(occurred_at_ms, bool)
        or occurred_at_ms <= 0
        or source not in _AGENT_LOG_SOURCES
        or not isinstance(chunk_index, int)
        or isinstance(chunk_index, bool)
        or not isinstance(chunk_count, int)
        or isinstance(chunk_count, bool)
        or chunk_count <= 0
        or chunk_count > _AGENT_LOG_MAX_CHUNKS
        or chunk_index < 0
        or chunk_index >= chunk_count
        or not isinstance(content, str)
        or not content
        or len(content.encode("utf-8")) > _AGENT_LOG_MAX_CONTENT_BYTES
    ):
        return None
    try:
        batch_id = str(uuid.UUID(batch_id))
    except ValueError:
        return None
    metadata = {}
    for field, limit in {
        "app_version": 64,
        "release_label": 128,
        "release_channel": 32,
        "build_id": 128,
        "git_commit": 128,
    }.items():
        value = data.get(field)
        if not isinstance(value, str) or not value or len(value) > limit or not value.isascii():
            return None
        metadata[field] = value
    return {
        "batch_id": batch_id,
        "occurred_at_ms": occurred_at_ms,
        "source": source,
        "chunk_index": chunk_index,
        "chunk_count": chunk_count,
        "content": redact_log_text(content),
        **metadata,
        "release_identity_source": _reported_identity_source(data),
    }


# Older entries are plain JSON. New entries are losslessly compressed, with
# an ASCII prefix so Redis clients using decode_responses=True remain compatible.
_AGENT_LOG_COMPRESSED_PREFIX = "z:"
_AGENT_LOG_DECOMPRESS_LIMIT = 64 * 1024


def _encode_agent_log_entry(encoded: str) -> str:
    compressed = _AGENT_LOG_COMPRESSED_PREFIX + base64.b64encode(
        zlib.compress(encoded.encode("utf-8"), level=3)
    ).decode("ascii")
    return compressed if len(compressed) < len(encoded) else encoded


def _decode_agent_log_entry(raw: str | bytes) -> dict[str, Any] | None:
    try:
        if isinstance(raw, bytes):
            raw = raw.decode("utf-8")
        if raw.startswith(_AGENT_LOG_COMPRESSED_PREFIX):
            packed = base64.b64decode(raw[len(_AGENT_LOG_COMPRESSED_PREFIX):], validate=True)
            decoder = zlib.decompressobj()
            output = decoder.decompress(packed, _AGENT_LOG_DECOMPRESS_LIMIT + 1)
            if len(output) > _AGENT_LOG_DECOMPRESS_LIMIT or not decoder.eof:
                return None
            raw = output.decode("utf-8")
        obj = json.loads(raw)
        return obj if isinstance(obj, dict) else None
    except (ValueError, TypeError, UnicodeDecodeError, zlib.error, binascii.Error):
        return None


async def _remember_agent_log_chunk(
    r: redis.Redis,
    discord_id: int,
    chunk: dict[str, Any],
) -> None:
    key = _agent_logs_redis_key(discord_id)
    encoded = json.dumps(chunk, ensure_ascii=False, separators=(",", ":"))
    await append_archive_record(discord_id, "log_chunk", chunk, occurred_at_ms=chunk.get("occurred_at_ms"))
    if not hasattr(r, "lpush"):
        return
    pipe = r.pipeline()
    pipe.lpush(key, _encode_agent_log_entry(encoded))
    pipe.ltrim(key, 0, _AGENT_LOG_MAX_ENTRIES - 1)
    pipe.expire(key, _AGENT_LOG_TTL_SEC)
    await pipe.execute()


_AGENT_UPDATE_STAGES = frozenset({
    "update_check",
    "update_available",
    "blocked",
    "download_start",
    "download_success",
    "install_start",
    "install_success",
    "failure",
})


def _agent_update_report(data: dict[str, Any]) -> dict[str, Any] | None:
    report_id = data.get("report_id")
    occurred_at_ms = data.get("occurred_at_ms")
    stage = data.get("stage")
    detail = data.get("detail")
    target_version = data.get("target_version")
    if (
        not isinstance(report_id, str)
        or not isinstance(occurred_at_ms, int)
        or isinstance(occurred_at_ms, bool)
        or occurred_at_ms <= 0
        or stage not in _AGENT_UPDATE_STAGES
        or not isinstance(detail, str)
        or not detail.strip()
        or len(detail) > 512
        or (target_version is not None and (not isinstance(target_version, str) or len(target_version) > 64))
    ):
        return None
    try:
        report_id = str(uuid.UUID(report_id))
    except ValueError:
        return None
    metadata = {}
    for field, limit in {
        "app_version": 64, "release_label": 128, "release_channel": 32,
        "build_id": 128, "git_commit": 128,
    }.items():
        value = data.get(field)
        if not isinstance(value, str) or not value or len(value) > limit or not value.isascii():
            return None
        metadata[field] = value
    return {
        "report_id": report_id,
        "occurred_at_ms": occurred_at_ms,
        "stage": stage,
        "detail": redact_log_text(" ".join(detail.split())),
        "target_version": target_version,
        **metadata,
        "release_identity_source": _reported_identity_source(data),
    }


def _verify_device_proof_payload(
    challenge: dict[str, str],
    data: dict[str, Any],
    *,
    session_id: str,
    connection_id: str,
) -> tuple[str, str] | None:
    challenge_id = data.get("challenge_id")
    device_id = data.get("device_id")
    public_key_b64 = data.get("device_public_key")
    signature_b64 = data.get("signature")
    if (
        not isinstance(challenge_id, str)
        or challenge_id != challenge.get("challenge_id")
        or not isinstance(device_id, str)
        or device_id != challenge.get("device_id")
        or not isinstance(public_key_b64, str)
        or public_key_b64 != challenge.get("public_key")
        or not isinstance(signature_b64, str)
    ):
        return None
    try:
        uuid.UUID(device_id)
        public_key = base64.b64decode(public_key_b64, validate=True)
        signature = base64.b64decode(signature_b64, validate=True)
    except (ValueError, TypeError, binascii.Error):
        return None
    if len(public_key) != 32 or len(signature) != 64:
        return None
    nonce = challenge.get("nonce")
    issued_at_ms = challenge.get("issued_at_ms")
    if not isinstance(nonce, str) or not isinstance(issued_at_ms, str):
        return None
    try:
        challenge_age_ms = int(time.time() * 1000) - int(issued_at_ms)
    except ValueError:
        return None
    if challenge_age_ms < -5_000 or challenge_age_ms > 30_000:
        return None
    message = (
        "yummi-device-proof-v1\0"
        f"{challenge_id}\0{nonce}\0{session_id}\0{connection_id}\0"
        f"{device_id}\0{public_key_b64}"
    ).encode("utf-8")
    try:
        Ed25519PublicKey.from_public_bytes(public_key).verify(signature, message)
    except (InvalidSignature, ValueError):
        return None
    return hashlib.sha256(public_key).hexdigest(), device_id


def _should_accept_agent_error(discord_id: int, report: dict[str, Any]) -> bool:
    now = time.monotonic()
    fingerprint = "|".join((
        report["component"],
        report["code"],
        report["summary"],
        report["release_label"],
    ))
    recent_cutoff = now - _AGENT_ERROR_DUPLICATE_COOLDOWN_SEC
    for key, seen_at in list(_agent_error_recent.items()):
        if seen_at < recent_cutoff:
            _agent_error_recent.pop(key, None)
    seen_at = _agent_error_recent.get(fingerprint)
    if seen_at is not None and seen_at >= recent_cutoff:
        return False
    last_by_user = _agent_error_last_by_discord.get(discord_id)
    if last_by_user is not None and now - last_by_user < _AGENT_ERROR_MIN_INTERVAL_SEC:
        return False
    _agent_error_last_by_discord[discord_id] = now
    _agent_error_recent[fingerprint] = now
    return True


async def _queue_spectator_watch_alert(r, conn, uid, payload, event_id=None):
    stage = payload.get("stage")
    if stage not in {"live_game", "champ_select", "gameflow"}:
        stage = "unknown"
    reason = payload.get("reason")
    if reason not in {"empty_response", "watch_unavailable", "legacy_unverified"}:
        reason = "legacy_unverified"
    version = payload.get("agent_version")
    version = version[:64] if isinstance(version, str) else "unknown"
    return await alert_failure(
        r, conn, uid, "spectator_watch_unknown", event_id, {},
        IngestFailure(None, f"stage={stage}; reason={reason}; agent_version={version}; /lol-gameflow/v1/watch"),
        quarantined=False,
    )


async def _handle_agent_message(
    websocket: WebSocket,
    conn: ConnectionManager,
    msg: str,
) -> None:
    try:
        data = json.loads(msg)
    except (json.JSONDecodeError, RecursionError, ValueError):
        return
    if not isinstance(data, dict):
        return

    msg_type = data.get("type")
    if not isinstance(msg_type, str):
        return
    # Anonymous aggregate reminder events never enter account audit/history.
    if msg_type == "login_reminder_stat":
        if not conn.device_fingerprint_for_ws(websocket):
            return
        event = login_reminder_stats.validated_event(data)
        if event is not None:
            try:
                await login_reminder_stats.record(websocket.app.state.redis, event)
            except Exception:
                logger.warning("login reminder stats unavailable", exc_info=True)
                return
            await _ack_agent_event(websocket, event[0])
        return
    if msg_type == "runtime_config_request":
        if not conn.device_fingerprint_for_ws(websocket):
            return
        info = conn.agent_info_for_ws(websocket) or {}
        if info.get("capabilities", {}).get("runtime_config_v1") is not True:
            return
        try:
            revision, document = await runtime_config.read(websocket.app.state.redis)
            response = runtime_config.effective(revision, document, info.get("release_channel"), conn.discord_id_for_ws(websocket))
            # Older v1 Agents reject unknown fields, so negotiate extensions.
            if info.get("capabilities", {}).get("runtime_update_policy_v1") is not True:
                for key in runtime_config.UPDATE_POLICY_KEYS:
                    response["settings"].pop(key, None)
        except Exception:
            logger.warning("runtime config unavailable", exc_info=True)
            return
        await websocket.send_json(response)
        return
    observed_discord_id = conn.discord_id_for_ws(websocket)
    if observed_discord_id is not None:
        await observe_agent_event(
            websocket.app.state.redis,
            observed_discord_id,
            msg_type,
            message_bytes=len(msg.encode("utf-8")),
            session_id=conn.ws_session_id(websocket),
            connection_id=conn.ws_connection_id(websocket),
        )
    if msg_type == "device_proof":
        challenge = conn.device_challenge_for_ws(websocket)
        session_id = conn.ws_session_id(websocket)
        connection_id = conn.ws_connection_id(websocket)
        if challenge is None or not session_id or not connection_id:
            await websocket.close(code=1008)
            return
        verified = _verify_device_proof_payload(
            challenge,
            data,
            session_id=session_id,
            connection_id=connection_id,
        )
        if verified is None:
            logger.warning(
                "기기 challenge 서명 검증 실패 session=%s connection_id=%s",
                session_id[:8],
                connection_id,
            )
            await websocket.close(code=1008)
            return
        fingerprint, device_id = verified
        conn.mark_device_verified(
            websocket, fingerprint=fingerprint, device_id=device_id
        )
        r: redis.Redis = websocket.app.state.redis
        await r.set(
            _session_device_fingerprint_redis_key(session_id),
            fingerprint,
            ex=config.relay_session_ttl_sec(),
        )
        raw_discord_id = await r.get(_session_redis_key(session_id))
        if raw_discord_id is None:
            restored_discord_id = await _restore_session_from_refresh(
                conn, r, session_id, fingerprint
            )
            if restored_discord_id is not None:
                raw_discord_id = str(restored_discord_id)
        if raw_discord_id is not None:
            try:
                saved_discord_id = int(raw_discord_id)
            except (TypeError, ValueError):
                saved_discord_id = 0
            if saved_discord_id > 0:
                legacy_notice_key = _new_device_notice_redis_key(
                    saved_discord_id, session_id
                )
                fingerprint_notice_key = _new_device_notice_redis_key(
                    saved_discord_id, fingerprint
                )
                if await r.exists(legacy_notice_key) and not await r.exists(
                    fingerprint_notice_key
                ):
                    await r.set(
                        fingerprint_notice_key, "1", ex=30 * 24 * 60 * 60
                    )
                trust_level = await _session_trust_level(
                    r, saved_discord_id, session_id
                )
                await _try_bind_discord(
                    conn,
                    r,
                    session_id,
                    saved_discord_id,
                    trust_level=trust_level,
                )
                if conn.ws_session_id(websocket) is None:
                    return
        logger.info(
            "기기 challenge 검증 완료 session=%s fingerprint=%s",
            session_id[:8],
            fingerprint[:16],
        )
        info = conn.agent_info_for_ws(websocket)
        if info is not None:
            replay = {"type": "agent_hello", **info}
            await _handle_agent_message(
                websocket, conn, json.dumps(replay, separators=(",", ":"))
            )
        return
    if msg_type == "spectator_watch_unknown":
        discord_id = conn.discord_id_for_ws(websocket)
        payload = data.get("data")
        if discord_id is None or not isinstance(payload, dict):
            return
        event_id = _relay_event_id(data)
        if await _queue_spectator_watch_alert(websocket.app.state.redis, conn, discord_id, payload, event_id):
            await _ack_agent_event(websocket, event_id)
        return

    if msg_type in _LCU_DATA_MESSAGE_TYPES - {"match_rofl", "live_game_update"}:
        payload = data.get("payload", data.get("data"))
        if isinstance(payload, dict):
            replay = _is_replay_live_game(payload)
            unknown = msg_type == "champ_select_update" and _is_unverified_live_spectator(payload)
            if replay or unknown:
                if unknown and not replay:
                    uid = conn.discord_id_for_ws(websocket)
                    if uid is not None:
                        await _queue_spectator_watch_alert(websocket.app.state.redis, conn, uid, {"stage": "champ_select"})
                await _ack_agent_event(websocket, _relay_event_id(data))
                return

    if msg_type in _LCU_DATA_MESSAGE_TYPES:
        discord_id = conn.discord_id_for_ws(websocket)
        payload = data.get("payload", data.get("data"))
        if (
            discord_id is not None
            and isinstance(payload, dict)
            and (msg_type != "participant_status_update" or payload.get("lcu_ready") is True)
        ):
            await _remember_recent_lcu_data(websocket.app.state.redis, discord_id)

    if msg_type == "agent_diagnostic_report":
        discord_id = conn.discord_id_for_ws(websocket)
        report = _agent_diagnostic_report(data)
        if discord_id is None or report is None:
            return
        r = websocket.app.state.redis
        await _remember_agent_diagnostic(r, discord_id, report)
        await remember_agent_state(
            r, discord_id,
            last_seen_at_ms=report["occurred_at_ms"],
            last_diagnostic_at_ms=report["occurred_at_ms"],
            last_diagnostic_category=report["category"],
            last_diagnostic_code=report["code"],
            agent_version=report["app_version"],
            release_label=report["release_label"],
            release_channel=report["release_channel"],
            release_identity_source=report["release_identity_source"],
            build_id=report["build_id"],
            git_commit=report["git_commit"],
        )
        await append_agent_history(
            r, discord_id, "diagnostic", occurred_at_ms=report["occurred_at_ms"],
            category=report["category"], code=report["code"],
            app_version=report["app_version"], release_label=report["release_label"],
            release_channel=report["release_channel"],
            release_identity_source=report["release_identity_source"], build_id=report["build_id"],
            git_commit=report["git_commit"], detail=report["detail"],
        )
        if report["category"] in {"relay", "relay_network"}:
            code = str(report["code"] or "relay_diagnostic")
            detail_lower = str(report.get("detail") or "").lower()
            if code in {"connection_error", "hard_revive", "force_reconnect", "activity_timeout"}:
                await _increment_agent_failure(websocket.app.state.redis, discord_id, code)
            if "11001" in detail_lower or "dns" in detail_lower and "error" in detail_lower:
                await _increment_agent_failure(websocket.app.state.redis, discord_id, "dns_failure")
            if "10060" in detail_lower:
                await _increment_agent_failure(websocket.app.state.redis, discord_id, "connect_timeout_10060")
            if "10054" in detail_lower:
                await _increment_agent_failure(websocket.app.state.redis, discord_id, "connection_reset_10054")
            if "pong_timeout" in detail_lower:
                await _increment_agent_failure(websocket.app.state.redis, discord_id, "pong_timeout")
        logger.info(
            "Agent diagnostic discord_id=%s category=%s code=%s version=%s release=%s "
            "channel=%s build=%s commit=%s report_id=%s occurred_at_ms=%s detail=%s",
            discord_id,
            report["category"],
            report["code"],
            report["app_version"],
            report["release_label"],
            report["release_channel"],
            report["build_id"],
            report["git_commit"],
            report["report_id"],
            report["occurred_at_ms"],
            report["detail"],
        )
        return

    if msg_type == "agent_log_chunk":
        discord_id = conn.discord_id_for_ws(websocket)
        chunk = _agent_log_chunk(data)
        if discord_id is None or chunk is None:
            return
        r = websocket.app.state.redis
        await _remember_agent_log_chunk(r, discord_id, chunk)
        await remember_agent_state(
            r, discord_id,
            last_seen_at_ms=chunk["occurred_at_ms"],
            last_log_at_ms=chunk["occurred_at_ms"],
            last_log_source=chunk["source"],
            agent_version=chunk["app_version"],
            release_label=chunk["release_label"],
            release_channel=chunk["release_channel"],
            release_identity_source=chunk["release_identity_source"],
            build_id=chunk["build_id"],
            git_commit=chunk["git_commit"],
        )
        # agent_log_chunk is already counted at the common wire ingress.
        logger.info(
            "Agent log chunk discord_id=%s source=%s batch_id=%s chunk=%s/%s version=%s build=%s commit=%s bytes=%s",
            discord_id,
            chunk["source"],
            chunk["batch_id"],
            chunk["chunk_index"] + 1,
            chunk["chunk_count"],
            chunk["app_version"],
            chunk["build_id"],
            chunk["git_commit"],
            len(chunk["content"].encode("utf-8")),
        )
        return

    if msg_type == "agent_update_report":
        discord_id = conn.discord_id_for_ws(websocket)
        report = _agent_update_report(data)
        if discord_id is None or report is None:
            return
        r = websocket.app.state.redis
        await _remember_agent_diagnostic(
            r, discord_id,
            {
                "report_id": str(report.get("report_id") or uuid.uuid4()),
                "occurred_at_ms": report["occurred_at_ms"],
                "category": "updater",
                "code": str(report["stage"]),
                "detail": report["detail"],
                "app_version": report["app_version"],
                "release_label": report["release_label"],
                "release_channel": report["release_channel"],
                "release_identity_source": report["release_identity_source"],
                "build_id": report["build_id"],
                "git_commit": report["git_commit"],
            },
        )
        await remember_agent_state(
            r, discord_id,
            last_seen_at_ms=report["occurred_at_ms"],
            last_update_at_ms=report["occurred_at_ms"],
            last_update_stage=report["stage"],
            agent_version=report["app_version"],
            release_label=report["release_label"], release_channel=report["release_channel"],
            release_identity_source=report["release_identity_source"],
            build_id=report["build_id"], git_commit=report["git_commit"],
            target_version=report["target_version"] or "",
        )
        await append_agent_history(
            r, discord_id, "update", occurred_at_ms=report["occurred_at_ms"],
            stage=report["stage"], app_version=report["app_version"],
            target_version=report["target_version"] or "", release_label=report["release_label"],
            release_channel=report["release_channel"],
            release_identity_source=report["release_identity_source"], build_id=report["build_id"],
            git_commit=report["git_commit"], detail=report["detail"],
        )
        logger.info(
            "Agent update diagnostic discord_id=%s stage=%s version=%s target=%s release=%s channel=%s build=%s commit=%s occurred_at_ms=%s detail=%s",
            discord_id, report["stage"], report["app_version"], report["target_version"] or "-",
            report["release_label"], report["release_channel"], report["build_id"],
            report["git_commit"], report["occurred_at_ms"], report["detail"],
        )
        return

    if msg_type == "agent_error_report":
        discord_id = conn.discord_id_for_ws(websocket)
        report = _agent_error_report(data)
        if discord_id is None or report is None:
            return
        if not _should_accept_agent_error(discord_id, report):
            return
        r = websocket.app.state.redis
        await _remember_agent_diagnostic(
            r, discord_id,
            {
                "report_id": report["report_id"],
                "occurred_at_ms": report["occurred_at_ms"],
                "category": "unexpected_error",
                "code": report["code"],
                "detail": report["summary"],
                "app_version": report["app_version"],
                "release_label": report["release_label"],
                "release_channel": report["release_channel"],
                "release_identity_source": report["release_identity_source"],
                "build_id": report["build_id"],
                "git_commit": report["git_commit"],
                "component": report["component"],
            },
        )
        await remember_agent_state(
            r, discord_id,
            last_seen_at_ms=report["occurred_at_ms"],
            last_error_at_ms=report["occurred_at_ms"],
            last_error_component=report["component"], last_error_code=report["code"],
            agent_version=report["app_version"], release_label=report["release_label"],
            release_channel=report["release_channel"],
            release_identity_source=report["release_identity_source"], build_id=report["build_id"],
            git_commit=report["git_commit"],
        )
        await append_agent_history(
            r, discord_id, "unexpected_error", occurred_at_ms=report["occurred_at_ms"],
            component=report["component"], code=report["code"], summary=report["summary"],
            app_version=report["app_version"], release_label=report["release_label"],
            release_channel=report["release_channel"],
            release_identity_source=report["release_identity_source"], build_id=report["build_id"],
            git_commit=report["git_commit"],
        )
        logger.error(
            "Agent unexpected error component=%s code=%s version=%s release=%s "
            "channel=%s build=%s commit=%s report_id=%s occurred_at_ms=%s summary=%s",
            report["component"],
            report["code"],
            report["app_version"],
            report["release_label"],
            report["release_channel"],
            report["build_id"],
            report["git_commit"],
            report["report_id"],
            report["occurred_at_ms"],
            report["summary"],
        )
        return

    if msg_type == "complete_oauth_link":
        code = data.get("code")
        if (
            not isinstance(code, str)
            or len(code.strip()) != 6
            or not code.strip().isascii()
            or not code.strip().isdigit()
        ):
            return
        r: redis.Redis = websocket.app.state.redis
        ok = await _complete_oauth_link(conn, r, websocket, code)
        if ok:
            await websocket.send_json({"type": "oauth_linked"})
        else:
            await websocket.send_json({"type": "oauth_link_failed", "message": "invalid or expired code"})
        return

    if msg_type == "guild_match_eog":
        discord_id = conn.discord_id_for_ws(websocket)
        payload = data.get("payload", data.get("data"))
        if discord_id is None or not isinstance(payload, dict):
            logger.warning("guild_match_eog 무시: discord_id=%s payload=%s", discord_id, type(payload))
            return
        event_id = _relay_event_id(data)
        if await already_quarantined(websocket.app.state.redis, conn, discord_id, "guild_match_eog", event_id):
            await _ack_agent_event(websocket, event_id)
            return
        if not await retry_ready(websocket.app.state.redis, discord_id, "guild_match_eog", event_id):
            return
        eog_at_ms = int(time.time() * 1000)
        participants = payload.get("participants")
        await remember_agent_state(
            websocket.app.state.redis,
            discord_id,
            last_seen_at_ms=eog_at_ms,
            last_guild_match_eog_at_ms=eog_at_ms,
            last_eog_game_id=str(payload.get("gameId") or "")[:64],
            last_eog_participant_count=len(participants) if isinstance(participants, list) else 0,
            last_eog_none_reason=str(payload.get("eog_none_reason") or "")[:256],
        )
        await append_agent_history(
            websocket.app.state.redis,
            discord_id,
            "guild_match_eog_received",
            occurred_at_ms=eog_at_ms,
            event_id=event_id or "",
            game_id=str(payload.get("gameId") or "")[:64],
            participant_count=len(participants) if isinstance(participants, list) else 0,
            none_reason=str(payload.get("eog_none_reason") or "")[:256],
            gameflow_phase=str(payload.get("gameflowPhase") or "")[:64],
        )
        logger.info(
            "guild_match_eog 수신 discord_id=%s context=%s",
            discord_id,
            _eog_log_json(payload, event_id),
        )
        http: aiohttp.ClientSession = websocket.app.state.http
        bot_pending = conn.register_pending_bot_eog(event_id) if event_id is not None else None
        bot_forwarded = await conn.forward_guild_match_eog(discord_id, payload, event_id)
        if not bot_forwarded and event_id is not None:
            conn.cancel_pending_bot_eog(event_id)
        web_persisted = await _forward_guild_match_eog(http, discord_id, payload, event_id)
        if web_persisted:
            await clear_retry(websocket.app.state.redis, discord_id, "guild_match_eog", event_id)
            if event_id is not None:
                conn.cancel_pending_bot_eog(event_id)
            await _ack_agent_event(websocket, event_id)
            logger.info(
                "guild_match_eog ACK direct-web discord_id=%s context=%s",
                discord_id,
                _eog_log_json(payload, event_id),
            )
            return

        # Bot websocket 전달 성공은 영속화가 아닙니다. direct ingest가 실패한 경우
        # 정확한 matchId를 아는 Bot이 API commit을 마쳤다는 event-id ACK까지 확인합니다.
        bot_persisted = False
        if bot_forwarded and bot_pending is not None and event_id is not None:
            try:
                bot_persisted = await asyncio.wait_for(
                    bot_pending, timeout=BOT_EOG_PERSIST_ACK_TIMEOUT_SEC
                )
            except asyncio.TimeoutError:
                conn.cancel_pending_bot_eog(event_id)
                logger.warning("Bot EOG persistence ACK timeout event_id=%s", event_id)
        if bot_persisted:
            await clear_retry(websocket.app.state.redis, discord_id, "guild_match_eog", event_id)
            await _ack_agent_event(websocket, event_id)
            logger.info(
                "guild_match_eog ACK bot-persisted discord_id=%s context=%s",
                discord_id,
                _eog_log_json(payload, event_id),
            )
            return

        # 매칭에 실패한 EOG도 원본 archive에 보존되면 terminal 처리한다.
        # 이전에는 ACK를 영구 보류해 Agent가 같은 event를 30초마다 무한 재전송했다.
        archived = await _forward_match_eog(http, discord_id, payload, event_id)
        if archived:
            await clear_retry(websocket.app.state.redis, discord_id, "guild_match_eog", event_id)
            if event_id is not None:
                conn.cancel_pending_bot_eog(event_id)
            await _ack_agent_event(websocket, event_id)
            logger.warning(
                "guild_match_eog ACK terminal-archive discord_id=%s bot_forwarded=%s context=%s",
                discord_id,
                bot_forwarded,
                _eog_log_json(payload, event_id),
            )
        elif await finish_failure(websocket.app.state.redis, conn, discord_id,
                                  "guild_match_eog", event_id, payload, archived):
            await clear_retry(websocket.app.state.redis, discord_id, "guild_match_eog", event_id)
            await _ack_agent_event(websocket, event_id)
            logger.warning("guild_match_eog ACK quarantined event_id=%s", event_id)
        else:
            await defer_retry(websocket.app.state.redis, discord_id, "guild_match_eog", event_id, archived)
            logger.warning(
                "guild_match_eog ACK 보류 discord_id=%s bot_forwarded=%s web_persisted=%s archive_persisted=%s context=%s",
                discord_id,
                bot_forwarded,
                web_persisted,
                archived,
                _eog_log_json(payload, event_id),
            )
        return

    if msg_type == "match_eog":
        discord_id = conn.discord_id_for_ws(websocket)
        payload = data.get("payload", data.get("data"))
        if discord_id is None or not isinstance(payload, dict):
            logger.warning("match_eog 무시: discord_id=%s payload=%s", discord_id, type(payload))
            return
        event_id = _relay_event_id(data)
        if await already_quarantined(websocket.app.state.redis, conn, discord_id, "match_eog", event_id):
            await _ack_agent_event(websocket, event_id)
            return
        if not await retry_ready(websocket.app.state.redis, discord_id, "match_eog", event_id):
            return
        eog_at_ms = int(time.time() * 1000)
        participants = payload.get("participants")
        await remember_agent_state(
            websocket.app.state.redis,
            discord_id,
            last_seen_at_ms=eog_at_ms,
            last_match_eog_at_ms=eog_at_ms,
            last_eog_game_id=str(payload.get("gameId") or "")[:64],
            last_eog_participant_count=len(participants) if isinstance(participants, list) else 0,
            last_eog_none_reason=str(payload.get("eog_none_reason") or "")[:256],
        )
        await append_agent_history(
            websocket.app.state.redis,
            discord_id,
            "match_eog_received",
            occurred_at_ms=eog_at_ms,
            event_id=event_id or "",
            game_id=str(payload.get("gameId") or "")[:64],
            participant_count=len(participants) if isinstance(participants, list) else 0,
            none_reason=str(payload.get("eog_none_reason") or "")[:256],
            gameflow_phase=str(payload.get("gameflowPhase") or "")[:64],
        )
        logger.info(
            "match_eog 수신 discord_id=%s context=%s",
            discord_id,
            _eog_log_json(payload, event_id),
        )
        http: aiohttp.ClientSession = websocket.app.state.http
        forwarded = await _forward_match_eog(http, discord_id, payload, event_id)
        if forwarded:
            await clear_retry(websocket.app.state.redis, discord_id, "match_eog", event_id)
            await _ack_agent_event(websocket, event_id)
            logger.info(
                "match_eog ACK archive-persisted discord_id=%s context=%s",
                discord_id,
                _eog_log_json(payload, event_id),
            )
        elif await finish_failure(websocket.app.state.redis, conn, discord_id,
                                  "match_eog", event_id, payload, forwarded):
            await clear_retry(websocket.app.state.redis, discord_id, "match_eog", event_id)
            await _ack_agent_event(websocket, event_id)
            logger.warning("match_eog ACK quarantined event_id=%s", event_id)
        else:
            await defer_retry(websocket.app.state.redis, discord_id, "match_eog", event_id, forwarded)
            logger.warning(
                "match_eog ACK 보류 discord_id=%s context=%s",
                discord_id,
                _eog_log_json(payload, event_id),
            )
        return

    if msg_type == "match_rofl":
        discord_id = conn.discord_id_for_ws(websocket)
        payload = data.get("payload", data.get("data"))
        if discord_id is None or not isinstance(payload, dict):
            logger.warning("match_rofl 무시: discord_id=%s payload=%s", discord_id, type(payload))
            return
        event_id = _relay_event_id(data)
        if await already_quarantined(websocket.app.state.redis, conn, discord_id, "match_rofl", event_id):
            await _ack_agent_event(websocket, event_id)
            return
        if not await retry_ready(websocket.app.state.redis, discord_id, "match_rofl", event_id):
            return
        rofl_at_ms = int(time.time() * 1000)
        participants = payload.get("participants")
        await remember_agent_state(
            websocket.app.state.redis,
            discord_id,
            last_seen_at_ms=rofl_at_ms,
            last_rofl_at_ms=rofl_at_ms,
            last_rofl_game_id=str(payload.get("gameId") or "")[:64],
            last_rofl_kind=str(payload.get("kind") or "")[:64],
            last_rofl_part=str(payload.get("part") or "")[:32],
            last_rofl_parts=str(payload.get("parts") or "")[:32],
        )
        await append_agent_history(
            websocket.app.state.redis,
            discord_id,
            "match_rofl_received",
            occurred_at_ms=rofl_at_ms,
            event_id=event_id or "",
            game_id=str(payload.get("gameId") or "")[:64],
            kind=str(payload.get("kind") or "")[:64],
            part=payload.get("part"),
            parts=payload.get("parts"),
            participant_count=len(participants) if isinstance(participants, list) else 0,
            client_version=str(payload.get("clientVersion") or "")[:64],
        )
        http: aiohttp.ClientSession = websocket.app.state.http
        persisted = await _forward_match_rofl(http, discord_id, payload, event_id)
        if persisted:
            await clear_retry(websocket.app.state.redis, discord_id, "match_rofl", event_id)
            await _ack_agent_event(websocket, event_id)
        elif await finish_failure(websocket.app.state.redis, conn, discord_id,
                                  "match_rofl", event_id, payload, persisted):
            await clear_retry(websocket.app.state.redis, discord_id, "match_rofl", event_id)
            await _ack_agent_event(websocket, event_id)
            logger.warning("match_rofl ACK quarantined event_id=%s", event_id)
        else:
            await defer_retry(websocket.app.state.redis, discord_id, "match_rofl", event_id, persisted)
            logger.warning(
                "match_rofl ACK 보류 discord_id=%s game_id=%s kind=%s event_id=%s",
                discord_id,
                payload.get("gameId"),
                payload.get("kind"),
                event_id,
            )
        return

    if msg_type == "discord_presence_context_request":
        host_discord_id = conn.discord_id_for_ws(websocket)
        if host_discord_id is None:
            return
        context = await _resolve_discord_presence_match_context(
            websocket.app.state.http,
            host_discord_id,
        )
        await websocket.send_json(
            {
                "type": "discord_presence_context",
                **context,
            }
        )
        return

    if msg_type == "discord_join_request":
        host_discord_id = conn.discord_id_for_ws(websocket)
        payload = data.get("data")
        requester_discord_id = (
            payload.get("requester_discord_id")
            if isinstance(payload, dict)
            else None
        )
        if (
            host_discord_id is None
            or not isinstance(requester_discord_id, int)
            or isinstance(requester_discord_id, bool)
            or requester_discord_id <= 0
        ):
            return

        status, riot_id = await _resolve_discord_join_riot_id(
            websocket.app.state.http,
            requester_discord_id,
        )
        await websocket.send_json(
            {
                "type": "discord_join_request_resolved",
                "requester_discord_id": requester_discord_id,
                "riot_id": riot_id,
                "status": status,
            }
        )
        logger.info(
            "Discord 참가 요청 조회 host_discord_id=%s requester_discord_id=%s status=%s",
            host_discord_id,
            requester_discord_id,
            status,
        )
        return

    if msg_type == "agent_hello":
        info = _agent_hello_info(data)
        await websocket.send_json(_server_hello(info))
        discord_id = await conn.set_agent_info_for_ws(websocket, info)
        r: redis.Redis = websocket.app.state.redis
        if conn.device_challenge_for_ws(websocket) is not None:
            # A device-key capable Agent must prove possession of its private key
            # before any saved-session bind or PUUID-based automatic login.
            return
        auto_login_riot_id: str | None = None
        auto_login_source = "unknown"
        if discord_id is None and info.get("lcu_ready") is True:
            session_id = conn.ws_session_id(websocket)
            if session_id:
                resolved = await _resolve_lcu_auto_login_identity(
                    websocket.app.state.http,
                    puuid=info.get("puuid"),
                    riot_id=info.get("riot_id"),
                )
                if resolved is not None:
                    resolved_discord_id, auto_login_riot_id, auto_login_source = resolved
                    pinned_discord_id = info.get("bound_discord_id")
                    if (
                        isinstance(pinned_discord_id, int)
                        and pinned_discord_id > 0
                        and pinned_discord_id != resolved_discord_id
                    ):
                        logger.warning(
                            "LCU 자동 로그인 차단: 저장된 Discord 바인딩과 현재 LCU identity 불일치 session=%s",
                            session_id[:8],
                        )
                        return
                    # Upgrade migration: a pre-device-key Agent may already have a
                    # DPAPI-protected local session pinned to this exact Discord account.
                    # If the current LCU identity resolves to the same account, enroll the
                    # newly generated device fingerprint as trusted instead of showing it
                    # as a brand-new environment. A copied session from another Windows
                    # profile/machine cannot normally be decrypted by DPAPI.
                    if (
                        isinstance(pinned_discord_id, int)
                        and pinned_discord_id > 0
                        and pinned_discord_id == resolved_discord_id
                    ):
                        await _mark_device_trusted(r, resolved_discord_id, session_id)
                        logger.info(
                            "LCU 기존 세션 기기 신뢰 마이그레이션 discord_id=%s session=%s",
                            resolved_discord_id,
                            session_id[:8],
                        )
                    ttl = config.relay_session_ttl_sec()
                    device_key = await _session_device_key(r, session_id)
                    pipe = r.pipeline()
                    pipe.set(
                        _session_redis_key(session_id),
                        str(resolved_discord_id),
                        ex=ttl,
                    )
                    pipe.set(_status_redis_key(session_id), "ok", ex=ttl)
                    pipe.set(_session_auth_source_redis_key(session_id), "auto", ex=ttl)
                    pipe.set(
                        _device_seen_redis_key(resolved_discord_id, device_key),
                        str(int(time.time() * 1000)),
                        nx=True,
                    )
                    await pipe.execute()
                    trust_level = await _session_trust_level(
                        r, resolved_discord_id, session_id
                    )
                    bound = await _try_bind_discord(
                        conn,
                        r,
                        session_id,
                        resolved_discord_id,
                        trust_level=trust_level,
                    )
                    if bound:
                        discord_id = resolved_discord_id
                        logger.info(
                            "LCU 자동 로그인 완료 discord_id=%s session=%s trust=%s source=%s",
                            discord_id,
                            session_id[:8],
                            trust_level,
                            auto_login_source,
                        )
                    else:
                        logger.info(
                            "LCU 자동 로그인 보류: 기존 정상 Agent 연결 유지 discord_id=%s session=%s",
                            resolved_discord_id,
                            session_id[:8],
                        )
                        return
        if discord_id is None:
            return
        session_id = conn.ws_session_id(websocket) or ""
        trust_level = conn.trust_level_for_discord(discord_id)
        if trust_level == "new_device" and session_id:
            await _send_new_device_login_notice(
                conn,
                r,
                http=websocket.app.state.http,
                websocket=websocket,
                discord_id=discord_id,
                session_id=session_id,
                riot_id=auto_login_riot_id or info.get("riot_id"),
                source=auto_login_source if auto_login_source != "unknown" else "restored",
            )
        await mark_lcu_linked(r, discord_id)
        await mark_lcu_agent_version(r, discord_id, info["version"])
        hello_at_ms = int(time.time() * 1000)
        raw_auth_source = None
        if session_id and hasattr(r, "get"):
            raw_auth_source = await r.get(_session_auth_source_redis_key(session_id))
        if isinstance(raw_auth_source, bytes):
            raw_auth_source = raw_auth_source.decode("utf-8", errors="ignore")
        auth_source = str(raw_auth_source or "unknown")[:32]
        fingerprint_for_ws = getattr(conn, "device_fingerprint_for_ws", None)
        device_id_for_ws = getattr(conn, "device_id_for_ws", None)
        device_fingerprint = (
            fingerprint_for_ws(websocket) if callable(fingerprint_for_ws) else None
        ) or ""
        device_id = (device_id_for_ws(websocket) if callable(device_id_for_ws) else None) or ""
        connection_id = conn.ws_connection_id(websocket) or ""
        if observed_discord_id is None:
            await observe_agent_event(
                r,
                discord_id,
                "agent_hello",
                occurred_at_ms=hello_at_ms,
                message_bytes=len(msg.encode("utf-8")),
                session_id=session_id,
                connection_id=connection_id,
            )
        await remember_agent_state(
            r,
            discord_id,
            status="connected",
            last_seen_at_ms=hello_at_ms,
            last_hello_at_ms=hello_at_ms,
            agent_version=info["version"],
            **_release_identity_fields(info),
            os=info["os"],
            lcu_ready=info["lcu_ready"],
            protocol_version=info["protocol_version"],
            session_id=session_id,
            connection_id=connection_id,
            trust_level=trust_level,
            auth_source=auth_source,
            auto_login_source=auto_login_source,
            device_fingerprint_prefix=device_fingerprint[:16],
            device_id_prefix=device_id[:8],
        )
        await append_agent_history(
            r,
            discord_id,
            "agent_hello",
            occurred_at_ms=hello_at_ms,
            version=info["version"],
            **_release_identity_fields(info),
            os=info["os"],
            lcu_ready=info["lcu_ready"],
            protocol_version=info["protocol_version"],
            session_id=session_id,
            connection_id=connection_id,
            trust_level=trust_level,
            auth_source=auth_source,
            auto_login_source=auto_login_source,
            device_fingerprint_prefix=device_fingerprint[:16],
            device_id_prefix=device_id[:8],
        )
        cached_status = conn.get_participant_status(discord_id)
        if cached_status is not None:
            await _forward_participant_status(conn, r, discord_id, cached_status)
        logger.info(
            "agent_hello discord_id=%s version=%s lcu_ready=%s",
            discord_id,
            info["version"],
            info["lcu_ready"],
        )
        if info["version"] == "0.7.0":
            notice_key = _legacy_update_notice_redis_key(discord_id, info["version"])
            if not await r.exists(notice_key):
                await conn.send_bot_event({
                    "type": "legacy_update_notice",
                    "discord_id": int(discord_id),
                    "version": info["version"],
                })
        return

    if msg_type == "party_lobby_update":
        discord_id = conn.discord_id_for_ws(websocket)
        payload = data.get("data")
        if discord_id is None or not isinstance(payload, dict):
            return
        party_at_ms = int(time.time() * 1000)
        conn.set_party_lobby(discord_id, payload)
        try:
            await websocket.app.state.redis.setex(
                _party_lobby_redis_key(discord_id),
                60 * 60,
                json.dumps({"captured_at_ms": party_at_ms, "data": payload}),
            )
        except Exception:
            logger.exception("party lobby cache 저장 실패 discord_id=%s", discord_id)
        party_members = payload.get("riot_ids_in_party")
        party_member_count = len(party_members) if isinstance(party_members, list) else 0
        await remember_agent_state(
            websocket.app.state.redis,
            discord_id,
            last_seen_at_ms=party_at_ms,
            last_party_lobby_at_ms=party_at_ms,
            party_in_lobby=bool(payload.get("in_lobby")),
            party_member_count=party_member_count,
        )
        await append_agent_history(
            websocket.app.state.redis,
            discord_id,
            "party_lobby",
            occurred_at_ms=party_at_ms,
            in_lobby=bool(payload.get("in_lobby")),
            member_count=party_member_count,
        )
        await conn.forward_party_lobby_update(discord_id, payload)
        return

    if msg_type == "ready_check_update":
        discord_id = conn.discord_id_for_ws(websocket)
        payload = data.get("data")
        if discord_id is None or not isinstance(payload, dict):
            return
        ready_at_ms = int(time.time() * 1000)
        await remember_agent_state(
            websocket.app.state.redis,
            discord_id,
            last_seen_at_ms=ready_at_ms,
            last_ready_check_at_ms=ready_at_ms,
            ready_check_active=bool(payload.get("active")),
            ready_check_state=str(payload.get("state") or "")[:64],
            ready_check_player_response=str(payload.get("player_response") or "")[:64],
        )
        await append_agent_history(
            websocket.app.state.redis,
            discord_id,
            "ready_check",
            occurred_at_ms=ready_at_ms,
            active=bool(payload.get("active")),
            state=str(payload.get("state") or "")[:64],
            player_response=str(payload.get("player_response") or "")[:64],
        )
        await conn.forward_ready_check_update(discord_id, payload)
        return

    if msg_type == "champ_select_update":
        discord_id = conn.discord_id_for_ws(websocket)
        payload = data.get("data")
        if discord_id is None or not isinstance(payload, dict):
            return
        log_champ_select_receipt(discord_id, payload)
        champ_at_ms = int(time.time() * 1000)
        current_action = payload.get("current_action")
        current_action = current_action if isinstance(current_action, dict) else {}
        my_team = payload.get("my_team")
        their_team = payload.get("their_team")
        await remember_agent_state(
            websocket.app.state.redis,
            discord_id,
            last_seen_at_ms=champ_at_ms,
            last_champ_select_at_ms=champ_at_ms,
            champ_select_active=bool(payload.get("active")),
            champ_select_game_id=str(payload.get("game_id") or "")[:64],
            champ_select_phase=str(payload.get("phase") or "")[:64],
            champ_select_timer_ms=payload.get("timer_ms") or 0,
            champ_select_spectating=bool(payload.get("is_spectating")),
            champ_select_current_action=str(current_action.get("type") or "")[:32],
            champ_select_current_champion_id=current_action.get("champion_id") or 0,
        )
        await append_agent_history(
            websocket.app.state.redis,
            discord_id,
            "champ_select",
            occurred_at_ms=champ_at_ms,
            active=bool(payload.get("active")),
            game_id=str(payload.get("game_id") or "")[:64],
            phase=str(payload.get("phase") or "")[:64],
            timer_ms=payload.get("timer_ms") or 0,
            is_spectating=bool(payload.get("is_spectating")),
            my_team_count=len(my_team) if isinstance(my_team, list) else 0,
            their_team_count=len(their_team) if isinstance(their_team, list) else 0,
            current_action_type=str(current_action.get("type") or "")[:32],
            current_action_champion_id=current_action.get("champion_id") or 0,
        )
        await conn.forward_champ_select_update(discord_id, payload)
        _enqueue_tournament_broadcast_lcu(
            websocket.app, discord_id, "champ_select", payload
        )
        return

    if msg_type == "gameflow_update":
        discord_id = conn.discord_id_for_ws(websocket)
        payload = data.get("data")
        if discord_id is None or not isinstance(payload, dict):
            return
        await conn.forward_gameflow_update(discord_id, payload)
        phase = str(payload.get("phase") or "")[:64]
        now_ms = int(time.time() * 1000)
        await remember_agent_state(
            websocket.app.state.redis, discord_id,
            last_seen_at_ms=now_ms, last_gameflow_at_ms=now_ms, gameflow_phase=phase,
        )
        await append_agent_history(
            websocket.app.state.redis, discord_id, "gameflow",
            occurred_at_ms=now_ms, phase=phase,
        )
        _enqueue_tournament_broadcast_lcu(
            websocket.app, discord_id, "gameflow", payload
        )
        if isinstance(payload, dict) and payload.get("phase") == "ReadyCheck":
            await conn.forward_ready_check_update(
                discord_id, {"active": True, "source": "gameflow"}
            )
        return

    if msg_type == "live_game_update":
        discord_id = conn.discord_id_for_ws(websocket)
        payload = data.get("data")
        if discord_id is None or not isinstance(payload, dict):
            return
        event_id = _relay_event_id(data)
        r: redis.Redis = websocket.app.state.redis
        relay_received_at_ms = await _first_live_received_at_ms(
            r, discord_id, event_id,
            stream_id=payload.get("stream_id") if payload.get("format") == "live-delta-v1" and isinstance(payload.get("stream_id"), str) else None,
            seq=payload.get("seq") if type(payload.get("seq")) is int else None,
        )
        if await already_quarantined(r, conn, discord_id, "live_game_update", event_id):
            stream_id = payload.get("stream_id")
            if payload.get("format") == "live-delta-v1" and isinstance(stream_id, str):
                await websocket.send_json({"type": "live_delta_resync", "stream_id": stream_id})
            else:
                await _ack_agent_event(websocket, event_id)
            return

        try:
            prepared = await _prepare_live_game_frame(r, discord_id, payload)
        except ValueError as error:
            stream_id = payload.get("stream_id")
            logger.warning(
                "live delta 형식 오류 discord_id=%s stream=%s error=%s",
                discord_id,
                stream_id,
                error,
            )
            saved = await finish_failure(r, conn, discord_id, "live_game_update", event_id,
                                         payload, IngestFailure(422, str(error)))
            if saved and isinstance(stream_id, str):
                await websocket.send_json({"type": "live_delta_resync", "stream_id": stream_id})
            elif saved:
                await _ack_agent_event(websocket, event_id)
            return

        status = prepared["status"]
        if status == "duplicate":
            await _ack_agent_event(websocket, event_id)
            logger.info(
                "live delta 중복 ACK discord_id=%s stream=%s seq=%s",
                discord_id,
                prepared.get("stream_id"),
                prepared.get("seq"),
            )
            return

        if status == "gap":
            requested = await _request_live_delta_resend(
                websocket,
                r,
                discord_id,
                prepared["stream_id"],
                prepared["from_seq"],
                prepared["to_seq"],
            )
            logger.warning(
                "live delta gap 감지 discord_id=%s stream=%s missing=%s..%s resend=%s",
                discord_id,
                prepared["stream_id"],
                prepared["from_seq"],
                prepared["to_seq"],
                "requested" if requested else "api_blocked",
            )
            return

        if status == "resync":
            await websocket.send_json(
                {
                    "type": "live_delta_resync",
                    "stream_id": prepared["stream_id"],
                }
            )
            logger.warning(
                "live delta base 없음 discord_id=%s stream=%s seq=%s resync 요청",
                discord_id,
                prepared["stream_id"],
                prepared["seq"],
            )
            return

        full_state = prepared.get("state")
        if not isinstance(full_state, dict):
            return
        # An Agent may not supply the trusted Relay receipt field.
        full_state = {k: v for k, v in full_state.items() if k != "relay_received_at_ms"}
        try:
            captured_ms = int(full_state.get("captured_at_ms"))
        except (ValueError, TypeError, OverflowError):
            captured_ms = 0
        if captured_ms > 0:
            # This includes the network delay; it is an observation, not a
            # precise NTP offset. Throttle diagnostics per Agent.
            observed_delta_ms = captured_ms - relay_received_at_ms
            if abs(observed_delta_ms) >= 5_000 and await r.set(
                f"relay:clock_delta_log:{int(discord_id)}", "1", ex=300, nx=True
            ):
                logger.warning(
                    "Agent↔Relay 시간 차이 감지 discord_id=%s delta_ms=%s "
                    "agent_captured_at_ms=%s relay_received_at_ms=%s",
                    discord_id, observed_delta_ms, captured_ms, relay_received_at_ms,
                )

        replay = _is_replay_live_game(full_state)
        unknown = _is_unverified_live_spectator(full_state)
        if replay or unknown:
            if unknown and not replay:
                await _queue_spectator_watch_alert(r, conn, discord_id, {"stage": "live_game"})
            if prepared.get("legacy") is not True:
                await _commit_live_delta_state(r, discord_id, prepared["stream_id"], prepared["seq"], full_state)
                await r.delete(_live_delta_api_block_key(discord_id, prepared["stream_id"]))
            await clear_retry(r, discord_id, "live_game_update", event_id)
            await conn.forward_live_game_update(discord_id, full_state)
            await _ack_agent_event(websocket, event_id)
            return

        if not await retry_ready(r, discord_id, "live_game_update", event_id):
            return
        canonical: dict[str, Any] = {}
        handled, matched = await _deliver_guild_match_live(
            websocket.app.state.http,
            discord_id,
            full_state,
            event_id,
            canonical_out=canonical,
            relay_received_at_ms=relay_received_at_ms,
        )
        if not handled:
            quarantined = await finish_failure(r, conn, discord_id, "live_game_update", event_id,
                                               {"frame": payload, "state": full_state}, handled)
            if quarantined:
                if prepared.get("legacy") is True:
                    await _ack_agent_event(websocket, event_id)
                else:
                    await websocket.send_json({"type": "live_delta_resync", "stream_id": prepared["stream_id"]})
                return
            wait_seconds = await defer_retry(r, discord_id, "live_game_update", event_id, handled)
            if prepared.get("legacy") is not True:
                await r.set(
                    _live_delta_api_block_key(discord_id, prepared["stream_id"]),
                    str(prepared["seq"]),
                    ex=max(LIVE_DELTA_API_BLOCK_TTL_SEC, wait_seconds),
                )
            logger.warning(
                "live delta ACK 보류 discord_id=%s stream=%s seq=%s 사유=API 미처리",
                discord_id,
                prepared.get("stream_id"),
                prepared.get("seq"),
            )
            return

        await clear_retry(r, discord_id, "live_game_update", event_id)
        if prepared.get("legacy") is not True:
            await _commit_live_delta_state(
                r,
                discord_id,
                prepared["stream_id"],
                prepared["seq"],
                full_state,
            )
            await r.delete(_live_delta_api_block_key(discord_id, prepared["stream_id"]))

        live_at_ms = int(time.time() * 1000)
        game = full_state.get("game")
        game = game if isinstance(game, dict) else {}
        players = full_state.get("players")
        await remember_agent_state(
            r,
            discord_id,
            last_seen_at_ms=live_at_ms,
            last_live_game_at_ms=live_at_ms,
            live_stream_id=str(prepared.get("stream_id") or "legacy")[:128],
            live_seq=prepared.get("seq") or 0,
            live_matched=bool(matched),
            live_game_id=str(
                game.get("game_id")
                or game.get("gameId")
                or full_state.get("game_id")
                or full_state.get("gameId")
                or ""
            )[:64],
            live_player_count=len(players) if isinstance(players, list) else 0,
        )
        # Web returned canonical display after persisting the source snapshot.
        # Keep Agent capture and authoritative Relay receipt separate for Bot voice discovery.
        bot_live_state = {**full_state, "relay_received_at_ms": relay_received_at_ms}
        await conn.forward_live_game_update(discord_id, bot_live_state, canonical=canonical or None)
        _enqueue_tournament_broadcast_lcu(
            websocket.app, discord_id, "live_game", full_state
        )
        await _ack_agent_event(websocket, event_id)
        logger.info(
            "live delta 처리 완료 discord_id=%s stream=%s seq=%s matched=%s",
            discord_id,
            prepared.get("stream_id") or "legacy",
            prepared.get("seq") or 0,
            matched,
        )
        return

    if msg_type == "league_presence_update":
        did = conn.discord_id_for_ws(websocket)
        connection_id = conn.ws_connection_id(websocket)
        payload = data.get("data")
        if did is None or not connection_id or not conn.is_current_ws(websocket) or not isinstance(payload, dict):
            return
        r = websocket.app.state.redis
        key = league_presence_key(did, connection_id)
        riot_id = league_presence_riot_id(payload)
        if riot_id is None:
            await r.delete(key)
        else:
            await r.set(key, riot_id, ex=40)
        return


    if msg_type == "participant_status_update":
        discord_id = conn.discord_id_for_ws(websocket)
        payload = data.get("data")
        if discord_id is None or not isinstance(payload, dict):
            return
        stored = conn.set_participant_status(discord_id, payload)
        r: redis.Redis = websocket.app.state.redis
        now_ms = int(time.time() * 1000)
        await remember_agent_state(
            r, discord_id,
            last_seen_at_ms=now_ms, last_participant_status_at_ms=now_ms,
            lcu_ready=bool(stored.get("lcu_ready")),
            participant_status=str(stored.get("status") or "")[:64],
            gameflow_phase=str(stored.get("phase") or "")[:64],
        )
        await append_agent_history(
            r, discord_id, "participant_status", occurred_at_ms=now_ms,
            lcu_ready=bool(stored.get("lcu_ready")),
            status=str(stored.get("status") or "")[:64],
            phase=str(stored.get("phase") or "")[:64],
        )
        await _forward_participant_status(conn, r, discord_id, stored)
        return

    if msg_type == "command_result":
        discord_id = conn.discord_id_for_ws(websocket)
        request_id = data.get("request_id")
        if discord_id is None or not isinstance(request_id, str) or not request_id:
            return
        result: dict[str, Any] = {
            "ok": bool(data.get("ok")),
            "message": str(data.get("message") or ""),
        }
        extra = data.get("data")
        if isinstance(extra, dict):
            result["data"] = extra
        conn.complete_pending_result(discord_id, request_id, result)


def _agent_message_type_for_log(msg: str) -> str:
    """Return only a bounded message type for diagnostics; never log payload fields."""
    try:
        data = json.loads(msg)
    except (json.JSONDecodeError, RecursionError, ValueError):
        return "unknown"
    if not isinstance(data, dict):
        return "unknown"
    msg_type = data.get("type")
    if (
        isinstance(msg_type, str)
        and re.fullmatch(r"[A-Za-z0-9_.-]{1,64}", msg_type)
    ):
        return msg_type
    return "unknown"


@app.websocket("/ws/agent")
async def ws_agent(
    websocket: WebSocket,
    session_id: str = Query(..., min_length=8, max_length=64),
) -> None:
    """C# 에이전트 연결. session_id(URL) + 첫 메시지 ws_token 으로 OAuth 바인딩 보호."""
    try:
        uuid.UUID(session_id)
    except ValueError:
        await websocket.close(code=1008)
        return

    await websocket.accept()
    auth_payload = await _read_ws_auth_payload(websocket)
    if auth_payload is None or auth_payload.get("type") != "auth":
        await websocket.close(code=1008)
        return
    ws_token = auth_payload.get("ws_token")
    refresh_token = auth_payload.get("refresh_token")
    raw_connection_id = auth_payload.get("connection_id")
    try:
        connection_id = str(uuid.UUID(str(raw_connection_id)))
    except (TypeError, ValueError, AttributeError):
        connection_id = f"legacy-{uuid.uuid4()}"
    if (
        not isinstance(ws_token, str)
        or len(ws_token) < 16
        or len(ws_token) > 128
        or not ws_token.isascii()
        or not all(character.isprintable() and not character.isspace() for character in ws_token)
    ):
        await websocket.close(code=1008)
        return

    if refresh_token is not None and (
        not isinstance(refresh_token, str)
        or len(refresh_token) < 32
        or len(refresh_token) > 256
        or not refresh_token.isascii()
        or not all(character.isprintable() and not character.isspace() for character in refresh_token)
    ):
        await websocket.close(code=1008)
        return
    refresh_token_hash = _refresh_token_hash(refresh_token) if refresh_token else None

    r: redis.Redis = websocket.app.state.redis
    if not await _claim_or_verify_ws_token(r, session_id, ws_token):
        await websocket.close(code=1008)
        return

    conn: ConnectionManager = websocket.app.state.connections
    attached = await conn.attach_session(
        session_id,
        websocket,
        ws_token,
        refresh_token_hash=refresh_token_hash,
        connection_id=connection_id,
    )

    proof_version = auth_payload.get("device_proof_version")
    raw_device_id = auth_payload.get("device_id")
    raw_device_public_key = auth_payload.get("device_public_key")
    has_device_proof_fields = any(
        value is not None
        for value in (proof_version, raw_device_id, raw_device_public_key)
    )
    device_proof_required = False
    if has_device_proof_fields:
        try:
            device_id = str(uuid.UUID(str(raw_device_id)))
            public_key = base64.b64decode(raw_device_public_key, validate=True)
        except (TypeError, ValueError, AttributeError, binascii.Error):
            await websocket.close(code=1008)
            return
        if proof_version != 1 or len(public_key) != 32:
            await websocket.close(code=1008)
            return
        challenge_id = str(uuid.uuid4())
        nonce = secrets.token_urlsafe(32)
        conn.set_device_challenge(
            websocket,
            challenge_id=challenge_id,
            nonce=nonce,
            device_id=device_id,
            public_key=raw_device_public_key,
        )
        await websocket.send_json(
            {
                "type": "device_challenge",
                "challenge_id": challenge_id,
                "nonce": nonce,
            }
        )
        device_proof_required = True

    raw = await r.get(_session_redis_key(session_id))
    if raw is not None and not device_proof_required:
        try:
            discord_id = int(raw)
            trust_level = await _session_trust_level(r, discord_id, session_id)
            if attached:
                await _try_bind_discord(
                    conn,
                    r,
                    session_id,
                    discord_id,
                    trust_level=trust_level,
                )
                if conn.ws_session_id(websocket) is None:
                    # A competing saved session was closed and removed by
                    # bind_discord; do not receive again on that closed socket.
                    return
            else:
                await websocket.send_json({
                    "type": "session_bound",
                    "discord_id": discord_id,
                    "trust_level": trust_level,
                })
        except ValueError:
            logger.warning(
                "Relay session discord_id 값 오류 session=%s",
                session_id[:8],
            )

    connected_at = time.monotonic()
    last_session_ttl_refresh = 0.0
    last_message_at = connected_at
    last_non_ping_at = connected_at
    last_ping_at: float | None = None
    last_pong_sent_at: float | None = None
    last_message_type = "auth"
    received_count = 0
    ping_count = 0
    non_ping_count = 0
    pong_sent_count = 0
    handler_max_ms = 0
    recent_messages: deque[tuple[int, str]] = deque(maxlen=12)
    session_short = session_id[:8]
    logger.info(
        "Agent websocket accepted connection_id=%s session=%s discord_id=%s current=%s",
        connection_id,
        session_short,
        conn.discord_id_for_ws(websocket) or "-",
        conn.is_current_ws(websocket),
    )

    try:
        while True:
            try:
                msg = await asyncio.wait_for(websocket.receive_text(), timeout=AGENT_HEARTBEAT_CHECK_SEC)
            except asyncio.TimeoutError:
                now = time.monotonic()
                activity_age = now - last_message_at
                if activity_age > AGENT_HEARTBEAT_STALE_SEC:
                    discord_id = conn.discord_id_for_ws(websocket)
                    last_ping_age_ms = (
                        max(0, int((now - last_ping_at) * 1000))
                        if last_ping_at is not None
                        else -1
                    )
                    last_non_ping_age_ms = max(0, int((now - last_non_ping_at) * 1000))
                    last_pong_sent_age_ms = (
                        max(0, int((now - last_pong_sent_at) * 1000))
                        if last_pong_sent_at is not None
                        else -1
                    )
                    recent_summary = ",".join(
                        f"{kind}@-{max(0, int(now * 1000) - at_ms)}ms"
                        for at_ms, kind in recent_messages
                    ) or "-"
                    timeout_detail = (
                        f"connection_id={connection_id} session={session_short} "
                        f"age_ms={int(activity_age * 1000)} "
                        f"connected_ms={max(0, int((now - connected_at) * 1000))} "
                        f"last_type={last_message_type} last_ping_age_ms={last_ping_age_ms} "
                        f"last_non_ping_age_ms={last_non_ping_age_ms} "
                        f"last_pong_sent_age_ms={last_pong_sent_age_ms} "
                        f"received={received_count} pings={ping_count} non_ping={non_ping_count} "
                        f"pongs_sent={pong_sent_count} handler_max_ms={handler_max_ms} "
                        f"current={conn.is_current_ws(websocket)} recent={recent_summary}"
                    )
                    logger.warning(
                        "Agent activity timeout discord_id=%s %s",
                        discord_id or "-",
                        timeout_detail,
                    )
                    if discord_id is not None:
                        await _increment_agent_failure(r, discord_id, "activity_timeout")
                        info = conn.agent_info(discord_id) or {}
                        try:
                            await _remember_agent_diagnostic(
                                r,
                                discord_id,
                                {
                                    "report_id": str(uuid.uuid4()),
                                    "occurred_at_ms": int(time.time() * 1000),
                                    "category": "relay",
                                    "code": "activity_timeout",
                                    "detail": timeout_detail,
                                    "source": "relay",
                                    "app_version": str(info.get("version") or "unknown")[:64],
                                },
                            )
                        except Exception:
                            logger.exception(
                                "Agent activity timeout diagnostic 저장 실패 discord_id=%s connection_id=%s",
                                discord_id,
                                connection_id,
                            )
                        timeout_at_ms = int(time.time() * 1000)
                        await remember_agent_state(
                            r, discord_id, status="activity_timeout",
                            last_seen_at_ms=timeout_at_ms, last_disconnect_at_ms=timeout_at_ms,
                            last_disconnect_code=1001, last_disconnect_reason="activity timeout",
                            session_id=session_id, connection_id=connection_id,
                        )
                        await observe_agent_event(
                            r, discord_id, "activity_timeout", occurred_at_ms=timeout_at_ms,
                            session_id=session_id, connection_id=connection_id,
                        )
                        await append_agent_history(
                            r, discord_id, "activity_timeout", occurred_at_ms=timeout_at_ms,
                            session_id=session_id, connection_id=connection_id, detail=timeout_detail,
                        )
                    await websocket.close(code=1001, reason="activity timeout")
                    return
                continue
            now = time.monotonic()
            last_message_at = now
            received_count += 1
            conn.mark_agent_activity(websocket)
            if len(msg.encode("utf-8")) > MAX_AGENT_MESSAGE_BYTES:
                logger.warning(
                    "Agent oversized frame discord_id=%s connection_id=%s session=%s bytes=%s",
                    conn.discord_id_for_ws(websocket) or "-", connection_id, session_short, len(msg.encode("utf-8")),
                )
                await websocket.close(code=1009)
                return
            if msg == "ping":
                ping_count += 1
                recent_messages.append((int(now * 1000), "ping"))
                last_ping_at = now
                last_message_type = "ping"
                sid = conn.ws_session_id(websocket)
                if sid and (not last_session_ttl_refresh or now - last_session_ttl_refresh >= min(60, max(1, config.relay_session_ttl_sec() / 4))):
                    await _refresh_session_ttl(r, sid)
                    last_session_ttl_refresh = now
                pong_started = time.monotonic()
                try:
                    await asyncio.wait_for(
                        websocket.send_json({"type": "pong"}),
                        timeout=AGENT_WS_SEND_TIMEOUT_SEC,
                    )
                except Exception as exc:
                    failed_did = conn.discord_id_for_ws(websocket)
                    if failed_did is not None:
                        await _increment_agent_failure(r, failed_did, "pong_send_failed")
                    logger.warning(
                        "Agent pong send failed discord_id=%s connection_id=%s session=%s "
                        "ping_count=%s pong_sent=%s elapsed_ms=%s error=%s",
                        conn.discord_id_for_ws(websocket) or "-",
                        connection_id,
                        session_short,
                        ping_count,
                        pong_sent_count,
                        max(0, int((time.monotonic() - pong_started) * 1000)),
                        redact_log_text(repr(exc))[:300],
                    )
                    raise
                last_pong_sent_at = time.monotonic()
                pong_sent_count += 1
                pong_elapsed_ms = max(0, int((last_pong_sent_at - pong_started) * 1000))
                if pong_elapsed_ms >= 500:
                    logger.warning(
                        "Agent pong send slow discord_id=%s connection_id=%s session=%s elapsed_ms=%s",
                        conn.discord_id_for_ws(websocket) or "-", connection_id, session_short, pong_elapsed_ms,
                    )
                continue
            non_ping_count += 1
            last_non_ping_at = now
            last_message_type = _agent_message_type_for_log(msg)
            recent_messages.append((int(now * 1000), last_message_type))
            handler_started = time.monotonic()
            await _handle_agent_message(websocket, conn, msg)
            handler_elapsed_ms = max(0, int((time.monotonic() - handler_started) * 1000))
            handler_max_ms = max(handler_max_ms, handler_elapsed_ms)
            if handler_elapsed_ms >= 1_000:
                logger.warning(
                    "Agent message handler slow discord_id=%s type=%s elapsed_ms=%s",
                    conn.discord_id_for_ws(websocket) or "-",
                    last_message_type,
                    handler_elapsed_ms,
                )
    except WebSocketDisconnect as exc:
        disconnected_at = time.monotonic()
        discord_id = conn.discord_id_for_ws(websocket)
        reason = redact_log_text(str(getattr(exc, "reason", "") or ""))[:160]
        code = getattr(exc, "code", None)
        connected_ms = max(0, int((disconnected_at - connected_at) * 1000))
        idle_ms = max(0, int((disconnected_at - last_message_at) * 1000))
        last_ping_age_ms = (
            max(0, int((disconnected_at - last_ping_at) * 1000))
            if last_ping_at is not None
            else -1
        )
        last_non_ping_age_ms = max(0, int((disconnected_at - last_non_ping_at) * 1000))
        last_pong_sent_age_ms = (
            max(0, int((disconnected_at - last_pong_sent_at) * 1000))
            if last_pong_sent_at is not None
            else -1
        )
        recent_summary = ",".join(
            f"{kind}@-{max(0, int(disconnected_at * 1000) - at_ms)}ms"
            for at_ms, kind in recent_messages
        ) or "-"
        disconnect_detail = (
            f"connection_id={connection_id} session={session_short} "
            f"code={code if code is not None else 'unknown'} reason={reason or '-'} "
            f"connected_ms={connected_ms} idle_ms={idle_ms} "
            f"last_ping_age_ms={last_ping_age_ms} last_non_ping_age_ms={last_non_ping_age_ms} "
            f"last_pong_sent_age_ms={last_pong_sent_age_ms} last_type={last_message_type} "
            f"received={received_count} pings={ping_count} non_ping={non_ping_count} "
            f"pongs_sent={pong_sent_count} handler_max_ms={handler_max_ms} "
            f"current={conn.is_current_ws(websocket)} recent={recent_summary}"
        )
        if discord_id is not None:
            info = conn.agent_info(discord_id) or {}
            try:
                await _remember_agent_diagnostic(
                    r,
                    discord_id,
                    {
                        "report_id": str(uuid.uuid4()),
                        "occurred_at_ms": int(time.time() * 1000),
                        "category": "relay",
                        "code": "server_disconnect",
                        "detail": disconnect_detail,
                        "source": "relay",
                        "app_version": str(info.get("version") or "unknown")[:64],
                    },
                )
            except Exception:
                logger.exception(
                    "Agent disconnect diagnostic 저장 실패 discord_id=%s",
                    discord_id,
                )
        if discord_id is not None:
            disconnect_at_ms = int(time.time() * 1000)
            await remember_agent_state(
                r, discord_id, status="disconnected",
                last_disconnect_at_ms=disconnect_at_ms, last_seen_at_ms=disconnect_at_ms,
                last_disconnect_code=code if code is not None else "unknown",
                last_disconnect_reason=reason or "", session_id=session_id,
                connection_id=connection_id,
            )
            await observe_agent_event(
                r, discord_id, "disconnect", occurred_at_ms=disconnect_at_ms,
                session_id=session_id, connection_id=connection_id,
            )
            await append_agent_history(
                r, discord_id, "disconnect", occurred_at_ms=disconnect_at_ms,
                code=code if code is not None else "unknown", reason=reason or "",
                session_id=session_id, connection_id=connection_id,
                connected_ms=connected_ms, idle_ms=idle_ms,
                received=received_count, pings=ping_count, non_ping=non_ping_count,
                pongs_sent=pong_sent_count, handler_max_ms=handler_max_ms,
                last_type=last_message_type, detail=disconnect_detail,
            )
        logger.info(
            "Agent websocket disconnected discord_id=%s %s",
            discord_id if discord_id is not None else "-",
            disconnect_detail,
        )
    finally:
        offline = await conn.unregister_ws(websocket)
        if offline is not None:
            did, payload = offline
            await _forward_participant_status(conn, r, did, payload)


# * ========================================================
# * # WebSocket (YummiBot) 파트 #
# * ========================================================


async def _handle_bot_message(conn: ConnectionManager, r: redis.Redis, msg: str) -> None:
    if msg == "ping":
        return
    try:
        data = json.loads(msg)
    except (json.JSONDecodeError, RecursionError, ValueError):
        return
    if not isinstance(data, dict):
        return

    msg_type = data.get("type")
    if not isinstance(msg_type, str):
        return
    if msg_type == "relay_ingest_failure_delivered":
        try:
            await ack_alert(r, data.get("alert_id"))
        except Exception:
            logger.warning("relay ingest alert delivery acknowledgement failed", exc_info=True)
        return
    if msg_type == "guild_match_eog_persisted":
        event_id = _relay_event_id(data)
        if event_id is not None:
            conn.complete_pending_bot_eog(event_id, data.get("ok") is True)
        return
    if msg_type == "legacy_update_notice_sent":
        raw_id = data.get("discord_id")
        version = data.get("version")
        if isinstance(raw_id, int) and raw_id > 0 and version == "0.7.0":
            await r.set(_legacy_update_notice_redis_key(raw_id, version), "1")
        return

    if msg_type == "new_device_login_notice_sent":
        raw_id = data.get("discord_id")
        raw_session_id = data.get("device_session_id")
        if (
            isinstance(raw_id, int)
            and raw_id > 0
            and isinstance(raw_session_id, str)
        ):
            try:
                session_id = str(uuid.UUID(raw_session_id))
            except ValueError:
                return
            device_key = await _session_device_key(r, session_id)
            # Persist both keys: a delayed ACK must remain valid even if the
            # session->fingerprint cache expired after the original dispatch.
            for key in {
                _new_device_notice_redis_key(raw_id, session_id),
                _new_device_notice_redis_key(raw_id, device_key),
            }:
                await r.set(key, "1", ex=NEW_DEVICE_NOTICE_TTL_SEC)
        return

    if msg_type == "voice_chat_message":
        raw_ids = data.get("discord_ids")
        raw_event = data.get("data")
        if not isinstance(raw_ids, list) or not isinstance(raw_event, dict):
            return
        targets = sorted(
            {value for value in raw_ids[:100] if isinstance(value, int) and not isinstance(value, bool) and value > 0}
        )
        guild_id = raw_event.get("guild_id")
        channel_id = raw_event.get("channel_id")
        message_id = raw_event.get("message_id")
        author_id = raw_event.get("author_id")
        author_name = raw_event.get("author_name")
        avatar_url = raw_event.get("avatar_url")
        content = raw_event.get("content")
        timestamp_ms = raw_event.get("timestamp_ms")
        if (
            not targets
            or not all(isinstance(value, int) and not isinstance(value, bool) and value > 0 for value in (guild_id, channel_id, message_id, author_id, timestamp_ms))
            or not isinstance(author_name, str)
            or not author_name.strip()
            or len(author_name) > 128
            or not isinstance(content, str)
            or not content.strip()
            or len(content) > 800
            or (avatar_url is not None and (not isinstance(avatar_url, str) or len(avatar_url) > 2048))
        ):
            return
        packet = {
            "type": "discord_voice_chat_message",
            "guild_id": guild_id,
            "channel_id": channel_id,
            "message_id": message_id,
            "author_id": author_id,
            "author_name": author_name.strip(),
            "avatar_url": avatar_url,
            "content": content.strip(),
            "timestamp_ms": timestamp_ms,
        }
        await asyncio.gather(
            *(conn.send_command(discord_id, packet) for discord_id in targets),
            return_exceptions=True,
        )
        return

    if msg_type == "voice_chat_clear":
        raw_id = data.get("discord_id")
        if isinstance(raw_id, int) and not isinstance(raw_id, bool) and raw_id > 0:
            await conn.send_command(raw_id, {"type": "discord_voice_chat_clear"})
        return

    if msg_type == "subscribe_party":
        raw_id = data.get("discord_id")
        if isinstance(raw_id, int) and raw_id > 0:
            conn.subscribe_party_lobby(raw_id)
            if conn.is_online(raw_id):
                await conn.send_command(raw_id, {"type": "request_party_snapshot"})
        return
    if msg_type == "unsubscribe_party":
        raw_id = data.get("discord_id")
        if isinstance(raw_id, int) and raw_id > 0:
            conn.unsubscribe_party_lobby(raw_id)
        return
    if msg_type == "subscribe_gameflow":
        raw_id = data.get("discord_id")
        if isinstance(raw_id, int) and raw_id > 0:
            conn.subscribe_gameflow(raw_id)
            await conn.replay_gameflow_update(raw_id)
            await conn.sync_live_game_polling(raw_id)
        return
    if msg_type == "unsubscribe_gameflow":
        raw_id = data.get("discord_id")
        if isinstance(raw_id, int) and raw_id > 0:
            conn.unsubscribe_gameflow(raw_id)
            await conn.sync_live_game_polling(raw_id)
        return
    if msg_type == "subscribe_live_game":
        raw_id = data.get("discord_id")
        if isinstance(raw_id, int) and raw_id > 0:
            recruitment_id = data.get("recruitment_id")
            if not isinstance(recruitment_id, (str, int)):
                recruitment_id = None
            conn.subscribe_live_game(raw_id, str(recruitment_id)[:128] if recruitment_id else None)
            await conn.replay_live_game_update(raw_id)
            await conn.sync_live_game_polling(raw_id)
            logger.info(
                "봇 live_game 구독 요청: discord_id=%s 모집_id=%s",
                raw_id,
                recruitment_id or "없음",
            )
        return
    if msg_type == "unsubscribe_live_game":
        raw_id = data.get("discord_id")
        if isinstance(raw_id, int) and raw_id > 0:
            conn.unsubscribe_live_game(raw_id)
            await conn.sync_live_game_polling(raw_id)
            logger.info(
                "봇 live_game 구독 해제 요청: discord_id=%s 모집_id=%s",
                raw_id,
                data.get("recruitment_id") or "없음",
            )
        return
    if msg_type == "subscribe_match_dm":
        raw_id = data.get("discord_id")
        if isinstance(raw_id, int) and raw_id > 0:
            conn.subscribe_match_dm(raw_id)
        return
    if msg_type == "unsubscribe_match_dm":
        raw_id = data.get("discord_id")
        if isinstance(raw_id, int) and raw_id > 0:
            conn.unsubscribe_match_dm(raw_id)
        return
    if msg_type == "subscribe_participant_status":
        raw_id = data.get("discord_id")
        if isinstance(raw_id, int) and raw_id > 0:
            conn.subscribe_participant_status(raw_id)
            if conn.is_online(raw_id):
                await conn.send_command(
                    raw_id, {"type": "request_participant_status"}
                )
            cached = conn.get_participant_status(raw_id)
            if cached is None:
                cached = conn.get_participant_statuses([raw_id]).get(raw_id)
            if cached is not None:
                await _forward_participant_status(conn, r, raw_id, cached)
        return
    if msg_type == "unsubscribe_participant_status":
        raw_id = data.get("discord_id")
        if isinstance(raw_id, int) and raw_id > 0:
            conn.unsubscribe_participant_status(raw_id)


@app.websocket("/ws/bot")
async def ws_bot(websocket: WebSocket) -> None:
    """YummiBot 실시간 이벤트 수신. 첫 메시지로 RELAY_INTERNAL_SECRET 인증."""
    await websocket.accept()
    auth_payload = await _read_ws_auth_payload(websocket)
    expected = config.relay_internal_secret()
    if not expected or auth_payload is None or auth_payload.get("type") != "auth":
        await websocket.close(code=1008)
        return
    secret = auth_payload.get("secret")
    if not isinstance(secret, str) or not _safe_compare_digest(secret, expected):
        await websocket.close(code=1008)
        return

    conn: ConnectionManager = websocket.app.state.connections
    r: redis.Redis = websocket.app.state.redis
    await conn.register_bot_ws(websocket)
    # A new-device login can happen while the bot WS is temporarily offline.
    # Retry any unacknowledged login notices as soon as the bot reconnects.
    for discord_id, session_id, info in conn.active_new_device_logins():
        device_key = await _session_device_key(r, session_id)
        if await r.exists(_new_device_notice_redis_key(discord_id, device_key)):
            continue
        await _send_new_device_login_notice(
            conn,
            r,
            http=websocket.app.state.http,
            websocket=None,
            discord_id=discord_id,
            session_id=session_id,
            riot_id=info.get("riot_id") if isinstance(info.get("riot_id"), str) else None,
            source="bot_reconnect",
        )

    try:
        while True:
            msg = await websocket.receive_text()
            if msg == "ping":
                await websocket.send_json({"type": "pong"})
                continue
            await _handle_bot_message(conn, r, msg)
    except WebSocketDisconnect:
        pass
    finally:
        await conn.unregister_bot_ws(websocket)


# * ========================================================
# * # Internal API (Yummibot) 파트 #
# * ========================================================


@app.get("/internal/livekit-session/{discord_id}")
async def internal_livekit_session(
    request: Request,
    discord_id: int,
    profile: str = Query("balanced", min_length=1, max_length=16),
    interactive: bool = Query(True),
    viewer_discord_id: int | None = Query(None, gt=0),
    x_relay_internal_secret: str | None = Header(None),
    x_yummi_live_share_token: str | None = Header(None),
) -> JSONResponse:
    await _verify_internal_secret(request, x_relay_internal_secret)
    if discord_id <= 0:
        raise HTTPException(400, "invalid discord_id")
    if not livekit_sfu.configured():
        raise HTTPException(503, "LiveKit SFU not configured")
    conn: ConnectionManager = request.app.state.connections
    if not await _runtime_live_allowed(request, discord_id, "live_sfu_enabled"):
        raise HTTPException(403, "live streaming disabled by runtime config")
    live_owner = await _live_owner_state(request.app.state.redis, discord_id)
    if not live_owner:
        raise HTTPException(403, "live is disabled by owner")
    if x_yummi_live_share_token is not None:
        expected_hash = live_owner.get("share_token_hash")
        supplied_hash = hashlib.sha256(x_yummi_live_share_token.encode("utf-8")).hexdigest()
        if not isinstance(expected_hash, str) or not hmac.compare_digest(expected_hash, supplied_hash):
            raise HTTPException(403, "live share link was revoked")
    if not conn.is_online(discord_id):
        raise HTTPException(404, "agent not connected")
    try:
        requested_quality = livekit_sfu.stream_profile(profile)
    except ValueError as exc:
        raise HTTPException(400, str(exc)) from exc
    profiles: dict[int, str] = request.app.state.livekit_profiles
    owner_profile = live_owner.get("profile") if isinstance(live_owner.get("profile"), str) else None
    quality = _live_owner_quality(live_owner) if owner_profile else requested_quality
    if interactive:
        profiles[discord_id] = quality.name
    else:
        profiles.setdefault(discord_id, quality.name)
    publisher = livekit_sfu.publisher_session(discord_id)
    viewer = livekit_sfu.viewer_session(
        discord_id,
        can_publish_data=interactive,
        name="Yummi Web Viewer" if interactive else "Yummi Shared Viewer",
        viewer_discord_id=viewer_discord_id if interactive else None,
    )
    ok = await conn.send_command(discord_id, {
        "type": "live_sfu_control",
        "enabled": True,
        "ttl_ms": 15_000,
        "url": publisher.url,
        "room": publisher.room,
        "token": publisher.token,
        "codec": "h264",
        "width": quality.width,
        "height": quality.height,
        "fps": quality.fps,
        "bitrate": quality.bitrate,
    })
    if not ok:
        raise HTTPException(502, "failed to start live publisher")
    return JSONResponse({
        "url": viewer.url,
        "room": viewer.room,
        "identity": viewer.identity,
        "agent_identity": publisher.identity,
        "token": viewer.token,
        "expires_at": viewer.expires_at,
        "codec": "h264",
        "profile": quality.name,
        "width": quality.width,
        "height": quality.height,
        "fps": quality.fps,
        "bitrate": quality.bitrate,
    }, headers={"Cache-Control": "no-store"})


@app.post("/internal/livekit-lease/{discord_id}")
async def internal_livekit_lease(
    request: Request,
    discord_id: int,
    profile: str = Query("balanced", min_length=1, max_length=16),
    follow_current: bool = Query(False),
    x_relay_internal_secret: str | None = Header(None),
    x_yummi_live_share_token: str | None = Header(None),
) -> JSONResponse:
    await _verify_internal_secret(request, x_relay_internal_secret)
    if discord_id <= 0:
        raise HTTPException(400, "invalid discord_id")
    if not livekit_sfu.configured():
        raise HTTPException(503, "LiveKit SFU not configured")
    conn: ConnectionManager = request.app.state.connections
    if not await _runtime_live_allowed(request, discord_id, "live_sfu_enabled"):
        raise HTTPException(403, "live streaming disabled by runtime config")
    live_owner = await _live_owner_state(request.app.state.redis, discord_id)
    if not live_owner:
        raise HTTPException(403, "live is disabled by owner")
    if x_yummi_live_share_token is not None:
        expected_hash = live_owner.get("share_token_hash")
        supplied_hash = hashlib.sha256(x_yummi_live_share_token.encode("utf-8")).hexdigest()
        if not isinstance(expected_hash, str) or not hmac.compare_digest(expected_hash, supplied_hash):
            raise HTTPException(403, "live share link was revoked")
    if not conn.is_online(discord_id):
        raise HTTPException(404, "agent not connected")
    try:
        requested_quality = livekit_sfu.stream_profile(profile)
    except ValueError as exc:
        raise HTTPException(400, str(exc)) from exc
    profiles: dict[int, str] = request.app.state.livekit_profiles
    owner_profile = live_owner.get("profile") if isinstance(live_owner.get("profile"), str) else None
    current_profile = profiles.get(discord_id)
    if owner_profile:
        quality = _live_owner_quality(live_owner)
    elif follow_current and current_profile:
        quality = livekit_sfu.stream_profile(current_profile)
    else:
        quality = requested_quality
    profiles[discord_id] = quality.name
    publisher = livekit_sfu.publisher_session(discord_id)
    ok = await conn.send_command(discord_id, {
        "type": "live_sfu_control",
        "enabled": True,
        "ttl_ms": 15_000,
        "url": publisher.url,
        "room": publisher.room,
        "token": publisher.token,
        "codec": "h264",
        "width": quality.width,
        "height": quality.height,
        "fps": quality.fps,
        "bitrate": quality.bitrate,
    })
    if not ok:
        raise HTTPException(502, "failed to refresh live publisher")
    return JSONResponse({"ok": True, "expires_at": publisher.expires_at})


@app.get("/internal/live-preview/{discord_id}")
async def internal_live_preview(
    request: Request,
    discord_id: int,
    x_relay_internal_secret: str | None = Header(None),
) -> Response:
    await _verify_internal_secret(request, x_relay_internal_secret)
    if discord_id <= 0:
        raise HTTPException(400, "invalid discord_id")
    if not await _runtime_live_allowed(request, discord_id, "live_preview_enabled"):
        raise HTTPException(403, "live preview disabled by runtime config")
    if not await _live_owner_state(request.app.state.redis, discord_id):
        raise HTTPException(403, "live is disabled by owner")
    conn: ConnectionManager = request.app.state.connections
    await conn.request_live_preview(discord_id)
    preview = conn.get_live_preview(discord_id)
    if preview is None:
        raise HTTPException(404, "live preview unavailable")
    return Response(
        content=preview["jpeg"],
        media_type="image/jpeg",
        headers={
            "Cache-Control": "no-store, max-age=0",
            "X-Yummi-Preview-Sequence": str(preview["sequence"]),
            "X-Yummi-Preview-Captured-At": str(preview["captured_at_ms"]),
            "X-Yummi-Preview-Width": str(preview["width"]),
            "X-Yummi-Preview-Height": str(preview["height"]),
            "X-Yummi-Preview-Age-Ms": str(preview["age_ms"]),
        },
    )


class InternalCommandBody(BaseModel):
    """봇 → Relay 명령."""

    discord_id: int = Field(..., gt=0)
    action: str = Field(..., min_length=1, max_length=64)
    payload: dict[str, Any] = Field(default_factory=dict)


async def _verify_internal_secret(
    request: Request,
    x_relay_internal_secret: str | None = Header(None),
) -> None:
    ip = _client_ip(request)
    r: redis.Redis = request.app.state.redis
    if await _is_internal_auth_rate_limited(r, ip):
        raise HTTPException(429, "too many requests")
    expected = config.relay_internal_secret()
    if not expected:
        raise HTTPException(503, "internal API not configured")
    if not x_relay_internal_secret or not _safe_compare_digest(x_relay_internal_secret, expected):
        await _record_internal_auth_failure(r, ip)
        raise HTTPException(401, "unauthorized")


@app.get("/internal/runtime-config")
async def internal_runtime_config(request: Request, x_relay_internal_secret: str | None = Header(None)):
    await _verify_internal_secret(request, x_relay_internal_secret)
    revision, document = await runtime_config.read(request.app.state.redis)
    return {"revision": revision, "document": document, "defaults": runtime_config.DEFAULTS}


@app.put("/internal/runtime-config")
async def update_internal_runtime_config(request: Request, body: dict[str, Any], x_relay_internal_secret: str | None = Header(None)):
    await _verify_internal_secret(request, x_relay_internal_secret)
    try:
        if set(body) != {"expected_revision", "document"}:
            raise ValueError("expected_revision and document required")
        revision = await runtime_config.write(request.app.state.redis, body["expected_revision"], body["document"])
    except ValueError as error:
        raise HTTPException(400, str(error)) from error
    if revision < 0:
        raise HTTPException(409, "revision conflict")
    return {"revision": revision}


@app.get("/internal/login-reminder-stats")
async def internal_login_reminder_stats(request: Request, days: int = Query(7, ge=1, le=365), x_relay_internal_secret: str | None = Header(None)):
    await _verify_internal_secret(request, x_relay_internal_secret)
    return await login_reminder_stats.report(request.app.state.redis, days)


@app.post("/internal/command")
async def internal_command(
    request: Request,
    body: InternalCommandBody,
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    """누른 유저 discord_id의 에이전트로만 action 전달."""
    await _verify_internal_secret(request, x_relay_internal_secret)
    policy = action_policy(body.action)
    if policy is None:
        raise HTTPException(400, f"action not allowed: {body.action}")
    for key, max_items in policy.list_limits:
        ids = body.payload.get(key)
        if isinstance(ids, list) and len(ids) > max_items:
            raise HTTPException(400, f"{key} max {max_items}")
    if body.action == "add_match_friend" and (not validate_match_friend_presence_payload(body.payload) or len(body.payload["riot_ids"]) != 1 or body.payload.get("confirmed") is not True):
        raise HTTPException(400, "invalid friend request")
    if body.action == "match_friend_presence" and not validate_match_friend_presence_payload(body.payload):
        raise HTTPException(400, "invalid match_friend_presence payload")
    if body.action == "resolve_riot_identity" and not validate_riot_identity_payload(body.payload):
        raise HTTPException(400, "invalid resolve_riot_identity payload")
    if body.action == "web_input" and not validate_web_input_payload(body.payload):
        raise HTTPException(400, "invalid web_input payload")
    conn: ConnectionManager = request.app.state.connections
    if not conn.is_online(body.discord_id):
        raise HTTPException(404, "agent not connected")
    trust_level = conn.trust_level_for_discord(body.discord_id)
    # The Relay checks the latest settings on every command, including for
    # older Agents. A disabled action never reaches the WebSocket.
    try:
        revision, document = await runtime_config.read(request.app.state.redis)
        channel = (conn.agent_info(body.discord_id) or {}).get("release_channel")
        settings = runtime_config.effective(revision, document, channel)["settings"]
    except Exception as error:
        logger.warning("runtime command policy unavailable", exc_info=True)
        raise HTTPException(503, "runtime command policy unavailable") from error
    if not runtime_config.action_enabled(settings, body.action):
        raise HTTPException(403, f"action disabled by runtime config: {body.action}")
    if trust_level == "new_device" and not policy.allow_new_device:
        raise HTTPException(403, "action not allowed for new device")
    if body.action == "add_match_friend":
        agent = conn.agent_info(body.discord_id) or {}
        if not agent.get("capabilities", {}).get("add_match_friend_v1") or agent.get("lcu_ready") is not True:
            raise HTTPException(409, "friend request unsupported or LCU not ready")
        if not await request.app.state.redis.set(f"lcu:friend_add_rate:v1:{body.discord_id}", "1", ex=15, nx=True):
            raise HTTPException(429, "friend request cooldown")
    if body.action == "match_friend_presence":
        agent = conn.agent_info(body.discord_id) or {}
        if not agent.get("capabilities", {}).get("match_friend_presence_v1") or agent.get("lcu_ready") is not True:
            raise HTTPException(409, "friend presence unsupported or LCU not ready")
    if body.action == "resolve_riot_identity":
        agent = conn.agent_info(body.discord_id) or {}
        if not agent.get("capabilities", {}).get("resolve_riot_identity_v1"):
            raise HTTPException(409, "agent update required for resolve_riot_identity")
        if agent.get("lcu_ready") is not True:
            raise HTTPException(409, "LCU not ready")
    if body.action == "kick_party_member":
        summoner_id = body.payload.get("summoner_id")
        if (
            not isinstance(summoner_id, int)
            or isinstance(summoner_id, bool)
            or summoner_id <= 0
        ):
            raise HTTPException(400, "summoner_id required")
    req_id = secrets.token_hex(8)
    r: redis.Redis = request.app.state.redis
    command_at_ms = int(time.time() * 1000)
    await observe_agent_event(
        r, body.discord_id, "command_sent", occurred_at_ms=command_at_ms
    )
    await append_agent_history(
        r,
        body.discord_id,
        "command_sent",
        occurred_at_ms=command_at_ms,
        request_id=req_id,
        action=body.action,
        trust_level=trust_level,
        payload_keys=sorted(str(key)[:64] for key in body.payload)[:32],
    )
    pending = conn.register_pending_result(body.discord_id, req_id)
    ok = await conn.send_command(
        body.discord_id,
        {
            "type": "command",
            "action": body.action,
            "request_id": req_id,
            "payload": body.payload,
        },
    )
    if not ok:
        conn.cancel_pending_result(body.discord_id, req_id)
        failed_at_ms = int(time.time() * 1000)
        await observe_agent_event(
            r, body.discord_id, "command_send_failed", occurred_at_ms=failed_at_ms
        )
        await append_agent_history(
            r, body.discord_id, "command_send_failed", occurred_at_ms=failed_at_ms,
            request_id=req_id, action=body.action,
        )
        raise HTTPException(502, "failed to send to agent")

    timeout_sec = policy.timeout_sec
    try:
        result = await asyncio.wait_for(pending, timeout=timeout_sec)
    except asyncio.TimeoutError:
        conn.cancel_pending_result(body.discord_id, req_id)
        timeout_at_ms = int(time.time() * 1000)
        await observe_agent_event(
            r, body.discord_id, "command_timeout", occurred_at_ms=timeout_at_ms
        )
        await append_agent_history(
            r, body.discord_id, "command_timeout", occurred_at_ms=timeout_at_ms,
            request_id=req_id, action=body.action, timeout_sec=timeout_sec,
        )
        raise HTTPException(504, "agent response timeout") from None
    except asyncio.CancelledError:
        disconnected_at_ms = int(time.time() * 1000)
        await observe_agent_event(
            r, body.discord_id, "command_disconnected", occurred_at_ms=disconnected_at_ms
        )
        await append_agent_history(
            r, body.discord_id, "command_disconnected", occurred_at_ms=disconnected_at_ms,
            request_id=req_id, action=body.action,
        )
        raise HTTPException(502, "agent disconnected") from None

    result_at_ms = int(time.time() * 1000)
    result_ok = bool(result.get("ok")) if isinstance(result, dict) else False
    result_message = str(result.get("message") or "")[:256] if isinstance(result, dict) else ""
    await append_agent_history(
        r, body.discord_id, "command_result", occurred_at_ms=result_at_ms,
        request_id=req_id, action=body.action, ok=result_ok, message=result_message,
        elapsed_ms=max(0, result_at_ms - command_at_ms),
    )
    return JSONResponse({"ok": True, "request_id": req_id, "result": result})


def league_presence_key(discord_id: int, connection_id: str) -> str:
    return f"lcu:league_presence:v1:{discord_id}:{connection_id}"


def league_presence_riot_id(payload: dict[str, Any]) -> str | None:
    value = payload.get("riot_id")
    if payload.get("online") is not True or not isinstance(value, str):
        return None
    value = value.strip()
    if len(value) > 128 or value.count("#") != 1 or any(not part.strip() for part in value.split("#")) or any(ord(ch) < 32 or 127 <= ord(ch) <= 159 for ch in value):
        return None
    return value


@app.get("/internal/league-presence")
async def internal_league_presence(
    request: Request,
    ids: str = Query(..., min_length=1, max_length=4096),
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    await _verify_internal_secret(request, x_relay_internal_secret)
    conn: ConnectionManager = request.app.state.connections
    parts = list(dict.fromkeys(part.strip() for part in ids.split(",")))
    if len(parts) > 50 or not all(part.isascii() and part.isdigit() and 0 < len(part) <= 20 for part in parts):
        raise HTTPException(400, "invalid ids")
    keys = {}
    for part in parts:
        did = int(part)
        connection_id = conn.connection_quality(did).get("connection_id")
        if conn.is_online(did) and connection_id:
            keys[part] = (connection_id, league_presence_key(did, connection_id))
    values = await request.app.state.redis.mget([key for _, key in keys.values()]) if keys else []
    online = {}
    for (part, (connection_id, _)), value in zip(keys.items(), values):
        did = int(part)
        if isinstance(value, bytes):
            value = value.decode("utf-8", errors="replace")
        riot_id = league_presence_riot_id({"online": True, "riot_id": value})
        if riot_id and conn.is_online(did) and conn.connection_quality(did).get("connection_id") == connection_id:
            online[part] = riot_id
    return JSONResponse({"online": online}, headers={"Cache-Control": "no-store"})


class MatchFriendPresenceBody(BaseModel):
    match_id: str = Field(min_length=1, max_length=128)
    actor: str = Field(min_length=1, max_length=20)
    ids: list[str] = Field(min_length=1, max_length=50)
    mode: str = Field(default="read", max_length=10)
    enabled: bool | None = None
    lease: str | None = Field(default=None, max_length=64)
    online: dict[str, str] = Field(default_factory=dict)
    offline: dict[str, str] = Field(default_factory=dict)
    addable: dict[str, str] = Field(default_factory=dict)


@app.post("/internal/match-friend-presence")
async def internal_match_friend_presence(
    request: Request, body: MatchFriendPresenceBody,
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    await _verify_internal_secret(request, x_relay_internal_secret)
    conn: ConnectionManager = request.app.state.connections
    r = request.app.state.redis
    ids = list(dict.fromkeys(body.ids))
    if (not all(ch.isascii() and (ch.isalnum() or ch in "_-") for ch in body.match_id)
        or body.actor not in ids
        or not all(part.isascii() and part.isdigit() and 0 < len(part) <= 20 for part in ids)
        or body.mode not in ("read", "consent", "lease", "store")):
        raise HTTPException(400, "invalid match presence scope")
    prefix = f"lcu:match_friend_presence:v1:{body.match_id}:"
    def consent_key(did: str) -> str:
        return f"{prefix}consent:{did}"
    def observation_key(did: str, connection_id: str) -> str:
        return f"{prefix}private-observed:{did}:{connection_id}"
    actor = int(body.actor)
    connection_id = conn.connection_quality(actor).get("connection_id")
    def decode(value):
        return value.decode("utf-8", errors="replace") if isinstance(value, bytes) else value
    if body.mode == "consent":
        if body.enabled is None:
            raise HTTPException(400, "enabled required")
        if body.enabled:
            # New generation prevents pre-revocation observations from reappearing.
            await r.set(consent_key(body.actor), secrets.token_hex(12), ex=86400)
        else:
            await r.delete(consent_key(body.actor))
    values = await r.mget([consent_key(did) for did in ids])
    consent = {did: decode(value) for did, value in zip(ids, values) if value}
    opted_in = list(consent)
    base = {"optedIn": opted_in, "observations": {}, "offline": {}, "addable": {}, "lease": None, "privateViewer": body.actor}
    headers = {"Cache-Control": "no-store"}
    lease_key = f"lcu:match_friend_presence:lease:v1:{body.actor}"
    if body.mode == "lease":
        agent = conn.agent_info(actor) or {}
        # Only the viewer's own Agent may inspect their own LCU friend list.
        # Other match participants never need to opt in to this private view.
        if (connection_id and conn.is_online(actor)
            and conn.trust_level_for_discord(actor) == "trusted"
            and agent.get("lcu_ready") is True
            and agent.get("capabilities", {}).get("match_friend_presence_v1")):
            token = secrets.token_hex(16)
            lease_payload = json.dumps({"token":token,"match":body.match_id,"connection":connection_id,"allowed":ids,"actor":body.actor})
            # Shorter than the Web's 20-second refresh interval.
            if await r.set(lease_key, lease_payload, ex=15, nx=True):
                base["lease"] = token
        return JSONResponse(base, headers=headers)
    if body.mode == "store":
        raw_lease = await r.get(lease_key)
        try:
            lease = json.loads(decode(raw_lease)) if raw_lease else {}
        except (ValueError, TypeError):
            lease = {}
        if (body.lease and lease.get("token") == body.lease and lease.get("match") == body.match_id
            and connection_id and lease.get("connection") == connection_id and conn.is_online(actor)
            and lease.get("actor") == body.actor and body.actor in lease.get("allowed", [])):
            if any(len(rows) > 50 for rows in (body.online, body.offline, body.addable)):
                raise HTTPException(400, "too many observations")
            allowed = set(ids) & set(lease["allowed"])
            def validate_rows(rows):
                observations = {}
                for did, riot_id in rows.items():
                    valid = league_presence_riot_id({"online":True,"riot_id":riot_id})
                    if did != body.actor and did in allowed and valid:
                        observations[did] = {"riot_id":valid}
                return observations
            await r.set(observation_key(body.actor, connection_id),
                        json.dumps({"online":validate_rows(body.online),"offline":validate_rows(body.offline),"addable":validate_rows(body.addable)}), ex=40)
        return JSONResponse(base, headers=headers)
    # Private view: only the authenticated viewer's own Agent observation.
    # Never enumerate or merge other participants' observation keys.
    if not connection_id or not conn.is_online(actor):
        return JSONResponse(base, headers=headers)
    raw = await r.get(observation_key(body.actor, connection_id))
    if not raw or not conn.is_online(actor) or conn.connection_quality(actor).get("connection_id") != connection_id:
        return JSONResponse(base, headers=headers)
    try:
        row = json.loads(decode(raw))
    except (TypeError, ValueError):
        return JSONResponse(base, headers=headers)
    if not isinstance(row, dict):
        return JSONResponse(base, headers=headers)
    for field, output in (("online","observations"),("offline","offline"),("addable","addable")):
        observations = {}
        for target, observation in row.get(field, {}).items():
            if target != body.actor and target in ids and isinstance(observation, dict):
                valid = league_presence_riot_id({"online":True,"riot_id":observation.get("riot_id")})
                if valid:
                    observations[target] = [valid]
        base[output] = observations
    return JSONResponse(base, headers=headers)


@app.get("/internal/participant-status")
async def internal_participant_status(
    request: Request,
    ids: str = Query(..., min_length=1, max_length=4096),
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    """참가자별 최신 LCU 상태 (에이전트 push 캐시)."""
    await _verify_internal_secret(request, x_relay_internal_secret)
    conn: ConnectionManager = request.app.state.connections
    discord_ids: list[int] = []
    for part in ids.split(","):
        part = part.strip()
        if part.isdigit():
            discord_ids.append(int(part))
    if not discord_ids:
        raise HTTPException(400, "ids required")
    if len(discord_ids) > 50:
        raise HTTPException(400, "ids max 50")
    statuses = conn.get_participant_statuses(discord_ids)
    r: redis.Redis = request.app.state.redis
    linked = await lcu_linked_map(r, discord_ids)
    recent = await recent_lcu_data_map(r, discord_ids)
    versions = await lcu_agent_version_map(r, discord_ids)
    last_connected = await lcu_last_connected_map(r, discord_ids)
    audit_states = await agent_state_map(r, discord_ids)
    for did in discord_ids:
        row = statuses.get(did)
        if row is None:
            row = {
                "status": "offline",
                "phase": "None",
                "game_started_at_ms": None,
                "lcu_ready": False,
                "agent_online": False,
                "updated_at": 0.0,
            }
            statuses[did] = row
        row["lcu_linked"] = linked.get(did, False)
        agent = conn.agent_info(did)
        current_version = str(agent.get("version") or "").strip() if agent else ""
        audit_state = audit_states.get(did, {})
        row["agent_version"] = current_version or versions.get(did) or audit_state.get("agent_version")
        # Prefer live identity. Historic metadata applies only to the same build.
        metadata = agent if agent else audit_state
        version = str(row["agent_version"] or "")
        label = str(metadata.get("release_label") or "")
        if agent or (version and (label == version or label.startswith(version + "-"))):
            for key in ("release_label", "release_channel"):
                value = metadata.get(key)
                if isinstance(value, str) and value:
                    row[key] = value
        row["agent_audit"] = audit_state
        row["last_agent_connected_at_ms"] = last_connected.get(did)
        row.update(conn.connection_quality(did))
        row.update(recent.get(did, {"recent_lcu_data": False, "last_lcu_data_at_ms": None}))
    return JSONResponse({"statuses": {str(k): v for k, v in statuses.items()}})


@app.get("/internal/agent-guests")
async def internal_agent_guests(
    request: Request,
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    await _verify_internal_secret(request, x_relay_internal_secret)
    return JSONResponse({"guests": request.app.state.connections.active_guests()})


@app.get("/internal/online/{discord_id}")
async def internal_online(
    request: Request,
    discord_id: int,
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    """에이전트 연결 여부 (봇 UI용)."""
    await _verify_internal_secret(request, x_relay_internal_secret)
    conn: ConnectionManager = request.app.state.connections
    online = conn.is_online(discord_id)
    try:
        revision, document = await runtime_config.read(request.app.state.redis)
        channel = (conn.agent_info(discord_id) or {}).get("release_channel") if online else None
        settings = runtime_config.effective(revision, document, channel)["settings"]
        allowed_actions = sorted(action for action in ALLOWED_ACTIONS if runtime_config.action_enabled(settings, action))
    except Exception:
        logger.warning("runtime command policy unavailable", exc_info=True)
        allowed_actions = []
    body: dict[str, Any] = {
        "online": online,
        "allowed_actions": allowed_actions,
        "connection": conn.connection_quality(discord_id),
    }
    if online:
        agent = conn.agent_info(discord_id)
        if agent:
            body["agent"] = agent
    return JSONResponse(body)


@app.post("/internal/force-reconnect/{discord_id}")
async def internal_force_reconnect(
    request: Request,
    discord_id: int,
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    await _verify_internal_secret(request, x_relay_internal_secret)
    conn: ConnectionManager = request.app.state.connections
    ok, detail = await conn.force_reconnect(discord_id, "operator_requested")
    if ok:
        await _increment_agent_failure(request.app.state.redis, discord_id, "force_reconnect_requested")
    status = 200 if ok else (409 if detail == "cooldown" else 404 if detail == "offline" else 502)
    return JSONResponse({"ok": ok, "detail": detail, "connection": conn.connection_quality(discord_id)}, status_code=status)


@app.get("/internal/connection-health/{discord_id}")
async def internal_connection_health(
    request: Request,
    discord_id: int,
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    await _verify_internal_secret(request, x_relay_internal_secret)
    conn: ConnectionManager = request.app.state.connections
    counters = await _read_agent_failure_counters(request.app.state.redis, discord_id)
    return JSONResponse({
        "discord_id": discord_id,
        "connection": conn.connection_quality(discord_id),
        "failures_30d": counters,
    })


@app.get("/internal/connection-health")
async def internal_connection_health_batch(
    request: Request,
    ids: str = Query(..., min_length=1, max_length=4096),
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    await _verify_internal_secret(request, x_relay_internal_secret)
    discord_ids = [int(part) for part in ids.split(",") if part.strip().isdigit()][:50]
    if not discord_ids:
        raise HTTPException(400, "ids required")
    conn: ConnectionManager = request.app.state.connections
    r: redis.Redis = request.app.state.redis
    counters = await asyncio.gather(*(_read_agent_failure_counters(r, did) for did in discord_ids))
    return JSONResponse({
        "health": {
            str(did): {
                "connection": conn.connection_quality(did),
                "failures": failure,
            }
            for did, failure in zip(discord_ids, counters, strict=True)
        }
    })


@app.get("/internal/audit/{discord_id}")
async def internal_agent_audit(
    request: Request,
    discord_id: int,
    limit: int = Query(100, ge=1, le=1000),
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    """Permanent per-user Agent state/lifecycle history. No TTL in Redis."""
    await _verify_internal_secret(request, x_relay_internal_secret)
    r: redis.Redis = request.app.state.redis
    states = await agent_state_map(r, [discord_id])
    event_stats = await agent_event_stats_map(r, [discord_id])
    rows = await r.lrange(f"lcu:agent_history:v1:{int(discord_id)}", -limit, -1)
    history: list[dict[str, Any]] = []
    for raw in rows:
        try:
            item = json.loads(raw)
        except (TypeError, json.JSONDecodeError):
            continue
        if isinstance(item, dict):
            history.append(item)
    return JSONResponse({
        "discord_id": discord_id,
        "state": states.get(discord_id, {}),
        "event_stats": event_stats.get(discord_id, {}),
        "history": history,
    })


@app.get("/internal/diagnostics/{discord_id}")
async def internal_agent_diagnostics(
    request: Request,
    discord_id: int,
    limit: int = Query(50, ge=1, le=200),
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    """최근 Agent 운영 진단. 민감값은 Agent/Relay 양쪽에서 redaction된다."""
    await _verify_internal_secret(request, x_relay_internal_secret)
    r: redis.Redis = request.app.state.redis
    rows = await r.lrange(_agent_diagnostics_redis_key(discord_id), 0, limit - 1)
    diagnostics: list[dict[str, Any]] = []
    for raw in rows:
        try:
            item = json.loads(raw)
        except (TypeError, json.JSONDecodeError):
            continue
        if isinstance(item, dict):
            diagnostics.append(item)
    return JSONResponse({"discord_id": discord_id, "diagnostics": diagnostics})


@app.get("/internal/logs/{discord_id}")
async def internal_agent_logs(
    request: Request,
    discord_id: int,
    limit: int = Query(200, ge=1, le=200),
    source: str | None = Query(None),
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    """최근 Agent 로그 chunk. Agent와 Relay 양쪽에서 민감값을 redaction한다."""
    await _verify_internal_secret(request, x_relay_internal_secret)
    if source is not None and source not in _AGENT_LOG_SOURCES:
        return JSONResponse({"detail": "invalid source"}, status_code=400)
    r: redis.Redis = request.app.state.redis
    rows = await r.lrange(_agent_logs_redis_key(discord_id), 0, _AGENT_LOG_MAX_ENTRIES - 1)
    logs: list[dict[str, Any]] = []
    for raw in rows:
        item = _decode_agent_log_entry(raw)
        if item is None:
            continue
        if source is not None and item.get("source") != source:
            continue
        logs.append(item)
        if len(logs) >= limit:
            break
    return JSONResponse({"discord_id": discord_id, "logs": logs})


@app.get("/internal/party-lobby/{discord_id}")
async def internal_party_lobby(
    request: Request,
    discord_id: int,
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    """Agent push로 받은 마지막 파티/로비 상태. 조회 자체는 LCU를 다시 호출하지 않습니다."""
    await _verify_internal_secret(request, x_relay_internal_secret)
    conn: ConnectionManager = request.app.state.connections
    online = conn.is_online(discord_id)
    cached = conn.get_party_lobby(discord_id)
    if online and cached is None:
        try:
            raw = await request.app.state.redis.get(_party_lobby_redis_key(discord_id))
            restored = json.loads(raw) if raw else None
            if isinstance(restored, dict) and isinstance(restored.get("data"), dict):
                data = restored["data"]
                conn.set_party_lobby(discord_id, data)
                captured_at_ms = int(restored.get("captured_at_ms") or 0)
                cached = {
                    "data": data,
                    "age_ms": max(0, int(time.time() * 1000) - captured_at_ms) if captured_at_ms else 0,
                }
        except Exception:
            logger.exception("party lobby cache 복구 실패 discord_id=%s", discord_id)
    return JSONResponse(
        {
            "online": online,
            "available": online and cached is not None,
            "data": cached["data"] if online and cached else None,
            "age_ms": cached["age_ms"] if online and cached else None,
        }
    )


@app.get("/internal/live-game/{discord_id}")
async def internal_live_game(
    request: Request,
    discord_id: int,
    x_relay_internal_secret: str | None = Header(None),
) -> JSONResponse:
    """해당 Agent가 마지막으로 수집한 짧은 TTL의 라이브 게임 상태."""
    await _verify_internal_secret(request, x_relay_internal_secret)
    conn: ConnectionManager = request.app.state.connections
    cached = conn.get_live_game(discord_id)
    return JSONResponse(
        {
            "online": conn.is_online(discord_id),
            "live": cached is not None,
            "data": cached["data"] if cached else None,
            "age_ms": cached["age_ms"] if cached else None,
        }
    )

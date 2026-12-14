# region [Imports]
"""Relay 환경 변수 로딩."""

from __future__ import annotations

import ipaddress
import os
from pathlib import Path
from urllib.parse import urlsplit

from dotenv import load_dotenv

# endregion

_ROOT = Path(__file__).resolve().parents[1]
load_dotenv(_ROOT / ".env", override=False)

_MIN_INTERNAL_SECRET_BYTES = 32


def _env(key: str, default: str = "") -> str:
    return (os.getenv(key) or default).strip()


def discord_client_id() -> str:
    return _env("DISCORD_CLIENT_ID")


def discord_client_secret() -> str:
    return _env("DISCORD_CLIENT_SECRET")


def discord_oauth_redirect_uri() -> str:
    return _env("DISCORD_OAUTH_REDIRECT_URI")


def relay_host() -> str:
    return _env("RELAY_HOST", "127.0.0.1")


def relay_port() -> int:
    return int(_env("RELAY_PORT", "8790"))


# Production uses yummi.gg; old clients still reach this Relay on DuckDNS.
def relay_public_base_url() -> str:
    base = _env("RELAY_PUBLIC_BASE_URL")
    if not base:
        return f"http://{relay_host()}:{relay_port()}"
    return base.rstrip("/")


def relay_public_base_url_must_be_https() -> None:
    """공개 Relay URL 이 localhost 가 아니면 HTTPS 만 허용."""
    base = relay_public_base_url()
    try:
        parsed = urlsplit(base)
        host = parsed.hostname or ""
        if host.lower() == "localhost":
            loopback = True
        else:
            try:
                loopback = ipaddress.ip_address(host).is_loopback
            except ValueError:
                loopback = False
    except ValueError:
        loopback = False
        parsed = urlsplit("")
    valid_scheme = parsed.scheme == "https" or (parsed.scheme == "http" and loopback)
    if (
        not valid_scheme
        or not parsed.hostname
        or parsed.username is not None
        or parsed.password is not None
        or parsed.query
        or parsed.fragment
        or parsed.path not in ("", "/")
    ):
        raise RuntimeError(
            "RELAY_PUBLIC_BASE_URL must be an HTTPS origin (HTTP is loopback-only)"
        )


def relay_internal_secret() -> str:
    value = _env("RELAY_INTERNAL_SECRET")
    if value and len(value.encode("utf-8")) < _MIN_INTERNAL_SECRET_BYTES:
        raise RuntimeError(
            f"RELAY_INTERNAL_SECRET must be at least {_MIN_INTERNAL_SECRET_BYTES} bytes"
        )
    return value


def relay_session_ttl_sec() -> int:
    return int(_env("RELAY_SESSION_TTL_SEC", "600"))


def livekit_public_url() -> str:
    return _env("LIVEKIT_PUBLIC_URL").rstrip("/")


def livekit_api_key() -> str:
    return _env("LIVEKIT_API_KEY")


def livekit_api_secret() -> str:
    value = _env("LIVEKIT_API_SECRET")
    if value and len(value.encode("utf-8")) < 16:
        raise RuntimeError("LIVEKIT_API_SECRET must be at least 16 bytes")
    return value

def redis_url() -> str:
    return _env("REDIS_URL", "redis://127.0.0.1:6379/0")


def oauth_configured() -> bool:
    return bool(discord_client_id() and discord_client_secret() and discord_oauth_redirect_uri())


def tournament_api_base_url() -> str:
    return _env(
        "YUMMI_API_BASE_URL",
        _env("TOURNAMENT_API_BASE_URL", "http://127.0.0.1:4000"),
    ).rstrip("/")


def tournament_bot_internal_token() -> str:
    return _env("YUMMI_BOT_INTERNAL_TOKEN", _env("TOURNAMENT_BOT_INTERNAL_TOKEN"))

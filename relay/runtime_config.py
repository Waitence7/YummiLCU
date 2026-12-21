"""Bounded, revisioned remote settings. No remote code; account overrides only for overlay safety."""
import json
from relay.actions import ALLOWED_ACTIONS

KEY = "relay:runtime_config:v1"
DEFAULTS = {
    "lcu_recovery_poll_secs": 8,
    "reconnect_max_secs": 30,
    "health_snapshot_enabled": True,
    "diagnostic_log_sync_enabled": True,
    "update_diagnostics_enabled": True,
    "auto_update_enabled": True,
    "downgrade_protection_enabled": True,
    "legacy_stable_migration_enabled": True,
    "login_reminder_enabled": True,
    "login_reminder_interval_hours": 24,
    "beta_overlay_tutorial_reset_enabled": True,
    "beta_overlay_onboarding_reset_enabled": True,
    "recording_enabled": True,
    "recording_prefer_hevc": True,
    "recording_max_width": 1920,
    "recording_max_height": 1080,
    "recording_fps": 60,
    "recording_hevc_bitrate": 6_000_000,
    "recording_h264_bitrate": 8_000_000,
    "auto_recording_enabled": True,
    "clip_buffer_enabled": True,
    "live_sharing_enabled": True,
    "overlay_enabled": True,
    "overlay_removal_requested": False,
    "live_preview_enabled": True,
    "live_sfu_enabled": True,
    "discord_voice_overlay_enabled": True,
    "discord_presence_context_enabled": True,
    "rofl_backfill_enabled": True,
    "rofl_recovery_enabled": True,
    **{f"lcu_{action}_enabled": True for action in sorted(ALLOWED_ACTIONS)},
}
RANGES = {"lcu_recovery_poll_secs": (5, 30), "reconnect_max_secs": (5, 30), "login_reminder_interval_hours": (6, 168)}
RANGES.update({"recording_max_width": (640, 3840), "recording_max_height": (360, 2160), "recording_fps": (15, 60), "recording_hevc_bitrate": (1_000_000, 30_000_000), "recording_h264_bitrate": (1_000_000, 30_000_000)})
UPDATE_POLICY_KEYS = frozenset({"auto_update_enabled", "downgrade_protection_enabled", "legacy_stable_migration_enabled"})
CHANNELS = frozenset({"stable", "beta", "dev"})
MAX_REVISION = 2**53 - 1
WRITE = """
local rev = tonumber(redis.call('HGET', KEYS[1], 'revision') or '0')
if rev ~= tonumber(ARGV[1]) then return -1 end
if rev >= 9007199254740991 then return -1 end
rev = rev + 1
redis.call('HSET', KEYS[1], 'revision', tostring(rev), 'document', ARGV[2])
return rev
"""

def validate_patch(raw):
    if not isinstance(raw, dict) or set(raw) - DEFAULTS.keys():
        raise ValueError("unknown runtime setting")
    for key, value in raw.items():
        if key in RANGES:
            low, high = RANGES[key]
            if type(value) is not int or not low <= value <= high or (key in ("recording_max_width", "recording_max_height") and value % 2):
                raise ValueError(f"invalid {key}: expected {low}..{high}")
        elif type(value) is not bool:
            raise ValueError(f"invalid {key}: expected boolean")
    return dict(raw)

def validate_document(raw):
    if not isinstance(raw, dict) or set(raw) - {"global", "channels", "overlay_safety"}:
        raise ValueError("invalid runtime config document")
    channels = raw.get("channels", {})
    if not isinstance(channels, dict) or set(channels) - CHANNELS:
        raise ValueError("invalid release channel")
    targets = raw.get("overlay_safety", {})
    if not isinstance(targets, dict) or len(targets) > 1000:
        raise ValueError("invalid overlay safety targets")
    for uid, mode in targets.items():
        if (not isinstance(uid, str) or not uid.isascii() or not uid.isdecimal()
            or not 17 <= len(uid) <= 20 or not 0 < int(uid) < 2**64
            or mode not in ("stop", "request_remove")):
            raise ValueError("invalid overlay safety target")
    global_settings = validate_patch(raw.get("global", {}))
    channel_settings = {name: validate_patch(patch) for name, patch in channels.items()}
    if "overlay_removal_requested" in global_settings or any("overlay_removal_requested" in patch for patch in channel_settings.values()):
        raise ValueError("overlay removal requests must be account scoped")
    return {"global": global_settings, "channels": channel_settings, "overlay_safety": targets}


async def read(r):
    raw = await r.hgetall(KEY)
    raw = {(k.decode() if isinstance(k, bytes) else k): v for k, v in raw.items()}
    revision = int(raw.get("revision", 0))
    if not 0 <= revision <= MAX_REVISION:
        raise ValueError("invalid stored revision")
    document = validate_document(json.loads(raw.get("document", "{}")))
    return revision, document

async def write(r, expected_revision, document):
    if type(expected_revision) is not int or not 0 <= expected_revision < MAX_REVISION:
        raise ValueError("invalid expected revision")
    document = validate_document(document)
    return int(await r.eval(WRITE, 1, KEY, expected_revision, json.dumps(document, separators=(",", ":"))))

def effective(revision, document, channel, discord_id=None):
    settings = {**DEFAULTS, **document["global"], **document["channels"].get(channel, {})}
    mode = document.get("overlay_safety", {}).get(str(discord_id)) if discord_id is not None else None
    if mode is not None:
        settings["overlay_enabled"] = False
        settings["overlay_removal_requested"] = mode == "request_remove"
    return {"type": "runtime_config", "schema": 1, "revision": revision, "account_bound": discord_id is not None, "settings": settings}


def action_enabled(settings, action):
    return action in ALLOWED_ACTIONS and settings.get(f"lcu_{action}_enabled") is True

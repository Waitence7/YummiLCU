# Agent runtime settings and overlay safety

The authenticated Relay internal endpoint GET /internal/runtime-config returns
the current revision, document, and defaults. PUT /internal/runtime-config
accepts an expected_revision and a complete replacement document. Fetch the
current document first and preserve unrelated entries. Revision mismatch is
HTTP 409; unknown keys, out-of-range numbers, and incorrect types are rejected.
Agents with the runtime_config_v1 capability request effective settings every
60 seconds, and again when the Discord session becomes bound. Guest responses
do not contain account overrides.

Example (illustrative only; do not apply blindly):
```json
{
  "expected_revision": 0,
  "document": {
    "global": {},
    "channels": {
      "stable": {"recording_enabled": false, "live_sharing_enabled": false},
      "beta": {"recording_enabled": true, "auto_recording_enabled": true, "clip_buffer_enabled": true, "live_sharing_enabled": true}
    },
    "overlay_safety": {
      "123456789012345678": "stop"
    }
  }
}
```

Use "stop" to quarantine a bound Discord account's Yummi overlay. Use
"request_remove" for the same quarantine plus a local removal recommendation.
The device releases input blocking and hides the input shield, rejects overlay
commands, stops Yummi widget processes belonging to the current Windows session,
and prevents new installs and automatic updates. The local safety marker
survives a Relay disconnect and Agent restart. A verified bound-account config
can lift the restriction; guest config cannot lift it. A widget package can
only be removed after the local user explicitly confirms removal in Agent.
Other packages, Game Bar itself, certificates, recording files, and the Agent
session are not removed. Account overrides cannot grant remote commands or
capture permissions. Removal is never a server-executed shell command.

Recording, auto recording, clip buffer and live sharing are independent
availability controls; enabling a flag does not bypass user consent or start
manual capture. Existing user auto-record preferences still determine auto
recording. Turning capture off stops the affected capture without deleting
saved recordings. Live owner permission is still required; Relay blocks new
live grants and leases when disabled. Defaults preserve existing behavior
until an operator chooses a channel override. Existing builds without the
capability cannot enforce local overlay or recording flags.

## Recording encoder
New manual/automatic recordings default to HEVC (H.265) at up to 1920×1080,
60 fps and 6 Mbps. If encoder creation fails, H.264 at 8 Mbps is tried,
followed by smaller H.264 profiles. Late HEVC frame/finish errors make
subsequent recordings use H.264 for the remainder of this Agent process
without overwriting the failed file. Windows requests hardware acceleration;
actual hardware availability is machine-dependent. The existing rolling
clip buffer stays H.264 for MediaComposition compatibility, and live SFU
remains unchanged. Profiles are pinned per capture (including all rolling
segments). Remote changes apply to the next capture, not the active file.
The active recording status and recording session metadata expose the
selected codec and target settings.

| Key | Default | Allowed |
|---|---:|---|
| recording_prefer_hevc | true | boolean |
| recording_max_width | 1920 | even 640–3840 |
| recording_max_height | 1080 | even 360–2160 |
| recording_fps | 60 | 15–60 |
| recording_hevc_bitrate | 6000000 | 1000000–30000000 |
| recording_h264_bitrate | 8000000 | 1000000–30000000 |

The capture library crops mismatched DirectX surfaces rather than scaling
them. When geometry differs, Agent uses an explicit whole-frame BGRA
resampling path; native-sized frames continue using DirectX. This fallback
may cost additional CPU and requires Windows performance/orientation testing.

## Login reminder on startup
An online, unbound Agent checks the reminder after verified config and the session restoration grace period. No prior login marker is required. Fresh installs, expired sessions and background startup/reconnect use the same path. The persisted 24-hour default cooldown, explicit manual logout and opt-out are respected. The installer opens the main window independently of the reminder; browser OAuth opens only on a user action.

## Startup and update window diagnostics
Automatic updates resample main-window visibility immediately before the updater handoff. A visible window is reopened; a tray-hidden/absent window stays hidden. The explicit manual beta action still requests a visible restart. The updater includes a random launch ID in both normal and rollback launches. Logs correlate the pre-update window state with post-launch actual visibility, presence, minimized state, and match result. Normal startup and interactive installer launch outcomes are also logged, including missing windows and retries. Records remain local until a linked Agent uploads diagnostics; these are window-state observations, not proof that WebView rendering was successful.

## Legacy update track migration
A current 0.8.0 agent with local stable-channel selection may install a signed stable 0.7.x release at or above 0.7.42, with the exact stable release label and normal rollout/minimum-version checks. No other downgrade or cross-channel install is permitted. The dev bridge stays on dev until the user selects another channel. Agents built before this rule and already stuck on stable 0.8.0 need the official stable installer once, because their old updater rejects the lower semver before downloading it.


## Runtime update policy
| Key | Default | Effect |
|---|---|---|
| auto_update_enabled | true | Relay permission for scheduled auto-updates; local auto-update opt-out still wins. |
| downgrade_protection_enabled | true | Reject older versions and prerelease sequence rollback, except the separately controlled legacy migration. |
| legacy_stable_migration_enabled | true | Permit the narrow 0.8.0 to 0.7.x (>=0.7.42) stable migration. |

Turning downgrade protection off permits a strictly older, signed manifest on the locally selected track; it never selects a different track or accepts unsigned files. Turning both downgrade protection on and legacy migration off prohibits rollback, including the special migration. The flags do not force a specific version or override local auto-update preferences. An automatic check waits for a verified runtime-config response on startup; the flags and selected channel are checked again before the updater process is started. Explicit manual beta updates remain available but obey the downgrade policy. Extension fields are sent only to Agents advertising runtime_update_policy_v1; existing strict v1 clients continue receiving their previous settings. A new Agent connected to an old Relay uses defaults for the absent extension fields.

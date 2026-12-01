//! The promoted release may reuse the exact candidate executable. Resolve the
//! installed identity consistently for UI, updater and every telemetry frame.
use serde::{Deserialize, Serialize};
use std::{fs::File, io::Read};

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct ReleaseIdentity {
    pub(crate) app_version: String,
    pub(crate) release_label: String,
    pub(crate) release_channel: String,
    pub(crate) build_id: String,
    pub(crate) git_commit: String,
    pub(crate) release_identity_source: &'static str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstalledMetadata {
    version: String,
    release_label: String,
    channel: String,
    build_id: String,
    commit: String,
}

const MAX_METADATA_BYTES: u64 = 4096;

fn valid_text(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b))
}

fn resolve(embedded: ReleaseIdentity, raw: Option<&[u8]>) -> ReleaseIdentity {
    let Some(meta) = raw.and_then(|raw| serde_json::from_slice::<InstalledMetadata>(raw).ok())
    else {
        return embedded;
    };
    if meta.version != embedded.app_version
        || !matches!(meta.channel.as_str(), "stable" | "beta" | "dev")
        || !valid_text(&meta.release_label, 128)
        || !valid_text(&meta.build_id, 128)
        || !valid_text(&meta.commit, 128)
        || (embedded.build_id != "local" && meta.build_id != embedded.build_id)
        || (embedded.git_commit != "unknown" && meta.commit != embedded.git_commit)
        || !match meta.channel.as_str() {
            "stable" => meta.release_label == meta.version,
            "beta" => meta
                .release_label
                .starts_with(&format!("{}-beta.", meta.version)),
            "dev" => {
                meta.release_label
                    .starts_with(&format!("{}-dev.", meta.version))
                    || meta
                        .release_label
                        .starts_with(&format!("{}-candidate.", meta.version))
            }
            _ => false,
        }
    {
        return embedded;
    }
    ReleaseIdentity {
        app_version: meta.version,
        release_label: meta.release_label,
        release_channel: meta.channel,
        build_id: meta.build_id,
        git_commit: meta.commit,
        release_identity_source: "installed",
    }
}

pub(crate) fn current() -> ReleaseIdentity {
    let embedded = ReleaseIdentity {
        app_version: env!("CARGO_PKG_VERSION").into(),
        release_label: option_env!("YUMMI_AGENT_RELEASE_LABEL")
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .into(),
        release_channel: option_env!("YUMMI_AGENT_RELEASE_CHANNEL")
            .unwrap_or("stable")
            .into(),
        build_id: option_env!("YUMMI_AGENT_BUILD_ID")
            .unwrap_or("local")
            .into(),
        git_commit: option_env!("YUMMI_AGENT_GIT_COMMIT")
            .unwrap_or("unknown")
            .into(),
        release_identity_source: "embedded",
    };
    // Read a small bounded file each time: a same-binary promotion can update
    // its metadata without restarting the process. No cached stale channel.
    let raw = std::env::current_exe().ok().and_then(|exe| {
        let path = exe.parent()?.join(".yummi-release.json");
        let file = File::open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_METADATA_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() as u64 <= MAX_METADATA_BYTES).then_some(bytes)
    });
    resolve(embedded, raw.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn candidate() -> ReleaseIdentity {
        ReleaseIdentity {
            app_version: "0.8.0".into(),
            release_label: "0.8.0-candidate.359".into(),
            release_channel: "dev".into(),
            build_id: "20261201.359".into(),
            git_commit: "13cd462".into(),
            release_identity_source: "embedded",
        }
    }
    fn metadata(channel: &str, label: &str, build: &str, commit: &str, version: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"version":version,"channel":channel,"releaseLabel":label,"buildId":build,"commit":commit})).unwrap()
    }
    #[test]
    fn candidate_promoted_to_stable_and_beta() {
        for (channel, label) in [("stable", "0.8.0"), ("beta", "0.8.0-beta.68")] {
            let raw = metadata(channel, label, "20261201.359", "13cd462", "0.8.0");
            let got = resolve(candidate(), Some(&raw));
            assert_eq!(got.release_channel, channel);
            assert_eq!(got.release_label, label);
            assert_eq!(got.release_identity_source, "installed");
        }
    }
    #[test]
    fn missing_malformed_or_stale_metadata_falls_back() {
        assert_eq!(resolve(candidate(), None), candidate());
        assert_eq!(resolve(candidate(), Some(b"{}")), candidate());
        for (channel, label, build, commit, version) in [
            ("stable", "0.8.0", "old", "13cd462", "0.8.0"),
            ("stable", "0.8.0", "20261201.359", "bad", "0.8.0"),
            ("stable", "0.7.40", "20261201.359", "13cd462", "0.7.40"),
            ("beta", "0.8.0", "20261201.359", "13cd462", "0.8.0"),
        ] {
            let raw = metadata(channel, label, build, commit, version);
            assert_eq!(resolve(candidate(), Some(&raw)), candidate());
        }
    }
}

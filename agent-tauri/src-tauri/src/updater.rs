use std::{
    collections::BTreeMap,
    fs,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use futures_util::StreamExt;
use reqwest::{redirect::Policy, Client};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};
use tokio::time::sleep;
use url::Url;
use uuid::Uuid;

use crate::{
    config::Config,
    error::{AgentError, AgentResult},
    http_diagnostics::{safe_url, status_detail, transport_detail},
    lcu::{lockfile_path_nonblocking, LcuClient},
    state::AppState,
};

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateTarget {
    version: String,
    url: Option<String>,
    patch_url: Option<String>,
    patch_from: Option<String>,
    sha256: Option<String>,
    patch_sha256: Option<String>,
    executable: Option<String>,
    signature: Option<String>,
    channel: Option<String>,
    release_label: Option<String>,
    build_id: Option<String>,
    commit: Option<String>,
    rollout_percent: Option<u8>,
    min_version: Option<String>,
    blocked_versions: Option<Vec<String>>,
    publisher_thumbprint: Option<String>,
    files: Option<Vec<UpdateFile>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateFile {
    path: String,
    sha256: String,
    size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateManifest {
    tauri: Option<UpdateTarget>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BetaReleaseInfo {
    pub(crate) version: String,
    pub(crate) release_label: String,
    pub(crate) build_id: String,
    pub(crate) commit: String,
    pub(crate) installer_url: String,
}

const MAX_UPDATE_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_UPDATE_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 4_096;
const OFFICIAL_UPDATE_HOST: &str = "yummi.gg";
const LEGACY_UPDATE_HOST: &str = "yummi.duckdns.org";
const BETA_UPDATE_MANIFEST_URL: &str =
    "https://yummi.gg/agent/releases/tauri/beta/version.json";
const BETA_INSTALLER_URL: &str =
    "https://yummi.gg/agent/releases/tauri/beta/latest-setup.exe";
const AUTO_UPDATE_INITIAL_DELAY: Duration = Duration::from_secs(2);
const AUTO_UPDATE_RECHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);
const AUTO_UPDATE_RETRY_DELAYS: [Duration; 5] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(2 * 60),
    Duration::from_secs(5 * 60),
];

fn next_update_check_delay(consecutive_failures: &mut usize, check_succeeded: bool) -> Duration {
    if check_succeeded {
        *consecutive_failures = 0;
        return AUTO_UPDATE_RECHECK_INTERVAL;
    }
    let delay =
        AUTO_UPDATE_RETRY_DELAYS[(*consecutive_failures).min(AUTO_UPDATE_RETRY_DELAYS.len() - 1)];
    *consecutive_failures = (*consecutive_failures + 1).min(AUTO_UPDATE_RETRY_DELAYS.len());
    delay
}

#[cfg(windows)]
struct WindowsUpdateMutex(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl WindowsUpdateMutex {
    fn acquire() -> AgentResult<Self> {
        use windows::{core::w, Win32::Foundation, Win32::System::Threading::CreateMutexW};

        let handle = unsafe { CreateMutexW(None, true, w!("Local\\YummiLcuAgentUpdate")) }
            .map_err(|error| AgentError::Update(format!("업데이트 잠금 생성 실패: {error}")))?;
        if unsafe { Foundation::GetLastError() } == Foundation::ERROR_ALREADY_EXISTS {
            let _ = unsafe { Foundation::CloseHandle(handle) };
            return Err(AgentError::Update("이미 업데이트가 진행 중입니다.".into()));
        }
        Ok(Self(handle))
    }

    fn hold_until_process_exit(self) {
        std::mem::forget(self);
    }
}

#[cfg(windows)]
impl Drop for WindowsUpdateMutex {
    fn drop(&mut self) {
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
    }
}

impl UpdateManifest {
    fn select_tauri(self) -> Option<UpdateTarget> {
        self.tauri
    }
}

fn canonical_json(value: &Value) -> AgentResult<String> {
    Ok(match value {
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => serde_json::to_string(value)?,
        Value::Array(values) => {
            let mut out = String::from("[");
            for (index, item) in values.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item)?);
            }
            out.push(']');
            out
        }
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map.iter().collect();
            let mut out = String::from("{");
            for (index, (key, item)) in sorted.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key)?);
                out.push(':');
                out.push_str(&canonical_json(item)?);
            }
            out.push('}');
            out
        }
    })
}

fn decode_base64_fixed<const N: usize>(label: &str, raw: &str) -> AgentResult<[u8; N]> {
    let decoded = BASE64_STANDARD
        .decode(raw.trim())
        .map_err(|_| AgentError::Update(format!("{label} base64 형식이 올바르지 않습니다.")))?;
    decoded
        .try_into()
        .map_err(|_| AgentError::Update(format!("{label} 길이가 올바르지 않습니다.")))
}

fn manifest_public_key() -> AgentResult<[u8; 32]> {
    let raw = option_env!("YUMMI_AGENT_MANIFEST_PUBLIC_KEY")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            AgentError::Update("업데이트 manifest 공개키가 빌드에 설정되지 않았습니다.".into())
        })?;
    decode_base64_fixed("manifest public key", raw)
}

pub(crate) fn verify_manifest_payload_signature(
    target: &Value,
    signature: &str,
) -> AgentResult<()> {
    let public_key = manifest_public_key()?;
    verify_tauri_manifest_signature_with_key(target, signature, &public_key)
}

fn verify_tauri_manifest_signature_with_key(
    target: &Value,
    signature: &str,
    public_key: &[u8; 32],
) -> AgentResult<()> {
    let signature_bytes = decode_base64_fixed::<64>("manifest signature", signature)?;
    let verifying_key = VerifyingKey::from_bytes(public_key)
        .map_err(|_| AgentError::Update("업데이트 manifest 공개키가 올바르지 않습니다.".into()))?;
    let signature = Signature::from_bytes(&signature_bytes);
    let payload = canonical_json(target)?;
    verifying_key
        .verify(payload.as_bytes(), &signature)
        .map_err(|_| AgentError::Update("업데이트 manifest 서명 검증 실패".into()))
}

fn parse_signed_manifest(bytes: &[u8]) -> AgentResult<UpdateManifest> {
    let value: Value = serde_json::from_slice(bytes)?;
    let Some(mut tauri_value) = value.get("tauri").cloned() else {
        return Ok(UpdateManifest { tauri: None });
    };
    let object = tauri_value.as_object_mut().ok_or_else(|| {
        AgentError::Update("업데이트 manifest tauri 블록이 올바르지 않습니다.".into())
    })?;
    let signature = object
        .remove("signature")
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .ok_or_else(|| AgentError::Update("업데이트 manifest 서명이 없습니다.".into()))?;
    verify_manifest_payload_signature(&tauri_value, &signature)?;
    let mut target: UpdateTarget = serde_json::from_value(tauri_value)?;
    target.signature = Some(signature);
    Ok(UpdateManifest {
        tauri: Some(target),
    })
}

fn version_tuple(value: &str) -> Option<(u64, u64, u64)> {
    let value = value.trim();
    if value.is_empty() || value.len() > 32 {
        return None;
    }
    let parts = value.split('.').collect::<Vec<_>>();
    if parts.len() > 3 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    Some((
        parts[0].parse().ok()?,
        parts.get(1).map_or(Some(0), |part| part.parse().ok())?,
        parts.get(2).map_or(Some(0), |part| part.parse().ok())?,
    ))
}

fn is_older(left: &str, right: &str) -> bool {
    match (version_tuple(left), version_tuple(right)) {
        (Some(left), Some(right)) => left < right,
        _ => false,
    }
}

fn update_channel_matches(target: &UpdateTarget, configured_channel: &str) -> bool {
    target.channel.as_deref().unwrap_or("stable") == configured_channel.trim()
}

fn numeric_identifier(value: &str) -> Option<Vec<u64>> {
    let value = value.trim();
    if value.is_empty() || value.len() > 64 {
        return None;
    }
    let parts = value.split('.').collect::<Vec<_>>();
    if parts.len() > 4 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    parts.into_iter().map(|part| part.parse().ok()).collect()
}

fn release_sequence(label: &str, version: &str, channel: &str) -> Option<Vec<u64>> {
    let prefix = format!("{version}-{channel}.");
    numeric_identifier(label.trim().strip_prefix(&prefix)?)
}

fn is_stable_track_migration(
    current_version: &str,
    target: &UpdateTarget,
    configured_channel: &str,
) -> bool {
    configured_channel.trim() == "stable"
        && current_version.trim() == "0.8.0"
        && target.channel.as_deref() == Some("stable")
        && target.release_label.as_deref() == Some(target.version.as_str())
        && version_tuple(&target.version).is_some_and(|v| v.0 == 0 && v.1 == 7 && v.2 >= 42)
}

fn is_newer_target(
    target: &UpdateTarget,
    current_version: &str,
    current_release_label: &str,
    current_build_id: &str,
    configured_channel: &str,
) -> bool {
    let Some(remote_version) = version_tuple(&target.version) else {
        return false;
    };
    let Some(local_version) = version_tuple(current_version) else {
        return false;
    };
    if remote_version != local_version {
        // A previously published 0.8.0 build may be on the stable track.
        // Allow only the documented 0.8.0 -> maintained 0.7.x migration,
        // when the local configured channel is stable and the signed target
        // explicitly declares stable. All ordinary downgrade rules remain.
        return remote_version > local_version
            || is_stable_track_migration(current_version, target, configured_channel);
    }

    let channel = configured_channel.trim();
    if channel == "stable" {
        return false;
    }
    // Explicitly switching from stable/dev to beta must not be mistaken for an
    // already-installed beta merely because the semver or CI build ID matches.
    // After the switch has installed the beta release label, normal monotonic
    // beta sequence comparison applies again.
    if channel == "beta"
        && release_sequence(current_release_label, current_version, channel).is_none()
    {
        return true;
    }

    // For prerelease channels the published release sequence is the canonical
    // ordering. Build IDs describe a particular CI artifact and are not monotonic
    // across isolated/promoted releases (for example beta.47 may intentionally
    // reuse or rebuild an older candidate with a smaller run number).
    if let (Some(remote), Some(local)) = (
        target
            .release_label
            .as_deref()
            .and_then(|label| release_sequence(label, &target.version, channel)),
        release_sequence(current_release_label, current_version, channel),
    ) {
        return remote > local;
    }

    // Fall back to build IDs only when either side does not have a comparable
    // channel release label (developer/candidate builds, legacy manifests, etc.).
    if let (Some(remote), Some(local)) = (
        target.build_id.as_deref().and_then(numeric_identifier),
        numeric_identifier(current_build_id),
    ) {
        return remote > local;
    }

    false
}

fn rollout_bucket(seed: &str, version: &str) -> u8 {
    let mut hash = Sha256::new();
    hash.update(seed.as_bytes());
    hash.update(b":");
    hash.update(version.as_bytes());
    let digest = hash.finalize();
    digest[0] % 100
}

fn rollout_seed() -> String {
    std::env::current_exe()
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "yummi-lcu-tauri".into())
}

// A rollback is limited to a signed manifest on the configured release track.
// Do not reinstall the same release/build or accept ambiguous labels.
fn is_explicit_same_track_rollback(target: &UpdateTarget, current_version: &str, current_label: &str, current_build: &str, channel: &str) -> bool {
    let (Some(remote), Some(local)) = (version_tuple(&target.version), version_tuple(current_version)) else { return false; };
    if target.channel.as_deref() != Some(channel) { return false; }
    let Some(label) = target.release_label.as_deref() else { return false; };
    if channel == "stable" {
        return label == target.version && remote < local;
    }
    if !matches!(channel, "beta" | "dev") { return false; }
    let Some(remote_sequence) = release_sequence(label, &target.version, channel) else { return false; };
    if remote != local { return remote < local; }
    if let Some(local_sequence) = release_sequence(current_label, current_version, channel) {
        return remote_sequence < local_sequence;
    }
    // Legacy candidate builds can be compared by build ID if available.
    matches!((target.build_id.as_deref().and_then(numeric_identifier), numeric_identifier(current_build)), (Some(r), Some(l)) if r < l)
}

#[cfg(test)]
fn should_apply_target(target: &UpdateTarget, current_version: &str, current_release_label: &str, current_build_id: &str, config_channel: &str) -> bool {
    should_apply_target_with_policy(target, current_version, current_release_label, current_build_id, config_channel, true, true)
}

fn should_apply_target_with_policy(
    target: &UpdateTarget,
    current_version: &str,
    current_release_label: &str,
    current_build_id: &str,
    config_channel: &str,
    downgrade_protection: bool,
    legacy_migration: bool,
) -> bool {
    if !update_channel_matches(target, config_channel) {
        return false;
    }
    let migration = is_stable_track_migration(current_version, target, config_channel);
    let newer = is_newer_target(target, current_version, current_release_label, current_build_id, config_channel);
    let rollback = !downgrade_protection && is_explicit_same_track_rollback(
        target, current_version, current_release_label, current_build_id, config_channel
    );
    if !(rollback || (newer && (!migration || legacy_migration))) {
        return false;
    }
    if target
        .min_version
        .as_deref()
        .is_some_and(|min_version| is_older(current_version, min_version))
    {
        return false;
    }
    let blocked_current = target
        .blocked_versions
        .as_ref()
        .is_some_and(|versions| versions.iter().any(|version| version == current_version));
    if blocked_current {
        return true;
    }
    let percent = target.rollout_percent.unwrap_or(100).min(100);
    percent > 0 && rollout_bucket(&rollout_seed(), &target.version) < percent
}

fn verify_hash(bytes: &[u8], expected: &str) -> bool {
    let expected = expected.trim();
    let expected = expected.strip_prefix("0x").unwrap_or(expected);
    if expected.len() != 64 {
        return false;
    }
    let mut hash = Sha256::new();
    hash.update(bytes);
    format!("{:x}", hash.finalize()).eq_ignore_ascii_case(expected)
}

fn validate_hash(bytes: &[u8], expected: &str) -> AgentResult<()> {
    if verify_hash(bytes, expected) {
        Ok(())
    } else {
        Err(AgentError::Update("자동 업데이트 SHA-256 검증 실패".into()))
    }
}

pub(crate) async fn beta_release_info() -> AgentResult<BetaReleaseInfo> {
    let manifest_url = Url::parse(BETA_UPDATE_MANIFEST_URL).map_err(|error| {
        AgentError::Update(format!("beta manifest URL이 올바르지 않습니다: {error}"))
    })?;
    let client = Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|error| {
            AgentError::Update(format!("beta manifest 클라이언트 생성 실패: {error}"))
        })?;
    let bytes = download_limited(&client, manifest_url, MAX_UPDATE_MANIFEST_BYTES).await?;
    let target = parse_signed_manifest(&bytes)?
        .select_tauri()
        .ok_or_else(|| AgentError::Update("beta manifest에 Tauri 배포 정보가 없습니다.".into()))?;
    if target.channel.as_deref() != Some("beta") {
        return Err(AgentError::Update(
            "beta manifest 채널이 올바르지 않습니다.".into(),
        ));
    }
    let installer_url = Url::parse(BETA_INSTALLER_URL).map_err(|error| {
        AgentError::Update(format!("beta 설치 파일 URL이 올바르지 않습니다: {error}"))
    })?;
    validate_update_download_url(&installer_url)?;

    Ok(BetaReleaseInfo {
        version: target.version,
        release_label: target.release_label.unwrap_or_else(|| "beta".into()),
        build_id: target.build_id.unwrap_or_else(|| "unknown".into()),
        commit: target.commit.unwrap_or_else(|| "unknown".into()),
        installer_url: installer_url.to_string(),
    })
}

pub(crate) fn beta_installer_url() -> &'static str {
    BETA_INSTALLER_URL
}

fn validate_update_download_url(url: &Url) -> AgentResult<()> {
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || (url.host_str() != Some(OFFICIAL_UPDATE_HOST)
            && url.host_str() != Some(LEGACY_UPDATE_HOST))
        || !url.path().starts_with("/agent/")
    {
        return Err(AgentError::Update(
            "업데이트 다운로드는 공식 HTTPS /agent/ URL만 허용됩니다.".into(),
        ));
    }
    Ok(())
}

fn safe_extract<R: Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    output: &Path,
) -> AgentResult<()> {
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(AgentError::Update("업데이트 ZIP 파일 수 제한 초과".into()));
    }
    let mut extracted_bytes = 0_u64;
    for index in 0..archive.len() {
        let mut file = archive
            .by_index(index)
            .map_err(|error| AgentError::Update(error.to_string()))?;
        let Some(name) = file.enclosed_name() else {
            continue;
        };
        extracted_bytes = extracted_bytes
            .checked_add(file.size())
            .filter(|size| *size <= MAX_EXTRACTED_BYTES)
            .ok_or_else(|| AgentError::Update("업데이트 ZIP 압축 해제 크기 제한 초과".into()))?;
        let destination = output.join(name);
        if file.is_dir() {
            fs::create_dir_all(&destination)?;
        } else {
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut output_file = fs::File::create(destination)?;
            std::io::copy(&mut file, &mut output_file)?;
        }
    }
    Ok(())
}

fn validate_manifest_file_path(path: &str) -> AgentResult<PathBuf> {
    let relative = Path::new(path);
    if relative.is_absolute()
        || path.contains('\0')
        || relative
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(AgentError::Update(
            "업데이트 파일 목록 경로가 올바르지 않습니다.".into(),
        ));
    }
    Ok(relative.to_owned())
}

fn validate_manifest_files(root: &Path, files: Option<&[UpdateFile]>) -> AgentResult<()> {
    let Some(files) = files else {
        return Ok(());
    };
    if files.len() > MAX_ARCHIVE_ENTRIES {
        return Err(AgentError::Update("업데이트 파일 목록 제한 초과".into()));
    }
    for file in files {
        let relative = validate_manifest_file_path(&file.path)?;
        let path = root.join(relative);
        let metadata = fs::metadata(&path).map_err(|error| {
            AgentError::Update(format!(
                "업데이트 파일을 확인하지 못했습니다: {} ({error})",
                file.path
            ))
        })?;
        if !metadata.is_file() || metadata.len() != file.size {
            return Err(AgentError::Update(format!(
                "업데이트 파일 크기가 올바르지 않습니다: {}",
                file.path
            )));
        }
        let bytes = fs::read(&path)?;
        validate_hash(&bytes, &file.sha256)?;
    }
    Ok(())
}

fn normalize_thumbprint(raw: &str) -> Option<String> {
    let normalized = raw
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .collect::<String>()
        .to_ascii_lowercase();
    (normalized.len() == 40 || normalized.len() == 64).then_some(normalized)
}

fn embedded_publisher_thumbprint() -> Option<String> {
    option_env!("YUMMI_AGENT_WINDOWS_SIGNING_THUMBPRINT").and_then(normalize_thumbprint)
}

fn expected_publisher_thumbprint(target: &UpdateTarget) -> AgentResult<Option<String>> {
    // The signed update manifest is the trust root for every release channel.
    // Authenticode publisher pinning is an additional check when a publisher
    // thumbprint is embedded in the Agent (or carried by the signed manifest),
    // but unsigned deployments must not make the stable updater unusable.
    Ok(embedded_publisher_thumbprint().or_else(|| {
        target
            .publisher_thumbprint
            .as_deref()
            .and_then(normalize_thumbprint)
    }))
}

fn ps_single_quoted(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "''"))
}

fn windows_signature_check_cmd(source: &Path, expected_thumbprint: Option<&str>) -> String {
    let Some(expected_thumbprint) = expected_thumbprint else {
        return String::new();
    };
    let source = ps_single_quoted(source);
    format!(
        "powershell -NoProfile -ExecutionPolicy Bypass -Command \"$sig = Get-AuthenticodeSignature -LiteralPath {}; if ($sig.Status -ne 'Valid') {{ exit 11 }}; if ($sig.SignerCertificate.Thumbprint.ToLowerInvariant() -ne '{}') {{ exit 12 }}\"\r\n\
         if errorlevel 1 goto restore\r\n",
        source, expected_thumbprint
    )
}

async fn download_limited(client: &Client, url: Url, max_bytes: usize) -> AgentResult<Vec<u8>> {
    let url_label = safe_url(&url);
    let response = client.get(url).send().await.map_err(|error| {
        AgentError::Update(format!(
            "업데이트 다운로드 연결 실패 (method=GET endpoint={url_label} {})",
            transport_detail(&error)
        ))
    })?;
    let status = response.status();
    if !status.is_success() {
        return Err(AgentError::Update(format!(
            "업데이트 다운로드 실패 (method=GET endpoint={url_label} {})",
            status_detail(status)
        )));
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(AgentError::Update(format!(
            "업데이트 다운로드 크기 제한 초과 (method=GET endpoint={url_label} {} content_length={})",
            status_detail(status),
            response.content_length().unwrap_or_default()
        )));
    }
    let mut bytes = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| {
            AgentError::Update(format!(
                "업데이트 다운로드 읽기 실패 (method=GET endpoint={url_label} {} {})",
                status_detail(status),
                transport_detail(&error)
            ))
        })?;
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(AgentError::Update(format!(
                "업데이트 다운로드 크기 제한 초과 (method=GET endpoint={url_label} {} received_bytes>{max_bytes})",
                status_detail(status)
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn installed_release_identity() -> (String, String, String) {
    let identity = crate::release_identity::current();
    (identity.release_label, identity.build_id, identity.git_commit)
}

fn current_build_matches_target(target: &UpdateTarget) -> bool {
    let (_, current_build, current_commit) = installed_release_identity();
    target.build_id.as_deref() == Some(current_build.as_str())
        && target.commit.as_deref() == Some(current_commit.as_str())
}

fn persist_release_identity(target_dir: &Path, target: &UpdateTarget) -> AgentResult<()> {
    let installed_release = serde_json::json!({
        "version": target.version,
        "releaseLabel": target.release_label,
        "channel": target.channel,
        "buildId": target.build_id,
        "commit": target.commit,
    });
    fs::write(
        target_dir.join(".yummi-release.json"),
        serde_json::to_vec_pretty(&installed_release)
            .map_err(|error| AgentError::Update(format!("릴리즈 메타데이터 생성 실패: {error}")))?,
    )?;
    Ok(())
}

enum ApplyUpdateOutcome {
    Installed,
    NoUpdate,
    Blocked(String),
}

fn resolve_update_window(present: bool, visible: Option<bool>, initial_visible: bool) -> bool {
    present && visible.unwrap_or(initial_visible)
}

fn update_restart_args(reopen: bool, launch_id: Uuid) -> String {
    format!("{} --post-update-launch={launch_id}", if reopen { "" } else { " --background" })
}

async fn apply_update(
    manifest: UpdateManifest,
    app: &AppHandle,
    state: &AppState,
    config: &Config,
    reopen_window_after_update: bool,
    manual_beta: bool,
) -> AgentResult<ApplyUpdateOutcome> {
    let Some(target_manifest) = manifest.select_tauri() else {
        return Ok(ApplyUpdateOutcome::NoUpdate);
    };
    let current_version = env!("CARGO_PKG_VERSION");
    let (current_release_label, current_build_id, _) = installed_release_identity();
    let settings = state.runtime_settings();
    if !manual_beta && !settings.auto_update_enabled {
        return Ok(ApplyUpdateOutcome::Blocked("runtime_auto_update_disabled".into()));
    }
    if !should_apply_target_with_policy(
        &target_manifest,
        current_version,
        &current_release_label,
        &current_build_id,
        &config.update_channel,
        settings.downgrade_protection_enabled,
        settings.legacy_stable_migration_enabled,
    ) {
        return Ok(ApplyUpdateOutcome::NoUpdate);
    }
    match update_block_reason(config).await {
        Ok(Some(reason)) => {
            state
                .report_update_diagnostic("blocked", &reason, Some(target_manifest.version.clone()))
                .await;
            state
                .log(
                    app,
                    format!(
                        "새 버전 {}이 있지만 게임 진행 중이라 업데이트를 보류합니다.",
                        target_manifest.version
                    ),
                )
                .await;
            return Ok(ApplyUpdateOutcome::Blocked(reason));
        }
        Ok(None) => {}
        Err(error) => {
            let detail = format!("게임 진행 상태 확인 실패; 업데이트는 계속합니다: {error}");
            state
                .report_update_diagnostic(
                    "block_check_failed",
                    &detail,
                    Some(target_manifest.version.clone()),
                )
                .await;
            state
                .record_flight("updater", format!("block_check_failed: {error}"))
                .await;
        }
    }

    let executable_name = target_manifest
        .executable
        .as_deref()
        .unwrap_or("yummi-lcu-tauri.exe");
    if !executable_name.eq_ignore_ascii_case("yummi-lcu-tauri.exe") {
        return Err(AgentError::Update(
            "Tauri 대상 실행 파일이 올바르지 않습니다.".into(),
        ));
    }
    let target = std::env::current_exe()
        .map_err(|error| AgentError::Update(format!("현재 실행 파일 확인 실패: {error}")))?;
    if !target
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(executable_name))
    {
        return Err(AgentError::Update(
            "현재 설치는 Tauri 배포물이 아닙니다.".into(),
        ));
    }
    let target_dir = target
        .parent()
        .ok_or_else(|| AgentError::Update("앱 폴더를 찾지 못했습니다.".into()))?;
    let legacy_update_lock = target_dir.join(".yummi-update.lock");

    let use_patch = target_manifest.patch_from.as_deref() == Some(current_version)
        && target_manifest.patch_url.is_some();
    let url = if use_patch {
        target_manifest.patch_url.as_deref()
    } else {
        target_manifest.url.as_deref()
    };
    let hash = if use_patch {
        target_manifest.patch_sha256.as_deref()
    } else {
        target_manifest.sha256.as_deref()
    };
    let (Some(url), Some(hash)) = (url, hash) else {
        return Ok(ApplyUpdateOutcome::NoUpdate);
    };
    let parsed = url::Url::parse(url)
        .map_err(|error| AgentError::Update(format!("업데이트 URL 오류: {error}")))?;
    validate_update_download_url(&parsed)?;
    let expected_thumbprint = expected_publisher_thumbprint(&target_manifest)?;

    state
        .report_update_diagnostic(
            "download_start",
            if use_patch { "patch" } else { "archive" },
            Some(target_manifest.version.clone()),
        )
        .await;
    state
        .set_update_message(
            app,
            Some(format!(
                "새 버전 {}을 다운로드하고 있습니다. 앱은 설치 후 자동으로 다시 시작됩니다.",
                target_manifest.version
            )),
        )
        .await;
    let client = Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|error| AgentError::Update(format!("업데이트 HTTP client 생성 실패: {error}")))?;
    let bytes = download_limited(&client, parsed, MAX_UPDATE_ARCHIVE_BYTES).await?;
    validate_hash(&bytes, hash)?;
    state
        .report_update_diagnostic(
            "download_success",
            format!("bytes={}", bytes.len()),
            Some(target_manifest.version.clone()),
        )
        .await;

    let work_root = std::env::temp_dir().join("yummi-lcu-update");
    fs::create_dir_all(&work_root)?;
    let work = work_root.join(Uuid::new_v4().to_string());
    fs::create_dir(&work)?;
    let extract = work.join("extract");
    fs::create_dir_all(&extract)?;
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|error| AgentError::Update(format!("업데이트 ZIP 오류: {error}")))?;
    safe_extract(&mut archive, &extract)?;
    validate_manifest_files(&extract, target_manifest.files.as_deref())?;

    let mut executable_candidates = vec![extract.join(executable_name)];
    for entry in fs::read_dir(&extract).map_err(|error| {
        AgentError::Update(format!("업데이트 압축 해제 경로 조회 실패: {error}"))
    })? {
        let entry = entry.map_err(|error| {
            AgentError::Update(format!("업데이트 압축 해제 항목 조회 실패: {error}"))
        })?;
        let path = entry.path();
        if path.is_dir() {
            executable_candidates.push(path.join(executable_name));
        }
    }
    let source = executable_candidates
        .into_iter()
        .find(|path| path.exists())
        .ok_or_else(|| AgentError::Update("업데이트 ZIP에 Tauri 실행 파일이 없습니다.".into()))?;
    let script = work.join("apply-update.cmd");
    let source_dir = source
        .parent()
        .ok_or_else(|| AgentError::Update("압축 해제 폴더를 찾지 못했습니다.".into()))?;
    // Persist the promoted release identity next to the executable. Candidate
    // binaries are reused for beta/stable promotion, so build-time environment
    // labels alone would otherwise keep showing `candidate.N` after promotion.
    persist_release_identity(source_dir, &target_manifest)?;
    let backup_dir = work.join("backup");
    let signature_check = windows_signature_check_cmd(&source, expected_thumbprint.as_deref());
    // The download may take minutes. Sample the window immediately before
    // handing off to the updater, not at the start of the download.
    let window = app.get_webview_window("main");
    let visible = window.as_ref().and_then(|w| w.is_visible().ok());
    let minimized = window.as_ref().and_then(|w| w.is_minimized().ok());
    let reopen = if manual_beta {
        reopen_window_after_update
    } else {
        resolve_update_window(window.is_some(), visible, reopen_window_after_update)
    };
    let launch_id = Uuid::new_v4();
    let restart_args = update_restart_args(reopen, launch_id);
    let detail = format!(
        "launch_id={launch_id} main_present={} visible={visible:?} minimized={minimized:?} initial_visible={reopen_window_after_update} expected_visible={reopen} manual_beta={manual_beta}",
        window.is_some()
    );
    state.report_update_diagnostic("install_start", &detail, Some(target_manifest.version.clone())).await;
    let script_text = format!(
        "@echo off\r\n\
         setlocal\r\n\
         timeout /t 2 /nobreak >nul\r\n\
         del /Q \"{}\" >nul 2>&1\r\n\
         taskkill /F /IM \"{}\" >nul 2>&1\r\n\
         set \"YUMMI_WAIT_COUNT=0\"\r\n\
         :wait_old_agent_exit\r\n\
         tasklist /FI \"IMAGENAME eq {}\" /NH 2>nul | find /I \"{}\" >nul\r\n\
         if errorlevel 1 goto old_agent_exited\r\n\
         set /A YUMMI_WAIT_COUNT+=1\r\n\
         if %YUMMI_WAIT_COUNT% GEQ 15 goto fail\r\n\
         taskkill /F /IM \"{}\" >nul 2>&1\r\n\
         timeout /t 1 /nobreak >nul\r\n\
         goto wait_old_agent_exit\r\n\
         :old_agent_exited\r\n\
         mkdir \"{}\" >nul 2>&1\r\n\
         robocopy \"{}\" \"{}\" /E /XF agent.json .yummi-update.lock >nul\r\n\
         if errorlevel 8 goto fail\r\n\
         {}\
         robocopy \"{}\" \"{}\" /E /XF agent.json >nul\r\n\
         if errorlevel 8 goto restore\r\n\
         if not exist \"{}\" goto restore\r\n\
         del /Q \"{}\" >nul 2>&1\r\n\
         start \"\" \"{}\"{}\r\n\
         rmdir /S /Q \"{}\" >nul 2>&1\r\n\
         del \"%~f0\"\r\n",
        legacy_update_lock.display(),
        executable_name,
        executable_name,
        executable_name,
        executable_name,
        backup_dir.display(),
        target_dir.display(),
        backup_dir.display(),
        signature_check,
        source_dir.display(),
        target_dir.display(),
        target.display(),
        legacy_update_lock.display(),
        target.display(),
        restart_args,
        backup_dir.display(),
    );
    let script_text = format!(
        "{}\
         exit /b 0\r\n\
         :restore\r\n\
         robocopy \"{}\" \"{}\" /E /XF agent.json .yummi-update.lock >nul\r\n\
         if exist \"{}\" del /Q \"{}\" >nul 2>&1\r\n\
         start \"\" \"{}\"{}\r\n\
         exit /b 1\r\n\
         :fail\r\n\
         if exist \"{}\" del /Q \"{}\" >nul 2>&1\r\n\
         exit /b 1\r\n",
        script_text,
        backup_dir.display(),
        target_dir.display(),
        legacy_update_lock.display(),
        legacy_update_lock.display(),
        target.display(),
        restart_args,
        legacy_update_lock.display(),
        legacy_update_lock.display(),
    );
    fs::write(&script, script_text)?;

    state
        .report_update_diagnostic(
            "install_start",
            "apply_script_spawn",
            Some(target_manifest.version.clone()),
        )
        .await;
    state
        .set_update_message(
            app,
            Some("업데이트를 설치하고 있습니다. 잠시 후 앱이 다시 시작됩니다."),
        )
        .await;

    // Re-evaluate after downloading: a remote stop, channel change or local
    // opt-out received during the download must prevent the handoff.
    let current_config = state.config.read().await.clone();
    let settings = state.runtime_settings();
    let allowed = current_config.update_channel == config.update_channel
        && (manual_beta || (current_config.auto_update_enabled && current_config.check_updates_on_startup && settings.auto_update_enabled))
        && should_apply_target_with_policy(&target_manifest, current_version, &current_release_label, &current_build_id, &current_config.update_channel, settings.downgrade_protection_enabled, settings.legacy_stable_migration_enabled);
    if !allowed {
        state.report_update_diagnostic("blocked", "update_policy_changed_before_install", Some(target_manifest.version.clone())).await;
        state.set_update_message(app, Some("업데이트 정책이 변경되어 설치를 보류했습니다.".into())).await;
        let _ = fs::remove_dir_all(&work);
        return Ok(ApplyUpdateOutcome::Blocked("update_policy_changed_before_install".into()));
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let update_mutex = WindowsUpdateMutex::acquire()?;
        std::process::Command::new("cmd.exe")
            .args(["/C", script.to_string_lossy().as_ref()])
            .creation_flags(0x08000000)
            .spawn()
            .map_err(|error| AgentError::Update(format!("업데이트 실행 실패: {error}")))?;
        update_mutex.hold_until_process_exit();
    }
    state
        .report_update_diagnostic(
            "install_success",
            "apply_script_spawned",
            Some(target_manifest.version.clone()),
        )
        .await;
    Ok(ApplyUpdateOutcome::Installed)
}

pub(crate) async fn auto_update_on_startup(app: AppHandle, state: Arc<AppState>) {
    let mut shutdown = state.shutdown_receiver();
    if !wait_for_update_check(&mut shutdown, AUTO_UPDATE_INITIAL_DELAY).await {
        return;
    }
    let mut consecutive_failures = 0;
    loop {
        let mut check_succeeded = true;
        let config = state.config.read().await.clone();
        if !config.check_updates_on_startup {
            state
                .report_update_diagnostic("blocked", "check_updates_on_startup=false", None)
                .await;
        } else if !config.auto_update_enabled {
            state
                .report_update_diagnostic("blocked", "auto_update_enabled=false", None)
                .await;
        } else if !state.runtime_config.read().unwrap_or_else(|e| e.into_inner()).received {
            // No verified policy yet. Retry quickly rather than applying a
            // release before the remote kill switch is known.
            state.report_update_diagnostic("blocked", "runtime_update_policy_pending", None).await;
            check_succeeded = false;
        } else if !state.runtime_settings().auto_update_enabled {
            state.report_update_diagnostic("blocked", "runtime_auto_update_disabled", None).await;
        } else if let Some(url) = config.update_manifest_url.clone() {
            // Preserve the user's current UI state across an automatic update.
            // Previously every scheduled update restarted with --background, so an
            // open desktop window appeared to vanish as soon as the update applied.
            let reopen_window_after_update = app
                .get_webview_window("main")
                .and_then(|window| window.is_visible().ok())
                .unwrap_or(false);
            check_succeeded =
                check_and_apply_update(&url, &config, &app, &state, reopen_window_after_update)
                    .await;
            if *shutdown.borrow() {
                return;
            }
        } else {
            state
                .report_update_diagnostic("blocked", "manifest_url_missing", None)
                .await;
        }
        let delay = next_update_check_delay(&mut consecutive_failures, check_succeeded);
        if !wait_for_update_check(&mut shutdown, delay).await {
            return;
        }
    }
}

pub(crate) async fn check_and_apply_update(
    url: &str,
    config: &Config,
    app: &AppHandle,
    state: &AppState,
    reopen_window_after_update: bool,
) -> bool {
    check_and_apply_update_inner(url, config, app, state, reopen_window_after_update, false).await
}

pub(crate) async fn check_and_apply_beta_update(
    url: &str,
    config: &Config,
    app: &AppHandle,
    state: &AppState,
    reopen_window_after_update: bool,
) -> bool {
    check_and_apply_update_inner(url, config, app, state, reopen_window_after_update, true).await
}

async fn check_and_apply_update_inner(
    url: &str,
    config: &Config,
    app: &AppHandle,
    state: &AppState,
    reopen_window_after_update: bool,
    manual_beta: bool,
) -> bool {
    state
        .report_update_diagnostic(
            "update_check",
            if manual_beta {
                "manual_beta"
            } else {
                "scheduled"
            },
            None,
        )
        .await;
    let parsed = match Url::parse(url) {
        Ok(parsed) => parsed,
        Err(error) => {
            let summary = format!("manifest URL parse failed: {error}");
            state
                .report_update_diagnostic("failure", &summary, None)
                .await;
            state.record_flight("updater_error", &summary).await;
            state
                .log(app, format!("자동 업데이트 설정 URL 오류: {error}"))
                .await;
            state
                .report_unexpected_error("updater", "manifest_url_invalid", &summary)
                .await;
            if manual_beta {
                state
                    .set_update_message(
                        app,
                        Some("베타 업데이트 확인에 실패했습니다. 연결 상태와 로그를 확인한 뒤 다시 시도하세요."),
                    )
                    .await;
            }
            return false;
        }
    };
    if parsed.scheme() != "https"
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        state
            .report_update_diagnostic("failure", "manifest_url_rejected", None)
            .await;
        state
            .record_flight("updater_error", "manifest_url_rejected")
            .await;
        state
            .log(app, "자동 업데이트 manifest URL 보안 검증 실패")
            .await;
        state
            .report_unexpected_error(
                "updater",
                "manifest_url_rejected",
                "manifest URL failed security validation",
            )
            .await;
        if manual_beta {
            state
                .set_update_message(
                    app,
                    Some("베타 업데이트 확인에 실패했습니다: manifest URL 보안 검증 실패"),
                )
                .await;
        }
        return false;
    }
    let client = match Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            let summary = format!("HTTP client build failed: {error}");
            state
                .report_update_diagnostic("failure", &summary, None)
                .await;
            state.record_flight("updater_error", &summary).await;
            state
                .log(app, format!("자동 업데이트 HTTP 준비 실패: {error}"))
                .await;
            state
                .report_unexpected_error("updater", "http_client_build_failed", &summary)
                .await;
            if manual_beta {
                state
                    .set_update_message(
                        app,
                        Some("베타 업데이트 확인에 실패했습니다. 연결 상태와 로그를 확인한 뒤 다시 시도하세요."),
                    )
                    .await;
            }
            return false;
        }
    };
    // Interactive beta apply retries transient network resets (e.g. Windows
    // 10054); scheduled automatic checks already retry on their own interval.
    let mut manifest_result =
        download_limited(&client, parsed.clone(), MAX_UPDATE_MANIFEST_BYTES).await;
    if manual_beta {
        for attempt in 1..=2 {
            let retryable = manifest_result.as_ref().err().is_some_and(|error| {
                let detail = error.to_string();
                detail.contains("transport=connect")
                    || detail.contains("transport=timeout")
                    || detail.contains("transport=request")
            });
            if !retryable {
                break;
            }
            state
                .report_update_diagnostic("manifest_retry", format!("attempt={attempt}"), None)
                .await;
            sleep(Duration::from_secs(attempt * 2)).await;
            manifest_result =
                download_limited(&client, parsed.clone(), MAX_UPDATE_MANIFEST_BYTES).await;
        }
    }
    let bytes = match manifest_result {
        Ok(bytes) => bytes,
        Err(error) => {
            let summary = error.to_string();
            state
                .report_update_diagnostic("failure", format!("manifest_download: {summary}"), None)
                .await;
            state
                .record_flight(
                    "updater_error",
                    format!("manifest_download_failed: {summary}"),
                )
                .await;
            state
                .log(app, format!("자동 업데이트 확인 실패: {summary}"))
                .await;
            if manual_beta {
                state
                    .set_update_message(
                        app,
                        Some("베타 업데이트 확인에 실패했습니다. 연결 상태와 로그를 확인한 뒤 다시 시도하세요."),
                    )
                    .await;
            }
            return false;
        }
    };
    let manifest = match parse_signed_manifest(&bytes) {
        Ok(manifest) => manifest,
        Err(error) => {
            state
                .report_update_diagnostic(
                    "failure",
                    format!("manifest_verification: {error}"),
                    None,
                )
                .await;
            state
                .log(app, format!("자동 업데이트 manifest 검증 실패: {error}"))
                .await;
            // Local developer builds intentionally omit the production signing key.
            // In signed builds, however, verification failure is actionable.
            if option_env!("YUMMI_AGENT_MANIFEST_PUBLIC_KEY").is_some() {
                state
                    .report_unexpected_error(
                        "updater",
                        "manifest_verification_failed",
                        error.to_string(),
                    )
                    .await;
            }
            if manual_beta {
                state
                    .set_update_message(
                        app,
                        Some("베타 업데이트 확인에 실패했습니다. 연결 상태와 로그를 확인한 뒤 다시 시도하세요."),
                    )
                    .await;
            }
            return false;
        }
    };
    let mut promoted_matching_build = false;
    if let Some(target) = manifest.tauri.clone() {
        // A promoted beta/stable release may reuse the exact candidate binary.
        // In that case no executable update is necessary, but the runtime release
        // identity must still be synchronized from the signed manifest.
        let policy = state.runtime_settings();
        let (local_label, local_build, _) = installed_release_identity();
        if update_channel_matches(&target, &config.update_channel)
            && target.version == env!("CARGO_PKG_VERSION")
            && current_build_matches_target(&target)
            && (target.release_label.as_deref() == Some(local_label.as_str())
                || should_apply_target_with_policy(&target, env!("CARGO_PKG_VERSION"), &local_label, &local_build, &config.update_channel, policy.downgrade_protection_enabled, policy.legacy_stable_migration_enabled))
        {
            if let Ok(executable) = std::env::current_exe() {
                if let Some(dir) = executable.parent() {
                    if persist_release_identity(dir, &target).is_ok() {
                        promoted_matching_build = true;
                        state
                            .set_release_identity(
                                app,
                                target.version.clone(),
                                target
                                    .release_label
                                    .clone()
                                    .unwrap_or_else(|| target.version.clone()),
                                target.channel.clone().unwrap_or_else(|| "stable".into()),
                                target.build_id.clone().unwrap_or_else(|| "unknown".into()),
                                target.commit.clone().unwrap_or_else(|| "unknown".into()),
                            )
                            .await;
                    }
                }
            }
        }
        let (installed_release_label, installed_build_id, _) = installed_release_identity();
        let settings = state.runtime_settings();
        if should_apply_target_with_policy(
            &target,
            env!("CARGO_PKG_VERSION"),
            &installed_release_label,
            &installed_build_id,
            &config.update_channel,
            settings.downgrade_protection_enabled,
            settings.legacy_stable_migration_enabled,
        ) {
            state
                .report_update_diagnostic("update_available", "applicable", Some(target.version))
                .await;
        }
    }
    match apply_update(manifest, app, state, config, reopen_window_after_update, manual_beta).await {
        Ok(ApplyUpdateOutcome::Installed) => {
            state.log(app, "새 버전을 설치하고 재시작합니다.").await;
            sleep(Duration::from_secs(1)).await;
            state.begin_shutdown();
            crate::tray::remove(app);
            app.exit(0);
        }
        Ok(ApplyUpdateOutcome::NoUpdate) => {
            state.record_flight("updater", "no_applicable_update").await;
            if manual_beta {
                state
                    .report_update_diagnostic(
                        "no_applicable_update",
                        "already_current_or_not_eligible",
                        None,
                    )
                    .await;
                state
                    .set_update_message(
                        app,
                        Some(if promoted_matching_build {
                            "현재 설치된 실행 파일이 최신 베타와 동일하여 릴리스 정보와 채널을 갱신했습니다."
                        } else {
                            "베타 업데이트 대상이 없습니다. 현재 설치 버전 또는 배포 조건을 확인하세요."
                        }),
                    )
                    .await;
            }
        }
        Ok(ApplyUpdateOutcome::Blocked(reason)) => {
            if manual_beta {
                state
                    .set_update_message(
                        app,
                        Some(format!(
                            "베타 업데이트 보류: {reason}. 게임 종료 후 다시 적용할 수 있습니다."
                        )),
                    )
                    .await;
            }
        }
        Err(error) => {
            state
                .report_update_diagnostic("failure", error.to_string(), None)
                .await;
            state.log(app, format!("자동 업데이트 실패: {error}")).await;
            state
                .report_unexpected_error("updater", "apply_failed", error.to_string())
                .await;
            state
                .set_update_message(
                    app,
                    Some(format!(
                        "{} 업데이트에 실패했습니다. 앱을 계속 사용할 수 있습니다: {error}",
                        if manual_beta { "베타" } else { "자동" }
                    )),
                )
                .await;
            return false;
        }
    }
    true
}

async fn wait_for_update_check(
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
    duration: Duration,
) -> bool {
    tokio::select! {
        _ = sleep(duration) => !*shutdown.borrow(),
        changed = shutdown.changed() => changed.is_ok() && !*shutdown.borrow(),
    }
}

async fn update_block_reason(config: &Config) -> Result<Option<String>, String> {
    let Some(path) = lockfile_path_nonblocking(config).await? else {
        return Ok(None);
    };
    let client = LcuClient::from_lockfile(&path)
        .or_else(|primary| {
            LcuClient::from_lockfile_legacy(&path).map_err(|legacy| {
                format!("LCU lockfile 확인 실패 primary={primary} legacy={legacy}")
            })
        })
        .map_err(|error| error.to_string())?;
    let phase = client
        .gameflow_phase()
        .await
        .map_err(|error| format!("gameflow phase 조회 실패: {error}"))?;
    Ok(blocks_update_for_gameflow_phase(&phase).then(|| format!("gameflow_phase={phase}")))
}

fn blocks_update_for_gameflow_phase(phase: &str) -> bool {
    matches!(
        phase,
        "Matchmaking"
            | "ReadyCheck"
            | "ChampSelect"
            | "InProgress"
            | "Reconnect"
            | "PreEndOfGame"
            | "EndOfGame"
            | "WaitingForStats"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn automatic_update_uses_latest_window_state() {
        assert!(resolve_update_window(true, Some(true), false));
        assert!(!resolve_update_window(true, Some(false), true));
        assert!(!resolve_update_window(false, None, true));
        assert!(resolve_update_window(true, None, true));
        let id = Uuid::nil();
        assert_eq!(update_restart_args(true, id), format!(" --post-update-launch={id}"));
        assert_eq!(update_restart_args(false, id), format!(" --background --post-update-launch={id}"));
    }

    #[test]
    fn failed_update_checks_retry_quickly_then_stay_at_five_minutes() {
        let mut failures = 0;
        let delays: Vec<_> = (0..8)
            .map(|_| next_update_check_delay(&mut failures, false).as_secs())
            .collect();
        assert_eq!(delays, [10, 30, 60, 120, 300, 300, 300, 300]);
    }

    #[test]
    fn successful_update_check_resets_failure_backoff() {
        let mut failures = 0;
        for _ in 0..8 {
            next_update_check_delay(&mut failures, false);
        }
        assert_eq!(
            next_update_check_delay(&mut failures, true),
            AUTO_UPDATE_RECHECK_INTERVAL
        );
        assert_eq!(failures, 0);
        assert_eq!(
            next_update_check_delay(&mut failures, false),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn update_manifest_keeps_public_schema() {
        let manifest: UpdateManifest = serde_json::from_str(
            r#"{
              "tauri": {
                "version": "0.6.8",
                "channel": "beta",
                "releaseLabel": "0.6.8-beta.1",
                "buildId": "20260824.1",
                "commit": "abcdef0",
                "url": "https://example.test/agent.zip",
                "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "executable": "yummi-lcu-tauri.exe"
              }
            }"#,
        )
        .unwrap();
        let target = manifest.select_tauri().unwrap();
        assert_eq!(target.version, "0.6.8");
        assert_eq!(target.channel.as_deref(), Some("beta"));
        assert_eq!(target.release_label.as_deref(), Some("0.6.8-beta.1"));
        assert_eq!(target.build_id.as_deref(), Some("20260824.1"));
        assert_eq!(target.commit.as_deref(), Some("abcdef0"));
        assert_eq!(target.executable.as_deref(), Some("yummi-lcu-tauri.exe"));
    }

    #[test]
    fn sha256_mismatch_stops_update_validation() {
        let wrong_hash = "00".repeat(32);
        assert!(validate_hash(b"yummi", &wrong_hash).is_err());
    }

    #[test]
    fn update_version_rejects_extra_or_path_like_segments() {
        assert_eq!(version_tuple("0.6.8"), Some((0, 6, 8)));
        assert!(version_tuple(r"0.6.8.\..\outside").is_none());
        assert!(version_tuple("0.6.8-beta").is_none());
    }

    #[test]
    fn signed_tauri_manifest_payload_is_verified() {
        let signing_key = SigningKey::from_bytes(&[7_u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let target = serde_json::json!({
            "version": "0.6.9",
            "channel": "stable",
            "rolloutPercent": 100,
            "url": "https://yummi.gg/agent/releases/tauri/tauri-0.6.9.zip",
            "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "executable": "yummi-lcu-tauri.exe"
        });
        let payload = canonical_json(&target).unwrap();
        let signature = signing_key.sign(payload.as_bytes());
        let signature = BASE64_STANDARD.encode(signature.to_bytes());
        assert!(verify_tauri_manifest_signature_with_key(
            &target,
            &signature,
            verifying_key.as_bytes()
        )
        .is_ok());

        let mut tampered = target.clone();
        tampered["version"] = Value::String("0.7.0".into());
        assert!(verify_tauri_manifest_signature_with_key(
            &tampered,
            &signature,
            verifying_key.as_bytes()
        )
        .is_err());
    }

    #[test]
    fn update_policy_respects_channel_min_version_and_rollout() {
        let target = UpdateTarget {
            version: "0.7.0".into(),
            channel: Some("beta".into()),
            release_label: Some("0.7.0-beta.1".into()),
            build_id: Some("20260824.1".into()),
            commit: Some("abcdef0".into()),
            rollout_percent: Some(0),
            min_version: Some("0.6.0".into()),
            blocked_versions: None,
            url: None,
            patch_url: None,
            patch_from: None,
            sha256: None,
            patch_sha256: None,
            executable: None,
            signature: None,
            publisher_thumbprint: None,
            files: None,
        };
        assert!(!should_apply_target(
            &target,
            "0.6.8",
            "0.6.8",
            "20260824.0",
            "stable",
        ));
        assert!(!should_apply_target(
            &target,
            "0.6.8",
            "0.6.8-beta.0",
            "20260824.0",
            "beta",
        ));

        let blocked = UpdateTarget {
            blocked_versions: Some(vec!["0.6.8".into()]),
            ..target
        };
        assert!(should_apply_target(
            &blocked,
            "0.6.8",
            "0.6.8-beta.0",
            "20260824.0",
            "beta",
        ));
    }

    #[test]
    fn explicit_switch_from_stable_to_same_semver_beta_is_not_skipped() {
        let target = UpdateTarget {
            version: "0.8.0".into(),
            channel: Some("beta".into()),
            release_label: Some("0.8.0-beta.65".into()),
            build_id: Some("20261118.337".into()),
            commit: Some("16bc42b".into()),
            rollout_percent: Some(100),
            min_version: None,
            blocked_versions: None,
            url: None,
            patch_url: None,
            patch_from: None,
            sha256: None,
            patch_sha256: None,
            executable: None,
            signature: None,
            publisher_thumbprint: None,
            files: None,
        };
        assert!(should_apply_target(
            &target,
            "0.8.0",
            "0.8.0",
            "20261121.999",
            "beta",
        ));
        assert!(should_apply_target(
            &target,
            "0.8.0",
            "0.8.0-candidate.327",
            "20261121.999",
            "beta",
        ));
        assert!(!should_apply_target(
            &target,
            "0.8.0",
            "0.8.0-beta.65",
            "20261118.337",
            "beta",
        ));
        assert!(!should_apply_target(
            &target,
            "0.8.1",
            "0.8.1",
            "20261121.999",
            "beta",
        ));
    }

    #[test]
    fn remote_update_policy_can_block_migration_or_allow_same_track_rollback() {
        let target: UpdateTarget = serde_json::from_value(serde_json::json!({
            "version": "0.7.42", "channel": "stable", "releaseLabel": "0.7.42",
            "rolloutPercent": 100
        })).unwrap();
        let allowed = |version, channel, protect, migrate| should_apply_target_with_policy(&target, version, version, "local", channel, protect, migrate);
        assert!(allowed("0.8.0", "stable", true, true));
        assert!(!allowed("0.8.0", "stable", true, false));
        assert!(!allowed("0.7.43", "stable", true, true));
        assert!(allowed("0.7.43", "stable", false, false));
        assert!(!allowed("0.7.43", "beta", false, true));
        assert!(!allowed("0.7.42", "stable", false, true));
        let beta: UpdateTarget = serde_json::from_value(serde_json::json!({
            "version": "0.8.0", "channel": "beta", "releaseLabel": "0.8.0-beta.70",
            "rolloutPercent": 100
        })).unwrap();
        assert!(!should_apply_target_with_policy(&beta,"0.8.0","0.8.0-beta.71","local","beta",true,true));
        assert!(should_apply_target_with_policy(&beta,"0.8.0","0.8.0-beta.71","local","beta",false,true));
    }

    #[test]
    fn legacy_stable_track_migration_is_narrow_and_obeys_rollout() {
        let mut target: UpdateTarget = serde_json::from_value(serde_json::json!({
            "version": "0.7.42", "channel": "stable", "releaseLabel": "0.7.42",
            "rolloutPercent": 100
        })).unwrap();
        assert!(should_apply_target(&target, "0.8.0", "0.8.0-candidate.359", "20261201.359", "stable"));
        assert!(should_apply_target(&target, "0.8.0", "0.8.0-dev.328", "20261111.327", "stable"));
        assert!(!should_apply_target(&target, "0.8.0", "0.8.0-beta.71", "20261203.374", "beta"));
        assert!(!should_apply_target(&target, "0.8.0", "0.8.0-dev.328", "20261111.327", "dev"));
        assert!(!should_apply_target(&target, "0.8.1", "0.8.1", "local", "stable"));
        target.rollout_percent = Some(0);
        assert!(!should_apply_target(&target, "0.8.0", "0.8.0", "local", "stable"));
        target.rollout_percent = Some(100);
        target.version = "0.7.41".into();
        target.release_label = Some("0.7.41".into());
        assert!(!should_apply_target(&target, "0.8.0", "0.8.0", "local", "stable"));
        target.version = "0.7.42".into();
        target.release_label = Some("0.7.42".into());
        target.channel = Some("dev".into());
        assert!(!should_apply_target(&target, "0.8.0", "0.8.0", "local", "stable"));
    }

    #[test]
    fn beta_updates_can_advance_within_the_same_semver() {
        let target = UpdateTarget {
            version: "0.7.0".into(),
            channel: Some("beta".into()),
            release_label: Some("0.7.0-beta.33".into()),
            build_id: Some("20260825.33".into()),
            commit: Some("abcdef1".into()),
            rollout_percent: Some(100),
            min_version: None,
            blocked_versions: None,
            url: None,
            patch_url: None,
            patch_from: None,
            sha256: None,
            patch_sha256: None,
            executable: None,
            signature: None,
            publisher_thumbprint: None,
            files: None,
        };

        assert!(should_apply_target(
            &target,
            "0.7.0",
            "0.7.0-beta.31",
            "20260825.31",
            "beta",
        ));
        assert!(!should_apply_target(
            &target,
            "0.7.0",
            "0.7.0-beta.33",
            "20260825.33",
            "beta",
        ));
        assert!(!should_apply_target(
            &target,
            "0.7.0",
            "0.7.0-beta.34",
            "20260825.34",
            "beta",
        ));
        assert!(!should_apply_target(
            &target,
            "0.7.0",
            "0.7.0",
            "20260825.31",
            "stable",
        ));
    }

    #[test]
    fn beta_release_sequence_beats_non_monotonic_build_id() {
        let target = UpdateTarget {
            version: "0.8.0".into(),
            channel: Some("beta".into()),
            release_label: Some("0.8.0-beta.47".into()),
            build_id: Some("20261102.1".into()),
            commit: Some("239aba3".into()),
            rollout_percent: Some(100),
            min_version: None,
            blocked_versions: None,
            url: None,
            patch_url: None,
            patch_from: None,
            sha256: None,
            patch_sha256: None,
            executable: None,
            signature: None,
            publisher_thumbprint: None,
            files: None,
        };

        // beta.47 is newer than beta.46 even though the isolated release's
        // CI build ID is numerically lower than beta.46's normal CI run.
        assert!(should_apply_target(
            &target,
            "0.8.0",
            "0.8.0-beta.46",
            "20261102.264",
            "beta",
        ));
        assert!(!should_apply_target(
            &target,
            "0.8.0",
            "0.8.0-beta.48",
            "20261102.999",
            "beta",
        ));
    }

    #[test]
    fn beta_same_version_falls_back_to_release_label_when_build_ids_are_unavailable() {
        let target = UpdateTarget {
            version: "0.7.0".into(),
            channel: Some("beta".into()),
            release_label: Some("0.7.0-beta.33".into()),
            build_id: None,
            commit: None,
            rollout_percent: Some(100),
            min_version: None,
            blocked_versions: None,
            url: None,
            patch_url: None,
            patch_from: None,
            sha256: None,
            patch_sha256: None,
            executable: None,
            signature: None,
            publisher_thumbprint: None,
            files: None,
        };

        assert!(should_apply_target(
            &target,
            "0.7.0",
            "0.7.0-beta.31",
            "local",
            "beta",
        ));
    }

    #[test]
    fn update_downloads_are_limited_to_public_agent_host() {
        assert!(validate_update_download_url(
            &Url::parse("https://yummi.gg/agent/releases/tauri/tauri-0.6.9.zip").unwrap()
        )
        .is_ok());
        // Already-installed Agents can still receive signed legacy-host download URLs.
        assert!(validate_update_download_url(
            &Url::parse("https://yummi.duckdns.org/agent/releases/tauri/tauri-0.6.9.zip").unwrap()
        )
        .is_ok());
        assert!(validate_update_download_url(
            &Url::parse("https://attacker.example/agent/releases/tauri.zip").unwrap()
        )
        .is_err());
        assert!(validate_update_download_url(
            &Url::parse("https://yummi.gg/other/tauri.zip").unwrap()
        )
        .is_err());
    }

    #[test]
    fn stable_updates_allow_manifest_hash_verification_without_publisher_pin() {
        let target = UpdateTarget {
            version: "9.9.9".into(),
            channel: Some("stable".into()),
            release_label: Some("9.9.9".into()),
            build_id: Some("20260824.2".into()),
            commit: Some("abcdef1".into()),
            rollout_percent: Some(100),
            min_version: None,
            blocked_versions: None,
            url: None,
            patch_url: None,
            patch_from: None,
            sha256: None,
            patch_sha256: None,
            executable: None,
            signature: None,
            publisher_thumbprint: None,
            files: None,
        };
        if embedded_publisher_thumbprint().is_none() {
            assert_eq!(expected_publisher_thumbprint(&target).unwrap(), None);
        }
    }

    #[test]
    fn signed_manifest_publisher_pin_is_used_when_no_pin_is_embedded() {
        let target = UpdateTarget {
            version: "9.9.9".into(),
            channel: Some("stable".into()),
            release_label: Some("9.9.9".into()),
            build_id: Some("20260824.2".into()),
            commit: Some("abcdef1".into()),
            rollout_percent: Some(100),
            min_version: None,
            blocked_versions: None,
            url: None,
            patch_url: None,
            patch_from: None,
            sha256: None,
            patch_sha256: None,
            executable: None,
            signature: None,
            publisher_thumbprint: Some("aa".repeat(20)),
            files: None,
        };
        if embedded_publisher_thumbprint().is_none() {
            assert_eq!(
                expected_publisher_thumbprint(&target).unwrap(),
                Some("aa".repeat(20))
            );
        }
    }

    #[test]
    fn active_gameflow_phases_defer_updates() {
        for phase in [
            "Matchmaking",
            "ReadyCheck",
            "ChampSelect",
            "InProgress",
            "Reconnect",
            "PreEndOfGame",
            "EndOfGame",
            "WaitingForStats",
        ] {
            assert!(blocks_update_for_gameflow_phase(phase), "{phase}");
        }
        for phase in ["None", "Lobby", "TerminatedInError"] {
            assert!(!blocks_update_for_gameflow_phase(phase), "{phase}");
        }
    }
}

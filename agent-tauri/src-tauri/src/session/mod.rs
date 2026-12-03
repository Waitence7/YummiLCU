mod dpapi;
pub(crate) mod login_reminder_stats;

use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    config::Config,
    diagnostics::write_bootstrap_error,
    error::{AgentError, AgentResult},
};

#[derive(Serialize, Deserialize)]
pub(crate) struct Session {
    pub(crate) session_id: String,
    pub(crate) ws_token: String,
    #[serde(default)]
    pub(crate) refresh_token: Option<String>,
    #[serde(default)]
    pub(crate) bound_discord_id: Option<u64>,
    saved_at_utc: u64,
    relay_base_url: String,
}

#[derive(Serialize, Deserialize)]
struct StoredDeviceIdentity {
    device_id: String,
    private_key: String,
}

pub(crate) struct DeviceIdentity {
    device_id: String,
    signing_key: SigningKey,
}

impl DeviceIdentity {
    pub(crate) fn device_id(&self) -> &str {
        &self.device_id
    }

    pub(crate) fn public_key_b64(&self) -> String {
        B64.encode(self.signing_key.verifying_key().to_bytes())
    }

    pub(crate) fn fingerprint(&self) -> String {
        let digest = Sha256::digest(self.signing_key.verifying_key().to_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    pub(crate) fn sign_challenge(
        &self,
        challenge_id: &str,
        nonce: &str,
        session_id: &str,
        connection_id: &str,
    ) -> String {
        let public_key = self.public_key_b64();
        let message = format!(
            "yummi-device-proof-v1\0{challenge_id}\0{nonce}\0{session_id}\0{connection_id}\0{}\0{public_key}",
            self.device_id
        );
        B64.encode(self.signing_key.sign(message.as_bytes()).to_bytes())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // The token is generated as ASCII; NUL replacement preserves String invariants.
        unsafe { self.ws_token.as_bytes_mut().fill(0) };
        if let Some(refresh_token) = self.refresh_token.as_mut() {
            unsafe { refresh_token.as_bytes_mut().fill(0) };
        }
    }
}

const MAX_SESSION_FILE_BYTES: u64 = 64 * 1024;
const MAX_DEVICE_IDENTITY_FILE_BYTES: u64 = 16 * 1024;

fn data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("YummiAgent")
}

fn reminder_now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn reminder_marker(name: &str) -> PathBuf { data_dir().join(name) }

pub(crate) fn remember_successful_login() {
    if let Err(error) = fs::create_dir_all(data_dir()).and_then(|_| fs::write(reminder_marker("had-discord-login.flag"), b"1")) {
        eprintln!("[login reminder] prior login marker: {error}");
    }
}
pub(crate) fn had_previous_login() -> bool {
    reminder_marker("had-discord-login.flag").is_file()
}
pub(crate) fn reminder_due(interval_hours: u64) -> bool {
    if auto_login_suppressed() || reminder_marker("login-reminder-opt-out.flag").exists() {
        return false;
    }
    let last = fs::read_to_string(reminder_marker("login-reminder-last.txt"))
        .ok().and_then(|raw| raw.trim().parse::<u64>().ok()).unwrap_or(0);
    reminder_now_secs().saturating_sub(last) >= interval_hours.saturating_mul(3600)
}
pub(crate) fn mark_reminder_shown() -> std::io::Result<()> {
    fs::create_dir_all(data_dir())?;
    fs::write(reminder_marker("login-reminder-last.txt"), reminder_now_secs().to_string())
}
pub(crate) fn opt_out_reminder() -> std::io::Result<()> {
    fs::create_dir_all(data_dir())?;
    fs::write(reminder_marker("login-reminder-opt-out.flag"), b"1")
}

pub(crate) fn overlay_safety_marker() -> bool {
    reminder_marker("overlay-safety-disabled.flag").exists()
}
pub(crate) fn save_overlay_safety_marker(disabled: bool) -> std::io::Result<()> {
    let path = reminder_marker("overlay-safety-disabled.flag");
    if disabled {
        fs::create_dir_all(data_dir())?;
        fs::write(path, b"1")
    } else {
        match fs::remove_file(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

fn path() -> PathBuf {
    data_dir().join("relay-session.json")
}

fn auto_login_suppression_path() -> PathBuf {
    data_dir().join("manual-logout.flag")
}

fn device_identity_path() -> PathBuf {
    data_dir().join("device-identity.json")
}

fn save_device_identity(identity: &StoredDeviceIdentity) -> AgentResult<()> {
    let path = device_identity_path();
    if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(AgentError::Session(
            "기기 인증 키 저장 경로가 올바르지 않습니다.".into(),
        ));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut plain = serde_json::to_vec(identity)?;
    let encrypted = dpapi::protect(&plain);
    plain.fill(0);
    let encrypted =
        encrypted.ok_or_else(|| AgentError::Session("DPAPI 기기 인증 키 암호화 실패".into()))?;
    let serialized = serde_json::to_vec(&json!({"V": 1, "Payload": encrypted}))?;
    let parent = path
        .parent()
        .ok_or_else(|| AgentError::Session("기기 인증 키 저장 경로 오류".into()))?;
    let temporary = parent.join(format!(".device-identity-{}.tmp", Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&serialized)?;
        file.sync_all()?;
        fs::rename(&temporary, &path)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(AgentError::Session(format!(
            "기기 인증 키 저장 실패: {error}"
        )));
    }
    Ok(())
}

fn decode_device_identity(mut stored: StoredDeviceIdentity) -> AgentResult<DeviceIdentity> {
    Uuid::parse_str(&stored.device_id)
        .map_err(|_| AgentError::Session("기기 ID가 올바르지 않습니다.".into()))?;
    let mut raw = B64
        .decode(stored.private_key.trim())
        .map_err(|_| AgentError::Session("기기 인증 키 형식이 올바르지 않습니다.".into()))?;
    unsafe { stored.private_key.as_bytes_mut().fill(0) };
    if raw.len() != 32 {
        raw.fill(0);
        return Err(AgentError::Session(
            "기기 인증 키 길이가 올바르지 않습니다.".into(),
        ));
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&raw);
    raw.fill(0);
    let signing_key = SigningKey::from_bytes(&seed);
    seed.fill(0);
    Ok(DeviceIdentity {
        device_id: stored.device_id,
        signing_key,
    })
}

pub(crate) fn load_or_create_device_identity() -> AgentResult<DeviceIdentity> {
    let path = device_identity_path();
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.is_file()
                || metadata.file_type().is_symlink()
                || metadata.len() > MAX_DEVICE_IDENTITY_FILE_BYTES
            {
                return Err(AgentError::Session(
                    "기기 인증 키 파일이 올바르지 않습니다.".into(),
                ));
            }
            let mut raw = Vec::new();
            fs::File::open(&path)?
                .take(MAX_DEVICE_IDENTITY_FILE_BYTES + 1)
                .read_to_end(&mut raw)?;
            if raw.len() as u64 > MAX_DEVICE_IDENTITY_FILE_BYTES {
                return Err(AgentError::Session(
                    "기기 인증 키 파일이 너무 큽니다.".into(),
                ));
            }
            let wrapper: Value = serde_json::from_slice(&raw)?;
            raw.fill(0);
            let payload = wrapper
                .get("Payload")
                .and_then(Value::as_str)
                .ok_or_else(|| AgentError::Session("기기 인증 키 payload가 없습니다.".into()))?;
            let mut plain = dpapi::unprotect(payload)
                .ok_or_else(|| AgentError::Session("기기 인증 키 DPAPI 복호화 실패".into()))?;
            let stored = serde_json::from_slice::<StoredDeviceIdentity>(&plain);
            plain.fill(0);
            decode_device_identity(stored?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut seed = [0u8; 32];
            getrandom::fill(&mut seed).map_err(|error| {
                AgentError::Session(format!("기기 인증 키 난수 생성 실패: {error}"))
            })?;
            let signing_key = SigningKey::from_bytes(&seed);
            seed.fill(0);
            let identity = DeviceIdentity {
                device_id: Uuid::new_v4().to_string(),
                signing_key,
            };
            let mut private_key = identity.signing_key.to_bytes();
            let mut stored = StoredDeviceIdentity {
                device_id: identity.device_id.clone(),
                private_key: B64.encode(private_key),
            };
            private_key.fill(0);
            save_device_identity(&stored)?;
            unsafe { stored.private_key.as_bytes_mut().fill(0) };
            Ok(identity)
        }
        Err(error) => Err(AgentError::Session(error.to_string())),
    }
}

pub(crate) fn auto_login_suppressed() -> bool {
    fs::symlink_metadata(auto_login_suppression_path())
        .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
}

pub(crate) fn suppress_auto_login() -> AgentResult<()> {
    let path = auto_login_suppression_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(AgentError::Session(
            "자동 로그인 억제 경로가 올바르지 않습니다.".into(),
        ));
    }
    fs::write(path, b"manual-logout\n")?;
    Ok(())
}

pub(crate) fn clear_auto_login_suppression() -> AgentResult<()> {
    match fs::remove_file(auto_login_suppression_path()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AgentError::Session(error.to_string())),
    }
}

pub(crate) fn create(config: &Config) -> Session {
    Session {
        session_id: Uuid::new_v4().to_string(),
        ws_token: B64.encode(Uuid::new_v4().as_bytes()),
        refresh_token: None,
        bound_discord_id: None,
        saved_at_utc: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        relay_base_url: config
            .relay_public_base_url
            .trim_end_matches('/')
            .to_lowercase(),
    }
}

pub(crate) fn load(config: &Config) -> Option<Session> {
    let path = path();
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            write_bootstrap_error(&format!("session_metadata_failed error={error}"));
            return None;
        }
    };
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() > MAX_SESSION_FILE_BYTES
    {
        write_bootstrap_error("session_load_rejected invalid_file_shape_or_size");
        return None;
    }
    let mut raw = Vec::new();
    if let Err(error) = fs::File::open(&path)
        .and_then(|file| file.take(MAX_SESSION_FILE_BYTES + 1).read_to_end(&mut raw))
    {
        write_bootstrap_error(&format!("session_load_io_failed error={error}"));
        return None;
    }
    if raw.len() as u64 > MAX_SESSION_FILE_BYTES {
        write_bootstrap_error("session_load_rejected file_too_large");
        return None;
    }
    let raw = match String::from_utf8(raw) {
        Ok(raw) => raw,
        Err(error) => {
            write_bootstrap_error(&format!("session_load_utf8_failed error={error}"));
            return None;
        }
    };
    let wrapper: Value = match serde_json::from_str(&raw) {
        Ok(wrapper) => wrapper,
        Err(error) => {
            write_bootstrap_error(&format!("session_wrapper_parse_failed error={error}"));
            return None;
        }
    };
    let Some(payload) = wrapper.get("Payload").and_then(Value::as_str) else {
        write_bootstrap_error("session_wrapper_payload_missing");
        return None;
    };
    let Some(mut plain) = dpapi::unprotect(payload) else {
        write_bootstrap_error("session_dpapi_unprotect_failed");
        return None;
    };
    let session = match serde_json::from_slice::<Session>(&plain) {
        Ok(session) => session,
        Err(error) => {
            plain.fill(0);
            write_bootstrap_error(&format!("session_payload_parse_failed error={error}"));
            return None;
        }
    };
    plain.fill(0);
    let now = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(value) => value.as_secs(),
        Err(error) => {
            write_bootstrap_error(&format!("session_clock_invalid error={error}"));
            return None;
        }
    };
    if !session_shape_valid(&session) {
        write_bootstrap_error("session_shape_invalid");
        return None;
    }
    if session.saved_at_utc > now.saturating_add(300) {
        write_bootstrap_error("session_timestamp_in_future");
        return None;
    }
    if session.relay_base_url
        != config
            .relay_public_base_url
            .trim_end_matches('/')
            .to_lowercase()
    {
        return None;
    }
    Some(session)
}

pub(crate) fn save(session: &Session) -> AgentResult<()> {
    if !session_shape_valid(session) {
        return Err(AgentError::Session(
            "세션 데이터가 올바르지 않습니다.".into(),
        ));
    }
    let path = path();
    if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(AgentError::Session(
            "세션 저장 경로가 올바르지 않습니다.".into(),
        ));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut plain = serde_json::to_vec(session)?;
    let encrypted = dpapi::protect(&plain);
    plain.fill(0);
    let encrypted =
        encrypted.ok_or_else(|| AgentError::Session("DPAPI 세션 암호화 실패".into()))?;
    let serialized = serde_json::to_vec(&json!({"V": 3, "Payload": encrypted}))?;
    let parent = path
        .parent()
        .ok_or_else(|| AgentError::Session("세션 저장 경로 오류".into()))?;
    let temporary = parent.join(format!(".relay-session-{}.tmp", Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&serialized)?;
        file.sync_all()?;
        fs::rename(&temporary, &path)
    })();
    if let Err(error) = result {
        let cleanup = fs::remove_file(&temporary).err();
        return Err(AgentError::Session(match cleanup {
            Some(cleanup_error) => {
                format!("세션 저장 실패: {error}; 임시 파일 정리 실패: {cleanup_error}")
            }
            None => format!("세션 저장 실패: {error}"),
        }));
    }
    Ok(())
}

fn session_shape_valid(session: &Session) -> bool {
    Uuid::parse_str(&session.session_id).is_ok()
        && (16..=128).contains(&session.ws_token.len())
        && session
            .ws_token
            .chars()
            .all(|character| character.is_ascii_graphic())
        && session.refresh_token.as_ref().is_none_or(|token| {
            (32..=256).contains(&token.len())
                && token.chars().all(|character| character.is_ascii_graphic())
        })
        && session
            .bound_discord_id
            .is_none_or(|discord_id| discord_id > 0)
        && !session.relay_base_url.is_empty()
        && session.relay_base_url.len() <= 2_048
}

pub(crate) fn set_refresh_token(session: &mut Session, refresh_token: String) -> AgentResult<()> {
    if !(32..=256).contains(&refresh_token.len())
        || !refresh_token
            .chars()
            .all(|character| character.is_ascii_graphic())
    {
        return Err(AgentError::Session(
            "Relay refresh token 형식이 올바르지 않습니다.".into(),
        ));
    }
    if let Some(mut previous) = session.refresh_token.replace(refresh_token) {
        unsafe { previous.as_bytes_mut().fill(0) };
    }
    save(session)
}

pub(crate) fn pin_discord_id(session: &mut Session, discord_id: u64) -> AgentResult<()> {
    if discord_id == 0 {
        return Err(AgentError::Session(
            "Discord 계정 바인딩 값이 올바르지 않습니다.".into(),
        ));
    }
    if let Some(expected) = session.bound_discord_id {
        if expected != discord_id {
            return Err(AgentError::Session(
                "저장된 Discord 계정과 Relay 바인딩 계정이 일치하지 않습니다.".into(),
            ));
        }
        return Ok(());
    }
    session.bound_discord_id = Some(discord_id);
    save(session)
}

pub(crate) fn remove() -> AgentResult<()> {
    match fs::remove_file(path()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AgentError::Session(error.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_json_field_names_remain_compatible() {
        let session = Session {
            session_id: Uuid::new_v4().to_string(),
            ws_token: "0123456789abcdef".into(),
            refresh_token: Some("r".repeat(48)),
            bound_discord_id: Some(42),
            saved_at_utc: 1,
            relay_base_url: "https://relay.example".into(),
        };
        let value = serde_json::to_value(session).unwrap();
        assert!(value.get("session_id").is_some());
        assert!(value.get("ws_token").is_some());
        assert!(value.get("refresh_token").is_some());
        assert_eq!(
            value.get("bound_discord_id").and_then(Value::as_u64),
            Some(42)
        );
        assert!(value.get("saved_at_utc").is_some());
        assert!(value.get("relay_base_url").is_some());
    }

    #[test]
    fn discord_binding_pin_rejects_account_switch() {
        let config = Config::default();
        let mut session = create(&config);
        session.bound_discord_id = Some(42);
        assert!(pin_discord_id(&mut session, 42).is_ok());
        assert!(pin_discord_id(&mut session, 43).is_err());
    }

    #[test]
    fn malformed_session_fields_are_rejected() {
        let session = Session {
            session_id: "not-a-uuid".into(),
            ws_token: "short".into(),
            refresh_token: None,
            bound_discord_id: None,
            saved_at_utc: 1,
            relay_base_url: "https://relay.example".into(),
        };
        assert!(!session_shape_valid(&session));
        assert!(dpapi::unprotect("not-valid-base64").is_none());
    }
}

//! Durable, identifier-free reminder events. Random event IDs are for retry dedup only.
use std::{fs, io::Write, path::PathBuf, sync::Mutex};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

static LOCK: Mutex<()> = Mutex::new(());
const MAX_PENDING: usize = 256;
const MAX_AGE: u64 = 30 * 24 * 60 * 60;
const CONVERSION_WINDOW: u64 = 24 * 60 * 60;

#[derive(Serialize, Deserialize)]
pub(crate) struct ReminderEvent {
    #[serde(rename = "type")]
    message_type: String,
    pub(crate) event_id: String,
    action: String,
    occurred_at: u64,
}

fn directory() -> PathBuf { super::data_dir().join("login-reminder-stats") }
fn now() -> u64 { super::reminder_now_secs() }
fn conversion_path() -> PathBuf { directory().join("conversion.json") }
fn event(action: &str) -> ReminderEvent {
    ReminderEvent { message_type: "login_reminder_stat".into(), event_id: Uuid::new_v4().to_string(), action: action.into(), occurred_at: now() }
}
fn write_new(path: PathBuf, data: &[u8]) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(data)?;
    file.sync_all()
}
fn queued_files() -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(directory()).into_iter().flatten().flatten()
        .filter_map(|e| {
            let path = e.path();
            let meta = e.file_type().ok()?;
            if !meta.is_file() || path.extension()?.to_str()? != "event" || Uuid::parse_str(path.file_stem()?.to_str()?).is_err() { return None; }
            Some(path)
        }).collect();
    paths.sort_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok());
    paths
}
fn read_event(path: &PathBuf) -> Option<ReminderEvent> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > 1024 { return None; }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}
fn enqueue_locked(e: &ReminderEvent) -> std::io::Result<()> {
    fs::create_dir_all(directory())?;
    let paths = queued_files();
    if paths.len() >= MAX_PENDING { return Err(std::io::Error::other("login reminder stats queue full")); }
    let data = serde_json::to_vec(e).map_err(std::io::Error::other)?;
    let path = directory().join(format!("{}.event", e.event_id));
    match write_new(path, &data) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}
fn log_result(result: std::io::Result<()>) {
    if let Err(error) = result { eprintln!("[login reminder stats] local queue: {error}"); }
}
pub(crate) fn record(action: &str) {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    log_result(enqueue_locked(&event(action)));
}
pub(crate) fn shown() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    log_result(enqueue_locked(&event("shown")));
    // One conversion opportunity per display; the ID is local until success.
    let path = conversion_path();
    let _ = fs::remove_file(&path);
    if let Ok(data) = serde_json::to_vec(&event("login_succeeded")) { log_result(write_new(path, &data)); }
}
pub(crate) fn succeeded() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = conversion_path();
    let Some(mut e) = read_event(&path) else { return; };
    if now().saturating_sub(e.occurred_at) > CONVERSION_WINDOW { let _ = fs::remove_file(path); return; }
    e.occurred_at = now();
    match enqueue_locked(&e) {
        Ok(()) => { let _ = fs::remove_file(path); }
        Err(error) => log_result(Err(error)),
    }
}
pub(crate) fn pending() -> Vec<ReminderEvent> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut result = Vec::new();
    for path in queued_files() {
        if let Some(e) = read_event(&path) {
            if now().saturating_sub(e.occurred_at) <= MAX_AGE {
                if result.len() < 8 { result.push(e); }
                continue;
            }
        }
        let _ = fs::remove_file(path);
    }
    result
}
pub(crate) fn ack(id: &str) -> bool {
    let Ok(id) = Uuid::parse_str(id) else { return false; };
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    fs::remove_file(directory().join(format!("{id}.event"))).is_ok()
}

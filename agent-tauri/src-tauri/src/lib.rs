#![recursion_limit = "256"]
mod app;
mod blocking_io;
mod commands;
mod config;
mod diagnostics;
mod discord_presence;
mod error;
mod gamebar_bridge;
mod http_diagnostics;
mod lcu;
mod league_ping_audio;
mod live_sfu;
mod platform;
mod recording;
mod recording_http;
mod relay;
mod release_identity;
mod session;
mod state;
mod tray;
mod updater;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() -> Result<(), tauri::Error> {
    app::run()
}

pub fn write_bootstrap_error(summary: &str) {
    diagnostics::write_bootstrap_error(summary);
}

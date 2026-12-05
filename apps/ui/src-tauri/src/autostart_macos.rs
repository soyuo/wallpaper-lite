//! Launch-at-login through a per-user LaunchAgent (`~/Library/LaunchAgents`).
//!
//! Mirrors the Windows module's public API. The wallpaper host restores the saved
//! display profiles on its own once the app starts hidden with `--autostart`.

use std::path::PathBuf;

use wallpaper_core::{
    error::{AppError, ErrorCode},
    launch_agent,
};

pub use launch_agent::AUTOSTART_ARGUMENT;

fn failed(reason: &'static str) -> AppError {
    tracing::warn!(
        component = "ui_backend",
        event = "autostart_launch_agent_failed",
        reason,
        "The launch-at-login agent could not be changed"
    );
    AppError::new(
        ErrorCode::AutostartFailed,
        "Launch at login could not be changed. Check the log for details.",
    )
}

fn agents_dir() -> Result<PathBuf, AppError> {
    let home = std::env::var_os("HOME").ok_or_else(|| failed("home_unavailable"))?;
    Ok(PathBuf::from(home).join("Library/LaunchAgents"))
}

fn executable() -> Result<PathBuf, AppError> {
    std::env::current_exe().map_err(|_| failed("executable_unavailable"))
}

pub fn is_enabled() -> Result<bool, AppError> {
    Ok(launch_agent::is_installed(&agents_dir()?, &executable()?))
}

pub fn set_enabled(enabled: bool) -> Result<(), AppError> {
    let dir = agents_dir()?;
    if enabled {
        launch_agent::install(&dir, &executable()?).map_err(|_| failed("install_failed"))
    } else {
        launch_agent::remove(&dir).map_err(|_| failed("remove_failed"))
    }
}

/// Rewrite an agent that points at a moved or removed install. Does nothing when
/// launch at login is off, and never runs in debug builds.
pub fn refresh_registration() -> Result<(), AppError> {
    if cfg!(debug_assertions) {
        return Ok(());
    }
    let (dir, executable) = (agents_dir()?, executable()?);
    let plist = dir.join(launch_agent::plist_file_name());
    if plist.exists() && !launch_agent::is_installed(&dir, &executable) {
        launch_agent::install(&dir, &executable).map_err(|_| failed("refresh_failed"))?;
    }
    Ok(())
}

/// True when the process was started by the login entry.
pub fn launched_by_autostart(args: impl IntoIterator<Item = String>) -> bool {
    args.into_iter()
        .any(|argument| argument == AUTOSTART_ARGUMENT)
}

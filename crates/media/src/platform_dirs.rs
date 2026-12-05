//! Per-user data directory shared by every settings store.

use std::{env, path::PathBuf};

/// The directory that holds `WallpaperLite`: `%APPDATA%` on Windows and
/// `~/Library/Application Support` on macOS. `None` when the location is unset or
/// relative, so stores never write to a path that depends on the working directory.
pub(crate) fn user_data_base() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let base = PathBuf::from(env::var_os("APPDATA")?);
    #[cfg(not(target_os = "windows"))]
    let base = PathBuf::from(env::var_os("HOME")?).join("Library/Application Support");
    base.is_absolute().then_some(base)
}

#[cfg(test)]
mod tests {
    #[test]
    fn base_is_absolute_when_present() {
        if let Some(base) = super::user_data_base() {
            assert!(base.is_absolute());
        }
    }
}

//! macOS launch-at-login through a per-user LaunchAgent property list.
//!
//! The plist lives in `~/Library/LaunchAgents`, so it needs no administrator rights.
//! The functions take the agents directory as an argument so they carry no platform
//! assumption and can be tested anywhere. The registered command passes `--autostart`,
//! matching the Windows Run-key entry.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub const AUTOSTART_ARGUMENT: &str = "--autostart";
pub const LABEL: &str = "com.soyuo.wallpaper-lite";

/// File name of the agent property list inside the LaunchAgents directory.
pub fn plist_file_name() -> String {
    format!("{LABEL}.plist")
}

fn escape_xml(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// The property list that starts `executable` hidden at login.
pub fn plist_contents(executable: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
\t<key>Label</key>\n\
\t<string>{LABEL}</string>\n\
\t<key>ProgramArguments</key>\n\
\t<array>\n\
\t\t<string>{}</string>\n\
\t\t<string>{AUTOSTART_ARGUMENT}</string>\n\
\t</array>\n\
\t<key>RunAtLoad</key>\n\
\t<true/>\n\
</dict>\n\
</plist>\n",
        escape_xml(&executable.to_string_lossy())
    )
}

fn plist_path(agents_dir: &Path) -> PathBuf {
    agents_dir.join(plist_file_name())
}

/// Whether the agent file exists and starts `executable`.
pub fn is_installed(agents_dir: &Path, executable: &Path) -> bool {
    fs::read_to_string(plist_path(agents_dir))
        .is_ok_and(|contents| contents == plist_contents(executable))
}

/// Writes the agent, replacing a stale one that points at another executable.
pub fn install(agents_dir: &Path, executable: &Path) -> io::Result<()> {
    fs::create_dir_all(agents_dir)?;
    fs::write(plist_path(agents_dir), plist_contents(executable))
}

/// Removes the agent; a missing file is not an error.
pub fn remove(agents_dir: &Path) -> io::Result<()> {
    match fs::remove_file(plist_path(agents_dir)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wallpaper-lite-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn plist_escapes_the_executable_path_and_passes_the_autostart_argument() {
        let contents = plist_contents(Path::new("/Apps/A&B <x>/wallpaper"));
        assert!(contents.contains("<string>/Apps/A&amp;B &lt;x&gt;/wallpaper</string>"));
        assert!(contents.contains("<string>--autostart</string>"));
        assert!(contents.contains("<key>RunAtLoad</key>\n\t<true/>"));
    }

    #[test]
    fn install_remove_and_staleness_round_trip() {
        let dir = temp_dir("agent");
        let current = Path::new("/Applications/wallpaper-lite.app/Contents/MacOS/wallpaper-lite");
        assert!(!is_installed(&dir, current));

        install(&dir, current).unwrap();
        assert!(is_installed(&dir, current));
        assert!(!is_installed(&dir, Path::new("/elsewhere/wallpaper-lite")));

        remove(&dir).unwrap();
        assert!(!is_installed(&dir, current));
        remove(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}

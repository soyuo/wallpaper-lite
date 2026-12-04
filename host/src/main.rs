//! Wallpaper host entry point. Windows and macOS hosts.

#[cfg(windows)]
mod independent_displays;
#[cfg(windows)]
mod performance_metrics;
#[cfg(windows)]
mod performance_signals;
#[cfg(windows)]
mod playback;
#[cfg(windows)]
mod recovery;
#[cfg(windows)]
#[path = "windows_main.rs"]
mod windows_main;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    windows_main::main()
}

#[cfg(target_os = "macos")]
mod macos_main;

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    macos_main::main()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn main() -> std::process::ExitCode {
    eprintln!("wallpaper-host is only implemented for Windows and macOS");
    std::process::ExitCode::FAILURE
}

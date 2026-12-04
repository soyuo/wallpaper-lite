//! Wallpaper host entry point. Only the Windows host is implemented.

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

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("wallpaper-host is only implemented for Windows");
    std::process::ExitCode::FAILURE
}

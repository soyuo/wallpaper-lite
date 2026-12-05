//! macOS wallpaper host: shows one still image on every display behind the desktop icons.
//!
//! Usage: `wallpaper-host [image-path]`; `LoadVideo` (still images only), `ClearWallpaper`,
//! `GetPlaybackState` and `Shutdown` also arrive over the Unix control socket. Windows-only features (IPC control, video, editor
//! transforms, display profiles, performance policies) are not wired up on macOS yet; this host
//! creates one window per display, renders with Metal, and rebuilds the windows when displays
//! change or the machine wakes.

use std::{env, process::ExitCode, thread, time::Duration};

use tokio::sync::watch;
use wallpaper_ipc::protocol::{
    Command, IpcPlaybackState, PlaybackCommandErrorCode, PlaybackCommandReceiver,
    PlaybackStateEvent, ResponseResult, playback_command_channel,
};

use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::{MainThreadMarker, NSDate, NSRunLoop};
use wallpaper_desktop::{MacosSystemEvent, MacosSystemEventObserver, MacosWallpaperWindow};
use wallpaper_display::{DisplayInfo, enumerate_displays};
use wallpaper_media::{DecodedImage, decode_image};
use wallpaper_renderer::{ImageTransform, MetalImagePresenter, PlacementMode};

const POLL_INTERVAL: Duration = Duration::from_millis(250);

pub fn main() -> ExitCode {
    let Some(mtm) = MainThreadMarker::new() else {
        eprintln!("wallpaper-host must run on the main thread");
        return ExitCode::FAILURE;
    };
    let mut image = None;
    if let Some(path) = env::args().nth(1) {
        match decode_image(&path) {
            Ok(decoded) => image = Some(decoded),
            Err(error) => {
                eprintln!("cannot decode {path}: {error:?}");
                return ExitCode::FAILURE;
            }
        }
    }

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let (_observer, events) = MacosSystemEventObserver::start();

    let (sender, mut commands) = playback_command_channel();
    let mut state = PlaybackStateEvent {
        sequence: 0,
        wallpaper_id: None,
        state: IpcPlaybackState::Stopped,
        media_time_100ns: 0,
        duration_100ns: None,
        frame_rate_numerator: None,
        frame_rate_denominator: None,
        audio_available: false,
        audio_effective_muted: false,
        speed_percent: 100,
        fps_limit: 0,
        loading_video: false,
        last_error: None,
    };
    let (state_sender, state_receiver) = watch::channel(state.clone());
    // The socket server runs on its own thread; AppKit stays on the main thread.
    let server = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        runtime
            .block_on(wallpaper_ipc::server::run_with_commands_and_events(
                sender,
                state_receiver,
            ))
            .map_err(|error| format!("{error:?}"))
    });

    let mut windows = image
        .as_ref()
        .map(|image| build_windows(mtm, image))
        .unwrap_or_default();
    let mut exit = ExitCode::SUCCESS;
    loop {
        let limit = NSDate::dateWithTimeIntervalSinceNow(POLL_INTERVAL.as_secs_f64());
        NSRunLoop::currentRunLoop().runUntilDate(&limit);

        let mut rebuild = false;
        while let Ok(event) = events.try_recv() {
            match event {
                MacosSystemEvent::ScreensChanged | MacosSystemEvent::DidWake => rebuild = true,
                // A still image needs no pause; the windows stay as they are.
                MacosSystemEvent::WillSleep => {}
            }
        }
        if rebuild && let Some(image) = &image {
            // Drop the old windows first so a failed rebuild never leaves stale frames.
            windows.clear();
            windows = build_windows(mtm, image);
        }

        if !handle_commands(
            mtm,
            &mut commands,
            &mut image,
            &mut windows,
            &mut state,
            &state_sender,
        ) {
            break;
        }
        if server.is_finished() {
            eprintln!("control socket stopped");
            exit = ExitCode::FAILURE;
            break;
        }
    }
    windows.clear();
    exit
}

/// Answers queued IPC commands; returns false once a shutdown was requested.
fn handle_commands(
    mtm: MainThreadMarker,
    commands: &mut PlaybackCommandReceiver,
    image: &mut Option<DecodedImage>,
    windows: &mut Vec<MacosWallpaperWindow>,
    state: &mut PlaybackStateEvent,
    state_sender: &watch::Sender<PlaybackStateEvent>,
) -> bool {
    while let Ok(request) = commands.try_recv() {
        let result = match request.command().clone() {
            Command::LoadVideo { wallpaper_id, path } => match decode_image(&path) {
                Ok(decoded) => {
                    windows.clear();
                    *windows = build_windows(mtm, &decoded);
                    *image = Some(decoded);
                    state.wallpaper_id = Some(wallpaper_id);
                    state.state = IpcPlaybackState::Paused;
                    state.last_error = None;
                    ResponseResult::PlaybackState(publish(state, state_sender))
                }
                Err(_) => {
                    // Video playback is not implemented on macOS; only stills decode.
                    state.last_error = Some(PlaybackCommandErrorCode::VideoLoadFailed);
                    ResponseResult::Error {
                        code: PlaybackCommandErrorCode::VideoLoadFailed,
                    }
                }
            },
            Command::ClearWallpaper | Command::Stop => {
                windows.clear();
                *image = None;
                state.wallpaper_id = None;
                state.state = IpcPlaybackState::Stopped;
                ResponseResult::PlaybackState(publish(state, state_sender))
            }
            Command::GetPlaybackState => ResponseResult::PlaybackState(state.clone()),
            Command::Shutdown => {
                request.respond(ResponseResult::ShuttingDown);
                return false;
            }
            _ => ResponseResult::Error {
                code: PlaybackCommandErrorCode::PlaybackUnavailable,
            },
        };
        request.respond(result);
    }
    true
}

fn publish(
    state: &mut PlaybackStateEvent,
    state_sender: &watch::Sender<PlaybackStateEvent>,
) -> PlaybackStateEvent {
    state.sequence += 1;
    let _ = state_sender.send(state.clone());
    state.clone()
}

/// One window per display; a display that fails is logged and skipped.
fn build_windows(mtm: MainThreadMarker, image: &DecodedImage) -> Vec<MacosWallpaperWindow> {
    let snapshot = match enumerate_displays() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("cannot enumerate displays: {error:?}");
            return Vec::new();
        }
    };
    let primary_height = snapshot
        .displays()
        .iter()
        .find(|display| display.is_primary())
        .map_or(0, |display| i32::try_from(display.bounds().height()).unwrap_or(0));
    snapshot
        .displays()
        .iter()
        .filter_map(|display| match build_window(mtm, display, primary_height, image) {
            Ok(window) => Some(window),
            Err(message) => {
                eprintln!("display {}: {message}", display.id().as_str());
                None
            }
        })
        .collect()
}

fn build_window(
    mtm: MainThreadMarker,
    display: &DisplayInfo,
    primary_height: i32,
    image: &DecodedImage,
) -> Result<MacosWallpaperWindow, String> {
    let scale = f64::from(display.dpi_scale_percent()) / 100.0;
    let width = (f64::from(display.bounds().width()) * scale).round() as u32;
    let height = (f64::from(display.bounds().height()) * scale).round() as u32;
    let mut presenter =
        MetalImagePresenter::new(width, height).map_err(|error| format!("{error:?}"))?;
    presenter.set_image(image).map_err(|error| format!("{error:?}"))?;
    let pixels = presenter
        .render(PlacementMode::Cover, ImageTransform::default())
        .map_err(|error| format!("{error:?}"))?;
    let window = MacosWallpaperWindow::create(mtm, display.bounds(), primary_height)
        .map_err(|error| format!("{error:?}"))?;
    window
        .set_rgba_image(mtm, &pixels, width, height)
        .map_err(|error| format!("{error:?}"))?;
    Ok(window)
}

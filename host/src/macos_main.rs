//! macOS wallpaper host: shows a still image or looping video on every display behind the icons.
//!
//! Usage: `wallpaper-host [image-path]`. `LoadVideo` (still image or video), `Play`, `Pause`,
//! `Seek`, `SetSpeed`, `ClearWallpaper`, `GetPlaybackState` and `Shutdown` arrive over the Unix
//! control socket. Video loops at the end; frames are paced by presentation timestamps and one
//! frame is held ahead of the clock. Audio, editor transforms, display profiles and performance
//! policies are not wired up on macOS yet. The host creates one window per display, renders with
//! Metal, and rebuilds the windows when displays change or the machine wakes.

use std::{
    env,
    process::ExitCode,
    thread,
    time::{Duration, Instant},
};

use tokio::sync::watch;
use wallpaper_ipc::protocol::{
    Command, IpcPlaybackState, PlaybackCommandErrorCode, PlaybackCommandReceiver,
    PlaybackStateEvent, ResponseResult, playback_command_channel,
};

use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::{MainThreadMarker, NSDate, NSRunLoop};
use wallpaper_desktop::{MacosSystemEvent, MacosSystemEventObserver, MacosWallpaperWindow};
use wallpaper_display::{DisplayInfo, enumerate_displays};
use wallpaper_media::{DecodedImage, VideoReadEvent, VideoSource, decode_image};
use wallpaper_renderer::{ImageTransform, MetalImagePresenter, PlacementMode};

const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Poll interval while a video plays, so frames are presented close to their timestamps.
const PLAYING_POLL_INTERVAL: Duration = Duration::from_millis(15);
const MAX_SPEED_PERCENT: u16 = 400;

/// One wallpaper window with the presenter that draws into it.
struct Target {
    window: MacosWallpaperWindow,
    presenter: MetalImagePresenter,
    width: u32,
    height: u32,
}

/// A video being played; at most one decoded frame is held ahead of the clock.
struct Video {
    source: VideoSource,
    /// Media time at `started`, or the paused position when `started` is `None`.
    base_100ns: i64,
    started: Option<Instant>,
    speed_percent: u16,
    pending: Option<(i64, DecodedImage)>,
}

impl Video {
    fn position_100ns(&self) -> i64 {
        let elapsed = self.started.map_or(0, |started| {
            i64::try_from(started.elapsed().as_nanos() / 100).unwrap_or(i64::MAX)
        });
        self.base_100ns
            .saturating_add(elapsed.saturating_mul(i64::from(self.speed_percent)) / 100)
    }

    fn pause(&mut self) {
        self.base_100ns = self.position_100ns();
        self.started = None;
    }

    fn play(&mut self) {
        if self.started.is_none() {
            self.started = Some(Instant::now());
        }
    }

    fn set_speed(&mut self, percent: u16) {
        // Re-anchor so the position does not jump when the clock rate changes.
        self.base_100ns = self.position_100ns();
        if self.started.is_some() {
            self.started = Some(Instant::now());
        }
        self.speed_percent = percent;
    }

    fn seek(&mut self, position_100ns: i64) -> Result<(), wallpaper_media::MediaError> {
        self.source.seek(position_100ns)?;
        self.pending = None;
        self.base_100ns = position_100ns;
        if self.started.is_some() {
            self.started = Some(Instant::now());
        }
        Ok(())
    }

    /// Returns the newest frame whose timestamp has been reached, looping at the end.
    fn next_due_frame(&mut self) -> Result<Option<DecodedImage>, wallpaper_media::MediaError> {
        let position = self.position_100ns();
        let mut due = None;
        // Bounded: stop after a few reads so a long decode backlog cannot stall the run loop.
        for _ in 0..8 {
            if self.pending.is_none() {
                match self.source.read_next()? {
                    VideoReadEvent::Frame(frame) => {
                        if let Some(image) = DecodedImage::from_video_frame(&frame) {
                            self.pending = Some((frame.pts_100ns(), image));
                        }
                        continue;
                    }
                    VideoReadEvent::StreamTick { .. } => continue,
                    VideoReadEvent::EndOfStream => {
                        self.seek(0)?;
                        return Ok(due);
                    }
                }
            }
            match self.pending.take() {
                Some((pts, image)) if pts <= position => due = Some(image),
                other => {
                    self.pending = other;
                    break;
                }
            }
        }
        Ok(due)
    }
}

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
    let mut video: Option<Video> = None;
    let mut exit = ExitCode::SUCCESS;
    loop {
        let playing = video.as_ref().is_some_and(|video| video.started.is_some());
        let interval = if playing { PLAYING_POLL_INTERVAL } else { POLL_INTERVAL };
        let limit = NSDate::dateWithTimeIntervalSinceNow(interval.as_secs_f64());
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

        if let Some(active) = video.as_mut() {
            match active.next_due_frame() {
                Ok(Some(frame)) => {
                    present_all(mtm, &mut windows, &frame);
                    image = Some(frame);
                    state.media_time_100ns = active.position_100ns();
                }
                Ok(None) => {}
                Err(error) => {
                    eprintln!("video playback failed: {error:?}");
                    video = None;
                    state.state = IpcPlaybackState::Stopped;
                    state.last_error = Some(PlaybackCommandErrorCode::PlaybackFailed);
                    publish(&mut state, &state_sender);
                }
            }
        }

        if !handle_commands(
            mtm,
            &mut commands,
            &mut image,
            &mut windows,
            &mut video,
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
    windows: &mut Vec<Target>,
    video: &mut Option<Video>,
    state: &mut PlaybackStateEvent,
    state_sender: &watch::Sender<PlaybackStateEvent>,
) -> bool {
    while let Ok(request) = commands.try_recv() {
        let result = match request.command().clone() {
            Command::LoadVideo { wallpaper_id, path } => {
                match load_media(mtm, &path) {
                    Ok(Loaded::Still(decoded)) => {
                        *video = None;
                        windows.clear();
                        *windows = build_windows(mtm, &decoded);
                        *image = Some(decoded);
                        state.state = IpcPlaybackState::Paused;
                        state.duration_100ns = None;
                        state.frame_rate_numerator = None;
                        state.frame_rate_denominator = None;
                    }
                    Ok(Loaded::Video(mut loaded)) => {
                        let metadata = loaded.source.metadata();
                        state.duration_100ns = Some(metadata.duration_100ns());
                        state.frame_rate_numerator = Some(metadata.frame_rate_numerator());
                        state.frame_rate_denominator = Some(metadata.frame_rate_denominator());
                        // Show the first frame right away; playback starts on Play.
                        let first = loaded.next_due_frame().ok().flatten();
                        if let Some(frame) = &first {
                            windows.clear();
                            *windows = build_windows(mtm, frame);
                        }
                        *image = first;
                        loaded.set_speed(state.speed_percent);
                        *video = Some(loaded);
                        state.state = IpcPlaybackState::Paused;
                    }
                    Err(code) => {
                        state.last_error = Some(code);
                        request.respond(ResponseResult::Error { code });
                        continue;
                    }
                }
                state.wallpaper_id = Some(wallpaper_id);
                state.media_time_100ns = 0;
                state.last_error = None;
                ResponseResult::PlaybackState(publish(state, state_sender))
            }
            Command::Play => match video.as_mut() {
                Some(active) => {
                    active.play();
                    state.state = IpcPlaybackState::Playing;
                    ResponseResult::PlaybackState(publish(state, state_sender))
                }
                None => ResponseResult::Error {
                    code: PlaybackCommandErrorCode::VideoNotLoaded,
                },
            },
            Command::Pause => match video.as_mut() {
                Some(active) => {
                    active.pause();
                    state.state = IpcPlaybackState::Paused;
                    state.media_time_100ns = active.position_100ns();
                    ResponseResult::PlaybackState(publish(state, state_sender))
                }
                None => ResponseResult::Error {
                    code: PlaybackCommandErrorCode::VideoNotLoaded,
                },
            },
            Command::Seek { position_100ns } => match video.as_mut() {
                Some(active) => {
                    let limit = state.duration_100ns.unwrap_or(0);
                    if position_100ns < 0 || position_100ns > limit {
                        ResponseResult::Error {
                            code: PlaybackCommandErrorCode::InvalidSeek,
                        }
                    } else if active.seek(position_100ns).is_err() {
                        ResponseResult::Error {
                            code: PlaybackCommandErrorCode::SeekFailed,
                        }
                    } else {
                        state.media_time_100ns = position_100ns;
                        ResponseResult::PlaybackState(publish(state, state_sender))
                    }
                }
                None => ResponseResult::Error {
                    code: PlaybackCommandErrorCode::VideoNotLoaded,
                },
            },
            Command::SetSpeed { percent } => match video.as_mut() {
                Some(active) if (1..=MAX_SPEED_PERCENT).contains(&percent) => {
                    active.set_speed(percent);
                    state.speed_percent = percent;
                    ResponseResult::PlaybackState(publish(state, state_sender))
                }
                Some(_) => ResponseResult::Error {
                    code: PlaybackCommandErrorCode::UnsupportedSpeed,
                },
                None => ResponseResult::Error {
                    code: PlaybackCommandErrorCode::VideoNotLoaded,
                },
            },
            Command::ClearWallpaper | Command::Stop => {
                *video = None;
                windows.clear();
                *image = None;
                state.wallpaper_id = None;
                state.state = IpcPlaybackState::Stopped;
                ResponseResult::PlaybackState(publish(state, state_sender))
            }
            // The UI sends these right after LoadVideo and aborts before Play when they fail.
            // Only the speed is applied; loop mode, segment, FPS limit and volume are ignored.
            Command::ApplyPlaybackSettings { settings, .. } => {
                if state.wallpaper_id != Some(settings.wallpaper_id()) {
                    ResponseResult::Error {
                        code: PlaybackCommandErrorCode::PlaybackSettingsSourceMismatch,
                    }
                } else {
                    let percent = settings.speed_percent();
                    if let Some(active) = video.as_mut()
                        && (1..=MAX_SPEED_PERCENT).contains(&percent)
                    {
                        active.set_speed(percent);
                        state.speed_percent = percent;
                        publish(state, state_sender);
                    }
                    ResponseResult::PlaybackSettingsApplied
                }
            }
            // Displays are rebuilt from system events; there is nothing per-target to refresh.
            Command::RefreshDisplayAssignments => ResponseResult::DisplayAssignmentsRefreshed {
                failed_targets: Vec::new(),
            },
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
fn build_windows(mtm: MainThreadMarker, image: &DecodedImage) -> Vec<Target> {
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
) -> Result<Target, String> {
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
    Ok(Target {
        window,
        presenter,
        width,
        height,
    })
}

/// Draws `image` into every window; a window that fails keeps its previous frame.
fn present_all(mtm: MainThreadMarker, targets: &mut [Target], image: &DecodedImage) {
    for target in targets {
        let result = target
            .presenter
            .set_image(image)
            .and_then(|()| {
                target
                    .presenter
                    .render(PlacementMode::Cover, ImageTransform::default())
            })
            .map_err(|error| format!("{error:?}"))
            .and_then(|pixels| {
                target
                    .window
                    .set_rgba_image(mtm, &pixels, target.width, target.height)
                    .map_err(|error| format!("{error:?}"))
            });
        if let Err(message) = result {
            eprintln!("cannot present frame: {message}");
        }
    }
}

enum Loaded {
    Still(DecodedImage),
    Video(Video),
}

/// Opens `path` as a still image first, then as a video.
fn load_media(_mtm: MainThreadMarker, path: &str) -> Result<Loaded, PlaybackCommandErrorCode> {
    if let Ok(decoded) = decode_image(path) {
        return Ok(Loaded::Still(decoded));
    }
    let source = VideoSource::open(path).map_err(|_| PlaybackCommandErrorCode::VideoLoadFailed)?;
    Ok(Loaded::Video(Video {
        source,
        base_100ns: 0,
        started: None,
        speed_percent: 100,
        pending: None,
    }))
}

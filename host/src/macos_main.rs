//! macOS wallpaper host: shows one still image on every display behind the desktop icons.
//!
//! Usage: `wallpaper-host <image-path>`. Windows-only features (IPC control, video, editor
//! transforms, display profiles, performance policies) are not wired up on macOS yet; this host
//! creates one window per display, renders with Metal, and rebuilds the windows when displays
//! change or the machine wakes.

use std::{env, process::ExitCode, time::Duration};

use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::{MainThreadMarker, NSDate, NSRunLoop};
use wallpaper_desktop::{MacosSystemEvent, MacosSystemEventObserver, MacosWallpaperWindow};
use wallpaper_display::{DisplayInfo, enumerate_displays};
use wallpaper_media::{DecodedImage, decode_image};
use wallpaper_renderer::{ImageTransform, MetalImagePresenter, PlacementMode};

const POLL_INTERVAL: Duration = Duration::from_millis(250);

pub fn main() -> ExitCode {
    let Some(path) = env::args().nth(1) else {
        eprintln!("usage: wallpaper-host <image-path>");
        return ExitCode::FAILURE;
    };
    let Some(mtm) = MainThreadMarker::new() else {
        eprintln!("wallpaper-host must run on the main thread");
        return ExitCode::FAILURE;
    };
    let image = match decode_image(&path) {
        Ok(image) => image,
        Err(error) => {
            eprintln!("cannot decode {path}: {error:?}");
            return ExitCode::FAILURE;
        }
    };

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let (_observer, events) = MacosSystemEventObserver::start();

    let mut windows = build_windows(mtm, &image);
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
        if rebuild {
            // Drop the old windows first so a failed rebuild never leaves stale frames.
            windows.clear();
            windows = build_windows(mtm, &image);
        }
    }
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

//! macOS wallpaper windows: one borderless window per display at the desktop window level.
//!
//! AppKit objects may only be used on the main thread, so creation needs a `MainThreadMarker`
//! and the window is not `Send`.

use objc2::{MainThreadOnly, rc::Retained};
use objc2_app_kit::{
    NSBackingStoreType, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_graphics::{CGWindowLevelForKey, CGWindowLevelKey};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize};
use wallpaper_display::DisplayRect;

use crate::DesktopError;

/// Convert a top-left-origin display rectangle to AppKit's bottom-left-origin screen frame.
///
/// `primary_height` is the height of the primary display, whose bottom-left corner is the
/// AppKit origin.
pub(crate) fn cocoa_frame(bounds: DisplayRect, primary_height: i32) -> (f64, f64, f64, f64) {
    (
        f64::from(bounds.left()),
        f64::from(primary_height) - f64::from(bounds.bottom()),
        f64::from(bounds.width()),
        f64::from(bounds.height()),
    )
}

/// A borderless, mouse-transparent window at the desktop level covering one display.
pub struct MacosWallpaperWindow {
    window: Retained<NSWindow>,
}

impl MacosWallpaperWindow {
    /// Create the window over `bounds`, below desktop icons and on every Space.
    pub fn create(
        mtm: MainThreadMarker,
        bounds: DisplayRect,
        primary_height: i32,
    ) -> Result<Self, DesktopError> {
        let (x, y, width, height) = cocoa_frame(bounds, primary_height);
        let frame = NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));
        // SAFETY: called on the main thread with a valid frame and style.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                frame,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: main thread; the window is owned by `window`, not by AppKit.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setLevel(isize::try_from(CGWindowLevelForKey(CGWindowLevelKey::DesktopWindowLevelKey))
            .map_err(|_| DesktopError::DesktopBackgroundLayerUnavailable)?);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        window.setIgnoresMouseEvents(true);
        window.setOpaque(true);
        window.orderFrontRegardless();
        Ok(Self { window })
    }

    /// Move the window over a changed display rectangle.
    pub fn set_display_bounds(&self, bounds: DisplayRect, primary_height: i32) {
        let (x, y, width, height) = cocoa_frame(bounds, primary_height);
        self.window.setFrame_display(
            NSRect::new(NSPoint::new(x, y), NSSize::new(width, height)),
            true,
        );
    }
}

impl Drop for MacosWallpaperWindow {
    fn drop(&mut self) {
        self.window.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secondary_display_above_primary_maps_to_positive_cocoa_y() {
        // Primary 1920x1080 at the origin; a display of the same size stacked above it.
        let above = DisplayRect::new(0, -1080, 1920, 0).unwrap();
        assert_eq!(cocoa_frame(above, 1080), (0.0, 1080.0, 1920.0, 1080.0));
        let primary = DisplayRect::new(0, 0, 1920, 1080).unwrap();
        assert_eq!(cocoa_frame(primary, 1080), (0.0, 0.0, 1920.0, 1080.0));
    }
}

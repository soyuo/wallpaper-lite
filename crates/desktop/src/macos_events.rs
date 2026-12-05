//! macOS display-change and sleep/wake notifications.
//!
//! The observers are registered with `NSNotificationCenter` and forward plain values over a
//! channel so the host can react on its own thread. They only fire while the main run loop is
//! running.

use std::{ptr::NonNull, sync::mpsc};

use block2::RcBlock;
use objc2::{
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
};
use objc2_app_kit::{
    NSApplicationDidChangeScreenParametersNotification, NSWorkspace,
    NSWorkspaceDidWakeNotification, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSNotificationName, NSObjectProtocol,
};
use wallpaper_display::DisplayRect;

/// A system change the wallpaper host has to react to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacosSystemEvent {
    /// Displays were added, removed, rearranged or changed resolution or scale.
    ScreensChanged,
    /// The machine is about to sleep; presentation should stop.
    WillSleep,
    /// The machine woke; displays must be re-enumerated before presenting.
    DidWake,
}

/// Keeps the notification observers registered; dropping it unregisters them.
pub struct MacosSystemEventObserver {
    registrations: Vec<(
        Retained<NSNotificationCenter>,
        Retained<ProtocolObject<dyn NSObjectProtocol>>,
    )>,
}

impl MacosSystemEventObserver {
    /// Register the observers and return the receiving end of their events.
    pub fn start() -> (Self, mpsc::Receiver<MacosSystemEvent>) {
        let (sender, receiver) = mpsc::channel();
        let default_center = NSNotificationCenter::defaultCenter();
        let workspace_center = NSWorkspace::sharedWorkspace().notificationCenter();
        let mut registrations = Vec::new();
        // SAFETY: the notification names are valid statics, and the blocks only send a
        // `Copy` value over a channel.
        unsafe {
            for (center, name, event) in [
                (
                    &default_center,
                    NSApplicationDidChangeScreenParametersNotification,
                    MacosSystemEvent::ScreensChanged,
                ),
                (
                    &workspace_center,
                    NSWorkspaceWillSleepNotification,
                    MacosSystemEvent::WillSleep,
                ),
                (
                    &workspace_center,
                    NSWorkspaceDidWakeNotification,
                    MacosSystemEvent::DidWake,
                ),
            ] {
                registrations.push((center.clone(), observe(center, name, event, sender.clone())));
            }
        }
        (Self { registrations }, receiver)
    }
}

/// # Safety
///
/// `name` must be a valid notification name.
unsafe fn observe(
    center: &NSNotificationCenter,
    name: &NSNotificationName,
    event: MacosSystemEvent,
    sender: mpsc::Sender<MacosSystemEvent>,
) -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
    let block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
        // The receiver may already be gone during shutdown.
        let _ = sender.send(event);
    });
    unsafe { center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block) }
}

impl Drop for MacosSystemEventObserver {
    fn drop(&mut self) {
        for (center, observer) in &self.registrations {
            // SAFETY: each observer was registered with exactly this center.
            unsafe { center.removeObserver(&*(Retained::as_ptr(observer).cast::<AnyObject>())) };
        }
    }
}

/// A visible, normal-layer window as reported by the window server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowSnapshot {
    pub layer: i32,
    pub bounds: DisplayRect,
    pub is_on_screen: bool,
}

/// True when a normal application window covers all of `display`.
///
/// This is how a full-screen app (or a maximized video player) is recognised: the desktop-level
/// wallpaper window and menu-bar/dock layers are ignored by requiring layer 0.
pub fn covers_display(windows: &[WindowSnapshot], display: DisplayRect) -> bool {
    windows.iter().any(|window| {
        window.is_on_screen
            && window.layer == 0
            && window.bounds.left() <= display.left()
            && window.bounds.top() <= display.top()
            && window.bounds.right() >= display.right()
            && window.bounds.bottom() >= display.bottom()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> DisplayRect {
        DisplayRect::new(left, top, right, bottom).expect("valid rectangle")
    }

    #[test]
    fn full_size_normal_window_covers_the_display() {
        let display = rect(0, 0, 1920, 1080);
        let window = WindowSnapshot {
            layer: 0,
            bounds: display,
            is_on_screen: true,
        };
        assert!(covers_display(&[window], display));
    }

    #[test]
    fn smaller_hidden_or_overlay_windows_do_not_count() {
        let display = rect(0, 0, 1920, 1080);
        let covering = |layer, is_on_screen, bounds| {
            covers_display(
                &[WindowSnapshot {
                    layer,
                    bounds,
                    is_on_screen,
                }],
                display,
            )
        };
        assert!(!covering(0, true, rect(0, 25, 1920, 1080)));
        assert!(!covering(0, false, display));
        assert!(!covering(25, true, display));
    }
}

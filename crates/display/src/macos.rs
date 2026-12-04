//! macOS display enumeration through Core Graphics.
//!
//! Bounds are in points with a top-left origin, the same space `MacosWallpaperWindow` converts
//! to AppKit frames. The identity is the `CGDirectDisplayID`, which is stable while the display
//! stays attached to the same port but is not a hardware UUID.

use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode,
    CGGetActiveDisplayList, CGMainDisplayID,
};

use crate::{
    DisplayError, DisplayId, DisplayInfo, DisplayRect, DisplaySnapshot, RefreshRate,
};

const MAX_DISPLAYS: usize = 32;

pub(crate) fn enumerate_displays() -> Result<DisplaySnapshot, DisplayError> {
    let mut ids = [0 as CGDirectDisplayID; MAX_DISPLAYS];
    let mut count = 0u32;
    // SAFETY: `ids` holds `MAX_DISPLAYS` entries and `count` is a valid out pointer.
    let status = unsafe { CGGetActiveDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut count) };
    if status.0 != 0 {
        return Err(DisplayError::DisplayTopologyChanged);
    }
    let main = CGMainDisplayID();
    let displays = ids[..count as usize]
        .iter()
        .map(|&id| display_info(id, id == main))
        .collect::<Result<Vec<_>, _>>()?;
    DisplaySnapshot::new(displays)
}

fn display_info(id: CGDirectDisplayID, primary: bool) -> Result<DisplayInfo, DisplayError> {
    let rect = CGDisplayBounds(id);
    let bounds = DisplayRect::new(
        rect.origin.x.round() as i32,
        rect.origin.y.round() as i32,
        (rect.origin.x + rect.size.width).round() as i32,
        (rect.origin.y + rect.size.height).round() as i32,
    )?;
    let mode = CGDisplayCopyDisplayMode(id);
    let mode = mode.as_deref();
    let points = CGDisplayMode::width(mode);
    let pixels = CGDisplayMode::pixel_width(mode);
    let scale = if points == 0 || pixels == 0 {
        100
    } else {
        u32::try_from(pixels * 100 / points).unwrap_or(100)
    };
    let hertz = CGDisplayMode::refresh_rate(mode);
    // Built-in panels report 0 Hz; leave the rate unknown then.
    let refresh = if hertz >= 1.0 {
        RefreshRate::new((hertz * 1000.0).round() as u32, 1000).ok()
    } else {
        None
    };
    let device_id = format!("cgdisplay:{id}");
    DisplayInfo::new(
        DisplayId::from_device_path(&device_id)?,
        format!("Display {id}"),
        device_id,
        bounds,
        scale,
        refresh,
        primary,
    )
}

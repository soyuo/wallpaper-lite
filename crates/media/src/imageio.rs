//! macOS still-image decoding through ImageIO.

use std::{ffi::c_void, path::Path};

use objc2_core_foundation::{CFURL, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_image_io::CGImageSource;

use crate::{DecodedImage, MediaError, checked_pixel_layout};

/// ImageIO uniform type identifiers for the formats wallpapers may use.
const SUPPORTED_TYPES: [&str; 3] = ["public.png", "public.jpeg", "com.microsoft.bmp"];

/// Decode the first frame of a PNG, JPEG or BMP file to straight-alpha RGBA8.
///
/// ImageIO reports no HRESULTs, so the `hresult` fields of the errors it returns are 0.
pub(super) fn decode_image(path: &Path) -> Result<DecodedImage, MediaError> {
    let decoder_error = MediaError::DecoderCreation { hresult: 0 };
    let url = CFURL::from_file_path(path).ok_or(decoder_error)?;
    // SAFETY: `url` is a valid file URL and no options dictionary is passed.
    let source = unsafe { CGImageSource::with_url(&url, None) }.ok_or(decoder_error)?;

    // SAFETY: `source` is a valid image source.
    let type_identifier = unsafe { source.r#type() }.ok_or(decoder_error)?.to_string();
    if !SUPPORTED_TYPES.contains(&type_identifier.as_str()) {
        return Err(MediaError::UnsupportedImageFormat);
    }
    // SAFETY: `source` is a valid image source.
    if unsafe { source.count() } == 0 {
        return Err(MediaError::ImageHasNoFrames);
    }
    // SAFETY: index 0 exists and no options dictionary is passed.
    let image = unsafe { source.image_at_index(0, None) }
        .ok_or(MediaError::FrameAccess { hresult: 0 })?;

    let width = u32::try_from(objc2_core_graphics::CGImage::width(Some(&image)))
        .map_err(|_| MediaError::ImageTooLarge)?;
    let height = u32::try_from(objc2_core_graphics::CGImage::height(Some(&image)))
        .map_err(|_| MediaError::ImageTooLarge)?;
    let (stride, byte_len) = checked_pixel_layout(width, height)?;

    let mut rgba8 = Vec::new();
    rgba8
        .try_reserve_exact(byte_len)
        .map_err(|_| MediaError::AllocationFailed)?;
    rgba8.resize(byte_len, 0);

    let conversion_error = MediaError::PixelFormatConversion { hresult: 0 };
    let color_space = CGColorSpace::new_device_rgb().ok_or(conversion_error)?;
    // Bitmap contexts only accept premultiplied alpha; the bytes are R, G, B, A in memory.
    let bitmap_info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::OrderDefault.0;
    // SAFETY: `rgba8` holds `stride * height` bytes and outlives `context`, which is
    // dropped before the buffer is read below.
    let context = unsafe {
        CGBitmapContextCreate(
            rgba8.as_mut_ptr().cast::<c_void>(),
            width as usize,
            height as usize,
            8,
            stride as usize,
            Some(&color_space),
            bitmap_info,
        )
    }
    .ok_or(conversion_error)?;
    CGContext::draw_image(
        Some(&context),
        CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize {
                width: f64::from(width),
                height: f64::from(height),
            },
        },
        Some(&image),
    );
    drop(context);

    unpremultiply(&mut rgba8);
    Ok(DecodedImage {
        width,
        height,
        stride,
        rgba8,
    })
}

/// Convert premultiplied RGBA8 to straight alpha, the layout every other backend returns.
fn unpremultiply(rgba8: &mut [u8]) {
    for pixel in rgba8.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        if alpha == 0 || alpha == 255 {
            continue;
        }
        for channel in &mut pixel[..3] {
            let straight = (u32::from(*channel) * 255 + alpha / 2) / alpha;
            *channel = u8::try_from(straight.min(255)).unwrap_or(255);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::unpremultiply;

    #[test]
    fn unpremultiply_restores_straight_alpha_and_keeps_opaque_and_clear_pixels() {
        let mut pixels = [6, 17, 28, 128, 10, 20, 30, 255, 0, 0, 0, 0];
        unpremultiply(&mut pixels);
        assert_eq!(pixels, [12, 34, 56, 128, 10, 20, 30, 255, 0, 0, 0, 0]);
    }
}

#![cfg(target_os = "macos")]

use std::path::PathBuf;

use wallpaper_media::{MediaError, decode_image};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

#[test]
fn decodes_png_to_straight_alpha_rgba8() {
    let image = decode_image(fixture("pixels.png")).expect("ImageIO should decode the PNG");

    assert_eq!((image.width(), image.height(), image.stride()), (2, 1, 8));
    let expected = [255u8, 0, 0, 255, 12, 34, 56, 128];
    for (actual, expected) in image.rgba8().iter().zip(expected) {
        assert!(
            actual.abs_diff(expected) <= 1,
            "{:?} should match {expected:?} within rounding",
            image.rgba8()
        );
    }
}

#[test]
fn decodes_a_4k_png_with_checked_dimensions() {
    let image = decode_image(fixture("4k.png")).expect("ImageIO should decode the 4K PNG");

    assert_eq!((image.width(), image.height()), (3840, 2160));
    assert_eq!(image.stride(), 15_360);
}

#[test]
fn decodes_jpeg_and_bmp() {
    assert!(decode_image(fixture("solid.jpg")).is_ok());
    assert!(decode_image(fixture("tiny.bmp")).is_ok());
}

#[test]
fn malformed_input_returns_a_typed_error() {
    assert!(matches!(
        decode_image(fixture("malformed.bin")),
        Err(MediaError::DecoderCreation { .. })
    ));
}

#[test]
fn rejects_other_image_formats() {
    assert_eq!(
        decode_image(fixture("unsupported.tiff")).unwrap_err(),
        MediaError::UnsupportedImageFormat
    );
}

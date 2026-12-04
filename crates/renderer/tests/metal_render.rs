#![cfg(target_os = "macos")]

use std::path::PathBuf;

use wallpaper_media::decode_image;
use wallpaper_renderer::{ImageTransform, MetalImagePresenter, PlacementMode};

#[test]
fn stretch_renders_source_pixels_without_blending() {
    let Ok(mut presenter) = MetalImagePresenter::new(4, 2) else {
        eprintln!("no Metal device on this machine; skipping");
        return;
    };
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/pixels.png");
    let image = decode_image(path).expect("decode the 2x1 fixture");
    presenter.set_image(&image).expect("upload the image");

    let rgba8 = presenter
        .render(PlacementMode::Stretch, ImageTransform::default())
        .expect("render");

    assert_eq!(rgba8.len(), 4 * 2 * 4);
    let pixel = |x: usize, y: usize| &rgba8[(y * 4 + x) * 4..][..4];
    let near = |actual: &[u8], expected: [u8; 4]| {
        actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.abs_diff(expected) <= 2)
    };
    assert!(near(pixel(0, 0), [255, 0, 0, 255]), "{:?}", pixel(0, 0));
    assert!(near(pixel(3, 1), [12, 34, 56, 128]), "{:?}", pixel(3, 1));
}

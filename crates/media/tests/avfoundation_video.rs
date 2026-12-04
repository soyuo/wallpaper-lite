#![cfg(target_os = "macos")]

use std::{fs, path::PathBuf};

use wallpaper_media::{MediaError, VideoPixelFormat, VideoReadEvent, VideoSource};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

#[test]
fn opens_h264_mp4_and_reports_metadata_without_modifying_source() {
    let path = fixture("short-h264.mp4");
    let original = fs::read(&path).unwrap();
    {
        let source = VideoSource::open(&path).expect("H.264 fixture should open");
        let metadata = source.metadata();
        assert_eq!((metadata.width(), metadata.height()), (64, 48));
        assert_eq!(metadata.duration_100ns(), 10_000_000);
    }
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn decodes_timestamped_rgba_frames_in_order_and_reports_eos() {
    let mut source = VideoSource::open(fixture("short-h264.mp4")).unwrap();
    let mut previous = None;
    let mut frames = 0;
    loop {
        match source.read_next().expect("samples should decode") {
            VideoReadEvent::Frame(frame) => {
                assert_eq!((frame.width(), frame.height()), (64, 48));
                assert_eq!(frame.pixel_format(), VideoPixelFormat::Rgba8);
                assert_eq!(frame.rgba8().len(), 64 * 48 * 4);
                assert!(frame.rgba8().chunks_exact(4).all(|pixel| pixel[3] == 255));
                assert!(previous.is_none_or(|previous| frame.pts_100ns() > previous));
                previous = Some(frame.pts_100ns());
                frames += 1;
            }
            VideoReadEvent::StreamTick { .. } => {}
            VideoReadEvent::EndOfStream => break,
        }
    }
    assert_eq!(frames, 30);
}

#[test]
fn seek_restarts_reading_and_rejects_positions_past_duration() {
    let mut source = VideoSource::open(fixture("short-h264.mp4")).unwrap();
    let duration = source.metadata().duration_100ns();
    assert_eq!(
        source.seek(duration + 1),
        Err(MediaError::InvalidVideoSeekPosition)
    );
    while source.read_next().unwrap() != VideoReadEvent::EndOfStream {}
    source.seek(0).unwrap();
    loop {
        match source.read_next().unwrap() {
            VideoReadEvent::Frame(frame) => {
                assert_eq!(frame.pts_100ns(), 0);
                break;
            }
            VideoReadEvent::StreamTick { .. } => {}
            VideoReadEvent::EndOfStream => panic!("seeked source ended without a frame"),
        }
    }
}

#[test]
fn rejects_audio_only_and_corrupt_sources() {
    assert!(VideoSource::open(fixture("audio-only.mp4")).is_err());
    assert!(VideoSource::open(fixture("malformed.bin")).is_err());
}

#[test]
fn volume_controls_are_accepted_without_an_audio_engine() {
    let mut source = VideoSource::open(fixture("short-h264.mp4")).unwrap();
    assert!(source.configure_audio(50, false, 100, true).is_ok());
    assert!(!source.has_audio());
}

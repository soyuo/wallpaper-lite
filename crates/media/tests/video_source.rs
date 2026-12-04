#[cfg(target_os = "windows")]
use std::fs;
use std::path::PathBuf;

#[cfg(target_os = "windows")]
use wallpaper_media::VideoStreamSelection;
use wallpaper_media::{MediaError, VideoSource};
#[cfg(target_os = "windows")]
use wallpaper_media::{VideoDecoderMode, VideoPixelFormat, VideoReadEvent};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

#[cfg(target_os = "windows")]
fn open_error(path: impl AsRef<std::path::Path>) -> MediaError {
    match VideoSource::open(path) {
        Ok(_) => panic!("video source should not open"),
        Err(error) => error,
    }
}

#[cfg(target_os = "windows")]
#[test]
fn opens_h264_mp4_and_reports_metadata_without_modifying_source() {
    let path = fixture("short-h264.mp4");
    let original_bytes = fs::read(&path).unwrap();

    {
        let source = VideoSource::open(&path).expect("H.264 fixture should open");
        let metadata = source.metadata();

        assert_eq!((metadata.width(), metadata.height()), (64, 48));
        assert_eq!(
            (
                metadata.frame_rate_numerator(),
                metadata.frame_rate_denominator()
            ),
            (30, 1)
        );
        assert_eq!(metadata.duration_100ns(), 10_000_000);
        assert_eq!(metadata.selected_stream(), VideoStreamSelection::FirstVideo);
    }

    assert_eq!(fs::read(&path).unwrap(), original_bytes);
}

#[cfg(target_os = "windows")]
#[test]
fn audio_track_is_detected_and_controls_accept_volume_mute_and_seek() {
    let path = fixture("short-h264-aac.mp4");
    let original_bytes = fs::read(&path).unwrap();
    let mut source = VideoSource::open(&path).expect("H.264/AAC fixture should open");
    assert!(source.has_audio());
    source
        .configure_audio(35, true, 100, false)
        .expect("volume and mute should be configurable while paused");
    source
        .seek(5_000_000)
        .expect("audio and video should seek together");
    assert!(
        source
            .audio_time_100ns()
            .is_some_and(|position| position.abs_diff(5_000_000) <= 1_000_000)
    );
    source
        .configure_audio(40, false, 100, true)
        .expect("1x playback should configure audio volume");
    assert!((source.audio_volume().unwrap() - 0.4).abs() < 0.001);
    assert_eq!(source.audio_is_muted(), Some(false));
    source
        .configure_audio(80, true, 100, true)
        .expect("user mute should apply without pausing video");
    assert!((source.audio_volume().unwrap() - 0.8).abs() < 0.001);
    assert_eq!(source.audio_is_muted(), Some(true));
    let muted_playing_time = source.audio_time_100ns().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(source.audio_time_100ns().unwrap() >= muted_playing_time + 1_000_000);
    source
        .configure_audio(80, false, 200, true)
        .expect("non-1x playback should keep audio suppressed");
    assert_eq!(source.audio_is_muted(), Some(true));
    let non_1x_time = source.audio_time_100ns().expect("audio clock should exist");
    std::thread::sleep(std::time::Duration::from_millis(120));
    assert!(source.audio_time_100ns().unwrap() - non_1x_time < 2_000_000);
    source
        .configure_audio(80, false, 100, true)
        .expect("1x playback should start audio");
    let playing_time = source.audio_time_100ns().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(source.audio_time_100ns().unwrap() >= playing_time + 1_000_000);
    source
        .configure_audio(80, false, 100, false)
        .expect("audio should pause with video");
    let paused_time = source.audio_time_100ns().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(source.audio_time_100ns().unwrap() <= paused_time + 500_000);
    drop(source);
    assert_eq!(fs::read(path).unwrap(), original_bytes);
}

#[cfg(target_os = "windows")]
#[test]
fn silent_video_remains_valid_without_an_audio_engine() {
    let mut source = VideoSource::open(fixture("short-h264.mp4"))
        .expect("silent H.264 video should remain supported");
    assert!(!source.has_audio());
    source
        .configure_audio(0, true, 100, true)
        .expect("audio settings should be harmless for silent video");
}

#[cfg(target_os = "windows")]
#[test]
fn rejects_audio_only_mp4_with_a_typed_error_and_safe_diagnostic() {
    let path = fixture("audio-only.mp4");
    let error = open_error(&path);

    assert!(matches!(error, MediaError::VideoStreamNotFound { .. }));
    assert_eq!(
        error.to_app_error().code,
        wallpaper_core::error::ErrorCode::VideoSourceOpenFailed
    );
    assert!(!error.diagnostic_summary().contains("audio-only.mp4"));
}

#[cfg(target_os = "windows")]
#[test]
fn rejects_corrupt_video_source_without_disclosing_its_path() {
    let path = fixture("malformed.bin");
    let error = open_error(&path);

    assert!(matches!(
        error,
        MediaError::VideoSourceOpenFailed { .. }
            | MediaError::VideoStreamNotFound { .. }
            | MediaError::VideoMetadataUnavailable { .. }
    ));
    assert!(!error.diagnostic_summary().contains("malformed.bin"));
}

#[cfg(target_os = "windows")]
#[test]
fn rejects_non_h264_video_as_unsupported() {
    let path = fixture("unsupported-mpeg4.mp4");
    let error = open_error(&path);

    assert_eq!(error, MediaError::UnsupportedVideoFormat);
    assert!(!error.diagnostic_summary().contains("unsupported-mpeg4.mp4"));
}

#[cfg(target_os = "windows")]
#[test]
fn rejects_h264_in_a_non_mp4_container() {
    let error = open_error(fixture("h264-avi.avi"));
    assert_eq!(error, MediaError::UnsupportedVideoContainer);
}

#[cfg(target_os = "windows")]
#[test]
fn rejects_embedded_nul_in_path_before_calling_media_foundation() {
    let error = open_error(std::path::Path::new("invalid\0video.mp4"));
    assert_eq!(error, MediaError::InvalidVideoPath);
}

#[cfg(target_os = "windows")]
#[test]
fn open_failures_and_multiple_sources_do_not_break_later_initialization() {
    let path = fixture("short-h264.mp4");
    assert!(VideoSource::open(fixture("malformed.bin")).is_err());

    let first = VideoSource::open(&path).expect("first source should open");
    let second = VideoSource::open(&path).expect("second source should open concurrently");
    drop(first);
    assert_eq!(second.metadata().width(), 64);
    drop(second);

    assert!(VideoSource::open(path).is_ok());
}

#[cfg(target_os = "windows")]
#[test]
fn decodes_timestamped_rgba_frames_in_presentation_order_and_reports_eos() {
    let path = fixture("short-h264.mp4");
    let original_bytes = fs::read(&path).unwrap();
    let mut source = VideoSource::open(&path).expect("software Source Reader should open fixture");
    assert_eq!(source.decoder_mode(), VideoDecoderMode::Software);

    let mut previous_pts = None;
    let mut frames = 0;
    loop {
        match source.read_next().expect("fixture samples should decode") {
            VideoReadEvent::Frame(frame) => {
                assert_eq!((frame.width(), frame.height()), (64, 48));
                assert_eq!(frame.pixel_format(), VideoPixelFormat::Rgba8);
                assert_eq!(frame.stride(), 64 * 4);
                assert_eq!(frame.rgba8().len(), 64 * 48 * 4);
                assert!(frame.rgba8().chunks_exact(4).all(|pixel| pixel[3] == 255));
                assert!(frame.duration_100ns() > 0);
                assert!(previous_pts.is_none_or(|previous| frame.pts_100ns() > previous));
                previous_pts = Some(frame.pts_100ns());
                frames += 1;
            }
            VideoReadEvent::StreamTick { timestamp_100ns } => {
                assert!(timestamp_100ns >= 0);
            }
            VideoReadEvent::EndOfStream => break,
        }
    }
    assert_eq!(frames, 30);
    assert_eq!(source.read_next().unwrap(), VideoReadEvent::EndOfStream);
    drop(source);
    assert_eq!(fs::read(path).unwrap(), original_bytes);
}

#[cfg(target_os = "windows")]
#[test]
fn seek_restarts_source_reader_and_rejects_positions_past_duration() {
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
            VideoReadEvent::StreamTick { .. } => continue,
            VideoReadEvent::EndOfStream => panic!("seeked source ended before returning a frame"),
        }
    }
}

#[cfg(target_os = "windows")]
#[test]
fn d3d11_device_enables_dxva_preference_without_forcing_hardware_only_decode() {
    use windows::Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11CreateDevice, ID3D11Device, ID3D11Multithread,
            },
        },
    };
    use windows::core::Interface;

    let path = fixture("short-h264.mp4");
    let original_bytes = fs::read(&path).unwrap();
    let mut device: Option<ID3D11Device> = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            windows::Win32::Graphics::Direct3D11::D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .expect("test machine should expose a D3D11 hardware device");
    let device = device.expect("D3D11 should return its device interface");
    let mut source = VideoSource::open_with_d3d11_device(&path, &device)
        .expect("DXVA-preferred Source Reader should open and retain software fallback");
    assert_eq!(source.decoder_mode(), VideoDecoderMode::HardwarePreferred);
    let context = unsafe { device.GetImmediateContext() }.unwrap();
    let multithread = context.cast::<ID3D11Multithread>().unwrap();
    assert!(unsafe { multithread.GetMultithreadProtected() }.as_bool());
    let mut frames = 0;
    while let VideoReadEvent::Frame(frame) =
        source.read_next().expect("DXVA frames should be readable")
    {
        assert_eq!(frame.pixel_format(), VideoPixelFormat::Rgba8);
        // DXVA frames stay on the GPU; only the software fallback carries CPU pixels.
        assert!(frame.gpu_texture().is_some() || frame.rgba8().len() == 64 * 48 * 4);
        frames += 1;
    }
    assert_eq!(frames, 30);
    drop(source);
    assert_eq!(fs::read(path).unwrap(), original_bytes);
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
#[test]
fn video_source_reports_unsupported_platform() {
    assert!(matches!(
        VideoSource::open(fixture("short-h264.mp4")),
        Err(MediaError::UnsupportedVideoPlatform)
    ));
}

#[cfg(target_os = "windows")]
fn expect_gif_frame(source: &mut VideoSource, pts: i64, duration: i64) -> Vec<u8> {
    match source.read_next().expect("GIF frame should decode") {
        VideoReadEvent::Frame(frame) => {
            assert_eq!((frame.width(), frame.height()), (4, 2));
            assert_eq!(frame.pixel_format(), VideoPixelFormat::Rgba8);
            assert_eq!((frame.pts_100ns(), frame.duration_100ns()), (pts, duration));
            frame.rgba8().to_vec()
        }
        _ => panic!("GIF ended early"),
    }
}

#[cfg(target_os = "windows")]
fn pixel(rgba: &[u8], x: usize, y: usize) -> [u8; 4] {
    rgba[(y * 4 + x) * 4..][..4].try_into().unwrap()
}

#[cfg(target_os = "windows")]
#[test]
fn animated_gif_plays_as_composited_frames_with_gif_timing_and_disposal() {
    let path = fixture("animated.gif");
    let original_bytes = fs::read(&path).unwrap();
    let mut source = VideoSource::open(&path).expect("animated GIF should open");
    let metadata = source.metadata();
    assert_eq!((metadata.width(), metadata.height()), (4, 2));
    // 200 ms + 300 ms + (0 cs raised to 100 ms).
    assert_eq!(metadata.duration_100ns(), 6_000_000);
    assert_eq!(source.decoder_mode(), VideoDecoderMode::Software);

    const RED: [u8; 4] = [255, 0, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    let first = expect_gif_frame(&mut source, 0, 2_000_000);
    assert_eq!((pixel(&first, 0, 0), pixel(&first, 3, 1)), (RED, RED));
    let second = expect_gif_frame(&mut source, 2_000_000, 3_000_000);
    assert_eq!((pixel(&second, 1, 0), pixel(&second, 2, 0)), (RED, BLUE));
    // The second frame is disposed to the background, so only the third frame's pixels remain.
    let third = expect_gif_frame(&mut source, 5_000_000, 1_000_000);
    assert_eq!((pixel(&third, 0, 0), pixel(&third, 1, 1)), (GREEN, RED));
    assert_eq!(pixel(&third, 3, 0)[3], 0);
    assert!(matches!(
        source.read_next().unwrap(),
        VideoReadEvent::EndOfStream
    ));

    source.seek(2_500_000).expect("GIF should seek");
    let after_seek = expect_gif_frame(&mut source, 2_000_000, 3_000_000);
    assert_eq!(after_seek, second);
    drop(source);
    assert_eq!(fs::read(&path).unwrap(), original_bytes);
}

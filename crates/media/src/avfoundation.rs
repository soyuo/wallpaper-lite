//! macOS video decoding through AVFoundation; audio plays through a separate `AVPlayer`
//! that the host keeps in step with the video clock.

use std::{path::Path, slice};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_av_foundation::{
    AVAssetReader, AVAssetReaderStatus, AVAssetReaderTrackOutput, AVAssetTrack, AVMediaTypeAudio,
    AVMediaTypeVideo, AVPlayer, AVURLAsset,
};
use objc2_core_media::{CMTime, CMTimeFlags, CMTimeRange, CMSampleBuffer};
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{MainThreadMarker, NSDictionary, NSNumber, NSString, NSURL};

use crate::{
    DecodedVideoFrame, MediaError, VideoDecoderMode, VideoMetadata, VideoPixelFormat,
    VideoReadEvent, VideoStreamSelection, checked_pixel_layout,
};

const TICKS_PER_SECOND: i128 = 10_000_000;
/// Upper bound on a track's nominal frame rate that is accepted as plausible metadata.
const MAX_FRAME_RATE: f32 = 1000.0;

/// An `AVPlayer` owned by exactly one source.
struct AudioPlayer(Retained<AVPlayer>);

// SAFETY: the player is only used through `&self`/`&mut self` of the owning source, and
// AVPlayer playback control may be called from any thread.
unsafe impl Send for AudioPlayer {}

pub(super) struct AvSource {
    asset: Retained<AVURLAsset>,
    track: Retained<AVAssetTrack>,
    reader: Retained<AVAssetReaderTrackOutput>,
    asset_reader: Retained<AVAssetReader>,
    default_frame_duration_100ns: i64,
    duration_100ns: i64,
    audio: Option<AudioPlayer>,
}

fn to_100ns(time: CMTime) -> Option<i64> {
    if !time.flags.contains(CMTimeFlags::Valid) || time.timescale <= 0 {
        return None;
    }
    i64::try_from(i128::from(time.value) * TICKS_PER_SECOND / i128::from(time.timescale)).ok()
}

fn from_100ns(ticks: i64) -> CMTime {
    CMTime {
        value: ticks,
        timescale: 10_000_000,
        flags: CMTimeFlags::Valid,
        epoch: 0,
    }
}

impl AvSource {
    pub(super) fn open(path: &Path) -> Result<(Self, VideoMetadata, VideoDecoderMode), MediaError> {
        let path = path.to_str().ok_or(MediaError::InvalidVideoPath)?;
        let url = NSURL::fileURLWithPath(&NSString::from_str(path));
        // SAFETY: `url` is a valid file URL; no options are passed.
        let asset = unsafe { AVURLAsset::URLAssetWithURL_options(&url, None) };
        let media_type = unsafe { AVMediaTypeVideo }.ok_or(MediaError::VideoStreamNotFound {
            hresult: 0,
        })?;
        // SAFETY: `asset` is a valid asset and `media_type` a valid media type.
        // The synchronous accessor is used because open() is synchronous; the async loader needs a run loop.
        #[allow(deprecated)]
        let tracks = unsafe { asset.tracksWithMediaType(media_type) };
        let track = tracks
            .firstObject()
            .ok_or(MediaError::VideoStreamNotFound { hresult: 0 })?;

        // SAFETY: `track` and `asset` are valid for the calls below.
        let size = unsafe { track.naturalSize() };
        let (width, height) = (size.width.round(), size.height.round());
        if !(width >= 1.0 && height >= 1.0 && width <= f64::from(u32::MAX) && height <= f64::from(u32::MAX)) {
            return Err(MediaError::InvalidVideoMetadata);
        }
        let (width, height) = (width as u32, height as u32);
        checked_pixel_layout(width, height).map_err(|_| MediaError::InvalidVideoMetadata)?;
        let frame_rate = unsafe { track.nominalFrameRate() };
        if !(frame_rate > 0.0 && frame_rate <= MAX_FRAME_RATE) {
            return Err(MediaError::InvalidVideoMetadata);
        }
        let duration_100ns = to_100ns(unsafe { asset.duration() })
            .filter(|duration| *duration > 0)
            .ok_or(MediaError::InvalidVideoMetadata)?;
        let metadata = VideoMetadata {
            width,
            height,
            frame_rate_numerator: (frame_rate * 1000.0).round() as u32,
            frame_rate_denominator: 1000,
            duration_100ns,
            selected_stream: VideoStreamSelection::FirstVideo,
        };
        let default_frame_duration_100ns = (TICKS_PER_SECOND as f64 / f64::from(frame_rate)) as i64;

        let (asset_reader, reader) = start_reader(&asset, &track, 0, duration_100ns)?;
        // SAFETY: `asset` is a valid asset and `AVMediaTypeAudio` a valid media type.
        #[allow(deprecated)]
        let has_audio = unsafe { AVMediaTypeAudio }
            .is_some_and(|audio_type| unsafe { asset.tracksWithMediaType(audio_type) }.count() > 0);
        let audio = has_audio.then(|| {
            // SAFETY: `url` is a valid file URL; the player starts paused. The binding demands a
            // main-thread marker, but AVPlayer playback control is documented as thread-safe and
            // this source is driven from the playback worker thread, not the main thread.
            let marker = unsafe { MainThreadMarker::new_unchecked() };
            AudioPlayer(unsafe { AVPlayer::playerWithURL(&url, marker) })
        });
        Ok((
            Self {
                asset,
                track,
                reader,
                asset_reader,
                default_frame_duration_100ns,
                duration_100ns,
                audio,
            },
            metadata,
            VideoDecoderMode::Software,
        ))
    }

    pub(super) fn read_next(&mut self) -> Result<VideoReadEvent, MediaError> {
        // SAFETY: the reader was started by `start_reader` and is only used from `&mut self`.
        let Some(sample) = (unsafe { self.reader.copyNextSampleBuffer() }) else {
            return match unsafe { self.asset_reader.status() } {
                AVAssetReaderStatus::Failed => {
                    Err(MediaError::VideoSampleDecodeFailed { hresult: 0 })
                }
                _ => Ok(VideoReadEvent::EndOfStream),
            };
        };
        let pts = to_100ns(unsafe { sample.presentation_time_stamp() })
            .ok_or(MediaError::InvalidVideoTimestamp)?;
        let duration = to_100ns(unsafe { sample.duration() })
            .filter(|duration| *duration > 0)
            .unwrap_or(self.default_frame_duration_100ns);
        frame_from_sample(&sample, pts, duration)
    }

    pub(super) fn seek(&mut self, position_100ns: i64) -> Result<(), MediaError> {
        // AVAssetReader cannot seek: restart it over the remaining time range.
        let (asset_reader, reader) = start_reader(
            &self.asset,
            &self.track,
            position_100ns,
            self.duration_100ns,
        )
        .map_err(|_| MediaError::VideoSeekFailed { hresult: 0 })?;
        self.asset_reader = asset_reader;
        self.reader = reader;
        if let Some(player) = &self.audio {
            // SAFETY: `player` is a valid AVPlayer; the time is a valid CMTime.
            unsafe { player.0.seekToTime(from_100ns(position_100ns)) };
        }
        Ok(())
    }

    pub(super) fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    pub(super) fn audio_time_100ns(&self) -> Option<i64> {
        // SAFETY: `player` is a valid AVPlayer.
        to_100ns(unsafe { self.audio.as_ref()?.0.currentTime() })
    }

    pub(super) fn audio_volume(&self) -> Option<f64> {
        // SAFETY: `player` is a valid AVPlayer.
        Some(f64::from(unsafe { self.audio.as_ref()?.0.volume() }))
    }

    pub(super) fn audio_is_muted(&self) -> Option<bool> {
        // SAFETY: `player` is a valid AVPlayer.
        Some(unsafe { self.audio.as_ref()?.0.isMuted() })
    }

    /// Mirrors the Windows engine: audio is muted and paused unless playing at 100% speed.
    pub(super) fn configure_audio(&self, volume_percent: u8, muted: bool, speed_percent: u16, playing: bool) {
        let Some(player) = &self.audio else { return };
        // SAFETY: `player` is a valid AVPlayer.
        let player = &player.0;
        unsafe {
            player.setVolume(f32::from(volume_percent.min(100)) / 100.0);
            player.setMuted(muted || speed_percent != 100);
            if speed_percent == 100 && playing {
                player.play();
            } else {
                player.pause();
            }
        }
    }
}

fn start_reader(
    asset: &AVURLAsset,
    track: &AVAssetTrack,
    start_100ns: i64,
    duration_100ns: i64,
) -> Result<(Retained<AVAssetReader>, Retained<AVAssetReaderTrackOutput>), MediaError> {
    let open_failed = MediaError::VideoSourceOpenFailed { hresult: 0 };
    // SAFETY: `asset` is a valid asset.
    let asset_reader = unsafe { AVAssetReader::assetReaderWithAsset_error(asset) }
        .map_err(|_| open_failed)?;
    let key = NSString::from_str("PixelFormatType");
    let format = NSNumber::new_u32(kCVPixelFormatType_32BGRA);
    let settings: Retained<NSDictionary<NSString, AnyObject>> =
        NSDictionary::from_retained_objects(&[&*key], &[unsafe { Retained::cast_unchecked::<AnyObject>(format) }]);
    // SAFETY: `track` belongs to `asset` and the settings dictionary has the expected types.
    let output =
        unsafe { AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(track, Some(&settings)) };
    unsafe {
        if start_100ns > 0 {
            asset_reader.setTimeRange(CMTimeRange {
                start: from_100ns(start_100ns),
                duration: from_100ns((duration_100ns - start_100ns).max(1)),
            });
        }
        if !asset_reader.canAddOutput(&output) {
            return Err(open_failed);
        }
        asset_reader.addOutput(&output);
        if !asset_reader.startReading() {
            return Err(open_failed);
        }
    }
    Ok((asset_reader, output))
}

fn frame_from_sample(
    sample: &CMSampleBuffer,
    pts_100ns: i64,
    duration_100ns: i64,
) -> Result<VideoReadEvent, MediaError> {
    // SAFETY: `sample` is a valid sample buffer.
    let Some(buffer) = (unsafe { sample.image_buffer() }) else {
        return Ok(VideoReadEvent::StreamTick {
            timestamp_100ns: pts_100ns,
        });
    };
    let width = u32::try_from(CVPixelBufferGetWidth(&buffer))
        .map_err(|_| MediaError::InvalidVideoSample)?;
    let height = u32::try_from(CVPixelBufferGetHeight(&buffer))
        .map_err(|_| MediaError::InvalidVideoSample)?;
    let (stride, byte_len) = checked_pixel_layout(width, height)
        .map_err(|_| MediaError::InvalidVideoSample)?;
    let mut rgba8 = Vec::new();
    rgba8
        .try_reserve_exact(byte_len)
        .map_err(|_| MediaError::VideoFrameAllocationFailed)?;
    rgba8.resize(byte_len, 0);

    // SAFETY: the base address is locked for reading while rows are copied and unlocked after.
    unsafe {
        if CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return Err(MediaError::VideoSampleBufferAccess { hresult: 0 });
        }
        let base = CVPixelBufferGetBaseAddress(&buffer).cast::<u8>();
        let source_stride = CVPixelBufferGetBytesPerRow(&buffer);
        let copied = if base.is_null() || source_stride < width as usize * 4 {
            false
        } else {
            for (row, target) in rgba8.chunks_exact_mut(stride as usize).enumerate() {
                let source = slice::from_raw_parts(base.add(row * source_stride), width as usize * 4);
                bgra_to_rgba(source, target);
            }
            true
        };
        CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags::ReadOnly);
        if !copied {
            return Err(MediaError::VideoSampleBufferAccess { hresult: 0 });
        }
    }

    Ok(VideoReadEvent::Frame(DecodedVideoFrame {
        gpu_texture: None,
        width,
        height,
        stride,
        pixel_format: VideoPixelFormat::Rgba8,
        rgba8,
        pts_100ns,
        duration_100ns,
    }))
}

fn bgra_to_rgba(source: &[u8], target: &mut [u8]) {
    for (pixel, out) in source.chunks_exact(4).zip(target.chunks_exact_mut(4)) {
        out.copy_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
    }
}

#[cfg(test)]
mod tests {
    use super::bgra_to_rgba;

    #[test]
    fn swaps_blue_and_red_and_keeps_alpha() {
        let mut out = [0u8; 8];
        bgra_to_rgba(&[1, 2, 3, 4, 5, 6, 7, 8], &mut out);
        assert_eq!(out, [3, 2, 1, 4, 7, 6, 5, 8]);
    }
}

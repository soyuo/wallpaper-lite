//! Animated GIF frame source decoded through WIC.
//!
//! GIF frames are sub-rectangles that are composited onto a logical screen. This module replays
//! that composition so each emitted [`DecodedVideoFrame`] is a complete, full-canvas RGBA8 image
//! whose presentation time comes from the per-frame delays. The host then schedules these frames
//! exactly like decoded video frames.

use std::{os::windows::ffi::OsStrExt, path::Path, ptr};

use windows::{
    Win32::{
        Foundation::GENERIC_READ,
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICBitmapDecoder,
            IWICImagingFactory, IWICMetadataQueryReader, WICBitmapDitherTypeNone,
            WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
        },
        System::Com::{
            CLSCTX_INPROC_SERVER, CoCreateInstance,
            StructuredStorage::{PROPVARIANT, PropVariantClear, PropVariantToUInt32},
        },
    },
    core::{HRESULT, PCWSTR, w},
};

use crate::{
    DecodedVideoFrame, MediaError, VideoDecoderMode, VideoMetadata, VideoPixelFormat,
    VideoReadEvent, VideoStreamSelection, checked_pixel_layout, wic::ComApartment,
};

/// Upper bound on frames read per GIF so metadata collection and seeks stay bounded.
const MAX_GIF_FRAMES: u32 = 10_000;
/// GIF delays are in 10 ms units; this is the unit expressed in 100 ns ticks.
const TICKS_PER_CENTISECOND: i64 = 100_000;
/// Delays of 0 or 1 centisecond mean "as fast as possible" in practice; they are played at
/// 10 centiseconds, as browsers do, so such files do not run at an uncapped rate.
const FALLBACK_DELAY_CENTISECONDS: u32 = 10;
/// `WINCODEC_ERR_PROPERTYNOTFOUND`, which the `windows` crate does not export.
const WINCODEC_ERR_PROPERTYNOTFOUND: HRESULT = HRESULT(0x8898_2F40_u32 as i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disposal {
    /// Leave the frame in place.
    Keep,
    /// Clear the frame's rectangle to transparent before the next frame.
    ClearToBackground,
    /// Put back what the frame's rectangle held before the frame was drawn.
    RestorePrevious,
}

impl Disposal {
    fn from_code(code: u32) -> Self {
        match code {
            2 => Self::ClearToBackground,
            3 => Self::RestorePrevious,
            _ => Self::Keep,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Rect {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Copy)]
struct FrameTiming {
    rect: Rect,
    disposal: Disposal,
    start_100ns: i64,
    duration_100ns: i64,
}

/// Work to do on the canvas before the following frame is drawn.
enum PendingDisposal {
    Clear(Rect),
    Restore(Rect, Vec<u8>),
}

pub(super) struct GifSource {
    frames: Vec<FrameTiming>,
    canvas: Vec<u8>,
    canvas_width: u32,
    canvas_height: u32,
    pending_disposal: Option<PendingDisposal>,
    next_index: usize,
    ended: bool,
    decoder: IWICBitmapDecoder,
    factory: IWICImagingFactory,
    // Dropped last: WIC objects must be released before COM is uninitialized.
    _apartment: ComApartment,
}

fn hresult_error(error: windows::core::Error) -> i32 {
    error.code().0
}

/// Reads an unsigned integer property, returning `None` when the file does not carry it.
///
/// GIF stores the graphic-control and logical-screen blocks optionally, so an absent property
/// is normal data rather than a failure; every other error is reported.
fn query_u32(reader: &IWICMetadataQueryReader, name: PCWSTR) -> Result<Option<u32>, i32> {
    let mut value = PROPVARIANT::default();
    match unsafe { reader.GetMetadataByName(name, &mut value) } {
        Ok(()) => {}
        Err(error) if error.code() == WINCODEC_ERR_PROPERTYNOTFOUND => return Ok(None),
        Err(error) => return Err(hresult_error(error)),
    }
    let parsed = unsafe { PropVariantToUInt32(ptr::from_ref(&value)) };
    let _ = unsafe { PropVariantClear(&mut value) };
    parsed.map(Some).map_err(hresult_error)
}

impl GifSource {
    pub(super) fn open(path: &Path) -> Result<(Self, VideoMetadata, VideoDecoderMode), MediaError> {
        let apartment = ComApartment::initialize().map_err(|error| match error {
            MediaError::ComInitialization { hresult } => {
                MediaError::VideoComInitializationFailed { hresult }
            }
            other => other,
        })?;
        let factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(|error| MediaError::VideoSourceOpenFailed {
                    hresult: hresult_error(error),
                })?;
        let mut filename: Vec<u16> = path.as_os_str().encode_wide().collect();
        if filename.contains(&0) {
            return Err(MediaError::InvalidVideoPath);
        }
        filename.push(0);
        let decoder = unsafe {
            factory.CreateDecoderFromFilename(
                PCWSTR(filename.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
        }
        .map_err(|error| MediaError::VideoSourceOpenFailed {
            hresult: hresult_error(error),
        })?;

        let frame_count = unsafe { decoder.GetFrameCount() }.map_err(|error| {
            MediaError::VideoSourceOpenFailed {
                hresult: hresult_error(error),
            }
        })?;
        if frame_count == 0 || frame_count > MAX_GIF_FRAMES {
            return Err(MediaError::InvalidVideoMetadata);
        }

        let (canvas_width, canvas_height) = logical_screen_size(&decoder)?;
        let (_, canvas_len) = checked_pixel_layout(canvas_width, canvas_height)
            .map_err(|_| MediaError::InvalidVideoMetadata)?;
        let mut canvas = Vec::new();
        canvas
            .try_reserve_exact(canvas_len)
            .map_err(|_| MediaError::VideoFrameAllocationFailed)?;
        canvas.resize(canvas_len, 0);

        let mut frames = Vec::with_capacity(frame_count as usize);
        let mut start_100ns = 0i64;
        for index in 0..frame_count {
            let timing = read_frame_timing(&decoder, index, start_100ns)?;
            start_100ns = timing.start_100ns + timing.duration_100ns;
            frames.push(timing);
        }
        let duration_100ns = start_100ns;

        let metadata = VideoMetadata {
            width: canvas_width,
            height: canvas_height,
            frame_rate_numerator: frame_count
                .checked_mul(1000)
                .ok_or(MediaError::InvalidVideoMetadata)?,
            frame_rate_denominator: u32::try_from(duration_100ns / 10_000)
                .ok()
                .filter(|milliseconds| *milliseconds > 0)
                .ok_or(MediaError::InvalidVideoMetadata)?,
            duration_100ns,
            selected_stream: VideoStreamSelection::FirstVideo,
        };
        Ok((
            Self {
                frames,
                canvas,
                canvas_width,
                canvas_height,
                pending_disposal: None,
                next_index: 0,
                ended: false,
                decoder,
                factory,
                _apartment: apartment,
            },
            metadata,
            VideoDecoderMode::Software,
        ))
    }

    pub(super) fn read_next(&mut self) -> Result<VideoReadEvent, MediaError> {
        if self.ended || self.next_index >= self.frames.len() {
            self.ended = true;
            return Ok(VideoReadEvent::EndOfStream);
        }
        let index = self.next_index;
        self.draw_frame(index)?;
        self.next_index += 1;
        let timing = self.frames[index];
        let rgba8 = self.canvas.clone();
        Ok(VideoReadEvent::Frame(DecodedVideoFrame {
            gpu_texture: None,
            width: self.canvas_width,
            height: self.canvas_height,
            stride: self.canvas_width * 4,
            pixel_format: VideoPixelFormat::Rgba8,
            rgba8,
            pts_100ns: timing.start_100ns,
            duration_100ns: timing.duration_100ns,
        }))
    }

    /// Positions the source so the next read returns the frame shown at `position_100ns`.
    ///
    /// Disposal makes a frame depend on the ones before it, so the canvas is rebuilt from the
    /// first frame up to the target.
    pub(super) fn seek(&mut self, position_100ns: i64) -> Result<(), MediaError> {
        let target = self
            .frames
            .iter()
            .position(|frame| position_100ns < frame.start_100ns + frame.duration_100ns)
            .unwrap_or(self.frames.len() - 1);
        self.canvas.fill(0);
        self.pending_disposal = None;
        for index in 0..target {
            self.draw_frame(index)?;
        }
        self.next_index = target;
        self.ended = false;
        Ok(())
    }

    /// Applies the previous frame's disposal, then composites frame `index` onto the canvas.
    fn draw_frame(&mut self, index: usize) -> Result<(), MediaError> {
        match self.pending_disposal.take() {
            Some(PendingDisposal::Clear(rect)) => {
                self.for_each_row(rect, |canvas_row, _| canvas_row.fill(0));
            }
            Some(PendingDisposal::Restore(rect, saved)) => {
                self.for_each_row(rect, |canvas_row, row_index| {
                    let row_bytes = canvas_row.len();
                    canvas_row.copy_from_slice(&saved[row_index * row_bytes..][..row_bytes]);
                });
            }
            None => {}
        }

        let timing = self.frames[index];
        if timing.disposal == Disposal::RestorePrevious {
            let mut saved = Vec::new();
            self.for_each_row(timing.rect, |canvas_row, _| {
                saved.extend_from_slice(canvas_row)
            });
            self.pending_disposal = Some(PendingDisposal::Restore(timing.rect, saved));
        } else if timing.disposal == Disposal::ClearToBackground {
            self.pending_disposal = Some(PendingDisposal::Clear(timing.rect));
        }

        let pixels = self.decode_frame_pixels(index, timing.rect)?;
        let canvas_width = self.canvas_width as usize;
        let rect = self.clipped(timing.rect);
        for row in 0..rect.height as usize {
            let source_start = row * timing.rect.width as usize * 4;
            let destination_start =
                ((rect.top as usize + row) * canvas_width + rect.left as usize) * 4;
            for column in 0..rect.width as usize {
                let source = &pixels[source_start + column * 4..][..4];
                // GIF transparency is binary: a transparent pixel keeps what is already there.
                if source[3] != 0 {
                    self.canvas[destination_start + column * 4..][..4].copy_from_slice(source);
                }
            }
        }
        Ok(())
    }

    fn clipped(&self, rect: Rect) -> Rect {
        let left = rect.left.min(self.canvas_width);
        let top = rect.top.min(self.canvas_height);
        Rect {
            left,
            top,
            width: rect.width.min(self.canvas_width - left),
            height: rect.height.min(self.canvas_height - top),
        }
    }

    /// Calls `visit` with each canvas row of `rect` (clipped to the canvas) and its row number.
    fn for_each_row(&mut self, rect: Rect, mut visit: impl FnMut(&mut [u8], usize)) {
        let rect = self.clipped(rect);
        let canvas_width = self.canvas_width as usize;
        for row in 0..rect.height as usize {
            let start = ((rect.top as usize + row) * canvas_width + rect.left as usize) * 4;
            visit(&mut self.canvas[start..][..rect.width as usize * 4], row);
        }
    }

    fn decode_frame_pixels(&self, index: usize, rect: Rect) -> Result<Vec<u8>, MediaError> {
        let frame = unsafe { self.decoder.GetFrame(index as u32) }.map_err(|error| {
            MediaError::VideoSampleDecodeFailed {
                hresult: hresult_error(error),
            }
        })?;
        let converter = unsafe { self.factory.CreateFormatConverter() }.map_err(|error| {
            MediaError::VideoSampleDecodeFailed {
                hresult: hresult_error(error),
            }
        })?;
        unsafe {
            converter.Initialize(
                &frame,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
        }
        .map_err(|error| MediaError::VideoSampleDecodeFailed {
            hresult: hresult_error(error),
        })?;
        let stride = rect.width * 4;
        let byte_len = (stride as usize)
            .checked_mul(rect.height as usize)
            .ok_or(MediaError::VideoFrameAllocationFailed)?;
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(byte_len)
            .map_err(|_| MediaError::VideoFrameAllocationFailed)?;
        pixels.resize(byte_len, 0);
        unsafe { converter.CopyPixels(ptr::null(), stride, &mut pixels) }.map_err(|error| {
            MediaError::VideoSampleDecodeFailed {
                hresult: hresult_error(error),
            }
        })?;
        Ok(pixels)
    }
}

fn logical_screen_size(decoder: &IWICBitmapDecoder) -> Result<(u32, u32), MediaError> {
    let first_frame =
        unsafe { decoder.GetFrame(0) }.map_err(|error| MediaError::VideoSourceOpenFailed {
            hresult: hresult_error(error),
        })?;
    let (mut frame_width, mut frame_height) = (0, 0);
    unsafe { first_frame.GetSize(&mut frame_width, &mut frame_height) }.map_err(|error| {
        MediaError::VideoSourceOpenFailed {
            hresult: hresult_error(error),
        }
    })?;
    let reader = unsafe { decoder.GetMetadataQueryReader() }.map_err(|error| {
        MediaError::VideoMetadataUnavailable {
            hresult: hresult_error(error),
        }
    })?;
    let width = query_u32(&reader, w!("/logscrdesc/Width"))
        .map_err(|hresult| MediaError::VideoMetadataUnavailable { hresult })?;
    let height = query_u32(&reader, w!("/logscrdesc/Height"))
        .map_err(|hresult| MediaError::VideoMetadataUnavailable { hresult })?;
    // A GIF without a logical screen descriptor is sized by its first frame.
    Ok((
        width.filter(|value| *value > 0).unwrap_or(frame_width),
        height.filter(|value| *value > 0).unwrap_or(frame_height),
    ))
}

fn read_frame_timing(
    decoder: &IWICBitmapDecoder,
    index: u32,
    start_100ns: i64,
) -> Result<FrameTiming, MediaError> {
    let frame =
        unsafe { decoder.GetFrame(index) }.map_err(|error| MediaError::VideoSourceOpenFailed {
            hresult: hresult_error(error),
        })?;
    let (mut width, mut height) = (0, 0);
    unsafe { frame.GetSize(&mut width, &mut height) }.map_err(|error| {
        MediaError::VideoSourceOpenFailed {
            hresult: hresult_error(error),
        }
    })?;
    checked_pixel_layout(width, height).map_err(|_| MediaError::InvalidVideoMetadata)?;
    let reader = unsafe { frame.GetMetadataQueryReader() }.map_err(|error| {
        MediaError::VideoMetadataUnavailable {
            hresult: hresult_error(error),
        }
    })?;
    let query = |name| {
        query_u32(&reader, name).map_err(|hresult| MediaError::VideoMetadataUnavailable { hresult })
    };
    let left = query(w!("/imgdesc/Left"))?.unwrap_or(0);
    let top = query(w!("/imgdesc/Top"))?.unwrap_or(0);
    let disposal = Disposal::from_code(query(w!("/grctlext/Disposal"))?.unwrap_or(0));
    let delay = match query(w!("/grctlext/Delay"))?.unwrap_or(0) {
        0 | 1 => FALLBACK_DELAY_CENTISECONDS,
        delay => delay,
    };
    Ok(FrameTiming {
        rect: Rect {
            left,
            top,
            width,
            height,
        },
        disposal,
        start_100ns,
        duration_100ns: i64::from(delay) * TICKS_PER_CENTISECOND,
    })
}

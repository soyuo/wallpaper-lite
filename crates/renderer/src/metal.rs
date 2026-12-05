//! Metal still-image presenter for macOS.
//!
//! Placement and transform math comes from the shared `placement` module, so the output uses the
//! same rules as the Direct3D 11 presenter and the editor preview. Rendering targets an offscreen
//! texture; presenting to a window layer is a separate step. Colour adjustments are not applied.

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSString, ns_string};
use objc2_metal::{
    MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLLoadAction, MTLOrigin, MTLPixelFormat,
    MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLSize, MTLStorageMode, MTLStoreAction,
    MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use wallpaper_media::DecodedImage;

use crate::{
    ImageTransform, PlacementDimensions, PlacementMode, RendererError,
    calculate_transformed_image_placement,
};

const SHADER: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct Vertex { float2 position; float2 uv; };
struct VertexOut { float4 position [[position]]; float2 uv; };

vertex VertexOut vs_main(uint id [[vertex_id]], constant Vertex *vertices [[buffer(0)]]) {
    VertexOut out;
    out.position = float4(vertices[id].position, 0.0, 1.0);
    out.uv = vertices[id].uv;
    return out;
}

fragment float4 fs_main(VertexOut in [[stage_in]], texture2d<float> image [[texture(0)]]) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    return image.sample(s, in.uv);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    position: [f32; 2],
    uv: [f32; 2],
}

pub struct MetalImagePresenter {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    target: Retained<ProtocolObject<dyn MTLTexture>>,
    output: PlacementDimensions,
    image: Option<(
        Retained<ProtocolObject<dyn MTLTexture>>,
        PlacementDimensions,
    )>,
}

fn texture(
    device: &ProtocolObject<dyn MTLDevice>,
    width: u32,
    height: u32,
    usage: MTLTextureUsage,
) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, RendererError> {
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::RGBA8Unorm,
            width as usize,
            height as usize,
            false,
        )
    };
    descriptor.setUsage(usage);
    descriptor.setStorageMode(MTLStorageMode::Shared);
    device
        .newTextureWithDescriptor(&descriptor)
        .ok_or(RendererError::ImageTextureCreation { hresult: 0 })
}

fn region(width: u32, height: u32) -> MTLRegion {
    MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width: width as usize,
            height: height as usize,
            depth: 1,
        },
    }
}

impl MetalImagePresenter {
    /// Creates a presenter that renders `width` x `height` output pixels on the system GPU.
    pub fn new(width: u32, height: u32) -> Result<Self, RendererError> {
        let output = PlacementDimensions::new(width, height)?;
        let device =
            MTLCreateSystemDefaultDevice().ok_or(RendererError::DeviceCreation { hresult: 0 })?;
        let queue = device
            .newCommandQueue()
            .ok_or(RendererError::DeviceCreation { hresult: 0 })?;
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADER), None)
            .map_err(|_| RendererError::ShaderCompilation { hresult: 0 })?;
        let vertex = library
            .newFunctionWithName(ns_string!("vs_main"))
            .ok_or(RendererError::ShaderCreation { hresult: 0 })?;
        let fragment = library
            .newFunctionWithName(ns_string!("fs_main"))
            .ok_or(RendererError::ShaderCreation { hresult: 0 })?;
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setVertexFunction(Some(&vertex));
        descriptor.setFragmentFunction(Some(&fragment));
        unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
            .setPixelFormat(MTLPixelFormat::RGBA8Unorm);
        let pipeline = device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|_| RendererError::ShaderCreation { hresult: 0 })?;
        let target = texture(
            &device,
            width,
            height,
            MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead,
        )?;
        Ok(Self {
            device,
            queue,
            pipeline,
            target,
            output,
            image: None,
        })
    }

    /// Uploads straight-alpha RGBA8 pixels as the source image.
    pub fn set_image(&mut self, image: &DecodedImage) -> Result<(), RendererError> {
        let dimensions = PlacementDimensions::new(image.width(), image.height())?;
        let source = texture(
            &self.device,
            image.width(),
            image.height(),
            MTLTextureUsage::ShaderRead,
        )?;
        let pixels = NonNull::new(image.rgba8().as_ptr().cast_mut().cast::<c_void>())
            .ok_or(RendererError::ImageTextureCreation { hresult: 0 })?;
        unsafe {
            source.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region(image.width(), image.height()),
                0,
                pixels,
                image.stride() as usize,
            );
        }
        self.image = Some((source, dimensions));
        Ok(())
    }

    /// Draws the image with the given placement and transform, then reads the output back as
    /// straight RGBA8 rows with a stride of `width * 4`.
    pub fn render(
        &self,
        mode: PlacementMode,
        transform: ImageTransform,
    ) -> Result<Vec<u8>, RendererError> {
        let (source, source_size) = self
            .image
            .as_ref()
            .ok_or(RendererError::ImageTextureCreation { hresult: 0 })?;
        let placement =
            calculate_transformed_image_placement(*source_size, self.output, mode, transform)?;
        let vertices = quad_vertices(&placement);

        let pass = MTLRenderPassDescriptor::new();
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(&self.target));
        attachment.setLoadAction(MTLLoadAction::Clear);
        attachment.setStoreAction(MTLStoreAction::Store);
        attachment.setClearColor(MTLClearColor {
            red: 0.0,
            green: 0.0,
            blue: 0.0,
            alpha: 1.0,
        });

        let buffer = self
            .queue
            .commandBuffer()
            .ok_or(RendererError::Present { hresult: 0 })?;
        let encoder = buffer
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or(RendererError::Present { hresult: 0 })?;
        encoder.setRenderPipelineState(&self.pipeline);
        unsafe {
            encoder.setVertexBytes_length_atIndex(
                NonNull::from(&vertices).cast::<c_void>(),
                std::mem::size_of_val(&vertices),
                0,
            );
            encoder.setFragmentTexture_atIndex(Some(source), 0);
            encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 6);
        }
        encoder.endEncoding();
        buffer.commit();
        buffer.waitUntilCompleted();

        let (width, height) = (self.output.width(), self.output.height());
        let mut rgba8 = vec![0u8; width as usize * height as usize * 4];
        unsafe {
            self.target.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::from(rgba8.as_mut_slice()).cast::<c_void>(),
                width as usize * 4,
                region(width, height),
                0,
            );
        }
        Ok(rgba8)
    }
}

/// Mirrors the Direct3D vertex shader: bilinear interpolation across the destination corners
/// (top-left, top-right, bottom-right, bottom-left) and the source UV rectangle.
fn quad_vertices(placement: &crate::ImagePlacement) -> [Vertex; 6] {
    let corners = placement.destination_corners();
    let uv = placement.source_uv();
    let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let vertex = |x: f32, y: f32| {
        let top = (
            lerp(corners[0].x(), corners[1].x(), x),
            lerp(corners[0].y(), corners[1].y(), x),
        );
        let bottom = (
            lerp(corners[3].x(), corners[2].x(), x),
            lerp(corners[3].y(), corners[2].y(), x),
        );
        let px = lerp(top.0, bottom.0, y);
        let py = lerp(top.1, bottom.1, y);
        Vertex {
            position: [px * 2.0 - 1.0, 1.0 - py * 2.0],
            uv: [
                lerp(uv.left(), uv.right(), x),
                lerp(uv.top(), uv.bottom(), y),
            ],
        }
    };
    [
        vertex(0.0, 0.0),
        vertex(1.0, 0.0),
        vertex(1.0, 1.0),
        vertex(0.0, 0.0),
        vertex(1.0, 1.0),
        vertex(0.0, 1.0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PlacementDimensions, calculate_image_placement};

    #[test]
    fn fill_quad_covers_the_whole_clip_space_with_the_full_texture() {
        let source = PlacementDimensions::new(4, 2).unwrap();
        let output = PlacementDimensions::new(8, 4).unwrap();
        let placement = calculate_image_placement(source, output, PlacementMode::Stretch);
        let vertices = quad_vertices(&placement);

        assert_eq!(vertices[0].position, [-1.0, 1.0]);
        assert_eq!(vertices[2].position, [1.0, -1.0]);
        assert_eq!(vertices[0].uv, [0.0, 0.0]);
        assert_eq!(vertices[2].uv, [1.0, 1.0]);
    }
}

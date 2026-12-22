//! Metal behind [`VideoRenderer`]. It has a device queue of its own and never
//! touches gpui's.
#![allow(unsafe_code)] // Metal calls are isolated in this adapter.
use super::{Picture, Shape, VideoSize};
use crate::error::UiError;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture, CVPixelBuffer,
};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlendFactor, MTLBlitCommandEncoder, MTLBuffer, MTLClearColor, MTLCommandBuffer,
    MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue, MTLCreateSystemDefaultDevice,
    MTLDevice, MTLLibrary, MTLLoadAction, MTLOrigin, MTLPixelFormat, MTLPrimitiveType,
    MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLResourceOptions, MTLSize, MTLStorageMode, MTLStoreAction,
    MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::time::Duration;

const FORMAT: MTLPixelFormat = MTLPixelFormat::BGRA8Unorm;

/// Draws pictures on the graphics processor. Works on any thread.
pub struct VideoRenderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    target: Retained<ProtocolObject<dyn MTLTexture>>,
    /// Lets the graphics processor draw where the video encoder reads.
    textures: CFRetained<CVMetalTextureCache>,
    size: VideoSize,
}

fn failed(what: &str) -> UiError {
    UiError::Video(format!("could not create the {what}"))
}

impl VideoRenderer {
    /// Prepares the graphics processor for pictures of `size`.
    pub fn new(size: VideoSize) -> Result<Self, UiError> {
        autoreleasepool(|_| {
            let device = MTLCreateSystemDefaultDevice()
                .ok_or_else(|| UiError::Video("no graphics processor found".into()))?;
            let queue = device.newCommandQueue().ok_or_else(|| failed("queue"))?;
            let pipeline = pipeline(&device)?;
            let target = target(&device, size)?;
            let textures = textures(&device)?;
            Ok(Self {
                textures,
                device,
                queue,
                pipeline,
                target,
                size,
            })
        })
    }

    /// Draws one picture and waits for it. Returns the time that the graphics
    /// processor took.
    pub fn draw(&mut self, picture: &Picture) -> Result<Duration, UiError> {
        autoreleasepool(|_| self.draw_into(picture, &self.target))
    }

    /// Draws one picture straight into the memory of a video frame.
    pub(crate) fn draw_frame(
        &mut self,
        picture: &Picture,
        frame: &CVPixelBuffer,
    ) -> Result<(), UiError> {
        let (width, height) = self.size.pixels();
        let mut texture: *mut CVMetalTexture = std::ptr::null_mut();
        // SAFETY: The cache checks that the frame has one BGRA plane of this
        // size, and hands over its reference on success.
        let texture = unsafe {
            CVMetalTextureCache::create_texture_from_image(
                None,
                &self.textures,
                frame,
                None,
                FORMAT,
                width,
                height,
                0,
                NonNull::from(&mut texture),
            );
            NonNull::new(texture).map(|texture| CFRetained::from_raw(texture))
        }
        .ok_or_else(|| failed("video frame"))?;
        let target = CVMetalTextureGetTexture(&texture).ok_or_else(|| failed("video frame"))?;
        // `texture` keeps the memory until the drawing is done.
        self.draw_into(picture, &target).map(|_| ())
    }

    fn draw_into(
        &self,
        picture: &Picture,
        target: &ProtocolObject<dyn MTLTexture>,
    ) -> Result<Duration, UiError> {
        if picture.size != self.size {
            return Err(UiError::Video("the picture has another size".into()));
        }
        let commands = self.commands()?;
        self.encode(picture, target, &commands)?;
        finish(&commands)?;
        let seconds = commands.GPUEndTime() - commands.GPUStartTime();
        Ok(Duration::try_from_secs_f64(seconds).unwrap_or_default())
    }

    /// The last picture, row by row from the top. Four bytes per pixel: blue,
    /// green, red, alpha.
    pub fn read(&self) -> Result<Vec<u8>, UiError> {
        let (width, height) = self.size.pixels();
        let (row, length) = (width * 4, width * height * 4);
        autoreleasepool(|_| {
            let copy = self
                .device
                .newBufferWithLength_options(length, MTLResourceOptions::StorageModeShared)
                .ok_or_else(|| failed("copy"))?;
            let commands = self.commands()?;
            let blit = commands
                .blitCommandEncoder()
                .ok_or_else(|| failed("copy"))?;
            // SAFETY: The buffer holds every row of the texture's only level.
            unsafe {
                blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                    &self.target,
                    0,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                    MTLSize { width, height, depth: 1 },
                    &copy,
                    0,
                    row,
                    length,
                );
            }
            blit.endEncoding();
            finish(&commands)?;
            // SAFETY: The copy has finished and nothing else writes to it.
            let bytes =
                unsafe { std::slice::from_raw_parts(copy.contents().cast().as_ptr(), length) };
            Ok(bytes.to_vec())
        })
    }

    fn commands(&self) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>, UiError> {
        self.queue
            .commandBuffer()
            .ok_or_else(|| failed("command buffer"))
    }

    fn encode(
        &self,
        picture: &Picture,
        target: &ProtocolObject<dyn MTLTexture>,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Result<(), UiError> {
        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: The first attachment always exists.
        let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        color.setTexture(Some(target));
        color.setLoadAction(MTLLoadAction::Clear);
        color.setClearColor(MTLClearColor {
            red: 0.,
            green: 0.,
            blue: 0.,
            alpha: 1.,
        });
        color.setStoreAction(MTLStoreAction::Store);
        let encoder = commands
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or_else(|| failed("render pass"))?;
        let drawn = self.encode_shapes(&picture.shapes, &picture.ink, &encoder);
        encoder.endEncoding();
        drawn
    }

    fn encode_shapes(
        &self,
        shapes: &[Shape],
        ink: &[u8],
        encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    ) -> Result<(), UiError> {
        if shapes.is_empty() {
            return Ok(());
        }
        // The shader needs a buffer even without any text.
        let ink = if ink.is_empty() { &[0][..] } else { ink };
        // SAFETY: Metal copies the shapes, which are plain numbers laid out as
        // the shader declares them, and the bytes of the texts.
        let (buffer, ink) = unsafe {
            let copy = |bytes, length| {
                self.device.newBufferWithBytes_length_options(
                    bytes,
                    length,
                    MTLResourceOptions::StorageModeShared,
                )
            };
            (
                copy(NonNull::from(shapes).cast::<c_void>(), size_of_val(shapes)),
                copy(NonNull::from(ink).cast::<c_void>(), ink.len()),
            )
        };
        let buffer = buffer.ok_or_else(|| failed("shapes"))?;
        let ink = ink.ok_or_else(|| failed("texts"))?;
        let (width, height) = self.size.pixels();
        let size = [width as f32, height as f32];
        encoder.setRenderPipelineState(&self.pipeline);
        // SAFETY: Both stages read `shapes.len()` shapes and one size. The
        // coverage of every text lies within `ink`.
        unsafe {
            encoder.setVertexBuffer_offset_atIndex(Some(&buffer), 0, 0);
            encoder.setFragmentBuffer_offset_atIndex(Some(&buffer), 0, 0);
            encoder.setFragmentBuffer_offset_atIndex(Some(&ink), 0, 1);
            encoder.setVertexBytes_length_atIndex(
                NonNull::from(&size).cast::<c_void>(),
                size_of_val(&size),
                1,
            );
            encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                shapes.len(),
            );
        }
        Ok(())
    }
}

fn finish(commands: &ProtocolObject<dyn MTLCommandBuffer>) -> Result<(), UiError> {
    commands.commit();
    commands.waitUntilCompleted();
    if commands.status() == MTLCommandBufferStatus::Completed {
        return Ok(());
    }
    Err(UiError::Video(commands.error().map_or_else(
        || "the graphics processor stopped".into(),
        |error| error.localizedDescription().to_string(),
    )))
}

fn pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, UiError> {
    let source = NSString::from_str(include_str!("shapes.metal"));
    let library = device
        .newLibraryWithSource_options_error(&source, None)
        .map_err(|error| UiError::Video(error.localizedDescription().to_string()))?;
    let function = |name| {
        library
            .newFunctionWithName(&NSString::from_str(name))
            .ok_or_else(|| failed("shader"))
    };
    let descriptor = MTLRenderPipelineDescriptor::new();
    descriptor.setVertexFunction(Some(&*function("shape_vertex")?));
    descriptor.setFragmentFunction(Some(&*function("shape_fragment")?));
    // SAFETY: The first attachment always exists.
    let color = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    color.setPixelFormat(FORMAT);
    color.setBlendingEnabled(true);
    color.setSourceRGBBlendFactor(MTLBlendFactor::SourceAlpha);
    color.setSourceAlphaBlendFactor(MTLBlendFactor::One);
    color.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    color.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    device
        .newRenderPipelineStateWithDescriptor_error(&descriptor)
        .map_err(|error| UiError::Video(error.localizedDescription().to_string()))
}

fn target(
    device: &ProtocolObject<dyn MTLDevice>,
    size: VideoSize,
) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, UiError> {
    let (width, height) = size.pixels();
    let descriptor = MTLTextureDescriptor::new();
    // SAFETY: Every Metal device supports 2D textures of these sizes.
    unsafe {
        descriptor.setWidth(width);
        descriptor.setHeight(height);
    }
    descriptor.setPixelFormat(FORMAT);
    descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
    descriptor.setStorageMode(MTLStorageMode::Private);
    device
        .newTextureWithDescriptor(&descriptor)
        .ok_or_else(|| failed("picture"))
}

fn textures(
    device: &ProtocolObject<dyn MTLDevice>,
) -> Result<CFRetained<CVMetalTextureCache>, UiError> {
    let mut cache: *mut CVMetalTextureCache = std::ptr::null_mut();
    // SAFETY: On success the new cache comes with its reference.
    unsafe {
        CVMetalTextureCache::create(None, None, device, None, NonNull::from(&mut cache));
        NonNull::new(cache).map(|cache| CFRetained::from_raw(cache))
    }
    .ok_or_else(|| failed("video memory"))
}

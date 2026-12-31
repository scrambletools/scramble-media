//! A Mac's decoded pictures as Metal textures over the decoder's own buffers, so nothing is copied.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;

use iced::wgpu;
use iced::wgpu::hal::api::Metal;
use metal::foreign_types::{ForeignType, ForeignTypeRef};
use scramble_media::frame::VideoFrame;

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVMetalTextureCacheCreate(
        allocator: *const c_void,
        cache_attributes: *const c_void,
        metal_device: *mut c_void,
        texture_attributes: *const c_void,
        cache_out: *mut *mut c_void,
    ) -> i32;
    fn CVMetalTextureCacheCreateTextureFromImage(
        allocator: *const c_void,
        texture_cache: *mut c_void,
        source_image: *mut c_void,
        texture_attributes: *const c_void,
        pixel_format: usize,
        width: usize,
        height: usize,
        plane_index: usize,
        texture_out: *mut *mut c_void,
    ) -> i32;
    fn CVMetalTextureGetTexture(image: *mut c_void) -> *mut c_void;
    fn CVMetalTextureCacheFlush(texture_cache: *mut c_void, options: u64);
    fn CVPixelBufferGetWidthOfPlane(pixel_buffer: *mut c_void, plane_index: usize) -> usize;
    fn CVPixelBufferGetHeightOfPlane(pixel_buffer: *mut c_void, plane_index: usize) -> usize;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: *const c_void);
}

pub(crate) const KEPT: usize = 3;

pub(crate) struct Cache(NonNull<c_void>);

unsafe impl Send for Cache {}
unsafe impl Sync for Cache {}

impl Cache {
    pub(crate) fn new(device: &wgpu::Device) -> Option<Self> {
        unsafe {
            let hal = device.as_hal::<Metal>()?;
            let metal_device = hal.raw_device().lock();
            let mut cache = ptr::null_mut();
            let status = CVMetalTextureCacheCreate(
                ptr::null(),
                ptr::null(),
                metal_device.as_ptr().cast(),
                ptr::null(),
                &mut cache,
            );
            let cache = NonNull::new(cache).filter(|_| status == 0).map(Self);
            if cache.is_none() {
                eprintln!(
                    "scramble-media: no Metal texture cache ({status}): pictures upload as elsewhere"
                );
            }
            cache
        }
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0.as_ptr()) };
    }
}

struct CoreVideoTexture(NonNull<c_void>);

unsafe impl Send for CoreVideoTexture {}
unsafe impl Sync for CoreVideoTexture {}

impl Drop for CoreVideoTexture {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0.as_ptr()) };
    }
}

pub(crate) struct Kept {
    _frame: Arc<VideoFrame>,
    _textures: Vec<CoreVideoTexture>,
}

pub(crate) type Plane = (wgpu::Texture, (u32, u32), wgpu::TextureFormat);

pub(crate) fn import(
    device: &wgpu::Device,
    cache: &Cache,
    frame: &Arc<VideoFrame>,
    formats: &[wgpu::TextureFormat],
) -> Option<(Vec<Plane>, Kept)> {
    let image = frame.surface()?;
    let mut planes = Vec::with_capacity(formats.len());
    let mut kept = Vec::with_capacity(formats.len());
    for (plane, format) in formats.iter().enumerate() {
        let pixel = match format {
            wgpu::TextureFormat::R8Unorm => metal::MTLPixelFormat::R8Unorm,
            wgpu::TextureFormat::Rg8Unorm => metal::MTLPixelFormat::RG8Unorm,
            wgpu::TextureFormat::Rgba8Unorm => metal::MTLPixelFormat::RGBA8Unorm,
            _ => return None,
        };
        unsafe {
            let width = CVPixelBufferGetWidthOfPlane(image.as_ptr(), plane);
            let height = CVPixelBufferGetHeightOfPlane(image.as_ptr(), plane);
            let mut made = ptr::null_mut();
            let status = CVMetalTextureCacheCreateTextureFromImage(
                ptr::null(),
                cache.0.as_ptr(),
                image.as_ptr(),
                ptr::null(),
                pixel as usize,
                width,
                height,
                plane,
                &mut made,
            );
            let made = CoreVideoTexture(NonNull::new(made).filter(|_| status == 0)?);
            let raw = NonNull::new(CVMetalTextureGetTexture(made.0.as_ptr()))?;
            let texture = metal::TextureRef::from_ptr(raw.as_ptr().cast()).to_owned();
            let size = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
            let hal = wgpu::hal::metal::Device::texture_from_raw(
                texture,
                *format,
                metal::MTLTextureType::D2,
                1,
                1,
                wgpu::hal::CopyExtent {
                    width: size.0,
                    height: size.1,
                    depth: 1,
                },
            );
            let texture = device.create_texture_from_hal::<Metal>(
                hal,
                &wgpu::TextureDescriptor {
                    label: Some("scramble-media video plane, the decoder's"),
                    size: wgpu::Extent3d {
                        width: size.0,
                        height: size.1,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: *format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                },
            );
            planes.push((texture, size, *format));
            kept.push(made);
        }
    }
    unsafe { CVMetalTextureCacheFlush(cache.0.as_ptr(), 0) };
    Some((
        planes,
        Kept {
            _frame: frame.clone(),
            _textures: kept,
        },
    ))
}

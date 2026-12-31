use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use iced::advanced::graphics::Viewport;
use iced::wgpu;
use iced::widget::shader;
use iced::{Rectangle, Size};
use scramble_media::frame::{Layout, Matrix, Transfer};
use scramble_media::{SubtitlePicture, Transform, VideoFrame};

#[cfg(target_vendor = "apple")]
use crate::metal;
use crate::screen::Placed;

#[derive(Debug)]
pub struct Primitive {
    pub id: u64,
    pub frame: Option<Arc<VideoFrame>>,
    pub subtitle: Option<Arc<SubtitlePicture>>,
    pub transform: Transform,
    pub placed: Placed,
}

const UNIFORMS: usize = 144;

fn uniforms(
    frame: &VideoFrame,
    transform: Transform,
    placed: Placed,
    widget: Size,
    srgb_target: bool,
    subtitle: Option<&SubtitlePicture>,
) -> [u8; UNIFORMS] {
    let colors = frame.colors;
    let (kr, kb) = match colors.matrix {
        Matrix::Bt601 => (0.299, 0.114),
        Matrix::Bt709 => (0.2126, 0.0722),
        Matrix::Bt2020 => (0.2627, 0.0593),
    };
    let kg = 1.0 - kr - kb;
    let rows = [
        [1.0, 0.0, 2.0 - 2.0 * kr],
        [
            1.0,
            -2.0 * kb * (1.0 - kb) / kg,
            -2.0 * kr * (1.0 - kr) / kg,
        ],
        [1.0, 2.0 - 2.0 * kb, 0.0],
    ];
    let largest = ((1u64 << colors.bits) - 1) as f32;
    let step = (1u64 << colors.bits.saturating_sub(8)) as f32;
    let (luma_offset, luma_scale, chroma_offset, chroma_scale) = if colors.full_range {
        (0.0, 1.0, (largest + 1.0) / 2.0 / largest, 1.0)
    } else {
        (
            16.0 * step / largest,
            largest / (219.0 * step),
            128.0 * step / largest,
            largest / (224.0 * step),
        )
    };
    let (layout, wide) = match frame.layout {
        Layout::Planar8 => (0, 0),
        Layout::Planar16 => (0, 1),
        Layout::SemiPlanar8 => (1, 0),
        Layout::SemiPlanar16 => (1, 1),
        Layout::Rgba => (2, 0),
    };
    let transfer = match colors.transfer {
        Transfer::Standard => 0,
        Transfer::Pq => 1,
        Transfer::Hlg => 2,
    };
    let mut words = [0u32; UNIFORMS / 4];
    for (row, values) in rows.iter().enumerate() {
        for (column, value) in values.iter().enumerate() {
            words[row * 4 + column] = (*value as f32).to_bits();
        }
    }
    words[12] = placed.size.0.to_bits();
    words[13] = placed.size.1.to_bits();
    words[14] = f32::to_bits(luma_offset);
    words[15] = f32::to_bits(luma_scale);
    words[16] = f32::to_bits(chroma_offset);
    words[17] = f32::to_bits(chroma_scale);
    words[18] = if frame.layout == Layout::Rgba {
        (1.0f32 / 255.0).to_bits()
    } else {
        colors.scale.to_bits()
    };
    let shown = transform.after_turns(frame.quarter_turns);
    words[19] = u32::from(shown.turns);
    words[20] = layout;
    words[21] = wide;
    words[22] = transfer;
    words[23] = u32::from(colors.wide_gamut);
    words[24] = u32::from(srgb_target);
    words[26] = u32::from(shown.mirrored);
    if let Some(subtitle) = subtitle.filter(|subtitle| {
        subtitle.canvas.0 > 0 && subtitle.canvas.1 > 0 && subtitle.width > 0 && subtitle.height > 0
    }) {
        let (width, height) = (subtitle.canvas.0 as f32, subtitle.canvas.1 as f32);
        words[25] = 1;
        words[27] = if transform.turns.is_multiple_of(2) {
            u32::from(frame.quarter_turns % 4)
        } else {
            4
        };
        words[28] = (subtitle.x as f32 / width).to_bits();
        words[29] = (subtitle.y as f32 / height).to_bits();
        words[30] = (subtitle.width as f32 / width).to_bits();
        words[31] = (subtitle.height as f32 / height).to_bits();
    }
    words[32] = placed.middle.0.to_bits();
    words[33] = placed.middle.1.to_bits();
    let pixel = pixel(widget, placed, shown);
    words[34] = pixel.0.to_bits();
    words[35] = pixel.1.to_bits();
    let mut bytes = [0u8; UNIFORMS];
    for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *chunk = word.to_ne_bytes();
    }
    bytes
}

/// How much of the picture one pixel covers across and down it, for a widget `widget` pixels large.
fn pixel(widget: Size, placed: Placed, shown: Transform) -> (f32, f32) {
    let across = 1.0 / (widget.width * placed.size.0).max(1.0);
    let down = 1.0 / (widget.height * placed.size.1).max(1.0);
    if shown.turns.is_multiple_of(2) {
        (across, down)
    } else {
        (down, across)
    }
}

/// How much of the widget the whole picture fills.
pub fn fitted_extent(frame: &VideoFrame, transform: Transform, bounds: Size) -> (f32, f32) {
    let mut aspect = if frame.aspect.is_finite() && frame.aspect > 0.0 {
        frame.aspect as f32
    } else {
        frame.width as f32 / frame.height.max(1) as f32
    };
    if transform.after_turns(frame.quarter_turns).turns % 2 == 1 {
        aspect = 1.0 / aspect;
    }
    if bounds.width <= 0.0 || bounds.height <= 0.0 {
        return (1.0, 1.0);
    }
    let space = bounds.width / bounds.height;
    if space > aspect {
        (aspect / space, 1.0)
    } else {
        (1.0, space / aspect)
    }
}

impl shader::Primitive for Primitive {
    type Pipeline = Pipeline;

    fn prepare(
        &self,
        pipeline: &mut Pipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        let Some(frame) = &self.frame else {
            pipeline.surfaces.remove(&self.id);
            return;
        };
        let srgb = pipeline.srgb;
        let surface = pipeline
            .surfaces
            .entry(self.id)
            .or_insert_with(|| Surface::new(device));
        surface.used = Instant::now();
        if surface.frame != frame.id {
            surface.upload(
                device,
                queue,
                frame,
                &pipeline.layout,
                &pipeline.sampler,
                &pipeline.blank,
                #[cfg(target_vendor = "apple")]
                pipeline.metal.as_ref(),
            );
        }
        let subtitle = self.subtitle.as_deref();
        surface.show_subtitle(device, queue, subtitle, &pipeline.subtitle_layout);
        queue.write_buffer(
            &surface.uniforms,
            0,
            &uniforms(
                frame,
                self.transform,
                self.placed,
                bounds.size() * viewport.scale_factor(),
                srgb,
                subtitle,
            ),
        );
    }

    fn draw(&self, pipeline: &Pipeline, render_pass: &mut wgpu::RenderPass<'_>) -> bool {
        let Some(surface) = pipeline.surfaces.get(&self.id) else {
            return true;
        };
        let (Some(_), Some(bind_group)) = (&self.frame, &surface.bind_group) else {
            return true;
        };
        render_pass.set_pipeline(&pipeline.pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        let subtitle = surface
            .subtitle
            .as_ref()
            .filter(|_| self.subtitle.is_some())
            .map_or(&pipeline.no_subtitle, |subtitle| &subtitle.group);
        render_pass.set_bind_group(1, subtitle, &[]);
        render_pass.draw(0..4, 0..1);
        true
    }
}

struct Surface {
    textures: Vec<(wgpu::Texture, (u32, u32), wgpu::TextureFormat)>,
    uniforms: wgpu::Buffer,
    bind_group: Option<wgpu::BindGroup>,
    staging: Vec<Staging>,
    subtitle: Option<SubtitleTexture>,
    frame: u64,
    used: Instant,
    imported: bool,
    #[cfg(target_vendor = "apple")]
    kept: std::collections::VecDeque<metal::Kept>,
}

struct SubtitleTexture {
    id: u64,
    texture: wgpu::Texture,
    group: wgpu::BindGroup,
}

fn subtitle_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    view: &wgpu::TextureView,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("scramble-media video subtitle"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(view),
        }],
    })
}

struct Staging {
    buffer: wgpu::Buffer,
    ready: Arc<AtomicBool>,
}

const STAGING_BUFFERS: usize = 2;

fn staging_layout(planes: &[((u32, u32), wgpu::TextureFormat)]) -> (Vec<(u64, u32)>, u64) {
    let align = u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let mut total = 0;
    let layout = planes
        .iter()
        .map(|((width, height), format)| {
            let row = u64::from(*width) * u64::from(format.block_copy_size(None).unwrap_or(1));
            let row = row.next_multiple_of(align);
            let offset = total;
            total += (row * u64::from(*height)).next_multiple_of(align);
            (offset, row as u32)
        })
        .collect();
    (layout, total.max(align))
}

impl Surface {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            textures: Vec::new(),
            uniforms: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("scramble-media video uniforms"),
                size: UNIFORMS as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            bind_group: None,
            staging: Vec::new(),
            subtitle: None,
            frame: 0,
            used: Instant::now(),
            imported: false,
            #[cfg(target_vendor = "apple")]
            kept: std::collections::VecDeque::new(),
        }
    }

    fn show_subtitle(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        subtitle: Option<&SubtitlePicture>,
        layout: &wgpu::BindGroupLayout,
    ) {
        let Some(subtitle) = subtitle.filter(|subtitle| subtitle.width > 0 && subtitle.height > 0)
        else {
            return;
        };
        if self
            .subtitle
            .as_ref()
            .is_some_and(|shown| shown.id == subtitle.id)
        {
            return;
        }
        let size = wgpu::Extent3d {
            width: subtitle.width,
            height: subtitle.height,
            depth_or_array_layers: 1,
        };
        let reusable = self
            .subtitle
            .take()
            .filter(|shown| shown.texture.size() == size);
        let (texture, group) = match reusable {
            Some(shown) => (shown.texture, shown.group),
            None => {
                let texture = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("scramble-media video subtitle"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                let group = subtitle_group(device, layout, &view);
                (texture, group)
            }
        };
        let premultiplied: Vec<u8> = subtitle
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|[red, green, blue, alpha]| {
                let times = |value: u8| ((u16::from(value) * u16::from(*alpha) + 127) / 255) as u8;
                [times(*red), times(*green), times(*blue), *alpha]
            })
            .collect();
        queue.write_texture(
            texture.as_image_copy(),
            &premultiplied,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(subtitle.width * 4),
                rows_per_image: Some(subtitle.height),
            },
            size,
        );
        self.subtitle = Some(SubtitleTexture {
            id: subtitle.id,
            texture,
            group,
        });
    }

    fn bind(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        blank: &wgpu::TextureView,
    ) {
        let views: Vec<wgpu::TextureView> = self
            .textures
            .iter()
            .map(|(texture, _, _)| texture.create_view(&wgpu::TextureViewDescriptor::default()))
            .collect();
        let view = |index: usize| views.get(index).unwrap_or(blank);
        self.bind_group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("scramble-media video planes"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniforms.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(view(0)),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(view(1)),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(view(2)),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        }));
    }

    #[allow(clippy::too_many_arguments)]
    fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &Arc<VideoFrame>,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        blank: &wgpu::TextureView,
        #[cfg(target_vendor = "apple")] metal: Option<&metal::Cache>,
    ) {
        let formats = plane_formats(frame.layout);
        #[cfg(target_vendor = "apple")]
        if let Some(cache) = metal
            && let Some((planes, kept)) = metal::import(device, cache, frame, formats)
        {
            self.textures = planes;
            self.imported = true;
            self.bind(device, layout, sampler, blank);
            self.kept.push_back(kept);
            while self.kept.len() > metal::KEPT {
                self.kept.pop_front();
            }
            self.frame = frame.id;
            return;
        }
        let wanted: Vec<((u32, u32), wgpu::TextureFormat)> = formats
            .iter()
            .enumerate()
            .map(|(index, format)| (frame.plane_size(index), *format))
            .collect();
        let same = !self.imported
            && self.textures.len() == wanted.len()
            && self.textures.iter().zip(&wanted).all(
                |((_, size, format), (wanted_size, wanted_format))| {
                    size == wanted_size && format == wanted_format
                },
            );
        if !same {
            self.textures = wanted
                .iter()
                .map(|((width, height), format)| {
                    let texture = device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("scramble-media video plane"),
                        size: wgpu::Extent3d {
                            width: (*width).max(1),
                            height: (*height).max(1),
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: *format,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                        view_formats: &[],
                    });
                    (texture, (*width, *height), *format)
                })
                .collect();
            self.imported = false;
            self.bind(device, layout, sampler, blank);
        }
        let planes: Vec<_> = self
            .textures
            .iter()
            .map(|(_, size, format)| (*size, *format))
            .collect();
        let (offsets, size) = staging_layout(&planes);
        self.staging.retain(|staging| staging.buffer.size() == size);
        if !self
            .staging
            .iter()
            .any(|staging| staging.ready.load(Ordering::Acquire))
            && self.staging.len() < STAGING_BUFFERS
        {
            self.staging.push(Staging {
                buffer: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("scramble-media video staging"),
                    size,
                    usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: true,
                }),
                ready: Arc::new(AtomicBool::new(true)),
            });
        }
        let Some(staging) = self
            .staging
            .iter()
            .find(|staging| staging.ready.load(Ordering::Acquire))
        else {
            for (index, (texture, (width, height), format)) in self.textures.iter().enumerate() {
                let (data, stride) = frame.plane(index);
                if !plane_fits(data, stride, *width, *height, *format) {
                    continue;
                }
                queue.write_texture(
                    texture.as_image_copy(),
                    data,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(stride as u32),
                        rows_per_image: Some(*height),
                    },
                    extent(*width, *height),
                );
            }
            self.frame = frame.id;
            return;
        };
        {
            let mut mapped = staging.buffer.slice(..).get_mapped_range_mut();
            for (index, ((width, height), format)) in planes.iter().enumerate() {
                let (data, stride) = frame.plane(index);
                if !plane_fits(data, stride, *width, *height, *format) {
                    continue;
                }
                let (offset, padded) = offsets[index];
                let row = *width as usize * format.block_copy_size(None).unwrap_or(1) as usize;
                let rows = *height as usize;
                let target = &mut mapped[offset as usize..][..padded as usize * rows];
                if stride == padded as usize && data.len() >= target.len() {
                    target.copy_from_slice(&data[..padded as usize * rows]);
                } else {
                    for (to, from) in target
                        .chunks_exact_mut(padded as usize)
                        .zip(data.chunks(stride))
                    {
                        to[..row].copy_from_slice(&from[..row]);
                    }
                }
            }
        }
        staging.buffer.unmap();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("scramble-media video upload"),
        });
        for (index, (texture, (width, height), format)) in self.textures.iter().enumerate() {
            let (data, stride) = frame.plane(index);
            if !plane_fits(data, stride, *width, *height, *format) {
                continue;
            }
            let (offset, padded) = offsets[index];
            encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &staging.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset,
                        bytes_per_row: Some(padded),
                        rows_per_image: Some(*height),
                    },
                },
                texture.as_image_copy(),
                extent(*width, *height),
            );
        }
        queue.submit([encoder.finish()]);
        staging.ready.store(false, Ordering::Release);
        let ready = staging.ready.clone();
        staging
            .buffer
            .slice(..)
            .map_async(wgpu::MapMode::Write, move |result| {
                ready.store(result.is_ok(), Ordering::Release);
            });
        self.frame = frame.id;
    }
}

fn plane_fits(
    data: &[u8],
    stride: usize,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> bool {
    let row = width as usize * format.block_copy_size(None).unwrap_or(1) as usize;
    let rows = height as usize;
    rows > 0 && stride >= row && data.len() >= stride * (rows - 1) + row
}

fn extent(width: u32, height: u32) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

fn plane_formats(layout: Layout) -> &'static [wgpu::TextureFormat] {
    use wgpu::TextureFormat::{R8Unorm, Rg8Unorm, Rgba8Unorm};
    match layout {
        Layout::Planar8 => &[R8Unorm, R8Unorm, R8Unorm],
        Layout::Planar16 => &[Rg8Unorm, Rg8Unorm, Rg8Unorm],
        Layout::SemiPlanar8 => &[R8Unorm, Rg8Unorm],
        Layout::SemiPlanar16 => &[Rg8Unorm, Rgba8Unorm],
        Layout::Rgba => &[Rgba8Unorm],
    }
}

pub struct Pipeline {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    subtitle_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    blank: wgpu::TextureView,
    no_subtitle: wgpu::BindGroup,
    srgb: bool,
    surfaces: HashMap<u64, Surface>,
    #[cfg(target_vendor = "apple")]
    metal: Option<metal::Cache>,
}

const KEEP_UNUSED: Duration = Duration::from_secs(5);

impl shader::Pipeline for Pipeline {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("scramble-media video"),
            source: wgpu::ShaderSource::Wgsl(include_str!("video.wgsl").into()),
        });
        let texture = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scramble-media video"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                texture(1),
                texture(2),
                texture(3),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let subtitle_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scramble-media video subtitle"),
            entries: &[texture(0)],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("scramble-media video"),
            bind_group_layouts: &[&layout, &subtitle_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("scramble-media video"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..wgpu::PrimitiveState::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            multiview: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("scramble-media video"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..wgpu::SamplerDescriptor::default()
        });
        let blank = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("scramble-media video blank"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &blank,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &[0],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(1),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let blank = blank.create_view(&wgpu::TextureViewDescriptor::default());
        let no_subtitle = subtitle_group(device, &subtitle_layout, &blank);
        Self {
            pipeline,
            layout,
            subtitle_layout,
            sampler,
            blank,
            no_subtitle,
            srgb: format.is_srgb(),
            surfaces: HashMap::new(),
            #[cfg(target_vendor = "apple")]
            metal: metal::Cache::new(device),
        }
    }

    fn trim(&mut self) {
        let now = Instant::now();
        self.surfaces
            .retain(|_, surface| now.duration_since(surface.used) < KEEP_UNUSED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::Screen;
    use futures::executor::block_on;
    use scramble_media::{Options, Player, Source};

    #[test]
    fn the_shader_is_valid_and_reads_the_uniforms_as_written() {
        let module = naga::front::wgsl::parse_str(include_str!("video.wgsl"))
            .unwrap_or_else(|error| panic!("{}", error.emit_to_string(include_str!("video.wgsl"))));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap_or_else(|error| panic!("{error:?}"));
        let uniforms = module
            .types
            .iter()
            .find(|(_, kind)| kind.name.as_deref() == Some("Uniforms"))
            .map(|(handle, _)| handle)
            .expect("a Uniforms struct");
        let mut layouter = naga::proc::Layouter::default();
        layouter.update(module.to_ctx()).expect("a layout");
        assert_eq!(layouter[uniforms].size as usize, UNIFORMS);
    }

    #[test]
    fn a_pixel_covers_as_much_of_the_picture_as_it_shows() {
        let widget = Size::new(200.0, 100.0);
        let placed = Placed {
            size: (0.5, 2.0),
            middle: (0.0, 0.0),
        };
        let mut shown = Transform::default();
        assert_eq!(pixel(widget, placed, shown), (0.01, 0.005));
        shown.turns = 3;
        assert_eq!(pixel(widget, placed, shown), (0.005, 0.01));
    }

    const SIDE: u32 = 256;

    /// What is drawn for `frame` in a square, as rows of RGBA.
    fn drawn(frame: Arc<VideoFrame>, screen: &Screen) -> Vec<u8> {
        let instance = wgpu::Instance::default();
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("something that draws");
        let (device, queue) =
            block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).expect("a device");
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: extent(SIDE, SIDE),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let size = Size::new(SIDE as f32, SIDE as f32);
        let transform = Transform::default();
        let primitive = Primitive {
            id: screen.id,
            placed: screen.place(size, fitted_extent(&frame, transform, size)),
            frame: Some(frame),
            subtitle: None,
            transform,
        };
        let mut pipeline = <Pipeline as shader::Pipeline>::new(&device, &queue, format);
        let viewport = Viewport::with_physical_size(Size::new(SIDE, SIDE), 1.0);
        let bounds = Rectangle::with_size(size);
        shader::Primitive::prepare(
            &primitive,
            &mut pipeline,
            &device,
            &queue,
            &bounds,
            &viewport,
        );
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..wgpu::RenderPassDescriptor::default()
            });
            assert!(shader::Primitive::draw(&primitive, &pipeline, &mut pass));
        }
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(SIDE * SIDE * 4),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(SIDE * 4),
                    rows_per_image: Some(SIDE),
                },
            },
            extent(SIDE, SIDE),
        );
        queue.submit([encoder.finish()]);
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, |mapped| mapped.expect("the picture"));
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("a finished drawing");
        buffer.slice(..).get_mapped_range().to_vec()
    }

    fn bars() -> Player {
        scramble_media::init();
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bars.mp4");
        let options = Options {
            muted: true,
            paused: true,
            ..Options::default()
        };
        Player::open(Source::parse(file), options, |event| println!("{event:?}"))
    }

    fn first_picture(player: &Player) -> Arc<VideoFrame> {
        let started = Instant::now();
        loop {
            if let Some(frame) = player.picture() {
                return frame;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "no picture");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_video_shows_in_its_colors() {
        let player = bars();
        let frame = first_picture(&player);
        println!("{:?}", frame.layout);
        let mut screen = Screen::default();
        let is_close = |pixels: &[u8], (x, y): (u32, u32), color: [u8; 3]| {
            let at = ((y * SIDE + x) * 4) as usize;
            let found = &pixels[at..at + 3];
            assert!(
                found.iter().zip(color).all(|(a, b)| a.abs_diff(b) <= 10),
                "{found:?} at {x}, {y} for {color:?}"
            );
        };

        let pixels = drawn(frame.clone(), &screen);
        is_close(&pixels, (128, 20), [0, 0, 0]);
        for (bar, color) in [
            [191, 191, 191],
            [191, 191, 0],
            [0, 191, 191],
            [0, 191, 0],
            [191, 0, 191],
            [191, 0, 0],
            [0, 0, 191],
        ]
        .into_iter()
        .enumerate()
        {
            is_close(&pixels, (SIDE * (2 * bar as u32 + 1) / 14, 100), color);
        }

        screen.pinch(8.0, iced::Point::new(55.0, 100.0), iced::Vector::ZERO);
        let pixels = drawn(frame, &screen);
        for (at, color) in [
            ((20, 20), [191, 191, 0]),
            ((150, 230), [191, 191, 0]),
            ((240, 128), [0, 191, 191]),
        ] {
            is_close(&pixels, at, color);
        }
    }
}

pub mod circle;
pub mod rectangle;

use super::camera::CameraUniform;
use super::uniform::{GpuUniforms, ParamsUniform};
use super::{HeatmapUpload, Primitive};
use circle::{CIRCLE_INDICES, CIRCLE_VERTICES, CircleInstance};
use rectangle::{RECT_INDICES, RECT_VERTICES, RectInstance};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};

use iced::wgpu;
use iced::wgpu::PipelineCompilationOptions;
use iced::wgpu::util::DeviceExt;

use rustc_hash::FxHashMap;

pub(super) const RECT_SHADER_SRC: &str = concat!(
    include_str!("../shaders/common.wgsl"),
    "\n",
    include_str!("../shaders/rect.wgsl"),
);
const CIRCLE_SHADER_SRC: &str = concat!(
    include_str!("../shaders/common.wgsl"),
    "\n",
    include_str!("../shaders/circle.wgsl"),
);
const HEATMAP_SHADER_SRC: &str = concat!(
    include_str!("../shaders/common.wgsl"),
    "\n",
    include_str!("../shaders/heatmap_tex.wgsl"),
);

mod bind {
    pub const CAMERA_GROUP: u32 = 0;

    pub const HEATMAP_GROUP: u32 = 1;
    pub const HEATMAP_TEX_BINDING: u32 = 0;
}

const CAMERA_UNIFORM_BYTES: usize = 24;
const PARAMS_UNIFORM_BYTES: usize = 8 * 16; // 8 vec4<f32>

// Compile-time guarantees (fail build immediately on mismatch)
const _: [(); CAMERA_UNIFORM_BYTES] = [(); std::mem::size_of::<CameraUniform>()];
const _: [(); PARAMS_UNIFORM_BYTES] = [(); std::mem::size_of::<ParamsUniform>()];

#[inline]
fn validate_host_layouts() {
    debug_assert_eq!(std::mem::size_of::<CameraUniform>(), CAMERA_UNIFORM_BYTES);
    debug_assert_eq!(std::mem::size_of::<ParamsUniform>(), PARAMS_UNIFORM_BYTES);
}

fn texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("heatmap depth"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

pub(super) struct InstanceBuffer<T> {
    pub(super) buffer: wgpu::Buffer,
    generation: Option<u64>,
    marker: std::marker::PhantomData<T>,
}

impl<T: bytemuck::Pod> InstanceBuffer<T> {
    pub(super) fn new(device: &wgpu::Device, count: usize) -> Self {
        let capacity = count.max(1).next_power_of_two();
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(std::any::type_name::<T>()),
            size: (capacity * std::mem::size_of::<T>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            buffer,
            generation: None,
            marker: std::marker::PhantomData,
        }
    }

    pub(super) fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        instances: &[T],
        generation: u64,
    ) {
        if self.generation == Some(generation) {
            return;
        }
        let bytes = bytemuck::cast_slice(instances);
        if bytes.len() as u64 > self.buffer.size() {
            *self = Self::new(device, instances.len());
        }
        if !bytes.is_empty() {
            queue.write_buffer(&self.buffer, 0, bytes);
        }
        self.generation = Some(generation);
    }
}

struct DepthTextures {
    levels: wgpu::Texture,
    bindings: wgpu::BindGroup,
}

impl DepthTextures {
    fn new(device: &wgpu::Device, layout: &wgpu::BindGroupLayout, width: u32, height: u32) -> Self {
        let levels = texture(device, width, height, wgpu::TextureFormat::Rg32Uint);
        let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("heatmap textures"),
            layout,
            entries: &[wgpu::BindGroupEntry {
                binding: bind::HEATMAP_TEX_BINDING,
                resource: wgpu::BindingResource::TextureView(
                    &levels.create_view(&Default::default()),
                ),
            }],
        });
        Self { levels, bindings }
    }

    fn matches_size(&self, width: u32, height: u32) -> bool {
        self.levels.width() == width && self.levels.height() == height
    }
}

struct PerSceneGpu {
    // The scene and its in-flight primitives share the upload acknowledgement.
    lifetime: Weak<AtomicU64>,
    rectangles: InstanceBuffer<RectInstance>,
    circles: InstanceBuffer<CircleInstance>,
    uniforms: GpuUniforms,
    depth: DepthTextures,
    heatmap_uploaded_gen: u64,
}

pub struct Pipeline {
    rect_pipeline: wgpu::RenderPipeline,
    circle_pipeline: wgpu::RenderPipeline,

    heatmap_pipeline: wgpu::RenderPipeline,
    heatmap_vertex_buffer: wgpu::Buffer,
    heatmap_index_buffer: wgpu::Buffer,
    heatmap_num_indices: u32,
    heatmap_tex_bind_group_layout: wgpu::BindGroupLayout,

    rect_vertex_buffer: wgpu::Buffer,
    circle_vertex_buffer: wgpu::Buffer,

    rect_index_buffer: wgpu::Buffer,
    circle_index_buffer: wgpu::Buffer,

    camera_bind_group_layout: wgpu::BindGroupLayout,

    per_scene: FxHashMap<u64, PerSceneGpu>,
    heatmap_upload_scratch: Vec<u8>,

    rect_num_indices: u32,
    circle_num_indices: u32,
}

impl Pipeline {
    pub fn new(device: &wgpu::Device, _queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        validate_host_layouts();

        // -- buffers
        let rect_vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("rect vertex buffer"),
            contents: bytemuck::cast_slice(RECT_VERTICES),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let rect_index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("rect index buffer"),
            contents: bytemuck::cast_slice(RECT_INDICES),
            usage: wgpu::BufferUsages::INDEX,
        });

        let circle_vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("circle vertex buffer"),
            contents: bytemuck::cast_slice(CIRCLE_VERTICES),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let circle_index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("circle index buffer"),
            contents: bytemuck::cast_slice(CIRCLE_INDICES),
            usage: wgpu::BufferUsages::INDEX,
        });

        let circle_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            source: wgpu::ShaderSource::Wgsl(CIRCLE_SHADER_SRC.into()),
            label: Some("circle shader"),
        });
        let heatmap_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            source: wgpu::ShaderSource::Wgsl(HEATMAP_SHADER_SRC.into()),
            label: Some("heatmap texture shader"),
        });

        // -- bind groups
        let camera_bind_group_layout = GpuUniforms::bind_group_layout(device);

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("heatmap pipeline layout"),
            bind_group_layouts: &[&camera_bind_group_layout],
            push_constant_ranges: &[],
        });

        // -- circle pipeline
        let circle_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("circle pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &circle_shader,
                entry_point: Some("vs_main"),
                buffers: &[
                    wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<[f32; 2]>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &[wgpu::VertexAttribute {
                            offset: 0,
                            shader_location: 0,
                            format: wgpu::VertexFormat::Float32x2,
                        }],
                    },
                    wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<CircleInstance>() as u64,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: &[
                            // @location(1) y_px: f32
                            wgpu::VertexAttribute {
                                offset: 0,
                                shader_location: 1,
                                format: wgpu::VertexFormat::Float32,
                            },
                            // @location(2) x_bin_rel: i32
                            wgpu::VertexAttribute {
                                offset: 4,
                                shader_location: 2,
                                format: wgpu::VertexFormat::Sint32,
                            },
                            // @location(3) x_frac: f32
                            wgpu::VertexAttribute {
                                offset: 8,
                                shader_location: 3,
                                format: wgpu::VertexFormat::Float32,
                            },
                            // @location(4) radius_px: f32
                            wgpu::VertexAttribute {
                                offset: 12,
                                shader_location: 4,
                                format: wgpu::VertexFormat::Float32,
                            },
                            // @location(5) color: vec4<f32>
                            wgpu::VertexAttribute {
                                offset: 20,
                                shader_location: 5,
                                format: wgpu::VertexFormat::Float32x4,
                            },
                        ],
                    },
                ],
                compilation_options: PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &circle_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let heatmap_vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("heatmap quad vertex buffer"),
            contents: bytemuck::cast_slice(RECT_VERTICES),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let heatmap_index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("heatmap quad index buffer"),
            contents: bytemuck::cast_slice(RECT_INDICES),
            usage: wgpu::BufferUsages::INDEX,
        });
        let heatmap_num_indices = RECT_INDICES.len() as u32;

        let heatmap_tex_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("heatmap texture bind group layout (u32 bid+ask packed RG)"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: bind::HEATMAP_TEX_BINDING,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Uint,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                }],
            });

        let rect_pipeline = rectangle::pipeline(device, format, &camera_bind_group_layout);

        let heatmap_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("heatmap texture pipeline layout"),
                bind_group_layouts: &[&camera_bind_group_layout, &heatmap_tex_bind_group_layout],
                push_constant_ranges: &[],
            });

        let heatmap_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("heatmap texture pipeline"),
            layout: Some(&heatmap_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &heatmap_shader,
                entry_point: Some("vs_main"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<[f32; 2]>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[wgpu::VertexAttribute {
                        offset: 0,
                        shader_location: 0,
                        format: wgpu::VertexFormat::Float32x2,
                    }],
                }],
                compilation_options: PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &heatmap_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        Self {
            rect_pipeline,
            circle_pipeline,
            rect_vertex_buffer,
            circle_vertex_buffer,
            rect_index_buffer,
            circle_index_buffer,
            camera_bind_group_layout,
            per_scene: FxHashMap::default(),
            heatmap_upload_scratch: Vec::new(),
            rect_num_indices: RECT_INDICES.len() as u32,
            circle_num_indices: CIRCLE_INDICES.len() as u32,
            heatmap_pipeline,
            heatmap_vertex_buffer,
            heatmap_index_buffer,
            heatmap_num_indices,
            heatmap_tex_bind_group_layout,
        }
    }

    pub(super) fn prepare_scene(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scene: &Primitive,
        camera: CameraUniform,
    ) {
        let layout = &self.heatmap_tex_bind_group_layout;
        let gpu = self
            .per_scene
            .entry(scene.id)
            .or_insert_with(|| PerSceneGpu {
                lifetime: Arc::downgrade(&scene.uploaded_generation),
                rectangles: InstanceBuffer::new(device, 4096),
                circles: InstanceBuffer::new(device, 4096),
                uniforms: GpuUniforms::new(
                    device,
                    &self.camera_bind_group_layout,
                    camera,
                    scene.params,
                ),
                depth: DepthTextures::new(device, layout, 1, 1),
                heatmap_uploaded_gen: 0,
            });
        gpu.uniforms.update_camera(queue, &camera);
        gpu.uniforms.update_params(queue, &scene.params);
        if let Some(built) = &scene.overlays {
            gpu.rectangles
                .upload(device, queue, &built.rects, scene.overlay_gen);
            gpu.circles
                .upload(device, queue, &built.circles, scene.overlay_gen);
        }

        let Some((generation, upload)) = &scene.heatmap_upload else {
            return;
        };
        if let HeatmapUpload::Cols { width, height, .. } = upload
            && (gpu.heatmap_uploaded_gen == 0 || !gpu.depth.matches_size(*width, *height))
        {
            scene.uploaded_generation.store(0, Ordering::Release);
            return;
        }
        if *generation > gpu.heatmap_uploaded_gen {
            let scratch = &mut self.heatmap_upload_scratch;
            match upload {
                HeatmapUpload::Full {
                    width,
                    height,
                    bid,
                    ask,
                } => {
                    let (width, height) = (*width, *height);
                    if width == 0 || height == 0 {
                        return;
                    }
                    if !gpu.depth.matches_size(width, height) {
                        gpu.depth = DepthTextures::new(device, layout, width, height);
                    }
                    Self::write_levels(queue, &gpu.depth.levels, 0, width, bid, ask, scratch);
                }
                HeatmapUpload::Cols { cols, .. } => {
                    for col in cols.iter() {
                        Self::write_levels(
                            queue,
                            &gpu.depth.levels,
                            col.x,
                            1,
                            &col.bid_col,
                            &col.ask_col,
                            scratch,
                        );
                    }
                }
            }
            gpu.heatmap_uploaded_gen = *generation;
        }
        scene
            .uploaded_generation
            .fetch_max(*generation, Ordering::Release);
    }

    pub fn trim_pipeline_cache(&mut self) {
        self.per_scene
            .retain(|_, gpu| gpu.lifetime.strong_count() > 0);

        if self.per_scene.is_empty() {
            self.heatmap_upload_scratch.clear();
            self.heatmap_upload_scratch.shrink_to_fit();
        }
    }

    #[inline]
    fn put_u32_le(dst: &mut [u8], off: usize, v: u32) {
        dst[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn write_levels(
        queue: &wgpu::Queue,
        tex: &wgpu::Texture,
        origin_x: u32,
        width: u32,
        bid: &[u32], // len == width*height
        ask: &[u32], // len == width*height
        scratch: &mut Vec<u8>,
    ) {
        let height = tex.height();
        debug_assert_eq!(bid.len(), (width * height) as usize);
        debug_assert_eq!(ask.len(), bid.len());
        let w = width as usize;
        let h = height as usize;

        // Each texel is 8 bytes (bid u32 + ask u32).
        let unpadded_bpr: usize = w * 8;
        let padded_bpr: usize = (unpadded_bpr + 255) & !255;

        let needed = padded_bpr * h;
        if scratch.len() < needed {
            scratch.resize(needed, 0u8);
        }
        let staging = &mut scratch[..needed];

        for y in 0..h {
            let row_dst = y * padded_bpr;
            let row_src = y * w;
            for x in 0..w {
                let i = row_src + x;
                let dst_off = row_dst + x * 8;
                Self::put_u32_le(staging, dst_off, bid[i]);
                Self::put_u32_le(staging, dst_off + 4, ask[i]);
            }
        }

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: tex,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: origin_x,
                    y: 0,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            staging,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_bpr as u32),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
    }

    pub fn draw_ordered(
        &self,
        id: u64,
        pass: &mut wgpu::RenderPass<'_>,
        built: &super::OverlayBuild,
    ) {
        let Some(gpu) = self.per_scene.get(&id) else {
            return;
        };

        pass.set_bind_group(bind::CAMERA_GROUP, &gpu.uniforms.bind_group, &[]);

        pass.set_pipeline(&self.heatmap_pipeline);
        pass.set_bind_group(bind::HEATMAP_GROUP, &gpu.depth.bindings, &[]);
        pass.set_vertex_buffer(0, self.heatmap_vertex_buffer.slice(..));
        pass.set_index_buffer(
            self.heatmap_index_buffer.slice(..),
            wgpu::IndexFormat::Uint16,
        );
        pass.draw_indexed(0..self.heatmap_num_indices, 0, 0..1);
        let draw_rects = |pass: &mut wgpu::RenderPass<'_>, range: std::ops::Range<u32>| {
            if range.is_empty() {
                return;
            }
            pass.set_pipeline(&self.rect_pipeline);
            pass.set_vertex_buffer(0, self.rect_vertex_buffer.slice(..));
            pass.set_vertex_buffer(1, gpu.rectangles.buffer.slice(..));
            pass.set_index_buffer(self.rect_index_buffer.slice(..), wgpu::IndexFormat::Uint16);
            pass.draw_indexed(0..self.rect_num_indices, 0, range);
        };
        draw_rects(pass, built.rect_depth_profile.clone());
        if !built.circles.is_empty() {
            pass.set_pipeline(&self.circle_pipeline);
            pass.set_vertex_buffer(0, self.circle_vertex_buffer.slice(..));
            pass.set_vertex_buffer(1, gpu.circles.buffer.slice(..));
            pass.set_index_buffer(
                self.circle_index_buffer.slice(..),
                wgpu::IndexFormat::Uint16,
            );

            pass.draw_indexed(0..self.circle_num_indices, 0, 0..built.circles.len() as u32);
        }
        draw_rects(pass, built.rect_volume.clone());
        draw_rects(pass, built.rect_volume_profile.clone());
    }
}

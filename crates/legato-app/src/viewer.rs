//! The window showing a Mac's extra display (virtual monitor mode): the decoded NV12
//! pictures are uploaded as two textures and converted to RGB on the GPU.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use iced::wgpu;
use iced::widget::shader::{self, Viewport};
use iced::{Rectangle, mouse};
use legato_engine::ViewerFrame;

/// The Mac's pictures, as they're decoded. The viewer draws the newest one whenever its
/// window is drawn, so a new picture needs only that window repainted (see
/// [`crate::platform::repaint_on_new_pictures`]), not an update of the whole app.
pub type Source = tokio::sync::watch::Receiver<Option<ViewerFrame>>;

/// How long the latest picture took from decoded to uploaded for drawing, and the worst
/// since [`take_worst_display_latency`], in microseconds.
static DISPLAY_US: AtomicU64 = AtomicU64::new(0);
static DISPLAY_MAX_US: AtomicU64 = AtomicU64::new(0);

/// How long the latest picture took from being decoded to being drawn.
pub fn display_latency() -> Duration {
    Duration::from_micros(DISPLAY_US.load(Ordering::Relaxed))
}

/// The worst of that since the last call.
pub fn take_worst_display_latency() -> Duration {
    Duration::from_micros(DISPLAY_MAX_US.swap(0, Ordering::Relaxed))
}

/// Logs GPU errors instead of crashing on them. wgpu treats an error nobody asked to
/// handle as fatal, and iced doesn't ask; but some are recoverable, like a window's
/// surface failing to resize while a PC that just woke is short on memory (iced then
/// tries again on a later frame). iced only lets the app reach its GPU device from a
/// shader, so this one draws nothing: its pipeline is made once per device, when it's
/// first drawn, and that's when the handler goes in. It's in the main window, which is
/// drawn before a viewer can be opened.
pub struct GpuErrors;

impl<Message> shader::Program<Message> for GpuErrors {
    type State = ();
    type Primitive = GpuErrorsPrimitive;

    fn draw(&self, _state: &(), _cursor: mouse::Cursor, _bounds: Rectangle) -> Self::Primitive {
        GpuErrorsPrimitive
    }
}

#[derive(Debug)]
pub struct GpuErrorsPrimitive;

impl shader::Primitive for GpuErrorsPrimitive {
    type Pipeline = GpuErrorsPipeline;

    fn prepare(
        &self,
        _pipeline: &mut GpuErrorsPipeline,
        _device: &wgpu::Device,
        _queue: &wgpu::Queue,
        _bounds: &Rectangle,
        _viewport: &Viewport,
    ) {
    }

    // Returning `true` keeps this no-op inside Iced's active render pass instead of
    // splitting every main-window frame into two passes.
    fn draw(&self, _pipeline: &GpuErrorsPipeline, _pass: &mut wgpu::RenderPass<'_>) -> bool {
        true
    }
}

pub struct GpuErrorsPipeline;

impl shader::Pipeline for GpuErrorsPipeline {
    fn new(device: &wgpu::Device, _queue: &wgpu::Queue, _format: wgpu::TextureFormat) -> Self {
        log_gpu_errors(device);
        Self
    }
}

/// See [`GpuErrors`].
fn log_gpu_errors(device: &wgpu::Device) {
    device.on_uncaptured_error(std::sync::Arc::new(|error| {
        tracing::error!("GPU error, carrying on: {error}");
    }));
}

/// Draws the newest picture from its source, letterboxed into the widget's bounds.
pub struct Picture {
    pub frames: Source,
    pub cursor: legato_proto::CursorShape,
}

impl<Message> shader::Program<Message> for Picture {
    type State = ();
    type Primitive = Primitive;

    fn draw(&self, _state: &(), _cursor: mouse::Cursor, _bounds: Rectangle) -> Primitive {
        Primitive(self.frames.borrow().clone())
    }

    fn mouse_interaction(
        &self,
        _state: &(),
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        let frames = self.frames.borrow();
        let Some(frame) = frames.as_ref() else {
            return mouse::Interaction::None;
        };
        let picture = legato_core::controller::fit_picture(
            (frame.nv12.width as f64, frame.nv12.height as f64),
            legato_proto::Rect::new(
                bounds.x as f64,
                bounds.y as f64,
                bounds.width as f64,
                bounds.height as f64,
            ),
        );
        if cursor
            .position()
            .is_some_and(|p| picture.contains(legato_proto::Point::new(p.x as f64, p.y as f64)))
        {
            interaction(self.cursor)
        } else {
            mouse::Interaction::None
        }
    }
}

fn interaction(shape: legato_proto::CursorShape) -> mouse::Interaction {
    use legato_proto::CursorShape as C;
    use mouse::Interaction as I;
    match shape {
        C::Arrow => I::Idle,
        C::Text => I::Text,
        C::Pointer => I::Pointer,
        C::Grab => I::Grab,
        C::Grabbing => I::Grabbing,
        C::Crosshair => I::Crosshair,
        C::NotAllowed => I::NotAllowed,
        C::Copy => I::Copy,
        C::Alias => I::Alias,
        C::ContextMenu => I::ContextMenu,
        C::ResizeHorizontal => I::ResizingHorizontally,
        C::ResizeVertical => I::ResizingVertically,
        C::ResizeDiagonalUp => I::ResizingDiagonallyUp,
        C::ResizeDiagonalDown => I::ResizingDiagonallyDown,
        C::ResizeColumn => I::ResizingColumn,
        C::ResizeRow => I::ResizingRow,
        C::ZoomIn => I::ZoomIn,
        C::ZoomOut => I::ZoomOut,
    }
}

#[derive(Debug)]
pub struct Primitive(Option<ViewerFrame>);

impl shader::Primitive for Primitive {
    type Pipeline = Pipeline;

    fn prepare(
        &self,
        pipeline: &mut Pipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        _viewport: &Viewport,
    ) {
        let Some(picture) = &self.0 else {
            return;
        };
        let frame = &picture.nv12;
        let size = (frame.width, frame.height);
        if pipeline.textures.as_ref().is_none_or(|t| t.size != size) {
            let previous = pipeline.textures.take();
            let cached = pipeline
                .spare
                .take()
                .filter(|textures| textures.size == size);
            pipeline.textures =
                Some(cached.unwrap_or_else(|| Textures::new(device, pipeline, size)));
            pipeline.spare = previous;
        }
        let textures = pipeline.textures.as_ref().expect("just made");
        if !pipeline
            .uploaded
            .upgrade()
            .is_some_and(|last| std::sync::Arc::ptr_eq(&last, picture))
        {
            let (w, h) = size;
            upload(queue, &textures.y, frame.y(), frame.stride, w, h);
            upload(queue, &textures.uv, frame.uv(), frame.stride, w / 2, h / 2);
            pipeline.uploaded = std::sync::Arc::downgrade(picture);
            let us = picture.decoded_at.elapsed().as_micros() as u64;
            DISPLAY_US.store(us, Ordering::Relaxed);
            DISPLAY_MAX_US.fetch_max(us, Ordering::Relaxed);
        }
        // Letterbox: the render pass's viewport is the widget's bounds, so scale the quad.
        let picture = legato_core::controller::fit_picture(
            (frame.width as f64, frame.height as f64),
            legato_proto::Rect::new(0.0, 0.0, bounds.width as f64, bounds.height as f64),
        );
        let uniforms = [
            (picture.width / bounds.width as f64) as f32,
            (picture.height / bounds.height as f64) as f32,
            if pipeline.srgb { 1.0 } else { 0.0 },
            0.0,
        ];
        if pipeline.last_uniforms != Some(uniforms) {
            let mut bytes = [0u8; 16];
            for (chunk, value) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(uniforms) {
                chunk.copy_from_slice(&value.to_le_bytes());
            }
            queue.write_buffer(&pipeline.uniforms, 0, &bytes);
            pipeline.last_uniforms = Some(uniforms);
        }
    }

    fn draw(&self, pipeline: &Pipeline, pass: &mut wgpu::RenderPass<'_>) -> bool {
        let Some(textures) = pipeline.textures.as_ref().filter(|_| self.0.is_some()) else {
            return true;
        };
        pass.set_pipeline(&pipeline.pipeline);
        pass.set_bind_group(0, &textures.bind_group, &[]);
        pass.draw(0..4, 0..1);
        true
    }
}

fn upload(queue: &wgpu::Queue, texture: &wgpu::Texture, data: &[u8], stride: u32, w: u32, h: u32) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride),
            rows_per_image: Some(h),
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
}

pub struct Pipeline {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniforms: wgpu::Buffer,
    /// The target stores linear colour, so the shader must decode sRGB first.
    srgb: bool,
    last_uniforms: Option<[f32; 4]>,
    textures: Option<Textures>,
    spare: Option<Textures>,
    uploaded: std::sync::Weak<legato_engine::Picture>,
}

struct Textures {
    size: (u32, u32),
    y: wgpu::Texture,
    uv: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

impl Textures {
    fn new(device: &wgpu::Device, pipeline: &Pipeline, (w, h): (u32, u32)) -> Self {
        let texture = |label, width, height, format| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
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
        };
        let y = texture("legato luma", w, h, wgpu::TextureFormat::R8Unorm);
        let uv = texture("legato chroma", w / 2, h / 2, wgpu::TextureFormat::Rg8Unorm);
        let view = |t: &wgpu::Texture| t.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("legato picture"),
            layout: &pipeline.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: pipeline.uniforms.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&view(&y)),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&view(&uv)),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&pipeline.sampler),
                },
            ],
        });
        Self {
            size: (w, h),
            y,
            uv,
            bind_group,
        }
    }
}

impl shader::Pipeline for Pipeline {
    fn new(device: &wgpu::Device, _queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        // In case no main window was drawn first (see [`GpuErrors`]).
        log_gpu_errors(device);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("legato nv12"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let texture_entry = |binding| wgpu::BindGroupLayoutEntry {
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
            label: Some("legato picture"),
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
                texture_entry(1),
                texture_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("legato picture"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("legato picture"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("legato picture"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("legato picture"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            pipeline,
            layout,
            sampler,
            uniforms,
            srgb: format.is_srgb(),
            last_uniforms: None,
            textures: None,
            spare: None,
            uploaded: std::sync::Weak::new(),
        }
    }
}

/// BT.709, limited range: what VideoToolbox is asked to produce.
const SHADER: &str = r#"
struct Uniforms {
    scale: vec2<f32>,
    srgb: f32,
    _pad: f32,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var luma: texture_2d<f32>;
@group(0) @binding(2) var chroma: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VsOut {
    var corners = array<vec2<f32>, 4>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(1.0, -1.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(1.0, 1.0),
    );
    let c = corners[i];
    var out: VsOut;
    out.pos = vec4<f32>(c * u.scale, 0.0, 1.0);
    out.uv = vec2<f32>((c.x + 1.0) * 0.5, (1.0 - c.y) * 0.5);
    return out;
}

fn to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    let y = (textureSample(luma, samp, in.uv).r - 16.0 / 255.0) * (255.0 / 219.0);
    let c = (textureSample(chroma, samp, in.uv).rg - vec2<f32>(128.0 / 255.0)) * (255.0 / 224.0);
    var rgb = vec3<f32>(
        y + 1.5748 * c.y,
        y - 0.1873 * c.x - 0.4681 * c.y,
        y + 1.8556 * c.x,
    );
    rgb = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    if (u.srgb > 0.5) {
        rgb = to_linear(rgb);
    }
    return vec4<f32>(rgb, 1.0);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use iced::widget::shader::Program;
    use legato_proto::CursorShape as C;

    #[test]
    fn remote_cursor_only_applies_over_the_live_letterboxed_picture() {
        let frame = std::sync::Arc::new(legato_engine::Picture {
            nv12: legato_screen::Nv12 {
                width: 1920,
                height: 1080,
                stride: 1920,
                data: vec![],
            },
            decoded_at: std::time::Instant::now(),
            mac: Duration::ZERO,
            network: Duration::ZERO,
            decode: Duration::ZERO,
        });
        let (tx, frames) = tokio::sync::watch::channel(Some(frame));
        let mut picture = Picture {
            frames,
            cursor: C::ResizeDiagonalUp,
        };
        let bounds = Rectangle {
            x: 40.0,
            y: 20.0,
            width: 800.0,
            height: 600.0,
        };
        let read = |picture: &Picture, at: mouse::Cursor| {
            <Picture as Program<()>>::mouse_interaction(picture, &(), bounds, at)
        };
        let center = mouse::Cursor::Available(iced::Point::new(400.0, 300.0));
        assert_eq!(
            read(&picture, center),
            mouse::Interaction::ResizingDiagonallyUp
        );
        // Both letterbox bars, the window's outer edges, and leaving the window.
        for at in [(400.0, 50.0), (400.0, 610.0), (10.0, 300.0), (840.0, 300.0)] {
            assert_eq!(
                read(&picture, mouse::Cursor::Available(at.into())),
                mouse::Interaction::None
            );
        }
        assert_eq!(
            read(&picture, mouse::Cursor::Unavailable),
            mouse::Interaction::None
        );
        // Shape changes apply at the same position, with the same decoded frame.
        for (shape, expected) in [
            (C::Pointer, mouse::Interaction::Pointer),
            (C::Text, mouse::Interaction::Text),
            (C::Arrow, mouse::Interaction::Idle),
            (
                C::ResizeDiagonalDown,
                mouse::Interaction::ResizingDiagonallyDown,
            ),
        ] {
            picture.cursor = shape;
            assert_eq!(read(&picture, center), expected);
        }
        assert_eq!(
            read(&picture, mouse::Cursor::Unavailable),
            mouse::Interaction::None
        );
        assert_eq!(
            read(&picture, center),
            mouse::Interaction::ResizingDiagonallyDown,
            "re-entering uses the latest shape"
        );
        tx.send_replace(None);
        assert_eq!(
            read(&picture, center),
            mouse::Interaction::None,
            "a stopped viewer cannot leave a remote cursor"
        );
    }
}

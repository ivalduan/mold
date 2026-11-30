//! The frame pipeline and its targets.
//!
//! One frame, in passes:
//! 1. **Sky bake** (only after the scene or its layers changed): the
//!    scene depth-only from up to 64 sky directions into the scene's
//!    occlusion maps, a few directions per frame ([`crate::shadow`]).
//! 2. **Key shadow** (only with [`Lighting::Full`](crate::Lighting::Full),
//!    when the view changed): depth-only from the key light.
//! 3. **Geometry**: the impostors, cartoons and opaque surfaces into a
//!    G-buffer: view-space normal, albedo, atom id (kept for picking), depth.
//! 4. **Transparent surfaces** (only if a layer has some): lit as they are
//!    drawn, depth-tested against the G-buffer, into two targets for weighted
//!    blended order-independent transparency: the weighted sum of their
//!    premultiplied colours, and the product of their transparencies. No
//!    sorting, any number of layers; they cast no shadows and are not picked.
//! 5. **Lighting**: full screen. Occlusion, key and fill light, tone mapping,
//!    silhouettes, depth cueing, the transparent surfaces composited over,
//!    then blended into an accumulation buffer.
//! 6. **Present**: the accumulation buffer into the caller's colour target.
//!
//! A still view converges: every repeated frame with the same inputs is a
//! new sub-pixel-jittered sample averaged into the last, up to
//! [`Look::samples`]. [`FrameTargets::converged`] says when more frames would
//! change nothing.

use std::num::NonZeroU64;

use glam::{Mat4, Vec3};
use mold_mol::PoseId;

use crate::camera::OrbitCamera;
use crate::look::{DEFAULT_BACKGROUND, Look, MAX_OCCLUSION_DIRECTIONS, OcclusionQuality, halton};
use crate::scene::{LAYER_UNIFORM_SIZE, LayerRuns, Scene};
use crate::shadow::{SHADOW_FORMAT, ShadowView, SkyMaps, SkyStamp, SkyUniform};
use crate::style::{ElementStyle, element_table};

pub const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
/// Atom index + 1 per pixel; 0 is background.
pub const ID_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Uint;
/// What [`OffscreenTarget`] renders to and [`Image`] holds.
pub const OFFSCREEN_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const NORMAL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
/// sRGB-encoded storage keeps dark albedos from banding.
const ALBEDO_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const ACCUM_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
/// Transparent surfaces: Σ w·α·colour and Σ w·α.
const TRANSPARENT_SUM_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
/// Transparent surfaces: Π (1 − α).
const TRANSPARENT_REVEAL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R16Float;

/// The background, linear RGB.
pub const DEFAULT_CLEAR: [f32; 3] = DEFAULT_BACKGROUND;
/// The selected atom's colour, linear RGB.
pub const HIGHLIGHT: [f32; 3] = [0.2, 1.0, 0.45];

/// Texels per side of the key light's shadow map.
const KEY_MAP_SIZE: u32 = 2048;
/// Towards the key light, in view space: upper left, in front.
const KEY_DIR: Vec3 = Vec3::new(-0.45, 0.6, 0.66);
/// Towards the fill light, in view space: lower right.
const FILL_DIR: Vec3 = Vec3::new(0.5, -0.3, 0.8);
/// Vertices per cartoon segment: `STEPS × RING × 6` for the body plus two
/// fans of `RING` triangles for the caps (`cartoon.wgsl`).
const CARTOON_VERTICES: u32 = 8 * 12 * 6 + 2 * 12 * 3;

/// Pushes the shadow-map depth of triangles (cartoons, surfaces) away from
/// the light (reversed Z: negative), more where a face is at a grazing angle
/// to it, against acne on flat faces. The impostors write their own depth,
/// which hardware bias does not touch.
const TRIANGLE_SHADOW_BIAS: wgpu::DepthBiasState = wgpu::DepthBiasState {
    constant: -2,
    slope_scale: -2.0,
    clamp: 0.0,
};

/// Atom-directions the sky bake may draw per frame: a small scene bakes all
/// its directions in one frame, a million atoms a few per frame.
const BAKE_ATOMS_PER_FRAME: u32 = 6_000_000;

/// Uniform slots of 256 bytes (the dynamic-offset alignment): the view,
/// one per sky direction, the key light.
const SLOT: u64 = 256;
const SLOT_VIEW: u32 = 0;
const fn slot_sky(i: u32) -> u32 {
    1 + i
}
const SLOT_KEY: u32 = 1 + MAX_OCCLUSION_DIRECTIONS;
const SLOTS: u32 = SLOT_KEY + 1;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Globals {
    view: [[f32; 4]; 4],
    proj: [[f32; 4]; 4],
    inv_proj: [[f32; 4]; 4],
    viewport: [f32; 4],
    reserved: [f32; 4],
    selected: [u32; 4],
    highlight: [f32; 4],
}

const _: () = assert!(size_of::<Globals>() as u64 == SLOT);

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ShadingUniform {
    inv_proj: [[f32; 4]; 4],
    inv_view: [[f32; 4]; 4],
    key_matrix: [[f32; 4]; 4],
    key_dir: [f32; 4],
    fill_dir: [f32; 4],
    terms: [f32; 4],
    occlusion: [f32; 4],
    key_shadow: [f32; 4],
    background: [f32; 4],
    fog_outline: [f32; 4],
    viewport: [f32; 4],
    jitter: [f32; 4],
    frame: [f32; 4],
}

/// How far an occlusion lookup moves across its direction on accumulation
/// samples after the first, Å: the penumbra of each baked direction.
const OCCLUSION_PENUMBRA: f32 = 0.9;
/// The same for the key light's shadow, Å: a small area light.
const KEY_PENUMBRA: f32 = 0.6;

/// Everything about one frame that is not the scene or the targets. What is
/// drawn, and in which representation, is the scene's
/// ([`Scene::set_layers`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameParams {
    pub camera: OrbitCamera,
    /// A global atom index drawn in [`HIGHLIGHT`].
    pub selected: Option<u32>,
    pub look: Look,
}

impl FrameParams {
    pub fn new(camera: OrbitCamera) -> Self {
        Self {
            camera,
            selected: None,
            look: Look::default(),
        }
    }
}

/// Which pass [`Renderer::draw_layers`] draws for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DrawPass {
    /// Opaque layers into the G-buffer.
    Geometry,
    /// Opaque layers, depth only.
    Shadow,
    /// Transparent layers.
    Transparent,
}

/// What a frame's accumulation is valid for: any change starts over.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FrameKey {
    scene: (u64, u64),
    params: FrameParams,
    sky_baked: u32,
}

/// A view and projection drawn into a target of `size` pixels.
#[derive(Clone, Copy)]
struct View {
    view: Mat4,
    proj: Mat4,
    size: (f32, f32),
    orthographic: bool,
}

/// The pipelines for one output colour format, the per-frame uniforms and
/// the key light's shadow map. Create once per device and target format;
/// one renderer draws one frame at a time.
#[derive(Debug)]
pub struct Renderer {
    color_format: wgpu::TextureFormat,
    occlusion: OcclusionQuality,
    spheres: wgpu::RenderPipeline,
    sticks: wgpu::RenderPipeline,
    cartoon: wgpu::RenderPipeline,
    sphere_depth: wgpu::RenderPipeline,
    stick_depth: wgpu::RenderPipeline,
    cartoon_depth: wgpu::RenderPipeline,
    surface: wgpu::RenderPipeline,
    surface_depth: wgpu::RenderPipeline,
    surface_transparent: wgpu::RenderPipeline,
    light: wgpu::RenderPipeline,
    present: wgpu::RenderPipeline,
    globals: wgpu::Buffer,
    globals_group: wgpu::BindGroup,
    pub(crate) scene_layout: wgpu::BindGroupLayout,
    light_layout: wgpu::BindGroupLayout,
    /// Group 2 of the transparent surfaces: what lighting needs.
    forward_layout: wgpu::BindGroupLayout,
    present_layout: wgpu::BindGroupLayout,
    shading: wgpu::Buffer,
    shadow_sampler: wgpu::Sampler,
    key_view: wgpu::TextureView,
    /// What the key map shows: (scene uid, generation, camera).
    key_stamp: Option<(u64, u64, OrbitCamera)>,
    /// Bound in place of a scene's sky before it has one.
    no_sky_view: wgpu::TextureView,
    no_sky_uniform: wgpu::Buffer,
}

fn uniform_entry(binding: u32, size: u64, dynamic: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: dynamic,
            min_binding_size: NonZeroU64::new(size),
        },
        count: None,
    }
}

fn storage_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::VERTEX,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn comparison_sampler_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Comparison),
        count: None,
    }
}

fn texture_entry(
    binding: u32,
    sample_type: wgpu::TextureSampleType,
    view_dimension: wgpu::TextureViewDimension,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type,
            view_dimension,
            multisampled: false,
        },
        count: None,
    }
}

const UNFILTERED: wgpu::TextureSampleType = wgpu::TextureSampleType::Float { filterable: false };
const D2: wgpu::TextureViewDimension = wgpu::TextureViewDimension::D2;

fn shadow_texture(
    device: &wgpu::Device,
    label: &str,
    size: u32,
    dimension: wgpu::TextureViewDimension,
) -> wgpu::TextureView {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: size,
            height: size,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: SHADOW_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    texture.create_view(&wgpu::TextureViewDescriptor {
        label: Some(label),
        dimension: Some(dimension),
        ..Default::default()
    })
}

impl Renderer {
    /// Compiles the pipelines for drawing into `color_format` (the surface's
    /// format, or [`OFFSCREEN_FORMAT`]), with the default occlusion quality.
    pub fn new(device: &wgpu::Device, color_format: wgpu::TextureFormat) -> Self {
        Self::with_occlusion(device, color_format, OcclusionQuality::default())
    }

    pub fn with_occlusion(
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
        occlusion: OcclusionQuality,
    ) -> Self {
        use wgpu::util::DeviceExt as _;

        let impostor = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("impostor"),
            source: wgpu::ShaderSource::Wgsl(include_str!("impostor.wgsl").into()),
        });
        let cartoon_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("cartoon"),
            source: wgpu::ShaderSource::Wgsl(include_str!("cartoon.wgsl").into()),
        });
        let shading_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("shading"),
            source: wgpu::ShaderSource::Wgsl(
                concat!(include_str!("lighting.wgsl"), include_str!("shading.wgsl")).into(),
            ),
        });
        let surface_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("surface"),
            source: wgpu::ShaderSource::Wgsl(
                concat!(include_str!("lighting.wgsl"), include_str!("surface.wgsl")).into(),
            ),
        });
        let present_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("present"),
            source: wgpu::ShaderSource::Wgsl(include_str!("present.wgsl").into()),
        });

        let globals_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("globals"),
            entries: &[
                uniform_entry(0, SLOT, true),
                uniform_entry(1, size_of::<[ElementStyle; 256]>() as u64, false),
            ],
        });
        let scene_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene"),
            entries: &[
                storage_entry(0),
                storage_entry(1),
                storage_entry(2),
                storage_entry(3),
                storage_entry(4),
                uniform_entry(5, LAYER_UNIFORM_SIZE, false),
            ],
        });
        let light_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lighting"),
            entries: &[
                uniform_entry(0, size_of::<ShadingUniform>() as u64, false),
                uniform_entry(1, size_of::<SkyUniform>() as u64, false),
                texture_entry(2, wgpu::TextureSampleType::Depth, D2),
                texture_entry(3, UNFILTERED, D2),
                texture_entry(4, UNFILTERED, D2),
                texture_entry(5, UNFILTERED, D2),
                texture_entry(
                    6,
                    wgpu::TextureSampleType::Depth,
                    wgpu::TextureViewDimension::D2Array,
                ),
                texture_entry(7, wgpu::TextureSampleType::Depth, D2),
                comparison_sampler_entry(8),
                texture_entry(9, UNFILTERED, D2),
                texture_entry(10, UNFILTERED, D2),
            ],
        });
        let forward_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("transparent lighting"),
            entries: &[
                uniform_entry(0, size_of::<ShadingUniform>() as u64, false),
                uniform_entry(1, size_of::<SkyUniform>() as u64, false),
                texture_entry(
                    6,
                    wgpu::TextureSampleType::Depth,
                    wgpu::TextureViewDimension::D2Array,
                ),
                texture_entry(7, wgpu::TextureSampleType::Depth, D2),
                comparison_sampler_entry(8),
            ],
        });
        let present_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("present"),
            entries: &[texture_entry(0, UNFILTERED, D2)],
        });

        let globals = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals"),
            size: SLOT * u64::from(SLOTS),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let table = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("element table"),
            contents: bytemuck::cast_slice(&element_table()),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let globals_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("globals"),
            layout: &globals_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &globals,
                        offset: 0,
                        size: NonZeroU64::new(SLOT),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: table.as_entire_binding(),
                },
            ],
        });

        let impostor_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("impostor"),
            bind_group_layouts: &[Some(&globals_layout), Some(&scene_layout)],
            immediate_size: 0,
        });
        let impostor_pipeline =
            |label: &str,
             vs: &str,
             fs: &str,
             depth: wgpu::TextureFormat,
             targets: &[Option<wgpu::ColorTargetState>]| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(label),
                    layout: Some(&impostor_layout),
                    vertex: wgpu::VertexState {
                        module: &impostor,
                        entry_point: Some(vs),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleStrip,
                        ..Default::default()
                    },
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: depth,
                        depth_write_enabled: Some(true),
                        // Reversed Z.
                        depth_compare: Some(wgpu::CompareFunction::Greater),
                        stencil: Default::default(),
                        bias: Default::default(),
                    }),
                    multisample: Default::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: &impostor,
                        entry_point: Some(fs),
                        compilation_options: Default::default(),
                        targets,
                    }),
                    multiview_mask: None,
                    cache: None,
                })
            };
        let gbuffer = [
            Some(NORMAL_FORMAT.into()),
            Some(ALBEDO_FORMAT.into()),
            Some(ID_FORMAT.into()),
        ];

        // Triangles with rasterised depth (early-Z), no culling: the cartoon
        // is closed and its normals point out, whatever the winding.
        let cartoon_pipeline =
            |label: &str,
             depth: wgpu::TextureFormat,
             targets: Option<&[Option<wgpu::ColorTargetState>]>| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(label),
                    layout: Some(&impostor_layout),
                    vertex: wgpu::VertexState {
                        module: &cartoon_module,
                        entry_point: Some("cartoon_vs"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        ..Default::default()
                    },
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: depth,
                        depth_write_enabled: Some(true),
                        depth_compare: Some(wgpu::CompareFunction::Greater),
                        stencil: Default::default(),
                        bias: if targets.is_none() {
                            TRIANGLE_SHADOW_BIAS
                        } else {
                            Default::default()
                        },
                    }),
                    multisample: Default::default(),
                    fragment: targets.map(|targets| wgpu::FragmentState {
                        module: &cartoon_module,
                        entry_point: Some("cartoon_fs"),
                        compilation_options: Default::default(),
                        targets,
                    }),
                    multiview_mask: None,
                    cache: None,
                })
            };

        // Surfaces: indexed triangles with rasterised depth, no culling (a
        // pocket's patch is open; the shaders light the side seen).
        let forward_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("transparent surfaces"),
                bind_group_layouts: &[
                    Some(&globals_layout),
                    Some(&scene_layout),
                    Some(&forward_layout),
                ],
                immediate_size: 0,
            });
        let surface_pipeline =
            |label: &str,
             layout: &wgpu::PipelineLayout,
             depth: wgpu::TextureFormat,
             write_depth: bool,
             fragment: Option<(&str, &[Option<wgpu::ColorTargetState>])>| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(label),
                    layout: Some(layout),
                    vertex: wgpu::VertexState {
                        module: &surface_module,
                        entry_point: Some("surface_vs"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        ..Default::default()
                    },
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: depth,
                        depth_write_enabled: Some(write_depth),
                        depth_compare: Some(wgpu::CompareFunction::Greater),
                        stencil: Default::default(),
                        bias: if fragment.is_none() {
                            TRIANGLE_SHADOW_BIAS
                        } else {
                            Default::default()
                        },
                    }),
                    multisample: Default::default(),
                    fragment: fragment.map(|(entry, targets)| wgpu::FragmentState {
                        module: &surface_module,
                        entry_point: Some(entry),
                        compilation_options: Default::default(),
                        targets,
                    }),
                    multiview_mask: None,
                    cache: None,
                })
            };
        let add = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        };
        let keep_transmitted = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::Zero,
            dst_factor: wgpu::BlendFactor::OneMinusSrc,
            operation: wgpu::BlendOperation::Add,
        };
        let transparent_targets = [
            Some(wgpu::ColorTargetState {
                format: TRANSPARENT_SUM_FORMAT,
                blend: Some(wgpu::BlendState {
                    color: add,
                    alpha: add,
                }),
                write_mask: wgpu::ColorWrites::ALL,
            }),
            Some(wgpu::ColorTargetState {
                format: TRANSPARENT_REVEAL_FORMAT,
                blend: Some(wgpu::BlendState {
                    color: keep_transmitted,
                    alpha: keep_transmitted,
                }),
                write_mask: wgpu::ColorWrites::ALL,
            }),
        ];

        let fullscreen_pipeline = |label: &str,
                                   module: &wgpu::ShaderModule,
                                   layout: &wgpu::BindGroupLayout,
                                   fs: &str,
                                   format: wgpu::TextureFormat| {
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &[Some(layout)],
                immediate_size: 0,
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some("fullscreen_vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(fs),
                    compilation_options: Default::default(),
                    targets: &[Some(format.into())],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let present_entry = if color_format.is_srgb() {
            "present_fs"
        } else {
            "present_encode_fs"
        };

        let shading = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("shading"),
            size: size_of::<ShadingUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let shadow_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("shadow"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            compare: Some(wgpu::CompareFunction::GreaterEqual),
            ..Default::default()
        });
        let no_sky_uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("no sky"),
            size: size_of::<SkyUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: false,
        });

        Self {
            color_format,
            occlusion: occlusion.clamped(),
            spheres: impostor_pipeline("spheres", "sphere_vs", "sphere_fs", DEPTH_FORMAT, &gbuffer),
            sticks: impostor_pipeline("sticks", "stick_vs", "stick_fs", DEPTH_FORMAT, &gbuffer),
            cartoon: cartoon_pipeline("cartoon", DEPTH_FORMAT, Some(&gbuffer)),
            cartoon_depth: cartoon_pipeline("cartoon shadows", SHADOW_FORMAT, None),
            surface: surface_pipeline(
                "surfaces",
                &impostor_layout,
                DEPTH_FORMAT,
                true,
                Some(("surface_fs", &gbuffer)),
            ),
            surface_depth: surface_pipeline(
                "surface shadows",
                &impostor_layout,
                SHADOW_FORMAT,
                true,
                None,
            ),
            surface_transparent: surface_pipeline(
                "transparent surfaces",
                &forward_pipeline_layout,
                DEPTH_FORMAT,
                false,
                Some(("surface_transparent_fs", &transparent_targets)),
            ),
            sphere_depth: impostor_pipeline(
                "sphere shadows",
                "sphere_vs",
                "sphere_depth_fs",
                SHADOW_FORMAT,
                &[],
            ),
            stick_depth: impostor_pipeline(
                "stick shadows",
                "stick_vs",
                "stick_depth_fs",
                SHADOW_FORMAT,
                &[],
            ),
            light: fullscreen_pipeline(
                "lighting",
                &shading_module,
                &light_layout,
                "light_fs",
                ACCUM_FORMAT,
            ),
            present: fullscreen_pipeline(
                "present",
                &present_module,
                &present_layout,
                present_entry,
                color_format,
            ),
            globals,
            globals_group,
            scene_layout,
            light_layout,
            forward_layout,
            present_layout,
            shading,
            shadow_sampler,
            key_view: shadow_texture(device, "key shadow", KEY_MAP_SIZE, D2),
            key_stamp: None,
            no_sky_view: shadow_texture(device, "no sky", 1, wgpu::TextureViewDimension::D2Array),
            no_sky_uniform,
        }
    }

    pub fn color_format(&self) -> wgpu::TextureFormat {
        self.color_format
    }

    pub fn occlusion_quality(&self) -> OcclusionQuality {
        self.occlusion
    }

    fn write_globals(&self, queue: &wgpu::Queue, slot: u32, view: View, selected: Option<u32>) {
        let globals = Globals {
            view: view.view.to_cols_array_2d(),
            proj: view.proj.to_cols_array_2d(),
            inv_proj: view.proj.inverse().to_cols_array_2d(),
            viewport: [
                view.size.0,
                view.size.1,
                f32::from(u8::from(view.orthographic)),
                0.0,
            ],
            reserved: [0.0; 4],
            selected: [selected.map_or(0, |a| a + 1), 0, 0, 0],
            highlight: [HIGHLIGHT[0], HIGHLIGHT[1], HIGHLIGHT[2], 1.0],
        };
        queue.write_buffer(
            &self.globals,
            u64::from(slot) * SLOT,
            bytemuck::bytes_of(&globals),
        );
    }

    /// Draws the runs of every layer that belongs in `kind` of pass with its
    /// pipelines, through the globals of `slot`. The transparent pass binds
    /// its group 2 first.
    fn draw_layers(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        layers: &[LayerRuns<'_>],
        slot: u32,
        kind: DrawPass,
    ) {
        let (spheres, sticks, cartoon, surface) = match kind {
            DrawPass::Geometry => (&self.spheres, &self.sticks, &self.cartoon, &self.surface),
            DrawPass::Shadow => (
                &self.sphere_depth,
                &self.stick_depth,
                &self.cartoon_depth,
                &self.surface_depth,
            ),
            DrawPass::Transparent => (
                &self.spheres,
                &self.sticks,
                &self.cartoon,
                &self.surface_transparent,
            ),
        };
        pass.set_bind_group(0, &self.globals_group, &[slot * SLOT as u32]);
        for layer in layers.iter().filter(|l| !l.runs.is_empty()) {
            if layer.layer.is_transparent() != (kind == DrawPass::Transparent) {
                continue;
            }
            pass.set_bind_group(1, &layer.layer.bind_group, &[]);
            let representation = layer.layer.representation();
            if representation.draws_surface() {
                let Some(indices) = &layer.layer.index_buffer else {
                    continue;
                };
                pass.set_pipeline(surface);
                pass.set_index_buffer(indices.slice(..), wgpu::IndexFormat::Uint32);
                for run in &layer.runs {
                    if !run.indices.is_empty() {
                        pass.draw_indexed(run.indices.clone(), 0, 0..1);
                    }
                }
                continue;
            }
            if representation.draws_cartoon() {
                pass.set_pipeline(cartoon);
                for run in &layer.runs {
                    if !run.trace.is_empty() {
                        pass.draw(0..CARTOON_VERTICES, run.trace.clone());
                    }
                }
                continue;
            }
            pass.set_pipeline(spheres);
            for run in &layer.runs {
                if !run.atoms.is_empty() {
                    pass.draw(0..4, run.atoms.clone());
                }
            }
            if layer.layer.representation().draws_sticks() {
                pass.set_pipeline(sticks);
                for run in &layer.runs {
                    if !run.sticks.is_empty() {
                        pass.draw(0..4, run.sticks.clone());
                    }
                }
            }
        }
    }

    /// Depth-only into one shadow map, through the globals of `slot`.
    fn shadow_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        layers: &[LayerRuns<'_>],
        slot: u32,
    ) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("shadow"),
            color_attachments: &[],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: target,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        self.draw_layers(&mut pass, layers, slot, DrawPass::Shadow);
    }

    /// Brings the scene's sky maps up to date, a frame's budget of
    /// directions at a time. Returns the directions now baked.
    fn bake_sky(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        scene: &mut Scene,
    ) -> u32 {
        let Some(bounds) = scene.visible_bounds() else {
            return 0;
        };
        let stamp = SkyStamp {
            generation: scene.generation,
        };
        let quality = self.occlusion;
        let mut sky = match scene.sky.take() {
            Some(sky) if sky.quality == quality => sky,
            _ => SkyMaps::new(device, quality),
        };
        if sky.stamp != Some(stamp) {
            sky.restart(queue, bounds, stamp);
        }
        let budget = (BAKE_ATOMS_PER_FRAME / scene.drawn_impostors().max(1)).max(1);
        let end = (sky.baked + budget).min(quality.directions);
        let size = quality.map_size as f32;
        {
            let layers = scene.layer_runs();
            for i in sky.baked..end {
                let shadow = &sky.views[i as usize];
                let view = View {
                    view: shadow.view,
                    proj: shadow.proj,
                    size: (size, size),
                    orthographic: true,
                };
                self.write_globals(queue, slot_sky(i), view, None);
                self.shadow_pass(encoder, &sky.layer_views[i as usize], &layers, slot_sky(i));
            }
        }
        sky.baked = end;
        scene.sky = Some(sky);
        end
    }

    /// Re-renders the key light's map if the view or the scene changed.
    /// Returns its camera.
    fn update_key_shadow(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        scene: &Scene,
        params: &FrameParams,
    ) -> Option<ShadowView> {
        let bounds = scene.visible_bounds()?;
        let camera = params.camera;
        let world_dir = camera
            .view()
            .inverse()
            .transform_vector3(KEY_DIR.normalize())
            .normalize();
        let shadow = ShadowView::new(world_dir, bounds, KEY_MAP_SIZE);
        let stamp = (scene.uid, scene.generation, camera);
        if self.key_stamp != Some(stamp) {
            let size = KEY_MAP_SIZE as f32;
            let view = View {
                view: shadow.view,
                proj: shadow.proj,
                size: (size, size),
                orthographic: true,
            };
            self.write_globals(queue, SLOT_KEY, view, None);
            self.shadow_pass(encoder, &self.key_view, &scene.layer_runs(), SLOT_KEY);
            self.key_stamp = Some(stamp);
        }
        Some(shadow)
    }

    /// Records one frame of `scene` into `color` (a view of a texture in
    /// [`Renderer::color_format`]) and `targets`, which must be the same size.
    /// Writes uniforms through `queue`, so submit before the next call.
    ///
    /// Drawing the same inputs again refines the picture (one more
    /// antialiasing sample), until [`FrameTargets::converged`].
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        scene: &mut Scene,
        params: &FrameParams,
        color: &wgpu::TextureView,
        targets: &mut FrameTargets,
    ) {
        let look = params.look;
        let terms = look.lighting.terms();

        // 1, 2: what is baked from the scene.
        let sky_baked = if look.lighting.uses_occlusion() {
            self.bake_sky(device, queue, encoder, scene)
        } else {
            0
        };
        let key = if look.lighting.casts_shadows() {
            self.update_key_shadow(queue, encoder, scene, params)
        } else {
            None
        };
        let sky = scene.sky.as_ref().filter(|_| sky_baked > 0);

        // Accumulation: the same inputs as last time make one more sample.
        let frame_key = FrameKey {
            scene: (scene.uid, scene.generation),
            params: *params,
            sky_baked,
        };
        let sample = if targets.last == Some(frame_key) {
            targets.samples
        } else {
            0
        };
        targets.last = Some(frame_key);
        targets.baking = sky.is_some_and(|s| !s.complete());
        let max_samples = look.samples.max(1);
        let weight = 1.0 / (sample.min(max_samples - 1) + 1) as f32;

        // 3: geometry, with a sub-pixel jitter after the first sample.
        let (width, height) = (targets.width as f32, targets.height as f32);
        let camera = &params.camera;
        let view = camera.view();
        let mut proj = camera.projection(width / height);
        if sample > 0 && max_samples > 1 {
            let [jx, jy] = halton(sample % 64 + 1);
            let jitter = Mat4::from_translation(Vec3::new(
                (jx - 0.5) * 2.0 / width,
                (jy - 0.5) * 2.0 / height,
                0.0,
            ));
            proj = jitter * proj;
        }
        let main_view = View {
            view,
            proj,
            size: (width, height),
            orthographic: camera.orthographic,
        };
        self.write_globals(queue, SLOT_VIEW, main_view, params.selected);
        {
            let clear = |view| {
                Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("geometry"),
                color_attachments: &[
                    clear(&targets.normal_view),
                    clear(&targets.albedo_view),
                    // Kept for picking.
                    clear(&targets.id_view),
                ],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &targets.depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            self.draw_layers(
                &mut pass,
                &scene.layer_runs(),
                SLOT_VIEW,
                DrawPass::Geometry,
            );
        }
        let transparent = scene.layer_runs().iter().any(|l| {
            l.layer.is_transparent() && l.layer.index_buffer.is_some() && !l.runs.is_empty()
        });

        // The lighting uniform, for passes 4 and 5.
        let (fog_start, fog_end, depth_jump) = match scene.visible_bounds() {
            Some(b) => {
                let center = -view.transform_point3(b.center).z;
                (
                    center - 0.2 * b.radius,
                    center + b.radius,
                    look.outline_depth_jump * 2.0 * b.radius,
                )
            }
            None => (0.0, 1.0, f32::MAX),
        };
        let (sky_offset, sky_bias) = sky
            .and_then(|s| s.views.first())
            .map_or((0.0, 0.0), ShadowView::bias);
        let (key_matrix, key_offset, key_bias) = key.map_or((Mat4::IDENTITY, 0.0, 0.0), |k| {
            let (offset, bias) = k.bias();
            (k.matrix(), offset, bias)
        });
        let shading = ShadingUniform {
            inv_proj: proj.inverse().to_cols_array_2d(),
            inv_view: view.inverse().to_cols_array_2d(),
            key_matrix: key_matrix.to_cols_array_2d(),
            key_dir: KEY_DIR.normalize().extend(terms.key).to_array(),
            fill_dir: FILL_DIR.normalize().extend(terms.fill).to_array(),
            terms: [
                terms.ambient,
                terms.specular,
                terms.shininess,
                terms.occlusion_power,
            ],
            occlusion: [sky_baked as f32, sky_offset, sky_bias, terms.flat],
            key_shadow: [
                f32::from(u8::from(key.is_some())),
                key_offset,
                key_bias,
                KEY_PENUMBRA,
            ],
            background: [
                look.background[0],
                look.background[1],
                look.background[2],
                look.fog.clamp(0.0, 1.0),
            ],
            fog_outline: [fog_start, fog_end, look.outline_px.max(0.0), depth_jump],
            viewport: [
                width,
                height,
                weight,
                f32::from(u8::from(camera.orthographic)),
            ],
            jitter: {
                let jittered = max_samples > 1 && sample > 0;
                let [hx, hy] = halton(sample);
                [
                    if jittered { sample as f32 } else { 0.0 },
                    OCCLUSION_PENUMBRA,
                    hx,
                    hy,
                ]
            },
            frame: [f32::from(u8::from(transparent)), 0.0, 0.0, 0.0],
        };
        queue.write_buffer(&self.shading, 0, bytemuck::bytes_of(&shading));
        let texture = |binding, view| wgpu::BindGroupEntry {
            binding,
            resource: wgpu::BindingResource::TextureView(view),
        };
        let sky_uniform = sky.map_or(&self.no_sky_uniform, |s| &s.uniform);
        let sky_view = sky.map_or(&self.no_sky_view, |s| &s.array_view);

        // 4: transparent surfaces, lit, against the G-buffer's depth.
        if transparent {
            let forward_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("transparent lighting"),
                layout: &self.forward_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.shading.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: sky_uniform.as_entire_binding(),
                    },
                    texture(6, sky_view),
                    texture(7, &self.key_view),
                    wgpu::BindGroupEntry {
                        binding: 8,
                        resource: wgpu::BindingResource::Sampler(&self.shadow_sampler),
                    },
                ],
            });
            let target = |view, clear| {
                Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear),
                        store: wgpu::StoreOp::Store,
                    },
                })
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("transparent"),
                color_attachments: &[
                    target(&targets.transparent_sum_view, wgpu::Color::TRANSPARENT),
                    target(&targets.transparent_reveal_view, wgpu::Color::WHITE),
                ],
                // Read-only: tested against, not written.
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &targets.depth_view,
                    depth_ops: None,
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_bind_group(2, &forward_group, &[]);
            self.draw_layers(
                &mut pass,
                &scene.layer_runs(),
                SLOT_VIEW,
                DrawPass::Transparent,
            );
        }

        // 5: lighting into the accumulation buffer.
        let (read, write) = (targets.current, 1 - targets.current);
        let light_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lighting"),
            layout: &self.light_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.shading.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: sky_uniform.as_entire_binding(),
                },
                texture(2, &targets.depth_view),
                texture(3, &targets.normal_view),
                texture(4, &targets.albedo_view),
                texture(5, &targets.accum_views[read]),
                texture(6, sky_view),
                texture(7, &self.key_view),
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: wgpu::BindingResource::Sampler(&self.shadow_sampler),
                },
                texture(9, &targets.transparent_sum_view),
                texture(10, &targets.transparent_reveal_view),
            ],
        });
        fullscreen_pass(
            encoder,
            "lighting",
            &targets.accum_views[write],
            &self.light,
            &light_group,
        );

        // 6: present.
        let present_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("present"),
            layout: &self.present_layout,
            entries: &[texture(0, &targets.accum_views[write])],
        });
        fullscreen_pass(encoder, "present", color, &self.present, &present_group);

        targets.current = write;
        targets.samples = sample + 1;
    }
}

fn fullscreen_pass(
    encoder: &mut wgpu::CommandEncoder,
    label: &str,
    target: &wgpu::TextureView,
    pipeline: &wgpu::RenderPipeline,
    group: &wgpu::BindGroup,
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, group, &[]);
    pass.draw(0..3, 0..1);
}

/// The per-size targets of a viewport: the G-buffer (normal, albedo, atom
/// ids, depth), the transparent surfaces' two targets and the accumulation
/// buffers. The id target keeps the last
/// frame's atom ids for [`FrameTargets::read_id`].
#[derive(Debug)]
pub struct FrameTargets {
    pub width: u32,
    pub height: u32,
    id: wgpu::Texture,
    id_view: wgpu::TextureView,
    depth_view: wgpu::TextureView,
    normal_view: wgpu::TextureView,
    albedo_view: wgpu::TextureView,
    transparent_sum_view: wgpu::TextureView,
    transparent_reveal_view: wgpu::TextureView,
    accum_views: [wgpu::TextureView; 2],
    /// Which accumulation buffer holds the latest frame.
    current: usize,
    readback: wgpu::Buffer,
    /// Samples accumulated for `last`.
    samples: u32,
    last: Option<FrameKey>,
    /// The last frame's occlusion was still being baked.
    baking: bool,
}

fn texture(
    device: &wgpu::Device,
    label: &str,
    (width, height): (u32, u32),
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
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
        usage,
        view_formats: &[],
    })
}

impl FrameTargets {
    pub fn new(device: &wgpu::Device, width: u32, height: u32) -> Self {
        let size = (width.max(1), height.max(1));
        let attachment = wgpu::TextureUsages::RENDER_ATTACHMENT;
        let sampled = attachment | wgpu::TextureUsages::TEXTURE_BINDING;
        let view = |label, format| {
            texture(device, label, size, format, sampled).create_view(&Default::default())
        };
        let id = texture(
            device,
            "atom ids",
            size,
            ID_FORMAT,
            attachment | wgpu::TextureUsages::COPY_SRC,
        );
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("pick readback"),
            size: u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Self {
            width: size.0,
            height: size.1,
            id_view: id.create_view(&Default::default()),
            id,
            depth_view: view("depth", DEPTH_FORMAT),
            normal_view: view("normals", NORMAL_FORMAT),
            albedo_view: view("albedo", ALBEDO_FORMAT),
            transparent_sum_view: view("transparent colour", TRANSPARENT_SUM_FORMAT),
            transparent_reveal_view: view("transparent reveal", TRANSPARENT_REVEAL_FORMAT),
            accum_views: [
                view("accumulation", ACCUM_FORMAT),
                view("accumulation", ACCUM_FORMAT),
            ],
            current: 0,
            readback,
            samples: 0,
            last: None,
            baking: false,
        }
    }

    /// Whether drawing the same inputs again would change nothing: every
    /// sample of the look is in and the occlusion is fully baked.
    pub fn converged(&self) -> bool {
        self.last
            .is_some_and(|key| !self.baking && self.samples >= key.params.look.samples.max(1))
    }

    /// Samples accumulated into the current picture.
    pub fn samples(&self) -> u32 {
        self.samples
    }

    /// Forget the accumulated picture: the next frame starts over.
    pub fn restart(&mut self) {
        self.last = None;
        self.samples = 0;
    }

    /// The global atom index drawn at pixel `(x, y)` in the last frame, or
    /// `None` for background or outside. Blocks until the GPU has copied it
    /// (desktop only; about a frame's latency at most).
    pub fn read_id(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        x: f32,
        y: f32,
    ) -> Option<u32> {
        if !(x >= 0.0 && y >= 0.0 && x < self.width as f32 && y < self.height as f32) {
            return None;
        }
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.id,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: x as u32,
                    y: y as u32,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: None,
                    rows_per_image: None,
                },
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        let bytes = map_and_read(device, &self.readback, 4);
        let id = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        id.checked_sub(1)
    }
}

fn map_and_read(device: &wgpu::Device, buffer: &wgpu::Buffer, len: u64) -> Vec<u8> {
    let slice = buffer.slice(..len);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        tx.send(result).ok();
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("waiting for a readback");
    rx.recv()
        .expect("map_async callback ran")
        .expect("mapping a readback buffer");
    let bytes = slice
        .get_mapped_range()
        .expect("reading the mapped range")
        .to_vec();
    buffer.unmap();
    bytes
}

/// What a pick found: the pose and the global atom index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pick {
    pub pose: PoseId,
    pub atom: u32,
}

/// Reads the atom under pixel `(x, y)` from the last frame drawn into
/// `targets` and maps it to its pose.
pub fn pick(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    targets: &FrameTargets,
    scene: &Scene,
    x: f32,
    y: f32,
) -> Option<Pick> {
    let atom = targets.read_id(device, queue, x, y)?;
    Some(Pick {
        pose: scene.pose_of_atom(atom)?,
        atom,
    })
}

/// An RGBA8 image, rows top to bottom, no padding. Bytes are sRGB-encoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Image {
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        [
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ]
    }
}

/// A colour texture plus [`FrameTargets`]: for tests, benchmarks, figures
/// and the CLI.
#[derive(Debug)]
pub struct OffscreenTarget {
    color: wgpu::Texture,
    color_view: wgpu::TextureView,
    pub frame: FrameTargets,
}

/// Frames [`OffscreenTarget::render_converged`] draws at most: every sample,
/// plus a frame per baked occlusion direction in the worst case.
const MAX_CONVERGE_FRAMES: u32 = 512;

impl OffscreenTarget {
    /// For a renderer created with [`OFFSCREEN_FORMAT`].
    pub fn new(device: &wgpu::Device, width: u32, height: u32) -> Self {
        let frame = FrameTargets::new(device, width, height);
        let color = texture(
            device,
            "offscreen colour",
            (frame.width, frame.height),
            OFFSCREEN_FORMAT,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        Self {
            color_view: color.create_view(&Default::default()),
            color,
            frame,
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.frame.width, self.frame.height)
    }

    /// Records and submits one frame (one more sample, if nothing changed
    /// since the last). Does not wait for it.
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut Renderer,
        scene: &mut Scene,
        params: &FrameParams,
    ) -> wgpu::SubmissionIndex {
        let mut encoder = device.create_command_encoder(&Default::default());
        renderer.draw(
            device,
            queue,
            &mut encoder,
            scene,
            params,
            &self.color_view,
            &mut self.frame,
        );
        queue.submit([encoder.finish()])
    }

    /// Renders from scratch until the picture converges (every sample of the
    /// look, the occlusion fully baked): the still-image quality, for
    /// figures. Returns the frames drawn.
    pub fn render_converged(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut Renderer,
        scene: &mut Scene,
        params: &FrameParams,
    ) -> u32 {
        self.frame.restart();
        let mut frames = 0;
        while frames < MAX_CONVERGE_FRAMES {
            self.render(device, queue, renderer, scene, params);
            frames += 1;
            if self.frame.converged() {
                break;
            }
        }
        frames
    }

    /// Copies the colour target back (waits for the GPU).
    pub fn read_rgba(&self, device: &wgpu::Device, queue: &wgpu::Queue) -> Image {
        let (width, height) = self.size();
        let row = width * 4;
        let padded = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("colour readback"),
            size: u64::from(padded * height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.color,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        let bytes = map_and_read(device, &buffer, u64::from(padded * height));
        let mut rgba = Vec::with_capacity((row * height) as usize);
        for y in 0..height {
            let start = (y * padded) as usize;
            rgba.extend_from_slice(&bytes[start..start + row as usize]);
        }
        Image {
            width,
            height,
            rgba,
        }
    }
}

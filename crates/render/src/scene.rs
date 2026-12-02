//! The arena on the GPU: positions uploaded as-is, one byte of element per
//! atom, and the [layers](crate::layer) that say what is drawn and how, each
//! with per-pose draw ranges.

use std::fmt;
use std::num::NonZeroU64;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use mold_mol::{Arena, PoseId};
use wgpu::util::DeviceExt as _;

use crate::camera::BoundingSphere;
use crate::layer::{Context, Layer, LayerData, PoseScope, orient_trace, preset};
use crate::renderer::Renderer;
use crate::shadow::SkyMaps;
use crate::style::Representation;

/// Distinguishes scenes in the renderer's caches.
static NEXT_SCENE: AtomicU64 = AtomicU64::new(1);

/// Added to the bounds of atom centres: about the largest van der Waals
/// radius drawn.
pub(crate) const BOUNDS_PAD: f32 = 2.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneError {
    /// The arena is larger than one storage binding of this device.
    TooLarge { bytes: u64, limit: u64 },
}

impl fmt::Display for SceneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { bytes, limit } => write!(
                f,
                "the scene needs a {bytes}-byte storage buffer; this GPU allows {limit}"
            ),
        }
    }
}

impl std::error::Error for SceneError {}

/// The shaders' per-layer uniform.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct LayerUniform {
    /// x: sphere scale (of the vdW radius), y: minimum sphere radius,
    /// z: stick radius.
    radii: [f32; 4],
    /// x: opacity.
    material: [f32; 4],
}

pub(crate) const LAYER_UNIFORM_SIZE: u64 = size_of::<LayerUniform>() as u64;

/// One layer on the GPU.
#[derive(Debug)]
pub(crate) struct GpuLayer {
    pub layer: Layer,
    pub bind_group: wgpu::BindGroup,
    /// Global atom indices drawn (kept for the bounds after a move).
    atoms: Vec<u32>,
    pose_atoms: Vec<Range<u32>>,
    pose_sticks: Vec<Range<u32>>,
    pose_trace: Vec<Range<u32>>,
    pose_indices: Vec<Range<u32>>,
    /// Surface layers: three vertex indices per triangle.
    pub index_buffer: Option<wgpu::Buffer>,
    /// Cartoon layers: the trace records (re-oriented after a move) and
    /// their buffer.
    trace: Vec<[u32; 4]>,
    trace_buffer: Option<wgpu::Buffer>,
    /// Per pose: the sphere around this layer's atom centres in it.
    pose_bounds: Vec<Option<BoundingSphere>>,
}

impl GpuLayer {
    pub fn representation(&self) -> Representation {
        self.layer.style.representation
    }

    /// Drawn in the transparent pass, not into the G-buffer or the shadows.
    pub fn is_transparent(&self) -> bool {
        self.layer.style.is_transparent()
    }
}

/// One layer's draw calls: maximal runs of consecutive drawn poses, as
/// ranges of the layer's atoms and stick instances.
#[derive(Debug)]
pub(crate) struct LayerRuns<'a> {
    pub layer: &'a GpuLayer,
    pub runs: Vec<DrawRun>,
}

/// Atoms, sticks, cartoon segments and surface indices drawn by one draw
/// call each (layer-local ranges).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DrawRun {
    pub atoms: Range<u32>,
    pub sticks: Range<u32>,
    pub trace: Range<u32>,
    pub indices: Range<u32>,
}

/// One arena's atoms on the GPU, drawn as layers. Holds no CPU copy of
/// coordinates: they live in the arena only (per-pose bounding spheres are
/// kept, for framing and for the shadow cameras).
#[derive(Debug)]
pub struct Scene {
    positions: wgpu::Buffer,
    elements: wgpu::Buffer,
    atom_count: u32,
    /// Per pose: its atoms (global indices).
    pose_atoms: Vec<Range<u32>>,
    context: Context,
    layers: Vec<GpuLayer>,
    visible: Vec<bool>,
    /// Unique per scene, for the renderer's caches.
    pub(crate) uid: u64,
    /// Bumped by every change to what is drawn or where (layers,
    /// visibility, positions): anything baked from the scene is stale after it.
    pub(crate) generation: u64,
    /// Ambient occlusion baked for this scene (the renderer fills it).
    pub(crate) sky: Option<SkyMaps>,
}

impl Scene {
    /// Uploads `arena`, drawn whole in the default representation
    /// ([`preset::whole`]). Bonds come from the arena; poses without any
    /// (PDB, mmCIF) get distance-guessed single bonds.
    pub fn new(
        device: &wgpu::Device,
        renderer: &Renderer,
        arena: &Arena,
    ) -> Result<Self, SceneError> {
        Self::with_layers(
            device,
            renderer,
            arena,
            &preset::whole(Representation::default()),
        )
    }

    /// Uploads `arena`, drawn as `layers`.
    pub fn with_layers(
        device: &wgpu::Device,
        renderer: &Renderer,
        arena: &Arena,
        layers: &[Layer],
    ) -> Result<Self, SceneError> {
        let atoms = arena.atom_count();
        let limit = device.limits().max_storage_buffer_binding_size;
        let position_bytes = (atoms * size_of::<[f32; 3]>()) as u64;
        if position_bytes > limit {
            return Err(SceneError::TooLarge {
                bytes: position_bytes,
                limit,
            });
        }
        // Storage buffers cannot be empty; the padding is never read.
        let mut flat: &[f32] = arena.positions_flat();
        let empty = [0f32; 4];
        if flat.is_empty() {
            flat = &empty;
        }
        let positions = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("positions"),
            contents: bytemuck::cast_slice(flat),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });
        // One byte per atom, four to a u32.
        let mut elements: Vec<u8> = arena.elements().iter().map(|e| e.0).collect();
        elements.resize(elements.len().next_multiple_of(4).max(4), 0);
        let elements = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("elements"),
            contents: &elements,
            usage: wgpu::BufferUsages::STORAGE,
        });
        let pose_atoms: Vec<Range<u32>> = arena
            .poses()
            .iter()
            .map(|p| p.atoms.start as u32..p.atoms.end as u32)
            .collect();
        let mut scene = Self {
            positions,
            elements,
            atom_count: atoms as u32,
            visible: vec![true; pose_atoms.len()],
            pose_atoms,
            context: Context::new(arena),
            layers: Vec::new(),
            uid: NEXT_SCENE.fetch_add(1, Ordering::Relaxed),
            generation: 0,
            sky: None,
        };
        scene.set_layers(device, renderer, arena, layers);
        Ok(scene)
    }

    /// Replaces what is drawn. `arena` must be the one this scene was built
    /// from. Costs a pass over the arena and an upload per layer.
    pub fn set_layers(
        &mut self,
        device: &wgpu::Device,
        renderer: &Renderer,
        arena: &Arena,
        layers: &[Layer],
    ) {
        assert_eq!(arena.atom_count(), self.atom_count as usize, "same arena");
        self.layers = layers
            .iter()
            .map(|layer| {
                let data = LayerData::build(arena, &self.context, layer);
                self.upload_layer(device, renderer, arena, layer, data)
            })
            .collect();
        self.generation += 1;
    }

    fn upload_layer(
        &self,
        device: &wgpu::Device,
        renderer: &Renderer,
        arena: &Arena,
        layer: &Layer,
        data: LayerData,
    ) -> GpuLayer {
        fn storage<T: bytemuck::Pod + Default>(
            device: &wgpu::Device,
            label: &str,
            items: &[T],
        ) -> wgpu::Buffer {
            let pad = [T::default()];
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(label),
                contents: bytemuck::cast_slice(if items.is_empty() { &pad } else { items }),
                usage: wgpu::BufferUsages::STORAGE,
            })
        }
        let radii = layer.style.representation.radii();
        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("layer"),
            contents: bytemuck::bytes_of(&LayerUniform {
                radii: [
                    radii.sphere_scale,
                    radii.sphere_min,
                    radii.stick_radius,
                    0.0,
                ],
                material: [layer.style.opacity, 0.0, 0.0, 0.0],
            }),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let atoms = storage(device, "layer atoms", &data.atoms);
        // A cartoon layer binds its trace records and their colours where
        // the impostor layers bind sticks and atom colours; a surface layer
        // binds its vertices there.
        let cartoon = layer.style.representation.draws_cartoon();
        let surface = layer.style.representation.draws_surface();
        let colors = if cartoon {
            storage(device, "trace colours", &data.trace_colors)
        } else {
            storage(device, "layer colours", &data.colors)
        };
        let sticks = if cartoon {
            let pad = [[0u32; 4]];
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("trace"),
                contents: bytemuck::cast_slice(if data.trace.is_empty() {
                    &pad
                } else {
                    &data.trace
                }),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            })
        } else if surface {
            storage(device, "surface vertices", &data.surface_vertices)
        } else {
            storage(device, "layer sticks", &data.sticks)
        };
        let index_buffer = (surface && !data.surface_indices.is_empty()).then(|| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("surface indices"),
                contents: bytemuck::cast_slice(&data.surface_indices),
                usage: wgpu::BufferUsages::INDEX,
            })
        });
        fn entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
            wgpu::BindGroupEntry {
                binding,
                resource: buffer.as_entire_binding(),
            }
        }
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("layer"),
            layout: &renderer.scene_layout,
            entries: &[
                entry(0, &self.positions),
                entry(1, &self.elements),
                entry(2, &atoms),
                entry(3, &colors),
                entry(4, &sticks),
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &uniform,
                        offset: 0,
                        size: NonZeroU64::new(LAYER_UNIFORM_SIZE),
                    }),
                },
            ],
        });
        GpuLayer {
            layer: layer.clone(),
            bind_group,
            pose_bounds: data.pose_bounds(arena),
            atoms: data.atoms,
            pose_atoms: data.pose_atoms,
            pose_sticks: data.pose_sticks,
            pose_trace: data.pose_trace,
            pose_indices: data.pose_indices,
            index_buffer,
            trace_buffer: (cartoon && !data.trace.is_empty()).then_some(sticks),
            trace: data.trace,
        }
    }

    /// The layers drawn, in order.
    pub fn layers(&self) -> impl ExactSizeIterator<Item = &Layer> {
        self.layers.iter().map(|l| &l.layer)
    }

    pub fn atom_count(&self) -> u32 {
        self.atom_count
    }

    /// Bonds of every pose (from the arena, or guessed).
    pub fn bond_count(&self) -> u32 {
        self.context.topology.bonds.len() as u32
    }

    /// Poses whose bonds were guessed from distances (the arena had none).
    pub fn guessed_bond_poses(&self) -> usize {
        self.context.topology.guessed_poses
    }

    pub fn pose_count(&self) -> usize {
        self.pose_atoms.len()
    }

    /// Re-uploads the coordinates after an in-place change in the arena
    /// (e.g. superposition). The topology must be the one this scene was
    /// built from. Layers keep their atoms (a pocket is not re-taken) and
    /// the secondary structure is not re-assigned; cartoons follow the new
    /// coordinates, and surfaces move with their atoms (each vertex keeps
    /// its offset from its atom; [`Scene::set_layers`] recomputes them).
    pub fn update_positions(&mut self, queue: &wgpu::Queue, arena: &Arena) {
        assert_eq!(arena.atom_count(), self.atom_count as usize, "same arena");
        if self.atom_count > 0 {
            queue.write_buffer(
                &self.positions,
                0,
                bytemuck::cast_slice(arena.positions_flat()),
            );
        }
        for layer in &mut self.layers {
            let data = LayerData {
                atoms: std::mem::take(&mut layer.atoms),
                pose_atoms: std::mem::take(&mut layer.pose_atoms),
                ..Default::default()
            };
            layer.pose_bounds = data.pose_bounds(arena);
            layer.atoms = data.atoms;
            layer.pose_atoms = data.pose_atoms;
            if let Some(buffer) = &layer.trace_buffer {
                orient_trace(&mut layer.trace, arena.positions());
                queue.write_buffer(buffer, 0, bytemuck::cast_slice(&layer.trace));
            }
        }
        self.generation += 1;
    }

    /// Bumped by every change that invalidates what was baked from the
    /// scene (layers, visibility, positions).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn is_visible(&self, pose: PoseId) -> bool {
        self.visible.get(pose.0 as usize).copied().unwrap_or(false)
    }

    /// Shows or hides one pose in the layers drawn for each pose. Layers
    /// scoped to one pose ([`PoseScope::Only`]) are drawn regardless.
    /// Unknown poses are ignored.
    pub fn set_visible(&mut self, pose: PoseId, visible: bool) {
        if let Some(v) = self.visible.get_mut(pose.0 as usize)
            && *v != visible
        {
            *v = visible;
            self.generation += 1;
        }
    }

    /// Shows every pose (`None`) or exactly one.
    pub fn show_only(&mut self, pose: Option<PoseId>) {
        let mut changed = false;
        for (i, v) in self.visible.iter_mut().enumerate() {
            let shown = pose.is_none_or(|p| p.0 as usize == i);
            changed |= *v != shown;
            *v = shown;
        }
        if changed {
            self.generation += 1;
        }
    }

    /// Shows exactly `poses` (unknown ones are ignored). Layers scoped to one
    /// pose ([`PoseScope::Only`]) are drawn regardless.
    pub fn show_poses(&mut self, poses: &[PoseId]) {
        let mut changed = false;
        for (i, v) in self.visible.iter_mut().enumerate() {
            let shown = poses.iter().any(|p| p.0 as usize == i);
            changed |= *v != shown;
            *v = shown;
        }
        if changed {
            self.generation += 1;
        }
    }

    /// Bounds of what "fit these poses" frames: the ligands of `poses` (see
    /// [`focus::focus_bounds`](crate::focus::focus_bounds)), never a shared
    /// receptor drawn with them, shown or not. `arena` must be the one this
    /// scene was built from.
    pub fn focus_bounds(&self, arena: &Arena, poses: &[PoseId]) -> Option<BoundingSphere> {
        crate::focus::focus_bounds(arena, &self.context.classes, poses)
    }

    /// The pose a global atom index (e.g. a pick) belongs to.
    pub fn pose_of_atom(&self, atom: u32) -> Option<PoseId> {
        pose_index(&self.pose_atoms, atom).map(|i| PoseId(i as u32))
    }

    /// Per pose: whether `layer` draws it this frame.
    fn drawn(&self, layer: &GpuLayer) -> Vec<bool> {
        match layer.layer.poses {
            PoseScope::Only(p) => (0..self.pose_count()).map(|i| i == p.0 as usize).collect(),
            PoseScope::Each => self.visible.clone(),
        }
    }

    /// What to draw, per layer: maximal runs of consecutive drawn poses.
    pub(crate) fn layer_runs(&self) -> Vec<LayerRuns<'_>> {
        self.layers
            .iter()
            .map(|layer| LayerRuns {
                layer,
                runs: draw_runs(
                    &self.drawn(layer),
                    [
                        &layer.pose_atoms,
                        &layer.pose_sticks,
                        &layer.pose_trace,
                        &layer.pose_indices,
                    ],
                ),
            })
            .collect()
    }

    /// Bounds of what is drawn, padded by about the largest van der Waals
    /// radius. `None` if nothing is. Merged from per-pose spheres, so it
    /// needs no coordinates.
    pub fn visible_bounds(&self) -> Option<BoundingSphere> {
        let mut sphere: Option<BoundingSphere> = None;
        for layer in &self.layers {
            let drawn = self.drawn(layer);
            for (bounds, _) in layer
                .pose_bounds
                .iter()
                .zip(&drawn)
                .filter(|(_, shown)| **shown)
            {
                let Some(next) = *bounds else { continue };
                sphere = Some(match sphere {
                    None => next,
                    Some(s) => merge(s, next),
                });
            }
        }
        sphere.map(|s| BoundingSphere {
            center: s.center,
            radius: s.radius + BOUNDS_PAD,
        })
    }

    /// Primitives drawn per pass (atoms and sticks where a layer draws them,
    /// a cartoon residue counted as 16 impostors' worth and 8 surface
    /// triangles as one): what a shadow pass costs.
    pub fn drawn_impostors(&self) -> u32 {
        self.layer_runs()
            .iter()
            .flat_map(|l| {
                let rep = l.layer.representation();
                l.runs.iter().map(move |r| {
                    let spheres = if rep.draws_spheres() {
                        r.atoms.len()
                    } else {
                        0
                    };
                    let sticks = if rep.draws_sticks() {
                        r.sticks.len()
                    } else {
                        0
                    };
                    (spheres + sticks + 16 * r.trace.len() + r.indices.len() / 24) as u32
                })
            })
            .sum()
    }
}

/// `ranges`: per pose, its atoms, sticks, trace records and surface indices.
fn draw_runs(drawn: &[bool], ranges: [&[Range<u32>]; 4]) -> Vec<DrawRun> {
    let mut runs: Vec<DrawRun> = Vec::new();
    let mut previous_drawn = false;
    for (i, &shown) in drawn.iter().enumerate() {
        let [atoms, sticks, trace, indices] = ranges.map(|r| r[i].clone());
        // A pose with nothing in this layer neither draws nor breaks a run:
        // its ranges are empty, so the runs on each side are contiguous.
        if atoms.is_empty() && sticks.is_empty() && trace.is_empty() && indices.is_empty() {
            continue;
        }
        if shown {
            match runs.last_mut() {
                Some(run) if previous_drawn => {
                    run.atoms.end = atoms.end;
                    run.sticks.end = sticks.end;
                    run.trace.end = trace.end;
                    run.indices.end = indices.end;
                }
                _ => runs.push(DrawRun {
                    atoms,
                    sticks,
                    trace,
                    indices,
                }),
            }
        }
        previous_drawn = shown;
    }
    runs
}

fn pose_index(poses: &[Range<u32>], atom: u32) -> Option<usize> {
    let i = poses.partition_point(|r| r.end <= atom);
    (i < poses.len() && poses[i].contains(&atom)).then_some(i)
}

fn merge(a: BoundingSphere, b: BoundingSphere) -> BoundingSphere {
    let offset = b.center - a.center;
    let d = offset.length();
    if d + b.radius <= a.radius {
        return a;
    }
    if d + a.radius <= b.radius {
        return b;
    }
    let radius = (d + a.radius + b.radius) * 0.5;
    let center = a.center + offset * ((radius - a.radius) / d.max(1e-6));
    BoundingSphere { center, radius }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::Vec3;

    #[test]
    fn pose_lookup() {
        let poses = [0..3, 3..3, 3..10];
        assert_eq!(pose_index(&poses, 0), Some(0));
        assert_eq!(pose_index(&poses, 2), Some(0));
        assert_eq!(pose_index(&poses, 3), Some(2));
        assert_eq!(pose_index(&poses, 9), Some(2));
        assert_eq!(pose_index(&poses, 10), None);
    }

    fn run(atoms: Range<u32>, sticks: Range<u32>) -> DrawRun {
        DrawRun {
            atoms,
            sticks,
            trace: 0..0,
            indices: 0..0,
        }
    }

    /// `draw_runs` with no cartoon or surface.
    fn runs_of(drawn: &[bool], atoms: &[Range<u32>], sticks: &[Range<u32>]) -> Vec<DrawRun> {
        let none = vec![0..0; atoms.len()];
        draw_runs(drawn, [atoms, sticks, &none, &none])
    }

    #[test]
    fn visible_poses_merge_into_runs() {
        let atoms = [0..10, 10..25, 25..30, 30..42];
        let sticks = [0..9, 9..23, 23..27, 27..38];
        let all = runs_of(&[true; 4], &atoms, &sticks);
        assert_eq!(all, vec![run(0..42, 0..38)]);
        let some = runs_of(&[true, false, true, true], &atoms, &sticks);
        assert_eq!(some, vec![run(0..10, 0..9), run(25..42, 23..38)]);
        assert!(runs_of(&[false; 4], &atoms, &sticks).is_empty());
    }

    #[test]
    fn a_pose_with_nothing_in_the_layer_does_not_split_a_run() {
        // Pose 1 has no ligand (a receptor-only pose): hiding it or not,
        // poses 0 and 2 are contiguous in the layer.
        let atoms = [0..30, 30..30, 30..60];
        let sticks = [0..32, 32..32, 32..64];
        let runs = runs_of(&[true, false, true], &atoms, &sticks);
        assert_eq!(runs, vec![run(0..60, 0..64)]);
    }

    #[test]
    fn merged_sphere_contains_both() {
        let a = BoundingSphere {
            center: Vec3::ZERO,
            radius: 2.0,
        };
        let b = BoundingSphere {
            center: Vec3::new(10.0, 0.0, 0.0),
            radius: 3.0,
        };
        let m = merge(a, b);
        assert!((m.center - Vec3::new(5.5, 0.0, 0.0)).length() < 1e-5);
        assert!((m.radius - 7.5).abs() < 1e-5);
        assert_eq!(merge(m, a), m);
    }
}

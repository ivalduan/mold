//! Shadow cameras and the baked sky occlusion.
//!
//! Ambient occlusion is computed the way ChimeraX's "soft" lighting does it:
//! the scene is rendered depth-only from many directions over the sky
//! (orthographic, around its bounding sphere), and the lighting pass asks
//! each map whether a point sees that piece of sky. The maps depend on the
//! scene and the representation, not on the view, so they are baked once —
//! a few directions per frame — and reused while the camera moves. That
//! gives occlusion that is exact at the scale of the maps, stable under
//! motion, and free of the halos of screen-space methods.

use glam::{Mat4, Vec3};

use crate::camera::BoundingSphere;
use crate::look::{MAX_OCCLUSION_DIRECTIONS, OcclusionQuality, sky_directions};
use crate::style::Representation;

/// Format of every shadow map: 16 bits over a scene's diameter is well
/// under 0.01 Å for anything that fits on a screen.
pub(crate) const SHADOW_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth16Unorm;

/// An orthographic camera looking at `bounds` from direction `dir`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ShadowView {
    pub view: Mat4,
    pub proj: Mat4,
    /// World size of one texel, Å.
    pub texel: f32,
    /// Depth (NDC) per Å along the view.
    pub depth_per_angstrom: f32,
}

impl ShadowView {
    /// `dir`: unit, from the scene towards the light.
    pub fn new(dir: Vec3, bounds: BoundingSphere, map_size: u32) -> Self {
        let r = bounds.radius.max(1e-3);
        let eye = bounds.center + dir * (2.0 * r);
        let up = if dir.y.abs() > 0.99 { Vec3::X } else { Vec3::Y };
        let view = glam::camera::rh::view::look_at_mat4(eye, bounds.center, up);
        // Reversed Z over the slab [r, 3r] in front of the eye.
        let proj = glam::camera::rh::proj::directx::orthographic(-r, r, -r, r, 3.0 * r, r);
        Self {
            view,
            proj,
            texel: 2.0 * r / map_size as f32,
            depth_per_angstrom: 1.0 / (2.0 * r),
        }
    }

    pub fn matrix(&self) -> Mat4 {
        self.proj * self.view
    }

    /// Normal offset (Å) and depth bias (NDC) that keep a surface from
    /// shadowing itself through the map's resolution.
    pub fn bias(&self) -> (f32, f32) {
        let normal_offset = 1.5 * self.texel;
        let depth = (0.75 * self.texel) * self.depth_per_angstrom + 2.0 / 65535.0;
        (normal_offset, depth)
    }
}

/// The shaders' `Sky` uniform.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct SkyUniform {
    pub dirs: [[f32; 4]; MAX_OCCLUSION_DIRECTIONS as usize],
    pub matrices: [[[f32; 4]; 4]; MAX_OCCLUSION_DIRECTIONS as usize],
}

/// What a bake is valid for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SkyStamp {
    pub generation: u64,
    pub representation: Representation,
}

/// One scene's baked sky: a depth map per direction, and the uniform the
/// lighting pass reads them with.
#[derive(Debug)]
pub(crate) struct SkyMaps {
    pub quality: OcclusionQuality,
    pub array_view: wgpu::TextureView,
    pub layer_views: Vec<wgpu::TextureView>,
    pub uniform: wgpu::Buffer,
    pub dirs: Vec<Vec3>,
    pub views: Vec<ShadowView>,
    /// Directions `0..baked` hold a current map.
    pub baked: u32,
    pub stamp: Option<SkyStamp>,
}

impl SkyMaps {
    pub fn new(device: &wgpu::Device, quality: OcclusionQuality) -> Self {
        let quality = quality.clamped();
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("sky occlusion maps"),
            size: wgpu::Extent3d {
                width: quality.map_size,
                height: quality.map_size,
                depth_or_array_layers: quality.directions,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: SHADOW_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let array_view = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("sky occlusion maps"),
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        let layer_views = (0..quality.directions)
            .map(|layer| {
                texture.create_view(&wgpu::TextureViewDescriptor {
                    label: Some("sky occlusion map"),
                    dimension: Some(wgpu::TextureViewDimension::D2),
                    base_array_layer: layer,
                    array_layer_count: Some(1),
                    ..Default::default()
                })
            })
            .collect();
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sky"),
            size: size_of::<SkyUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            quality,
            array_view,
            layer_views,
            uniform,
            dirs: sky_directions(quality.directions),
            views: Vec::new(),
            baked: 0,
            stamp: None,
        }
    }

    pub fn complete(&self) -> bool {
        self.baked >= self.quality.directions
    }

    /// Starts over for new bounds: new cameras, nothing baked.
    pub fn restart(&mut self, queue: &wgpu::Queue, bounds: BoundingSphere, stamp: SkyStamp) {
        self.views = self
            .dirs
            .iter()
            .map(|&d| ShadowView::new(d, bounds, self.quality.map_size))
            .collect();
        let mut uniform = SkyUniform {
            dirs: [[0.0; 4]; MAX_OCCLUSION_DIRECTIONS as usize],
            matrices: [[[0.0; 4]; 4]; MAX_OCCLUSION_DIRECTIONS as usize],
        };
        for (i, (dir, view)) in self.dirs.iter().zip(&self.views).enumerate() {
            uniform.dirs[i] = dir.extend(0.0).to_array();
            uniform.matrices[i] = view.matrix().to_cols_array_2d();
        }
        queue.write_buffer(&self.uniform, 0, bytemuck::bytes_of(&uniform));
        self.baked = 0;
        self.stamp = Some(stamp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_view_keeps_the_sphere_inside_its_slab() {
        let bounds = BoundingSphere {
            center: Vec3::new(3.0, -1.0, 7.0),
            radius: 10.0,
        };
        for dir in sky_directions(16) {
            let m = ShadowView::new(dir, bounds, 512).matrix();
            for probe in [
                Vec3::X,
                -Vec3::X,
                Vec3::Y,
                -Vec3::Y,
                Vec3::Z,
                -Vec3::Z,
                dir,
                -dir,
            ] {
                let clip = m * (bounds.center + probe * bounds.radius).extend(1.0);
                assert!(clip.x.abs() <= 1.0 + 1e-4 && clip.y.abs() <= 1.0 + 1e-4);
                assert!(clip.z >= -1e-4 && clip.z <= 1.0 + 1e-4, "{clip}");
            }
            // The side facing the light is nearer it: larger reversed depth.
            let towards = m * (bounds.center + dir * bounds.radius).extend(1.0);
            let away = m * (bounds.center - dir * bounds.radius).extend(1.0);
            assert!(towards.z > away.z);
            assert!((towards.z - 1.0).abs() < 1e-4 && away.z.abs() < 1e-4);
        }
    }
}

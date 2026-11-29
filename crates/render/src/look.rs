//! How a frame is lit and finished: the lighting model, ambient occlusion,
//! silhouettes, depth cueing and the background. Independent of the scene
//! and of its layers; changing it re-uploads nothing per atom.
//!
//! The presets follow what structural-biology figures use: a soft,
//! occlusion-dominated light that shows the shape of a surface, a
//! key light with cast shadows for depth, and a flat illustrative style with
//! heavy outlines.

/// The lighting model. See [`Look`] for the rest of the frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Lighting {
    /// A headlight and a fill light, no occlusion: the cheapest, for
    /// debugging and very large scenes.
    Simple,
    /// Light from the whole sky, occluded per direction: pockets and
    /// crevices darken, exposed surfaces stay bright. A weak key light keeps
    /// the curvature readable. The default.
    #[default]
    Soft,
    /// Soft plus a key light from the upper left that casts shadows.
    Full,
    /// Flat colour shaded only by occlusion, with heavy outlines: the
    /// illustrative style of cell and molecule paintings.
    Illustrative,
}

impl Lighting {
    pub const ALL: [Lighting; 4] = [Self::Simple, Self::Soft, Self::Full, Self::Illustrative];

    pub fn label(self) -> &'static str {
        match self {
            Self::Simple => "Simple",
            Self::Soft => "Soft",
            Self::Full => "Full",
            Self::Illustrative => "Illustrative",
        }
    }

    /// Whether this model samples the baked ambient occlusion.
    pub fn uses_occlusion(self) -> bool {
        !matches!(self, Self::Simple)
    }

    /// Whether the key light casts shadows (a depth pass per new view).
    pub fn casts_shadows(self) -> bool {
        matches!(self, Self::Full)
    }

    pub(crate) fn terms(self) -> LightTerms {
        match self {
            Self::Simple => LightTerms {
                key: 0.85,
                fill: 0.35,
                ambient: 0.3,
                specular: 0.3,
                shininess: 48.0,
                occlusion_power: 0.0,
                flat: 0.0,
            },
            Self::Soft => LightTerms {
                key: 0.3,
                fill: 0.0,
                ambient: 0.95,
                specular: 0.12,
                shininess: 40.0,
                occlusion_power: 2.4,
                flat: 0.0,
            },
            Self::Full => LightTerms {
                key: 0.75,
                fill: 0.1,
                ambient: 0.6,
                specular: 0.25,
                shininess: 56.0,
                occlusion_power: 2.0,
                flat: 0.0,
            },
            Self::Illustrative => LightTerms {
                key: 0.0,
                fill: 0.0,
                ambient: 1.0,
                specular: 0.0,
                shininess: 1.0,
                occlusion_power: 1.2,
                flat: 1.0,
            },
        }
    }
}

/// The light intensities a [`Lighting`] stands for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LightTerms {
    pub key: f32,
    pub fill: f32,
    pub ambient: f32,
    pub specular: f32,
    pub shininess: f32,
    /// Exponent on the occlusion term: above 1 deepens crevices.
    pub occlusion_power: f32,
    /// 1: no diffuse shading at all, colour × occlusion only.
    pub flat: f32,
}

/// Everything about how a frame looks that is not the camera, the scene or
/// what the scene draws (its layers).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub lighting: Lighting,
    /// Silhouette width in physical pixels at depth jumps; 0 turns them off.
    pub outline_px: f32,
    /// A depth jump that draws a silhouette, as a fraction of the scene's
    /// depth (its bounding diameter).
    pub outline_depth_jump: f32,
    /// Depth cueing: how far the back of the scene fades into the
    /// background, 0 (none) to 1 (fully).
    pub fog: f32,
    /// Linear RGB.
    pub background: [f32; 3],
    /// Samples a still view converges to (jittered for antialiasing and
    /// accumulated). 1 turns accumulation off.
    pub samples: u32,
}

/// The default interactive background, linear RGB.
pub const DEFAULT_BACKGROUND: [f32; 3] = [0.015, 0.02, 0.035];

impl Default for Look {
    fn default() -> Self {
        Self {
            lighting: Lighting::Soft,
            outline_px: 1.5,
            outline_depth_jump: 0.03,
            fog: 0.45,
            background: DEFAULT_BACKGROUND,
            samples: 32,
        }
    }
}

impl Look {
    /// A publication figure: white background, key-light shadows, thin
    /// silhouettes, light depth cueing.
    pub fn figure() -> Self {
        Self {
            lighting: Lighting::Full,
            outline_px: 1.5,
            fog: 0.3,
            background: [1.0, 1.0, 1.0],
            samples: 64,
            ..Self::default()
        }
    }

    /// The illustrative style on a warm paper background.
    pub fn illustrative() -> Self {
        Self {
            lighting: Lighting::Illustrative,
            outline_px: 3.0,
            outline_depth_jump: 0.015,
            fog: 0.0,
            background: [0.93, 0.89, 0.80],
            samples: 32,
        }
    }

    /// No occlusion, no silhouettes, no fog, one sample: the cheapest frame.
    pub fn simple() -> Self {
        Self {
            lighting: Lighting::Simple,
            outline_px: 0.0,
            fog: 0.0,
            samples: 1,
            ..Self::default()
        }
    }
}

/// Ambient occlusion quality: how many sky directions are baked into shadow
/// maps, and their resolution. Baked once per scene and its layers
/// (not per view), a few directions per frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OcclusionQuality {
    /// At most [`MAX_OCCLUSION_DIRECTIONS`].
    pub directions: u32,
    /// Texels per side of each direction's depth map.
    pub map_size: u32,
}

/// The size of the shaders' direction table.
pub const MAX_OCCLUSION_DIRECTIONS: u32 = 64;

impl Default for OcclusionQuality {
    /// 64 directions at 1024²: 128 MiB of 16-bit depth.
    fn default() -> Self {
        Self {
            directions: MAX_OCCLUSION_DIRECTIONS,
            map_size: 1024,
        }
    }
}

impl OcclusionQuality {
    /// For tests and small GPUs: 32 directions at 512² (16 MiB).
    pub fn low() -> Self {
        Self {
            directions: 32,
            map_size: 512,
        }
    }

    pub(crate) fn clamped(self) -> Self {
        Self {
            directions: self.directions.clamp(1, MAX_OCCLUSION_DIRECTIONS),
            map_size: self.map_size.clamp(64, 4096),
        }
    }
}

/// `n` directions spread evenly over the sphere (a Fibonacci lattice),
/// ordered so that every prefix is spread evenly too: occlusion baked a few
/// directions at a time looks right before it is complete.
pub(crate) fn sky_directions(n: u32) -> Vec<glam::Vec3> {
    let n = n.max(1);
    let lattice: Vec<glam::Vec3> = (0..n)
        .map(|i| {
            let z = 1.0 - 2.0 * (i as f32 + 0.5) / n as f32;
            let r = (1.0 - z * z).max(0.0).sqrt();
            let a = i as f32 * 2.399_963_2;
            glam::Vec3::new(r * a.cos(), z, r * a.sin())
        })
        .collect();
    // Farthest-point order: each next direction is the one farthest from
    // all chosen so far.
    let mut order = Vec::with_capacity(n as usize);
    let mut nearest = vec![f32::MAX; n as usize];
    let mut next = 0usize;
    for _ in 0..n {
        order.push(lattice[next]);
        let chosen = lattice[next];
        nearest[next] = f32::MIN;
        let mut best = (f32::MIN, 0usize);
        for (i, d) in lattice.iter().enumerate() {
            if nearest[i] == f32::MIN {
                continue;
            }
            nearest[i] = nearest[i].min(1.0 - d.dot(chosen));
            if nearest[i] > best.0 {
                best = (nearest[i], i);
            }
        }
        next = best.1;
    }
    order
}

/// The `index`-th point of the Halton (2, 3) sequence, in [0, 1)².
pub(crate) fn halton(index: u32) -> [f32; 2] {
    fn radical_inverse(mut i: u32, base: u32) -> f32 {
        let mut f = 1.0;
        let mut r = 0.0;
        while i > 0 {
            f /= base as f32;
            r += f * (i % base) as f32;
            i /= base;
        }
        r
    }
    [radical_inverse(index, 2), radical_inverse(index, 3)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sky_directions_are_unit_distinct_and_balanced() {
        let dirs = sky_directions(64);
        assert_eq!(dirs.len(), 64);
        for d in &dirs {
            assert!((d.length() - 1.0).abs() < 1e-5);
        }
        // Every prefix of 8 or more is roughly balanced: its mean is short.
        for k in [8, 16, 32, 64] {
            let mean = dirs[..k].iter().copied().sum::<glam::Vec3>() / k as f32;
            assert!(mean.length() < 0.25, "prefix {k}: mean {mean}");
        }
        for (i, a) in dirs.iter().enumerate() {
            for b in &dirs[i + 1..] {
                assert!(a.dot(*b) < 0.999, "duplicate direction");
            }
        }
    }

    #[test]
    fn halton_points_fill_the_square() {
        let points: Vec<[f32; 2]> = (1..=16).map(halton).collect();
        assert_eq!(halton(1), [0.5, 1.0 / 3.0]);
        for quadrant in 0..4 {
            let (qx, qy) = ((quadrant & 1) as f32 * 0.5, (quadrant >> 1) as f32 * 0.5);
            let inside = points
                .iter()
                .filter(|[x, y]| *x >= qx && *x < qx + 0.5 && *y >= qy && *y < qy + 0.5)
                .count();
            assert!((3..=5).contains(&inside), "quadrant {quadrant}: {inside}");
        }
    }

    #[test]
    fn presets_differ_where_it_matters() {
        assert!(!Lighting::Simple.uses_occlusion());
        assert!(Lighting::Full.casts_shadows() && !Lighting::Soft.casts_shadows());
        assert_eq!(Look::simple().samples, 1);
        assert_eq!(Look::figure().background, [1.0; 3]);
        let q = OcclusionQuality {
            directions: 500,
            map_size: 1,
        }
        .clamped();
        assert_eq!(q.directions, MAX_OCCLUSION_DIRECTIONS);
        assert_eq!(q.map_size, 64);
    }
}

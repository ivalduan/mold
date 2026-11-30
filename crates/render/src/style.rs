//! How atoms look: per-element colour and radii, and the representations.

use mold_mol::Element;

/// How a layer's atoms are drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Representation {
    /// Van der Waals spheres, no bonds.
    #[default]
    SpaceFilling,
    /// Small spheres (a quarter of the van der Waals radius) and thin sticks.
    BallAndStick,
    /// Sticks only, with round joints of the stick radius at the atoms.
    Sticks,
    /// Polymer backbone as a ribbon through the CA atoms: helices as flat
    /// ribbons, strands as arrows, the rest as a tube. Draws nothing for
    /// residues without a CA (ligands, water).
    Cartoon,
    /// The solvent-excluded ("molecular") surface ([`crate::surface`]) of
    /// the molecule each atom belongs to (a pose's polymer; each ligand and
    /// ion on its own; water has none), drawn where it belongs to the
    /// layer's atoms: a pocket's atoms draw the receptor's surface around
    /// the pocket. [`Style::opacity`](crate::Style::opacity) below 1 makes it
    /// transparent.
    Surface,
}

/// Radius of a stick (and of the joints in [`Representation::Sticks`]), Å.
pub const STICK_RADIUS: f32 = 0.15;

impl Representation {
    pub const ALL: [Representation; 5] = [
        Self::SpaceFilling,
        Self::BallAndStick,
        Self::Sticks,
        Self::Cartoon,
        Self::Surface,
    ];

    /// The radii the shaders use: an atom's sphere radius is
    /// `max(vdw * sphere_scale, sphere_min)`; sticks are drawn when
    /// `stick_radius > 0`.
    pub fn radii(self) -> Radii {
        match self {
            Self::SpaceFilling => Radii {
                sphere_scale: 1.0,
                sphere_min: 0.0,
                stick_radius: 0.0,
            },
            Self::BallAndStick => Radii {
                sphere_scale: 0.25,
                sphere_min: 0.0,
                stick_radius: STICK_RADIUS,
            },
            Self::Sticks => Radii {
                sphere_scale: 0.0,
                sphere_min: STICK_RADIUS,
                stick_radius: STICK_RADIUS,
            },
            Self::Cartoon | Self::Surface => Radii {
                sphere_scale: 0.0,
                sphere_min: 0.0,
                stick_radius: 0.0,
            },
        }
    }

    /// The radius an atom of `element` is drawn with.
    pub fn sphere_radius(self, element: Element) -> f32 {
        let radii = self.radii();
        (vdw_radius(element) * radii.sphere_scale).max(radii.sphere_min)
    }

    pub fn draws_spheres(self) -> bool {
        !matches!(self, Self::Cartoon | Self::Surface)
    }

    pub fn draws_sticks(self) -> bool {
        self.radii().stick_radius > 0.0
    }

    pub fn draws_cartoon(self) -> bool {
        self == Self::Cartoon
    }

    pub fn draws_surface(self) -> bool {
        self == Self::Surface
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::SpaceFilling => "Spheres",
            Self::BallAndStick => "Ball & stick",
            Self::Sticks => "Sticks",
            Self::Cartoon => "Cartoon",
            Self::Surface => "Surface",
        }
    }
}

/// See [`Representation::radii`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Radii {
    pub sphere_scale: f32,
    pub sphere_min: f32,
    pub stick_radius: f32,
}

/// Van der Waals radius, Å (Bondi 1964; Rowland & Taylor 1996 for H).
/// Unknown and unlisted elements get carbon's.
pub fn vdw_radius(element: Element) -> f32 {
    match element.atomic_number() {
        1 => 1.10,
        5 => 1.92,
        6 => 1.70,
        7 => 1.55,
        8 => 1.52,
        9 => 1.47,
        11 => 2.27,
        12 => 1.73,
        14 => 2.10,
        15 => 1.80,
        16 => 1.80,
        17 => 1.75,
        19 => 2.75,
        20 => 2.31,
        26 => 1.94,
        29 => 1.40,
        30 => 1.39,
        34 => 1.90,
        35 => 1.85,
        53 => 1.98,
        _ => 1.70,
    }
}

/// Single-bond covalent radius, Å (Cordero et al. 2008). Unknown elements
/// get carbon's; unlisted ones 1.5 Å (metals).
pub fn covalent_radius(element: Element) -> f32 {
    match element.atomic_number() {
        0 => 0.76,
        1 => 0.31,
        5 => 0.84,
        6 => 0.76,
        7 => 0.71,
        8 => 0.66,
        9 => 0.57,
        11 => 1.66,
        12 => 1.41,
        14 => 1.11,
        15 => 1.07,
        16 => 1.05,
        17 => 1.02,
        19 => 2.03,
        20 => 1.76,
        26 => 1.32,
        29 => 1.32,
        30 => 1.22,
        34 => 1.20,
        35 => 1.20,
        53 => 1.39,
        _ => 1.50,
    }
}

/// The colour of an element as sRGB `0xRRGGBB`: Jmol's CPK palette, carbon
/// a little lighter so it reads on a dark background, and nitrogen, oxygen
/// and sulfur a little softer than Jmol's (pure CPK red and blue are harsh
/// under occlusion lighting and in print). Unlisted elements are pink.
pub fn element_srgb(element: Element) -> u32 {
    match element.atomic_number() {
        1 => 0xffffff,
        5 => 0xffb5b5,
        6 => 0xa0a0a0,
        7 => 0x4068e8,
        8 => 0xec3a2e,
        9 => 0x90e050,
        11 => 0xab5cf2,
        12 => 0x8aff00,
        14 => 0xf0c8a0,
        15 => 0xff8000,
        16 => 0xf5cf3a,
        17 => 0x1ff01f,
        19 => 0x8f40d4,
        20 => 0x3dff00,
        26 => 0xe06633,
        29 => 0xc88033,
        30 => 0x7d80b0,
        34 => 0xffa100,
        35 => 0xa62929,
        53 => 0x940094,
        _ => 0xff1493,
    }
}

/// Linear RGBA of an element ([`element_srgb`], decoded).
pub fn element_color(element: Element) -> [f32; 4] {
    let [r, g, b] = srgb_hex_to_linear(element_srgb(element));
    [r, g, b, 1.0]
}

/// `0xRRGGBB` (sRGB) as linear RGB.
pub fn srgb_hex_to_linear(srgb: u32) -> [f32; 3] {
    let channel = |shift: u32| srgb_to_linear(((srgb >> shift) & 0xff) as f32 / 255.0);
    [channel(16), channel(8), channel(0)]
}

/// Carbons of ligands in the presets: amber, apart from every element colour
/// and from the chain palette.
pub const LIGAND_CARBON: u32 = 0xf29b30;

/// Chains, in order (sRGB): soft, mid-light tones that keep CPK heteroatoms
/// readable on their carbons and look restrained in print.
pub const CHAIN_PALETTE: [u32; 8] = [
    0x8cb3d9, // blue
    0xa3cf8c, // sage
    0xd99ab8, // rose
    0xb3a3d9, // lavender
    0x7fc8c0, // teal
    0xe0d27a, // sand
    0xc9a18f, // clay
    0x9fb0bf, // slate
];

/// A pocket's transparent surface in the presets (sRGB): a cool near-white
/// that reads as glass over any chain colour.
pub const POCKET_SURFACE: u32 = 0xaebccb;

/// Secondary structure (sRGB): helix, strand, coil.
pub const SECONDARY_PALETTE: [u32; 3] = [0xd9607a, 0xf0c050, 0xd5d8dc];

/// AlphaFold's pLDDT bands (sRGB): very high (> 90), confident (70–90), low
/// (50–70), very low (< 50).
pub const PLDDT_PALETTE: [u32; 4] = [0x0053d6, 0x65cbf3, 0xffdb13, 0xff7d45];

/// A diverging low → mid → high ramp for B-factors (sRGB).
pub const B_FACTOR_RAMP: [u32; 3] = [0x3b6fd9, 0xf2f2f2, 0xd9473b];

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// One entry of the shaders' element table.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct ElementStyle {
    pub color: [f32; 4],
    /// x: van der Waals radius.
    pub radius: [f32; 4],
}

/// The table the shaders index by atomic number.
pub(crate) fn element_table() -> [ElementStyle; 256] {
    std::array::from_fn(|z| {
        let element = Element(z as u8);
        ElementStyle {
            color: element_color(element),
            radius: [vdw_radius(element), 0.0, 0.0, 0.0],
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn representation_radii() {
        assert_eq!(Representation::SpaceFilling.sphere_radius(Element::C), 1.70);
        assert!(!Representation::SpaceFilling.draws_sticks());
        assert_eq!(
            Representation::Sticks.sphere_radius(Element::C),
            STICK_RADIUS
        );
        assert_eq!(
            Representation::Sticks.sphere_radius(Element::H),
            STICK_RADIUS
        );
        let ball = Representation::BallAndStick.sphere_radius(Element::O);
        assert!(ball > STICK_RADIUS && ball < 0.5, "{ball}");
    }

    #[test]
    fn colours_are_linear_and_distinct() {
        let c = element_color(Element::C);
        let o = element_color(Element::O);
        assert_ne!(c, o);
        // sRGB 0xa0 is about 0.35 linear.
        assert!((c[0] - 0.351).abs() < 0.01, "{c:?}");
        assert_eq!(element_color(Element::H), [1.0, 1.0, 1.0, 1.0]);
    }

    #[test]
    fn table_is_indexed_by_atomic_number() {
        let table = element_table();
        assert_eq!(table[8].color, element_color(Element::O));
        assert_eq!(table[16].radius[0], 1.80);
        assert_eq!(size_of::<ElementStyle>(), 32);
    }
}

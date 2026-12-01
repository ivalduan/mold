//! Colours (0xRRGGBB), one palette per GPUI Kit theme mode.
//!
//! The surfaces (background, nodes, headers, text) follow GPUI Kit's neutral scale,
//! so the canvas sits in the app's panels like one of them. The colours that carry
//! meaning (port types, evaluation badges, accept/refuse) keep their hue in both
//! modes, darker on the light palette so they read on white.

use gpui_kit::App;
use gpui_kit::base::{Theme, ThemeAppearance};
use mold_graph::PortType;

use crate::canvas::EvalState;

/// The canvas's colours for one theme mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub background: u32,
    pub node: u32,
    pub header: u32,
    pub border: u32,
    pub selected: u32,
    pub text: u32,
    pub muted: u32,
    pub dimmed: u32,
    pub accepted: u32,
    pub refused: u32,
    pub badge_text: u32,
    /// Structure, Sequence, LigandSet, Msa, PoseSet, Table, Scalar.
    ports: [u32; 7],
    /// Dirty, Running, Cached, Failed.
    evals: [u32; 4],
}

impl Palette {
    pub const DARK: Palette = Palette {
        background: 0x0a0a0a,
        node: 0x171717,
        header: 0x262626,
        border: 0x404040,
        selected: 0xf0c060,
        text: 0xfafafa,
        muted: 0xa3a3a3,
        dimmed: 0x525252,
        accepted: 0x4cd07d,
        refused: 0xff5a5a,
        badge_text: 0x0a0a0a,
        ports: [
            0x6aa8ff, 0xc58bff, 0x52d6c4, 0xff9fd0, 0xffb454, 0xa3d977, 0xd0d4dc,
        ],
        evals: [0xe0b040, 0x5aa0ff, 0x4cd07d, 0xff5a5a],
    };

    pub const LIGHT: Palette = Palette {
        background: 0xf5f5f5,
        node: 0xffffff,
        header: 0xe5e5e5,
        border: 0xd4d4d4,
        selected: 0xd97706,
        text: 0x0a0a0a,
        muted: 0x737373,
        dimmed: 0xa3a3a3,
        accepted: 0x16a34a,
        refused: 0xdc2626,
        badge_text: 0xffffff,
        ports: [
            0x2563eb, 0x9333ea, 0x0d9488, 0xdb2777, 0xea580c, 0x4d7c0f, 0x525252,
        ],
        evals: [0xb45309, 0x2563eb, 0x15803d, 0xdc2626],
    };

    /// The palette for a theme mode.
    pub fn for_mode(dark: bool) -> &'static Palette {
        if dark { &Self::DARK } else { &Self::LIGHT }
    }

    /// The palette for GPUI Kit's current theme (its base layer, which the component
    /// layer's `Theme::change` keeps in step). No theme yet: dark.
    pub fn current(cx: &App) -> &'static Palette {
        let dark = cx
            .try_global::<Theme>()
            .is_none_or(|t| t.appearance == ThemeAppearance::Dark);
        Self::for_mode(dark)
    }

    /// One colour per port type, shared by ports, edges and the dragged wire.
    pub fn port(&self, ty: PortType) -> u32 {
        self.ports[match ty {
            PortType::Structure => 0,
            PortType::Sequence => 1,
            PortType::LigandSet => 2,
            PortType::Msa => 3,
            PortType::PoseSet => 4,
            PortType::Table => 5,
            PortType::Scalar => 6,
        }]
    }

    pub fn eval(&self, e: EvalState) -> u32 {
        self.evals[match e {
            EvalState::Dirty => 0,
            EvalState::Running => 1,
            EvalState::Cached => 2,
            EvalState::Failed => 3,
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG relative luminance of an sRGB colour.
    fn luminance(c: u32) -> f64 {
        let ch = |shift: u32| {
            let v = f64::from((c >> shift) & 0xff) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * ch(16) + 0.7152 * ch(8) + 0.0722 * ch(0)
    }

    fn contrast(a: u32, b: u32) -> f64 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    const PORTS: [PortType; 7] = [
        PortType::Structure,
        PortType::Sequence,
        PortType::LigandSet,
        PortType::Msa,
        PortType::PoseSet,
        PortType::Table,
        PortType::Scalar,
    ];
    const EVALS: [EvalState; 4] = [
        EvalState::Dirty,
        EvalState::Running,
        EvalState::Cached,
        EvalState::Failed,
    ];

    /// WCAG targets: text 4.5:1 on nodes and headers; secondary text, badge labels
    /// (small bold text) and the graphical marks (port dots, wires, selection and
    /// drop rings) 3:1 against what they sit on.
    #[test]
    fn both_palettes_have_contrast() {
        for (name, p) in [("dark", Palette::DARK), ("light", Palette::LIGHT)] {
            for surface in [p.node, p.header] {
                assert!(contrast(p.text, surface) >= 4.5, "{name}: text");
                assert!(contrast(p.muted, surface) >= 3.0, "{name}: muted");
            }
            for ty in PORTS {
                for surface in [p.node, p.background] {
                    let c = contrast(p.port(ty), surface);
                    assert!(c >= 3.0, "{name}: port {ty:?} at {c:.2}");
                }
            }
            for e in EVALS {
                let c = contrast(p.badge_text, p.eval(e));
                assert!(c >= 3.0, "{name}: badge {e:?} at {c:.2}");
            }
            for c in [p.selected, p.accepted, p.refused] {
                let k = contrast(c, p.node);
                assert!(k >= 3.0, "{name}: {c:06x} at {k:.2}");
            }
        }
    }

    #[test]
    fn port_types_keep_distinct_colours() {
        for p in [Palette::DARK, Palette::LIGHT] {
            let mut colours: Vec<u32> = PORTS.iter().map(|&t| p.port(t)).collect();
            colours.sort_unstable();
            colours.dedup();
            assert_eq!(colours.len(), PORTS.len());
        }
    }
}

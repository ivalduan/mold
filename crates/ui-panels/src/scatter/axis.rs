//! Axis ranges, tick values and the data ⇄ screen transform. GPUI-free.

/// A closed data interval `[min, max]` with `min < max`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AxisRange {
    pub min: f64,
    pub max: f64,
}

/// Fraction of the data span added on each side, so no point sits on the frame.
pub const PADDING: f64 = 0.05;

impl AxisRange {
    /// The range shown for data spanning `lo..=hi` (finite, `lo <= hi`): padded
    /// by [`PADDING`] of the span on each side. A degenerate span (one point, or
    /// all values equal) is widened to ±10 % of the value, or ±0.5 around zero,
    /// so the transform never divides by zero.
    pub fn padded(lo: f64, hi: f64) -> Self {
        debug_assert!(lo.is_finite() && hi.is_finite() && lo <= hi);
        let span = hi - lo;
        let pad = if span > 0.0 {
            span * PADDING
        } else if lo == 0.0 {
            0.5
        } else {
            lo.abs() * 0.1
        };
        let r = Self {
            min: lo - pad,
            max: hi + pad,
        };
        // A pad too small to change a huge value (e.g. 1e300 ± 1e-20) would
        // leave min == max: fall back to the unit interval around it.
        if r.max > r.min {
            r
        } else {
            Self {
                min: lo - 0.5,
                max: lo + 0.5,
            }
        }
    }

    /// The range of an axis with no data.
    pub const UNIT: AxisRange = AxisRange { min: 0.0, max: 1.0 };

    pub fn span(&self) -> f64 {
        self.max - self.min
    }

    pub fn contains(&self, v: f64) -> bool {
        self.min <= v && v <= self.max
    }
}

/// Tick values for an axis, at "nice" steps (1, 2 or 5 × 10ⁿ).
#[derive(Debug, Clone, PartialEq)]
pub struct Ticks {
    /// Ascending, all inside the range.
    pub values: Vec<f64>,
    /// Decimals that tell neighbouring ticks apart.
    pub decimals: usize,
}

impl Ticks {
    /// About `target` ticks (at least 2) inside `range`.
    pub fn new(range: AxisRange, target: usize) -> Self {
        let target = target.max(2) as f64;
        let raw = range.span() / target;
        if !(raw.is_finite() && raw > 0.0) {
            return Self {
                values: Vec::new(),
                decimals: 0,
            };
        }
        // d3's tickIncrement: the 1/2/5/10 multiple nearest (geometrically) to
        // the raw step.
        let magnitude = 10f64.powf(raw.log10().floor());
        let error = raw / magnitude;
        let factor = if error >= 50f64.sqrt() {
            10.0
        } else if error >= 10f64.sqrt() {
            5.0
        } else if error >= 2f64.sqrt() {
            2.0
        } else {
            1.0
        };
        let step = factor * magnitude;
        let first = (range.min / step).ceil() as i64;
        let last = (range.max / step).floor() as i64;
        let decimals = (-step.log10().floor()).max(0.0) as usize;
        let scale = 10f64.powi(decimals as i32);
        let values = (first..=last)
            .map(|i| {
                // Round off float dust (3 × 0.2 = 0.6000000000000001) and -0.
                let v = (i as f64 * step * scale).round() / scale;
                if v == 0.0 { 0.0 } else { v }
            })
            .collect();
        Self { values, decimals }
    }

    /// The label of tick value `v`.
    pub fn label(&self, v: f64) -> String {
        format!("{v:.*}", self.decimals)
    }
}

/// The plot area on screen, in logical pixels (y grows downwards).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlotRect {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

impl PlotRect {
    pub fn new(left: f32, top: f32, width: f32, height: f32) -> Self {
        Self {
            left,
            top,
            width,
            height,
        }
    }

    pub fn contains(&self, (x, y): (f32, f32)) -> bool {
        self.left <= x
            && x <= self.left + self.width
            && self.top <= y
            && y <= self.top + self.height
    }
}

/// Data ⇄ screen for one plot rect and the two axis ranges. Larger y values
/// are drawn higher.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transform {
    pub rect: PlotRect,
    pub x: AxisRange,
    pub y: AxisRange,
}

impl Transform {
    pub fn new(rect: PlotRect, x: AxisRange, y: AxisRange) -> Self {
        Self { rect, x, y }
    }

    /// Screen position of the data point `(x, y)`.
    pub fn to_screen(&self, x: f64, y: f64) -> (f32, f32) {
        let fx = (x - self.x.min) / self.x.span();
        let fy = (y - self.y.min) / self.y.span();
        (
            self.rect.left + (fx * self.rect.width as f64) as f32,
            self.rect.top + ((1.0 - fy) * self.rect.height as f64) as f32,
        )
    }

    /// Data coordinates of the screen position `(sx, sy)`. A zero-sized rect
    /// maps everything to the range minimum.
    pub fn to_data(&self, sx: f32, sy: f32) -> (f64, f64) {
        let fx = if self.rect.width > 0.0 {
            (sx - self.rect.left) as f64 / self.rect.width as f64
        } else {
            0.0
        };
        let fy = if self.rect.height > 0.0 {
            1.0 - (sy - self.rect.top) as f64 / self.rect.height as f64
        } else {
            0.0
        };
        (
            self.x.min + fx * self.x.span(),
            self.y.min + fy * self.y.span(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_is_a_fraction_of_the_span() {
        let r = AxisRange::padded(0.0, 10.0);
        assert_eq!(
            r,
            AxisRange {
                min: -0.5,
                max: 10.5
            }
        );
    }

    #[test]
    fn degenerate_spans_are_widened() {
        let r = AxisRange::padded(2.0, 2.0);
        assert!(r.min < 2.0 && 2.0 < r.max);
        assert!((r.span() - 0.4).abs() < 1e-12);
        let z = AxisRange::padded(0.0, 0.0);
        assert_eq!(
            z,
            AxisRange {
                min: -0.5,
                max: 0.5
            }
        );
        let n = AxisRange::padded(-3.0, -3.0);
        assert!(n.min < -3.0 && -3.0 < n.max);
        let huge = AxisRange::padded(1e300, 1e300);
        assert!(huge.max > huge.min);
    }

    #[test]
    fn ticks_are_nice_and_inside() {
        let t = Ticks::new(
            AxisRange {
                min: -0.07,
                max: 1.07,
            },
            5,
        );
        assert_eq!(t.values, vec![0.0, 0.2, 0.4, 0.6, 0.8, 1.0]);
        assert_eq!(t.decimals, 1);
        assert_eq!(t.label(t.values[3]), "0.6");
        let t = Ticks::new(
            AxisRange {
                min: -2.3,
                max: 3.1,
            },
            5,
        );
        assert_eq!(t.values, vec![-2.0, -1.0, 0.0, 1.0, 2.0, 3.0]);
        assert_eq!(t.decimals, 0);
        assert_eq!(t.label(0.0), "0");
        let t = Ticks::new(
            AxisRange {
                min: 40.0,
                max: 98.0,
            },
            5,
        );
        assert_eq!(t.values, vec![40.0, 50.0, 60.0, 70.0, 80.0, 90.0]);
        let t = Ticks::new(
            AxisRange {
                min: 0.72,
                max: 0.88,
            },
            4,
        );
        assert!(t.values.iter().all(|v| (0.72..=0.88).contains(v)));
        assert!(t.values.len() >= 2);
        assert_eq!(t.decimals, 2);
    }

    #[test]
    fn transform_round_trips_and_flips_y() {
        let t = Transform::new(
            PlotRect::new(40.0, 10.0, 400.0, 300.0),
            AxisRange {
                min: -2.0,
                max: 2.0,
            },
            AxisRange { min: 0.0, max: 1.0 },
        );
        assert_eq!(t.to_screen(-2.0, 0.0), (40.0, 310.0));
        assert_eq!(t.to_screen(2.0, 1.0), (440.0, 10.0));
        assert_eq!(t.to_screen(0.0, 0.5), (240.0, 160.0));
        for (x, y) in [(-1.7, 0.03), (0.0, 0.5), (1.234, 0.987), (2.0, 1.0)] {
            let (sx, sy) = t.to_screen(x, y);
            let (bx, by) = t.to_data(sx, sy);
            assert!(
                (bx - x).abs() < 1e-4 && (by - y).abs() < 1e-5,
                "{x},{y} → {bx},{by}"
            );
        }
    }
}

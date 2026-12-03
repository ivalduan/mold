//! The scatter plot's view model, GPUI-free: two Float64 pose-table columns
//! against each other (default: affinity vs. ipTM), the axis ranges, the
//! data ⇄ screen transform, hit testing, box selection, clicks → `Selection`
//! and `Selection` → emphasised points.
//!
//! Reads the pose table only (the same [`PoseTable`] snapshot the table uses),
//! never coordinates or the arena. Points keep table order, which is also the
//! tie-break wherever two points compete (hit test) and the paint order.

mod axis;

use std::collections::BTreeSet;
use std::fmt;

use mold_mol::pose_table::ColumnType;
use mold_mol::{PoseId, Selection, pose_columns};

use crate::table::{ColumnSpec, PoseTable};

pub use axis::{AxisRange, PADDING, PlotRect, Ticks, Transform};

/// Default x axis: predicted affinity as pIC50, so **higher binds tighter** and
/// the axis needs no reversing (`mold_mol::pose_columns::AFFINITY_PRED` states
/// the units). A docking score in kcal/mol is `AFFINITY_KCAL`, a column of its
/// own; chosen as an axis it reads backwards, since no axis here is reversed.
pub const DEFAULT_X: &str = pose_columns::AFFINITY_PRED;
/// Default y axis: ipTM, the interface confidence.
pub const DEFAULT_Y: &str = pose_columns::IPTM;
/// How far from a point's centre a click still picks it, in logical px.
pub const HIT_RADIUS_PX: f32 = 6.0;
/// A press and release closer than this (logical px) is a click, not a box.
pub const DRAG_THRESHOLD_PX: f32 = 4.0;

/// One plotted pose: both axis values are present and finite.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScatterPoint {
    pub pose: PoseId,
    /// Row in the pose table.
    pub row: u32,
    pub x: f64,
    pub y: f64,
    /// `gate_pass`, if the table has that column and the value is not null.
    pub gate: Option<bool>,
}

/// Why an axis change was refused (the old axes stay).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AxisError {
    /// No such column in this pose table.
    UnknownColumn(String),
    /// Only Float64 columns can be an axis.
    NotFloat { column: String, ty: ColumnType },
}

impl fmt::Display for AxisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AxisError::UnknownColumn(c) => write!(f, "no column `{c}` in this pose table"),
            AxisError::NotFloat { column, ty } => {
                write!(f, "column `{column}` is {ty:?}; an axis must be Float64")
            }
        }
    }
}

impl std::error::Error for AxisError {}

/// What a click or a box does with the current selection. From the modifiers
/// with [`PickMode::from_modifiers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickMode {
    /// No modifier: the click or box *is* the new selection. A click on empty
    /// space clears.
    Replace,
    /// Ctrl (Cmd): a click toggles one pose, a box adds its poses; the rest of
    /// the selection stays, poses this plot cannot show included.
    Toggle,
    /// Shift: a click or box adds; nothing is removed.
    Add,
}

impl PickMode {
    /// Shift wins over Ctrl (Shift+Ctrl adds).
    pub fn from_modifiers(ctrl: bool, shift: bool) -> Self {
        if shift {
            PickMode::Add
        } else if ctrl {
            PickMode::Toggle
        } else {
            PickMode::Replace
        }
    }
}

/// A `Selection` resolved against the plot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectionPoints {
    /// Indices into [`ScatterModel::points`] of the selected plotted poses, ascending.
    pub selected: Vec<usize>,
    /// Selected poses in the table that have no value on an axis (not plotted).
    pub unplotted: Vec<PoseId>,
    /// Selected poses this table does not have.
    pub absent: Vec<PoseId>,
}

impl SelectionPoints {
    /// Whether point `i` is drawn emphasised.
    pub fn is_selected(&self, i: usize) -> bool {
        self.selected.binary_search(&i).is_ok()
    }

    /// Whether the unselected points are drawn dimmed: whenever anything is
    /// selected, even if none of it is plotted here (so the plot never looks
    /// like "nothing selected" while something is).
    pub fn dims_others(&self) -> bool {
        !(self.selected.is_empty() && self.unplotted.is_empty() && self.absent.is_empty())
    }

    /// One flag per point: selected or not.
    pub fn mask(&self, points: usize) -> Vec<bool> {
        let mut m = vec![false; points];
        for &i in &self.selected {
            if let Some(f) = m.get_mut(i) {
                *f = true;
            }
        }
        m
    }
}

const NO_POINT: u32 = u32::MAX;

/// The scatter view model: a [`PoseTable`] seen as points on two Float64 axes.
#[derive(Debug, Clone)]
pub struct ScatterModel {
    table: PoseTable,
    /// Axis columns (indices into `table.columns()`); `None` when the table
    /// has no Float64 column at all.
    x: Option<usize>,
    y: Option<usize>,
    points: Vec<ScatterPoint>,
    /// Table row → point index, `NO_POINT` if not plotted.
    point_of_row: Vec<u32>,
    x_range: AxisRange,
    y_range: AxisRange,
}

impl ScatterModel {
    /// The plot of `table` on the default axes ([`DEFAULT_X`] vs. [`DEFAULT_Y`]).
    /// A missing default falls back to the first Float64 column(s) present.
    pub fn new(table: PoseTable) -> Self {
        let floats: Vec<usize> = float_columns(&table).collect();
        let pick = |name: &str, avoid: Option<usize>| {
            table
                .column_index(name)
                .filter(|c| floats.contains(c))
                .or_else(|| floats.iter().copied().find(|&c| Some(c) != avoid))
                .or_else(|| floats.first().copied())
        };
        let x = pick(DEFAULT_X, None);
        let y = pick(DEFAULT_Y, x);
        let mut m = Self {
            table,
            x,
            y,
            points: Vec::new(),
            point_of_row: Vec::new(),
            x_range: AxisRange::UNIT,
            y_range: AxisRange::UNIT,
        };
        m.rebuild();
        m
    }

    pub fn table(&self) -> &PoseTable {
        &self.table
    }

    /// The columns that can be an axis (Float64, present), in `SCHEMA` order.
    pub fn axis_choices(&self) -> Vec<ColumnSpec> {
        float_columns(&self.table)
            .map(|c| self.table.columns()[c])
            .collect()
    }

    /// The x-axis column, if the table has any Float64 column.
    pub fn x_axis(&self) -> Option<&ColumnSpec> {
        self.x.map(|c| &self.table.columns()[c])
    }

    pub fn y_axis(&self) -> Option<&ColumnSpec> {
        self.y.map(|c| &self.table.columns()[c])
    }

    /// Plot `x` against `y` (column names). Refused, keeping the current axes,
    /// if either is absent or not Float64. The same column on both is allowed.
    pub fn set_axes(&mut self, x: &str, y: &str) -> Result<(), AxisError> {
        let x = self.float_column(x)?;
        let y = self.float_column(y)?;
        self.x = Some(x);
        self.y = Some(y);
        self.rebuild();
        Ok(())
    }

    /// Change the x axis only.
    pub fn set_x(&mut self, x: &str) -> Result<(), AxisError> {
        let y = self.y_axis().map_or(x, |s| s.name);
        self.set_axes(x, y)
    }

    /// Change the y axis only.
    pub fn set_y(&mut self, y: &str) -> Result<(), AxisError> {
        let x = self.x_axis().map_or(y, |s| s.name);
        self.set_axes(x, y)
    }

    fn float_column(&self, name: &str) -> Result<usize, AxisError> {
        let c = self
            .table
            .column_index(name)
            .ok_or_else(|| AxisError::UnknownColumn(name.to_owned()))?;
        match self.table.columns()[c].ty {
            ColumnType::Float64 => Ok(c),
            ty => Err(AxisError::NotFloat {
                column: name.to_owned(),
                ty,
            }),
        }
    }

    /// One pass over the two axis columns (and `gate_pass`).
    fn rebuild(&mut self) {
        let n = self.table.len();
        self.points.clear();
        self.point_of_row = vec![NO_POINT; n];
        let (Some(x), Some(y)) = (self.x_axis(), self.y_axis()) else {
            self.x_range = AxisRange::UNIT;
            self.y_range = AxisRange::UNIT;
            return;
        };
        let xs = self.table.floats(x.name).expect("x is a Float64 column");
        let ys = self.table.floats(y.name).expect("y is a Float64 column");
        let gate = self.table.booleans(pose_columns::GATE_PASS);
        let (mut x_lo, mut x_hi) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut y_lo, mut y_hi) = (f64::INFINITY, f64::NEG_INFINITY);
        let mut points = Vec::with_capacity(n);
        for row in 0..n {
            // Null, NaN and ±inf are not plotted (counted in `unplotted`).
            let (Some(vx), Some(vy)) = (
                xs[row].filter(|v| v.is_finite()),
                ys[row].filter(|v| v.is_finite()),
            ) else {
                continue;
            };
            x_lo = x_lo.min(vx);
            x_hi = x_hi.max(vx);
            y_lo = y_lo.min(vy);
            y_hi = y_hi.max(vy);
            self.point_of_row[row] = points.len() as u32;
            points.push(ScatterPoint {
                pose: self.table.pose_id(row),
                row: row as u32,
                x: vx,
                y: vy,
                gate: gate.and_then(|g| g[row]),
            });
        }
        self.points = points;
        if self.points.is_empty() {
            self.x_range = AxisRange::UNIT;
            self.y_range = AxisRange::UNIT;
        } else {
            self.x_range = AxisRange::padded(x_lo, x_hi);
            self.y_range = AxisRange::padded(y_lo, y_hi);
        }
    }

    /// The plotted poses, in table order.
    pub fn points(&self) -> &[ScatterPoint] {
        &self.points
    }

    /// Poses in the table without a value on one of the axes (null, NaN, ±inf).
    pub fn unplotted(&self) -> usize {
        self.table.len() - self.points.len()
    }

    /// Whether the table has `gate_pass` (points can be coloured by it).
    pub fn has_gate(&self) -> bool {
        self.table.booleans(pose_columns::GATE_PASS).is_some()
    }

    pub fn x_range(&self) -> AxisRange {
        self.x_range
    }

    pub fn y_range(&self) -> AxisRange {
        self.y_range
    }

    /// The transform for a plot drawn in `rect`.
    pub fn transform(&self, rect: PlotRect) -> Transform {
        Transform::new(rect, self.x_range, self.y_range)
    }

    /// The point index of `pose`, if it is plotted.
    pub fn point_of(&self, pose: PoseId) -> Option<usize> {
        let row = self.table.row_of(pose)?;
        match self.point_of_row[row] {
            NO_POINT => None,
            i => Some(i as usize),
        }
    }

    /// The point nearest to the screen position `at`, within `radius` px.
    /// Equally near points: the first in table order wins.
    pub fn hit_test(&self, t: &Transform, at: (f32, f32), radius: f32) -> Option<usize> {
        let r2 = radius * radius;
        let mut best: Option<(usize, f32)> = None;
        for (i, p) in self.points.iter().enumerate() {
            let (sx, sy) = t.to_screen(p.x, p.y);
            let d2 = (sx - at.0).powi(2) + (sy - at.1).powi(2);
            if d2 <= r2 && best.is_none_or(|(_, b)| d2 < b) {
                best = Some((i, d2));
            }
        }
        best.map(|(i, _)| i)
    }

    /// Points whose screen position lies in the box spanned by the corners `a`
    /// and `b` (any two opposite corners, edges included), in table order.
    pub fn in_box(&self, t: &Transform, a: (f32, f32), b: (f32, f32)) -> Vec<usize> {
        // Compare in data space: one transform of the box, not one per point.
        let (x0, y0) = t.to_data(a.0, a.1);
        let (x1, y1) = t.to_data(b.0, b.1);
        let (xl, xh) = (x0.min(x1), x0.max(x1));
        let (yl, yh) = (y0.min(y1), y0.max(y1));
        self.points
            .iter()
            .enumerate()
            .filter(|(_, p)| xl <= p.x && p.x <= xh && yl <= p.y && p.y <= yh)
            .map(|(i, _)| i)
            .collect()
    }

    /// The selection of these points (out-of-range indices are skipped).
    pub fn selection_of(&self, points: impl IntoIterator<Item = usize>) -> Selection {
        Selection {
            poses: points
                .into_iter()
                .filter_map(|i| self.points.get(i).map(|p| p.pose))
                .collect(),
            atom_mask: None,
        }
    }

    /// The selection after a click that hit point `hit` (or empty space).
    ///
    /// - on a point: `Replace` selects just it, `Toggle` adds or removes it,
    ///   `Add` adds it;
    /// - on empty space: `Replace` clears; `Toggle`/`Add` change nothing.
    ///
    /// Whatever is kept, is kept whole: poses this plot cannot show stay
    /// selected. The result has no atom mask unless it is the unchanged current
    /// selection (publishing that is a no-op on the bus).
    pub fn click(&self, current: &Selection, hit: Option<usize>, mode: PickMode) -> Selection {
        let Some(pose) = hit.and_then(|i| self.points.get(i)).map(|p| p.pose) else {
            return match mode {
                PickMode::Replace => Selection::default(),
                PickMode::Toggle | PickMode::Add => current.clone(),
            };
        };
        match mode {
            PickMode::Replace => Selection::single(pose),
            PickMode::Toggle => {
                let mut poses: BTreeSet<PoseId> = current.poses.clone();
                if !poses.remove(&pose) {
                    poses.insert(pose);
                }
                Selection {
                    poses,
                    atom_mask: None,
                }
            }
            PickMode::Add => {
                let mut poses = current.poses.clone();
                poses.insert(pose);
                Selection {
                    poses,
                    atom_mask: None,
                }
            }
        }
    }

    /// The selection after dragging a box over `points` (from [`Self::in_box`]):
    /// `Replace` = exactly those (an empty box clears); `Toggle`/`Add` add them.
    pub fn box_select(&self, current: &Selection, points: &[usize], mode: PickMode) -> Selection {
        let boxed = self.selection_of(points.iter().copied());
        match mode {
            PickMode::Replace => boxed,
            PickMode::Toggle | PickMode::Add => {
                let mut poses = current.poses.clone();
                poses.extend(boxed.poses);
                Selection {
                    poses,
                    atom_mask: None,
                }
            }
        }
    }

    /// The selection after a mouse press at `press` and release at `release`
    /// (screen px): a click on the nearest point within [`HIT_RADIUS_PX`] if
    /// the pointer moved less than [`DRAG_THRESHOLD_PX`], else a box.
    pub fn release(
        &self,
        current: &Selection,
        t: &Transform,
        press: (f32, f32),
        release: (f32, f32),
        mode: PickMode,
    ) -> Selection {
        if is_drag(press, release) {
            let points = self.in_box(t, press, release);
            self.box_select(current, &points, mode)
        } else {
            let hit = self.hit_test(t, press, HIT_RADIUS_PX);
            self.click(current, hit, mode)
        }
    }

    /// Resolve a selection against the plot. The atom mask is ignored.
    pub fn map_selection(&self, selection: &Selection) -> SelectionPoints {
        let mut out = SelectionPoints::default();
        for &pose in &selection.poses {
            match self.table.row_of(pose) {
                None => out.absent.push(pose),
                Some(row) => match self.point_of_row[row] {
                    NO_POINT => out.unplotted.push(pose),
                    i => out.selected.push(i as usize),
                },
            }
        }
        out.selected.sort_unstable();
        out
    }

    /// Two lines describing point `i` (for a tooltip): the ligand and pose,
    /// then both axis values as the table formats them.
    pub fn describe(&self, i: usize) -> Option<[String; 2]> {
        let p = self.points.get(i)?;
        let (xc, yc) = (self.x?, self.y?);
        let row = p.row as usize;
        let ligand = self
            .table
            .strings(pose_columns::LIGAND_ID)
            .and_then(|l| l[row].clone());
        let title = match ligand {
            Some(l) => format!("{l} · pose {}", p.pose.0),
            None => format!("pose {}", p.pose.0),
        };
        let specs = self.table.columns();
        let values = format!(
            "{} {} · {} {}",
            specs[xc].title,
            self.table.cell(row, xc).text,
            specs[yc].title,
            self.table.cell(row, yc).text
        );
        Some([title, values])
    }

    /// The status line: points shown, poses without values, and selected poses
    /// this plot cannot show.
    pub fn status(&self, selection: &Selection) -> String {
        let selected = selection.poses.len();
        let selection = self.map_selection(selection);
        let mut s = format!(
            "{} of {} poses plotted",
            self.points.len(),
            self.table.len()
        );
        let missing = self.unplotted();
        if missing > 0 {
            s += &format!(" · {missing} without values");
        }
        if selected > 0 {
            s += &format!(" · selected {selected}");
            if !selection.unplotted.is_empty() {
                s += &format!(", {} not plotted", selection.unplotted.len());
            }
            if !selection.absent.is_empty() {
                s += &format!(", {} not in this table", selection.absent.len());
            }
        }
        s
    }
}

/// Whether a press → release is a drag (a box) rather than a click.
pub fn is_drag(press: (f32, f32), release: (f32, f32)) -> bool {
    let d2 = (release.0 - press.0).powi(2) + (release.1 - press.1).powi(2);
    d2 >= DRAG_THRESHOLD_PX * DRAG_THRESHOLD_PX
}

fn float_columns(table: &PoseTable) -> impl Iterator<Item = usize> + '_ {
    table
        .columns()
        .iter()
        .enumerate()
        .filter(|(_, s)| s.ty == ColumnType::Float64)
        .map(|(c, _)| c)
}

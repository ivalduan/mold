use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::base::Selectable as _;
use gpui_kit::base::plot::label::Text;
use gpui_kit::base::plot::scale::{Scale as _, ScaleLinear};
use gpui_kit::base::plot::{AxisText, Grid, PlotAxis, PlotLabel};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::Button;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use mold_mol::{PoseId, Selection};

use super::hub::{Connection, SelectionHub};
use crate::bus::{PanelId, Publication};
use crate::scatter::{
    AxisError, HIT_RADIUS_PX, PickMode, PlotRect, ScatterModel, SelectionPoints, Ticks, is_drag,
};

/// Space around the plot area for tick labels and axis titles, in px.
const MARGIN_LEFT: f32 = 52.0;
const MARGIN_RIGHT: f32 = 16.0;
const MARGIN_TOP: f32 = 22.0;
const MARGIN_BOTTOM: f32 = 36.0;
/// Marker radii, px.
const POINT_R: f32 = 3.0;
const SELECTED_R: f32 = 4.5;
const HOVER_R: f32 = 6.0;
/// Opacity of unselected points while something is selected.
const DIMMED: f32 = 0.22;

/// A box drag in progress (window coordinates).
#[derive(Debug, Clone, Copy)]
struct Drag {
    start: (f32, f32),
    now: (f32, f32),
    mode: PickMode,
}

/// Theme colours the canvas needs (it outlives `render`'s borrow of the theme).
#[derive(Clone, Copy)]
struct Palette {
    grid: Hsla,
    axis: Hsla,
    label: Hsla,
    point: Hsla,
    pass: Hsla,
    fail: Hsla,
    selected_ring: Hsla,
    hover_ring: Hsla,
    box_fill: Hsla,
    box_border: Hsla,
}

/// What one frame paints; shared with the canvas closures.
struct Frame {
    model: Rc<ScatterModel>,
    marks: Rc<SelectionPoints>,
    hovered: Option<usize>,
    drag: Option<Drag>,
    by_gate: bool,
    palette: Palette,
}

/// The affinity-vs-confidence scatter panel: axis pickers, the plot (grid, axes
/// and labels from `gpui_kit::base::plot`, points as quads), a hover tooltip and
/// a status line. Connected to the [`SelectionHub`].
///
/// One path for both directions, as in the table: a click or box publishes on
/// the bus and the emphasis is drawn when the echo comes back.
pub struct ScatterView {
    model: Rc<ScatterModel>,
    hub: Entity<SelectionHub>,
    connection: Connection,
    /// The bus's current selection, as last delivered.
    selection: Arc<Selection>,
    /// `selection` resolved against the plot.
    marks: Rc<SelectionPoints>,
    hovered: Option<usize>,
    drag: Option<Drag>,
    by_gate: bool,
    /// The plot area as last painted (window coordinates), and the canvas
    /// origin: mouse events are mapped through them.
    rect: Rc<Cell<Option<PlotRect>>>,
    origin: Rc<Cell<(f32, f32)>>,
    /// Feedback for a refused axis change.
    note: Option<SharedString>,
}

impl std::fmt::Debug for ScatterView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScatterView")
            .field("connection", &self.connection)
            .field("points", &self.model.points().len())
            .field("selected", &self.selection.poses.len())
            .finish_non_exhaustive()
    }
}

impl ScatterView {
    /// A scatter panel on `hub`, registered as "plot".
    pub fn new(hub: &Entity<SelectionHub>, model: ScatterModel, cx: &mut Context<Self>) -> Self {
        let connection = SelectionHub::connect(hub, "plot", cx, Self::on_selection);
        let selection = Arc::new(hub.read(cx).current().clone());
        let marks = Rc::new(model.map_selection(&selection));
        Self {
            by_gate: model.has_gate(),
            model: Rc::new(model),
            hub: hub.clone(),
            connection,
            selection,
            marks,
            hovered: None,
            drag: None,
            rect: Rc::default(),
            origin: Rc::new(Cell::new((0.0, 0.0))),
            note: None,
        }
    }

    /// This panel's id on the bus.
    pub fn panel(&self) -> PanelId {
        self.connection.panel
    }

    pub fn model(&self) -> &ScatterModel {
        &self.model
    }

    /// Replace the data (a new pose table from the graph). The axes are kept
    /// where the new table has them.
    pub fn set_model(&mut self, mut model: ScatterModel, cx: &mut Context<Self>) {
        if let (Some(x), Some(y)) = (self.model.x_axis(), self.model.y_axis()) {
            let _ = model.set_axes(x.name, y.name);
        }
        self.by_gate &= model.has_gate();
        self.model = Rc::new(model);
        self.refresh_marks();
        cx.notify();
    }

    /// Plot `x` against `y` (pose-table column names).
    pub fn set_axes(&mut self, x: &str, y: &str, cx: &mut Context<Self>) -> Result<(), AxisError> {
        let r = Rc::make_mut(&mut self.model).set_axes(x, y);
        self.note = r.as_ref().err().map(|e| e.to_string().into());
        self.refresh_marks();
        cx.notify();
        r
    }

    /// Colour points by `gate_pass` (when the table has it).
    pub fn set_color_by_gate(&mut self, on: bool, cx: &mut Context<Self>) {
        self.by_gate = on && self.model.has_gate();
        cx.notify();
    }

    fn refresh_marks(&mut self) {
        self.marks = Rc::new(self.model.map_selection(&self.selection));
        self.hovered = None;
    }

    fn on_selection(&mut self, p: Publication, cx: &mut Context<Self>) {
        // Own echo or not, the emphasis follows the bus.
        self.selection = p.selection;
        self.marks = Rc::new(self.model.map_selection(&self.selection));
        cx.notify();
    }

    fn publish(&mut self, selection: Selection, cx: &mut Context<Self>) {
        let panel = self.panel();
        self.hub.update(cx, |h, cx| h.publish(panel, selection, cx));
    }

    fn mouse_down(&mut self, e: &MouseDownEvent, cx: &mut Context<Self>) {
        let at = xy(e.position);
        if !self.rect.get().is_some_and(|r| r.contains(at)) {
            return;
        }
        let m = &e.modifiers;
        self.drag = Some(Drag {
            start: at,
            now: at,
            mode: PickMode::from_modifiers(m.control || m.platform, m.shift),
        });
        cx.notify();
    }

    fn mouse_move(&mut self, e: &MouseMoveEvent, cx: &mut Context<Self>) {
        let at = xy(e.position);
        let mut changed = false;
        if let Some(d) = &mut self.drag {
            if e.pressed_button == Some(MouseButton::Left) {
                d.now = at;
            } else {
                // Released outside the window: drop the drag.
                self.drag = None;
            }
            changed = true;
        }
        let hovered = self.rect.get().and_then(|r| {
            let t = self.model.transform(r);
            self.model.hit_test(&t, at, HIT_RADIUS_PX)
        });
        if hovered != self.hovered {
            self.hovered = hovered;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn mouse_up(&mut self, e: &MouseUpEvent, cx: &mut Context<Self>) {
        let (Some(drag), Some(rect)) = (self.drag.take(), self.rect.get()) else {
            return;
        };
        let t = self.model.transform(rect);
        let selection =
            self.model
                .release(&self.selection, &t, drag.start, xy(e.position), drag.mode);
        // The emphasis changes when the echo comes back; an unchanged
        // selection publishes nothing.
        self.publish(selection, cx);
        cx.notify();
    }

    /// **A seam for the app's self-test** (WS-11), not part of the panel's API:
    /// click the point of `pose` as a mouse would.
    ///
    /// Locates the point, computes its window position from the plot rect stored
    /// at the last prepaint and the model's transform, and then runs this view's
    /// own [`Self::mouse_down`] and [`Self::mouse_up`] with synthesized GPUI
    /// events — the same path a real click takes, so what the app measures is
    /// the product's chain: click → [`ScatterModel::release`] → the selection
    /// bus → the 3D view's re-aim.
    ///
    /// Returns the pose the click selected: `pose` itself, unless another point
    /// is pixel-coincident with it and earlier in table order, which the hit
    /// test prefers (the same pose a user clicking there would get). `None` if
    /// `pose` is not plotted, or if no frame has been painted yet — `rect` is
    /// only set during prepaint, so the plot must have painted once.
    ///
    /// Why not GPUI's own test support: GPUI Kit's `test-support` feature would
    /// unify into every Windows `cargo test --workspace` build of the whole GPUI
    /// tree (`ui-viewport` included), which this tree deliberately does not do
    /// (see this crate's `CLAUDE.md`). It would also measure the wrong thing:
    /// the acceptance test is about the real window, the real bus and the real
    /// render thread, which is the app's `--self-test`, not a headless harness.
    pub fn click_pose_for_test(&mut self, pose: PoseId, cx: &mut Context<Self>) -> Option<PoseId> {
        let rect = self.rect.get()?;
        let i = self.model.point_of(pose)?;
        let p = *self.model.points().get(i)?;
        let t = self.model.transform(rect);
        let at = t.to_screen(p.x, p.y);
        let hit = self.model.hit_test(&t, at, HIT_RADIUS_PX)?;
        let hit = self.model.points()[hit].pose;
        let position = point(px(at.0), px(at.1));
        self.mouse_down(
            &MouseDownEvent {
                button: MouseButton::Left,
                position,
                click_count: 1,
                ..Default::default()
            },
            cx,
        );
        self.mouse_up(
            &MouseUpEvent {
                button: MouseButton::Left,
                position,
                click_count: 1,
                ..Default::default()
            },
            cx,
        );
        Some(hit)
    }

    fn axis_picker(&self, axis: Axis, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let current = match axis {
            Axis::X => self.model.x_axis(),
            Axis::Y => self.model.y_axis(),
        }
        .map(|s| s.name);
        let label = match axis {
            Axis::X => "x:",
            Axis::Y => "y:",
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.0))
            .child(
                div()
                    .w(px(16.0))
                    .text_size(px(12.0))
                    .text_color(muted)
                    .child(label),
            )
            .children(
                self.model
                    .axis_choices()
                    .into_iter()
                    .enumerate()
                    .map(|(i, spec)| {
                        let id = (
                            match axis {
                                Axis::X => "scatter-x",
                                Axis::Y => "scatter-y",
                            },
                            i as u32,
                        );
                        Button::new(id)
                            .small()
                            .label(spec.title)
                            .selected(current == Some(spec.name))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let (x, y) = match axis {
                                    Axis::X => (
                                        spec.name,
                                        this.model.y_axis().map_or(spec.name, |s| s.name),
                                    ),
                                    Axis::Y => (
                                        this.model.x_axis().map_or(spec.name, |s| s.name),
                                        spec.name,
                                    ),
                                };
                                let _ = this.set_axes(x, y, cx);
                            }))
                    }),
            )
    }

    fn tooltip(&self, palette: &Palette, cx: &App) -> Option<AnyElement> {
        let i = self.hovered?;
        if self.drag.is_some_and(|d| is_drag(d.start, d.now)) {
            return None;
        }
        let rect = self.rect.get()?;
        let p = self.model.points().get(i)?;
        let [title, values] = self.model.describe(i)?;
        let (sx, sy) = self.model.transform(rect).to_screen(p.x, p.y);
        let (ox, oy) = self.origin.get();
        // Right of the point; flipped to the left near the right edge.
        let flip = sx > rect.left + rect.width * 0.65;
        let left = if flip {
            sx - ox - 190.0
        } else {
            sx - ox + 10.0
        };
        let theme = cx.theme();
        Some(
            div()
                .absolute()
                .left(px(left))
                .top(px(sy - oy - 36.0))
                .w(px(180.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(4.0))
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .text_color(theme.popover_foreground)
                .text_size(px(12.0))
                .child(div().child(title))
                .child(div().text_color(palette.label).child(values))
                .into_any_element(),
        )
    }
}

#[derive(Debug, Clone, Copy)]
enum Axis {
    X,
    Y,
}

fn xy(p: Point<Pixels>) -> (f32, f32) {
    (p.x.as_f32(), p.y.as_f32())
}

fn plot_rect(bounds: Bounds<Pixels>) -> PlotRect {
    let (x, y) = xy(bounds.origin);
    let (w, h) = (bounds.size.width.as_f32(), bounds.size.height.as_f32());
    PlotRect::new(
        x + MARGIN_LEFT,
        y + MARGIN_TOP,
        (w - MARGIN_LEFT - MARGIN_RIGHT).max(1.0),
        (h - MARGIN_TOP - MARGIN_BOTTOM).max(1.0),
    )
}

fn dot(center: (f32, f32), r: f32, color: Hsla) -> PaintQuad {
    fill(
        Bounds::new(
            point(px(center.0 - r), px(center.1 - r)),
            size(px(2.0 * r), px(2.0 * r)),
        ),
        color,
    )
    .corner_radii(px(r))
}

fn ring(center: (f32, f32), r: f32, fill_color: Hsla, border: Hsla, width: f32) -> PaintQuad {
    dot(center, r, fill_color)
        .border_widths(px(width))
        .border_color(border)
}

/// Paint one frame of the plot into `bounds` (the canvas, window coordinates).
fn paint_plot(bounds: Bounds<Pixels>, f: &Frame, window: &mut Window, cx: &mut App) {
    let rect = plot_rect(bounds);
    let model = &f.model;
    let pal = f.palette;
    let area = Bounds::new(
        point(px(rect.left), px(rect.top)),
        size(px(rect.width), px(rect.height)),
    );

    // Grid, axes and tick labels: GPUI Kit's plot primitives. Positions are
    // relative to `area`; ScaleLinear maps the same ranges as our Transform.
    let (xr, yr) = (model.x_range(), model.y_range());
    let xticks = Ticks::new(xr, (rect.width / 90.0).round() as usize);
    let yticks = Ticks::new(yr, (rect.height / 50.0).round() as usize);
    let xs = ScaleLinear::new([xr.min, xr.max], [0.0, rect.width]);
    let ys = ScaleLinear::new([yr.min, yr.max], [rect.height, 0.0]);
    let xpos: Vec<(f64, f32)> = xticks
        .values
        .iter()
        .filter_map(|&v| xs.tick(&v).map(|p| (v, p)))
        .collect();
    let ypos: Vec<(f64, f32)> = yticks
        .values
        .iter()
        .filter_map(|&v| ys.tick(&v).map(|p| (v, p)))
        .collect();
    Grid::new()
        .x(xpos.iter().map(|&(_, p)| px(p)))
        .y(ypos.iter().map(|&(_, p)| px(p)))
        .stroke(pal.grid)
        .dash_array(&[px(4.0), px(3.0)])
        .paint(&area, window);
    PlotAxis::new()
        .x(px(rect.height))
        .x_label(xpos.iter().map(|&(v, p)| {
            AxisText::new(xticks.label(v), px(p), pal.label).align(TextAlign::Center)
        }))
        .y(px(0.0))
        .y_axis(true)
        .y_label_side(gpui_kit::base::plot::AxisLabelSide::Start)
        .y_label(ypos.iter().map(|&(v, p)| {
            AxisText::new(yticks.label(v), px(p), pal.label).align(TextAlign::Right)
        }))
        .stroke(pal.axis)
        .paint(&area, window, cx);

    // Axis titles: x under its tick labels at the right, y above the plot at the left.
    let mut titles = Vec::new();
    if let Some(x) = model.x_axis() {
        titles.push(
            Text::new(
                format!("{} →", x.title),
                point(px(rect.width), px(rect.height + 20.0)),
                pal.label,
            )
            .font_size(px(11.0))
            .align(TextAlign::Right),
        );
    }
    if let Some(y) = model.y_axis() {
        titles.push(
            Text::new(
                format!("↑ {}", y.title),
                point(px(-MARGIN_LEFT + 6.0), px(-17.0)),
                pal.label,
            )
            .font_size(px(11.0)),
        );
    }
    PlotLabel::new(titles).paint(&area, window, cx);

    // Points. Painted in reverse table order so the first pose of a stack is
    // on top, as the hit test picks it; selected points above all others.
    let t = model.transform(rect);
    let dims = f.marks.dims_others();
    let color = |gate: Option<bool>| match (f.by_gate, gate) {
        (true, Some(true)) => pal.pass,
        (true, Some(false)) => pal.fail,
        (true, None) => pal.axis,
        (false, _) => pal.point,
    };
    let mask = f.marks.mask(model.points().len());
    for (i, p) in model.points().iter().enumerate().rev() {
        if mask[i] {
            continue;
        }
        let c = color(p.gate);
        let c = if dims { c.opacity(DIMMED) } else { c };
        window.paint_quad(dot(t.to_screen(p.x, p.y), POINT_R, c));
    }
    for &i in f.marks.selected.iter().rev() {
        let p = &model.points()[i];
        window.paint_quad(ring(
            t.to_screen(p.x, p.y),
            SELECTED_R,
            color(p.gate),
            pal.selected_ring,
            1.5,
        ));
    }
    if let Some(p) = f.hovered.and_then(|i| model.points().get(i)) {
        window.paint_quad(ring(
            t.to_screen(p.x, p.y),
            HOVER_R,
            transparent_black(),
            pal.hover_ring,
            2.0,
        ));
    }

    // The box being dragged.
    if let Some(d) = f.drag.filter(|d| is_drag(d.start, d.now)) {
        let (x0, y0) = (d.start.0.min(d.now.0), d.start.1.min(d.now.1));
        let (x1, y1) = (d.start.0.max(d.now.0), d.start.1.max(d.now.1));
        window.paint_quad(
            fill(
                Bounds::new(point(px(x0), px(y0)), size(px(x1 - x0), px(y1 - y0))),
                pal.box_fill,
            )
            .border_widths(px(1.0))
            .border_color(pal.box_border),
        );
    }
}

impl Render for ScatterView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let palette = Palette {
            grid: theme.border.opacity(0.6),
            axis: theme.muted_foreground,
            label: theme.muted_foreground,
            point: theme.chart_1,
            pass: theme.success,
            fail: theme.danger,
            selected_ring: theme.foreground,
            hover_ring: theme.ring,
            box_fill: theme.primary.opacity(0.12),
            box_border: theme.primary,
        };
        let muted = theme.muted_foreground;
        let border = theme.border;
        let status = self.model.status(&self.selection);
        let frame = Rc::new(Frame {
            model: self.model.clone(),
            marks: self.marks.clone(),
            hovered: self.hovered,
            drag: self.drag,
            by_gate: self.by_gate,
            palette,
        });
        let (rect_cell, origin_cell) = (self.rect.clone(), self.origin.clone());
        let tooltip = self.tooltip(&palette, cx);
        let has_gate = self.model.has_gate();

        let toolbar = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(8.0))
            .border_b_1()
            .border_color(border)
            .child(self.axis_picker(Axis::X, cx))
            .child(self.axis_picker(Axis::Y, cx))
            .when(has_gate, |d| {
                d.child(
                    div().flex().items_center().gap(px(6.0)).child(
                        Button::new("scatter-gate")
                            .small()
                            .label("colour by gate")
                            .selected(self.by_gate)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let on = !this.by_gate;
                                this.set_color_by_gate(on, cx)
                            })),
                    ),
                )
            })
            .when_some(self.note.clone(), |d, note| {
                d.child(div().text_size(px(12.0)).text_color(muted).child(note))
            });

        let plot = div()
            .id("scatter-plot")
            .relative()
            // The tooltip stays inside the plot (no popup over a neighbour).
            .overflow_hidden()
            .flex_1()
            .min_h_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _, cx| this.mouse_down(e, cx)),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| this.mouse_move(e, cx)))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, e: &MouseUpEvent, _, cx| this.mouse_up(e, cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, e: &MouseUpEvent, _, cx| this.mouse_up(e, cx)),
            )
            .child(
                canvas(
                    move |bounds, _, _| {
                        rect_cell.set(Some(plot_rect(bounds)));
                        origin_cell.set(xy(bounds.origin));
                    },
                    move |bounds, _, window, cx| paint_plot(bounds, &frame, window, cx),
                )
                .size_full(),
            )
            .children(tooltip);

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(toolbar)
            .child(plot)
            .child(
                div()
                    .px(px(8.0))
                    .py(px(4.0))
                    .text_size(px(12.0))
                    .text_color(muted)
                    .child(status),
            )
    }
}

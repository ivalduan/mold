//! The 3D view: a `ui-viewport` surface drawn by `mold-render` on its own thread.
//!
//! The panel owns the render host (device, queue, render thread) and the native
//! surface; the UI thread only sends messages. Anything painted over the surface is
//! `deferred(..)` (ADR-0003), or it lands behind the swap chain.
//!
//! It is one panel on the selection bus. The bus carries pose-table `pose_id`s; the
//! scene puts the shared receptor first, so the panel maps between the two through
//! the [`PoseView`] it shows.

use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::Instant;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::*;
use mold_mol::{Arena, PoseId, Selection};
use mold_render::host::{Event, FitReport, Msg, PickReport, RenderHost};
use mold_render::{Layer, Look, preset, srgb_hex_to_linear};
use mold_ui_panels::Publication;
use mold_ui_panels::view::{Connection, SelectionHub};
use mold_ui_viewport::backend::{native_backend, wgpu_backends};
use mold_ui_viewport::element::{Viewport, ViewportElement};

use super::chrome;
use crate::outputs::PoseView;

/// A toolbar label and the layers it stands for.
type NamedPreset = (&'static str, fn() -> Vec<Layer>);

/// The representations the panel header offers. `Poses` draws the scene's pose 0 as
/// the shared receptor, which is where [`PoseView`] puts it.
const PRESETS: [NamedPreset; 5] = [
    ("Poses", || preset::shared_receptor(PoseId(0))),
    ("Complex", preset::complex),
    ("Cartoon", preset::cartoon),
    ("Surface", preset::surface),
    ("Pocket", preset::pocket),
];
const POSES: usize = 0;
const COMPLEX: usize = 1;

/// What is on the GPU, once the render thread says so.
#[derive(Debug, Clone, Copy)]
struct Scene {
    atoms: u32,
    poses: usize,
}

pub struct ViewportPanel {
    // Dropped before `host`: the render thread outlives the surface.
    viewport: Option<Rc<Viewport>>,
    host: Option<Rc<RenderHost>>,
    hub: Entity<SelectionHub>,
    connection: Option<Connection>,
    /// Why there is no picture, in the panel and on stderr.
    failure: Option<String>,
    scene: Option<Scene>,
    /// What the scene is: which node, and the pose mapping when it is poses.
    source: Option<String>,
    poses: Option<PoseView>,
    /// The table poses another panel selected, shown (over the receptor) and
    /// framed; empty: every pose is shown.
    selected: Vec<PoseId>,
    /// Where pose fits report their re-aimed frame: the self-test measures them.
    fit_reports: Option<mpsc::Sender<FitReport>>,
    /// The `at` of the last `Msg::FitPoses`: the instant the selection reached
    /// this panel, which is where `FitReport::request_to_present_ms` starts.
    /// The self-test joins its own click to that report through this.
    last_fit_at: Option<Instant>,
    /// The first frame has been presented.
    ready: bool,
    /// Index into `PRESETS`.
    preset: usize,
    /// The background last sent to the render thread (sRGB 0xRRGGBB): the theme's.
    background: Option<u32>,
}

impl std::fmt::Debug for ViewportPanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewportPanel")
            .field("scene", &self.scene)
            .field("source", &self.source)
            .field("failure", &self.failure)
            .finish_non_exhaustive()
    }
}

impl ViewportPanel {
    /// Start the render thread and attach its swap chain to a native surface in
    /// `window`. A machine without a usable GPU path gets a message in the panel, not
    /// a crash: the rest of the app works without a 3D view.
    pub fn new(hub: &Entity<SelectionHub>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (events_tx, events) = mpsc::channel();
        let host = match RenderHost::new(wgpu_backends(), events_tx) {
            Ok(host) => Rc::new(host),
            Err(error) => return Self::failed(hub, format!("no 3D view: {error}")),
        };
        host.send(Msg::SetLayers(PRESETS[COMPLEX].1()));
        let viewport = native_backend()
            .ok_or_else(|| "this platform has no viewport backend yet".to_string())
            .and_then(|backend| Viewport::new(window, backend.as_ref(), &host));
        let viewport = match viewport {
            Ok(viewport) => viewport,
            Err(error) => return Self::failed(hub, format!("no 3D view: {error}")),
        };
        pump_events(events, cx);
        let connection =
            SelectionHub::connect(hub, "3D view", cx, |this, p, cx| this.on_selection(p, cx));
        Self {
            viewport: Some(viewport),
            host: Some(host),
            hub: hub.clone(),
            connection: Some(connection),
            failure: None,
            scene: None,
            source: None,
            poses: None,
            selected: Vec::new(),
            fit_reports: None,
            last_fit_at: None,
            ready: false,
            preset: COMPLEX,
            background: None,
        }
    }

    fn failed(hub: &Entity<SelectionHub>, message: String) -> Self {
        eprintln!("mold-app: {message}");
        Self {
            viewport: None,
            host: None,
            hub: hub.clone(),
            connection: None,
            failure: Some(message),
            scene: None,
            source: None,
            poses: None,
            selected: Vec::new(),
            fit_reports: None,
            last_fit_at: None,
            ready: false,
            preset: COMPLEX,
            background: None,
        }
    }

    /// The first frame has been presented.
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// Why there is no 3D view, if there is none.
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// The GPU adapter the view draws with, for the status bar.
    pub fn adapter(&self) -> Option<&str> {
        self.host.as_deref().map(|h| h.adapter.as_str())
    }

    /// Atoms and poses on the GPU, once the render thread has them.
    pub fn scene_size(&self) -> Option<(u32, usize)> {
        self.scene.map(|s| (s.atoms, s.poses))
    }

    /// The table pose shown alone, if exactly one is selected.
    pub fn focused(&self) -> Option<PoseId> {
        match self.selected.as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    }

    /// The table poses shown (and framed) because another panel selected them.
    pub fn selected(&self) -> &[PoseId] {
        &self.selected
    }

    /// From now on, every pose fit reports its re-aimed frame on the returned
    /// channel (the self-test's latency check).
    pub fn measure_fits(&mut self) -> mpsc::Receiver<FitReport> {
        let (sender, receiver) = mpsc::channel();
        self.fit_reports = Some(sender);
        receiver
    }

    /// When the selection of the last pose fit was delivered to this panel: the
    /// instant `FitReport::request_to_present_ms` is measured from. The
    /// self-test adds the two to time a click through to the presented frame.
    pub fn last_fit_at(&self) -> Option<Instant> {
        self.last_fit_at
    }

    /// The 3D background the render thread was last given (sRGB 0xRRGGBB).
    pub fn background(&self) -> Option<u32> {
        self.background
    }

    fn send(&self, msg: Msg) {
        if let Some(host) = &self.host {
            host.send(msg);
        }
    }

    /// Frame what is shown.
    pub fn fit(&self) {
        self.send(Msg::Fit);
    }

    /// Show a node's poses over their shared receptor.
    pub fn show_poses(&mut self, source: &str, view: PoseView, cx: &mut Context<Self>) {
        let preset = if view.receptor.is_some() {
            POSES
        } else {
            COMPLEX
        };
        self.load(source, view.scene.clone(), preset);
        self.poses = Some(view);
        cx.notify();
    }

    /// Show a structure as it is.
    pub fn show_structure(&mut self, source: &str, arena: Arc<Arena>, cx: &mut Context<Self>) {
        self.load(source, arena, COMPLEX);
        self.poses = None;
        cx.notify();
    }

    /// Show nothing (the graph was replaced).
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.load("", Arc::new(Arena::new()), COMPLEX);
        self.source = None;
        self.poses = None;
        self.scene = None;
        cx.notify();
    }

    fn load(&mut self, source: &str, arena: Arc<Arena>, preset: usize) {
        self.source = Some(source.to_string());
        self.selected.clear();
        self.scene = None;
        self.preset = preset;
        self.send(Msg::SetLayers(PRESETS[preset].1()));
        self.send(Msg::ShowOnly(None));
        self.send(Msg::LoadScene { arena });
    }

    fn set_preset(&mut self, preset: usize, cx: &mut Context<Self>) {
        self.preset = preset;
        self.send(Msg::SetLayers(PRESETS[preset].1()));
        cx.notify();
    }

    /// Another panel (the table, a plot) selected poses: show them over the receptor
    /// and frame them. One pose or several, the same: `Msg::ShowPoses` draws exactly
    /// those (plus the receptor, which also keeps it in presets that draw it per
    /// pose), and `Msg::FitPoses` re-aims on their ligands together, keeping the
    /// viewing direction, with the pocket around them in view. Nothing selected:
    /// every pose again, and the camera stays where it is.
    ///
    /// Our own echo is ignored: a 3D pick already re-aimed on the picked atom (on the
    /// render thread), and fitting again would fight the click.
    fn on_selection(&mut self, p: Publication, cx: &mut Context<Self>) {
        if self.connection.as_ref().is_some_and(|c| p.is_from(c.panel)) {
            return;
        }
        let at = Instant::now();
        let Some(view) = &self.poses else { return };
        let selected: Vec<PoseId> = p
            .selection
            .poses
            .iter()
            .copied()
            .filter(|pose| (pose.0 as usize) < view.len())
            .collect();
        // No "unchanged, do nothing" shortcut: the bus delivers only changes, and a
        // row selected again after a 3D pick (our own echo, skipped above) re-frames.
        if selected.is_empty() {
            self.send(Msg::ShowOnly(None));
        } else {
            let poses: Vec<PoseId> = selected.iter().map(|&p| view.scene_pose(p)).collect();
            let shown = view
                .receptor
                .into_iter()
                .chain(poses.iter().copied())
                .collect();
            self.send(Msg::ShowPoses(shown));
            self.send(Msg::FitPoses {
                poses,
                at,
                report: self.fit_reports.clone(),
            });
            self.last_fit_at = Some(at);
        }
        self.selected = selected;
        cx.notify();
    }

    /// A click in 3D picked an atom (and the render thread re-aimed on it): select
    /// its pose's row. The receptor is not a row, so picking it selects nothing.
    fn on_pick(&mut self, report: &PickReport, cx: &mut Context<Self>) {
        let (Some(hit), Some(view), Some(connection)) = (report.hit, &self.poses, &self.connection)
        else {
            return;
        };
        let Some(pose) = view.table_pose(hit.pose) else {
            return;
        };
        let me = connection.panel;
        self.hub
            .update(cx, |h, cx| h.publish(me, Selection::single(pose), cx));
    }

    fn on_event(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::CommitComposition => {
                if let Some(viewport) = &self.viewport {
                    viewport.commit();
                }
                return;
            }
            Event::SceneLoaded { atoms, poses, .. } => {
                self.scene = (atoms > 0).then_some(Scene { atoms, poses });
            }
            Event::Failed(message) => {
                eprintln!("mold-app: the 3D view failed: {message}");
                self.failure = Some(message);
            }
            Event::Ready => self.ready = true,
            Event::Picked(report) => {
                self.on_pick(&report, cx);
                return;
            }
            // Stats and the context menu are not shown yet.
            Event::Pressed | Event::ContextMenu { .. } | Event::Stats(_) => return,
        }
        cx.notify();
    }
}

impl Render for ViewportPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut tools: Vec<AnyElement> = PRESETS
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != POSES || self.poses.is_some())
            .map(|(index, (label, _))| {
                let button = Button::new(("preset", index)).xsmall().label(*label);
                let button = if self.preset == index {
                    button.primary()
                } else {
                    button.ghost()
                };
                button
                    .on_click(cx.listener(move |this, _, _, cx| this.set_preset(index, cx)))
                    .into_any_element()
            })
            .collect();
        tools.push(
            Button::new("fit")
                .xsmall()
                .ghost()
                .label("Fit")
                .on_click(cx.listener(|this, _, _, _| this.fit()))
                .into_any_element(),
        );

        let mut title = "3D view".to_string();
        if let Some(source) = &self.source {
            title.push_str(&format!(" · {source}"));
        }
        match (&self.poses, self.scene, self.selected.as_slice()) {
            (Some(_), _, [pose]) => title.push_str(&format!(" · pose {}", pose.0)),
            (Some(view), _, []) => title.push_str(&format!(" · {} poses", view.len())),
            (Some(view), _, several) => {
                title.push_str(&format!(" · {} of {} poses", several.len(), view.len()))
            }
            (None, Some(scene), _) => title.push_str(&format!(" · {} atoms", scene.atoms)),
            (None, None, _) => {}
        }
        // The 3D view sits in the panel like the rest of it: the theme's background,
        // sent to the render thread whenever the theme changes it.
        let background = srgb_hex(cx.theme().background);
        if self.host.is_some() && self.background != Some(background) {
            self.send(Msg::SetLook(Look {
                background: srgb_hex_to_linear(background),
                ..Look::default()
            }));
            self.background = Some(background);
        }
        let mut body = div().size_full().relative().bg(rgb(background));
        if let Some(viewport) = &self.viewport {
            body = body.child(ViewportElement {
                viewport: viewport.clone(),
            });
        }
        let hint = match (&self.failure, self.scene, &self.source) {
            (Some(failure), _, _) => Some(failure.clone()),
            (None, None, None) => Some("Nothing to show yet: run the graph (F5)".into()),
            (None, None, Some(_)) => Some("Loading…".into()),
            (None, Some(_), _) => None,
        };
        if let Some(hint) = hint {
            // Above the swap chain: only deferred content reaches the overlay layer.
            // The text sits on an opaque pill: text on a transparent part of the
            // overlay disappears over the native surface when it is dark (light theme).
            let theme = cx.theme();
            body = body.child(
                deferred(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .px(px(12.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.popover)
                                .text_size(px(13.0))
                                .text_color(theme.muted_foreground)
                                .child(hint),
                        ),
                )
                .priority(1),
            );
        }
        chrome::panel(title, tools, body, cx)
    }
}

/// Render-thread events → UI thread, without blocking it: a background task waits on
/// the channel.
fn pump_events(events: mpsc::Receiver<Event>, cx: &mut Context<ViewportPanel>) {
    cx.spawn(async move |this, cx| {
        let mut events = events;
        loop {
            let (back, event) = cx
                .background_spawn(async move {
                    let event = events.recv();
                    (events, event)
                })
                .await;
            events = back;
            let Ok(event) = event else { break };
            if this
                .update(cx, |this, cx| this.on_event(event, cx))
                .is_err()
            {
                break;
            }
        }
    })
    .detach();
}

/// A theme colour as sRGB `0xRRGGBB`, rounded (GPUI's `u32::from(Rgba)` truncates and
/// keeps alpha).
fn srgb_hex(color: Hsla) -> u32 {
    let c = Rgba::from(color);
    let channel = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    (channel(c.r) << 16) | (channel(c.g) << 8) | channel(c.b)
}

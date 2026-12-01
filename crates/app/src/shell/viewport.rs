//! The 3D view: a `ui-viewport` surface drawn by `mold-render` on its own thread.
//!
//! The panel owns the render host (device, queue, render thread) and the native
//! surface; the UI thread only sends messages. Anything painted over the surface is
//! `deferred(..)` (ADR-0003), or it lands behind the swap chain.

use std::rc::Rc;
use std::sync::mpsc;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::*;
use mold_render::host::{Event, Msg, RenderHost};
use mold_render::{Layer, preset};
use mold_ui_viewport::backend::{native_backend, wgpu_backends};
use mold_ui_viewport::element::{Viewport, ViewportElement};

use super::chrome;

/// A toolbar label and the layers it stands for.
type NamedPreset = (&'static str, fn() -> Vec<Layer>);

/// The representations the panel header offers.
const PRESETS: [NamedPreset; 4] = [
    ("Complex", preset::complex),
    ("Cartoon", preset::cartoon),
    ("Surface", preset::surface),
    ("Pocket", preset::pocket),
];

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
    /// Why there is no picture, in the panel and on stderr.
    failure: Option<String>,
    scene: Option<Scene>,
    /// The first frame has been presented.
    ready: bool,
    /// Index into `PRESETS`.
    preset: usize,
}

impl std::fmt::Debug for ViewportPanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewportPanel")
            .field("scene", &self.scene)
            .field("failure", &self.failure)
            .finish_non_exhaustive()
    }
}

impl ViewportPanel {
    /// Start the render thread and attach its swap chain to a native surface in
    /// `window`. A machine without a usable GPU path gets a message in the panel, not
    /// a crash: the rest of the app works without a 3D view.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (events_tx, events) = mpsc::channel();
        let host = match RenderHost::new(wgpu_backends(), events_tx) {
            Ok(host) => Rc::new(host),
            Err(error) => return Self::failed(format!("no 3D view: {error}")),
        };
        host.send(Msg::SetLayers(PRESETS[0].1()));
        let viewport = native_backend()
            .ok_or_else(|| "this platform has no viewport backend yet".to_string())
            .and_then(|backend| Viewport::new(window, backend.as_ref(), &host));
        let viewport = match viewport {
            Ok(viewport) => viewport,
            Err(error) => return Self::failed(format!("no 3D view: {error}")),
        };
        pump_events(events, cx);
        Self {
            viewport: Some(viewport),
            host: Some(host),
            failure: None,
            scene: None,
            ready: false,
            preset: 0,
        }
    }

    fn failed(message: String) -> Self {
        eprintln!("mold-app: {message}");
        Self {
            viewport: None,
            host: None,
            failure: Some(message),
            scene: None,
            ready: false,
            preset: 0,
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

    fn send(&self, msg: Msg) {
        if let Some(host) = &self.host {
            host.send(msg);
        }
    }

    /// Frame what is shown.
    pub fn fit(&self) {
        self.send(Msg::Fit);
    }

    fn set_preset(&mut self, preset: usize, cx: &mut Context<Self>) {
        self.preset = preset;
        self.send(Msg::SetLayers(PRESETS[preset].1()));
        cx.notify();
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
                self.scene = Some(Scene { atoms, poses });
            }
            Event::Failed(message) => {
                eprintln!("mold-app: the 3D view failed: {message}");
                self.failure = Some(message);
            }
            Event::Ready => self.ready = true,
            // Picks re-aim inside the render thread; the selection bus is wired in a
            // later step. Stats and context menus are not shown yet.
            Event::Pressed | Event::ContextMenu { .. } | Event::Picked(_) | Event::Stats(_) => {
                return;
            }
        }
        cx.notify();
    }
}

impl Render for ViewportPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut tools: Vec<AnyElement> = PRESETS
            .iter()
            .enumerate()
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

        let title = match self.scene {
            Some(Scene { atoms, poses }) => format!("3D view · {poses} poses · {atoms} atoms"),
            None => "3D view".to_string(),
        };
        let mut body = div().size_full().relative().bg(rgb(0x0a0c10));
        if let Some(viewport) = &self.viewport {
            body = body.child(ViewportElement {
                viewport: viewport.clone(),
            });
        }
        let hint = match (&self.failure, self.scene) {
            (Some(failure), _) => Some(failure.clone()),
            (None, None) => Some("Nothing to show yet: run the graph, or inspect a node".into()),
            (None, Some(_)) => None,
        };
        if let Some(hint) = hint {
            // Above the swap chain: only deferred content reaches the overlay layer.
            body = body.child(
                deferred(
                    div()
                        .absolute()
                        .inset_0()
                        .child(chrome::empty_state(hint, cx)),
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

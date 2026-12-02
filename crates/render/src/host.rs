//! The interactive renderer: its own wgpu device and render thread, drawing a
//! scene into a `wgpu::Surface` someone else created (the viewport's
//! `ViewportBackend`). Commands come in over a channel, events go out over
//! another; a slow frame blocks this thread only.
//!
//! Knows nothing about GPUI: pointer events arrive already in the surface's
//! physical pixels, stamped with the `Instant` the UI thread received them.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use glam::{Vec2, Vec3};
use mold_mol::{Arena, PoseId};

use crate::camera::{BoundingSphere, OrbitCamera};
use crate::focus::focus_framing;
use crate::gpu::Gpu;
use crate::layer::{Layer, preset};
use crate::look::Look;
use crate::renderer::{FrameParams, FrameTargets, Pick, Renderer, pick};
use crate::scene::Scene;
use crate::style::Representation;

/// The surface format the host configures. DX12 offers it on every surface.
pub const SURFACE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PointerKind {
    Down(Button),
    Up(Button),
    Move,
    /// Lines; positive zooms in.
    Scroll(f32),
    Leave,
}

/// A pointer event, already in the surface's physical pixels.
#[derive(Clone, Copy, Debug)]
pub struct Pointer {
    pub kind: PointerKind,
    pub x: f32,
    pub y: f32,
    /// In the window's logical pixels, for placing popups.
    pub window_x: f32,
    pub window_y: f32,
    /// When the UI thread received the event: where click latency starts.
    pub at: Instant,
}

/// UI thread → render thread.
#[derive(Debug)]
pub enum Msg {
    /// The surface, already configured once by [`RenderHost::attach`].
    Attach(wgpu::Surface<'static>),
    Resize {
        width: u32,
        height: u32,
    },
    Pointer(Pointer),
    /// Uploads an arena, drawn with the current layers, and frames it. Bonds
    /// come from the arena (guessed for poses that have none).
    LoadScene {
        arena: Arc<Arena>,
    },
    /// What is drawn and how ([`preset::complex`] until set).
    SetLayers(Vec<Layer>),
    /// Everything in one representation: [`preset::whole`].
    SetRepresentation(Representation),
    /// Lighting, silhouettes, fog, background, antialiasing samples.
    SetLook(Look),
    /// Parallel (`true`) or perspective projection.
    SetOrthographic(bool),
    /// Draw every pose (`None`) or only one.
    ShowOnly(Option<PoseId>),
    /// Draw exactly these poses (layers scoped to one pose, such as a shared
    /// receptor, are drawn regardless).
    ShowPoses(Vec<PoseId>),
    /// Frame everything drawn, the shared receptor included.
    Fit,
    /// Frame these poses, shown or not: their ligands with a margin for the
    /// pocket around them ([`crate::focus`]), from the current viewing
    /// direction. Several poses are framed together. The next frame presented
    /// is the re-aimed one; once it is presented, a [`FitReport`] goes to
    /// `report` (if given), timed from `at` (when the request was made, e.g.
    /// a selection delivered).
    FitPoses {
        poses: Vec<PoseId>,
        at: Instant,
        report: Option<Sender<FitReport>>,
    },
    SetVisible(bool),
    /// Keep turning the camera, so every frame is a new one.
    SetSpin(bool),
    /// Sleep this long in every frame (shows a slow frame does not block the
    /// UI thread).
    SetFrameDelay(Duration),
    /// Self-test: click where global atom `atom` is drawn, as if at `at`.
    ClickAtom {
        atom: u32,
        at: Instant,
    },
    Shutdown,
}

/// Render thread → UI thread.
#[derive(Clone, Debug)]
pub enum Event {
    /// The first frame has been presented.
    Ready,
    /// A newly configured swap chain has presented: on platforms whose
    /// backend says so, the UI thread must commit the composition now.
    CommitComposition,
    /// The viewport was pressed: dismiss open popups.
    Pressed,
    ContextMenu {
        window_x: f32,
        window_y: f32,
    },
    SceneLoaded {
        atoms: u32,
        bonds: u32,
        poses: usize,
    },
    Picked(PickReport),
    Stats(Stats),
    Failed(String),
}

#[derive(Clone, Copy, Debug)]
pub struct PickReport {
    pub hit: Option<Pick>,
    /// GPU readback of the id under the pointer, including the wait.
    pub pick_us: f32,
    /// From the UI thread receiving the press to `present` returning for the
    /// first frame with the re-aimed camera. `None` on a miss.
    pub click_to_present_ms: Option<f32>,
    /// How far the picked atom's centre lands from the viewport centre after
    /// re-aiming, in physical pixels.
    pub centring_error_px: Option<f32>,
}

/// What a [`Msg::FitPoses`] did.
#[derive(Clone, Copy, Debug)]
pub struct FitReport {
    /// Poses asked for.
    pub poses: usize,
    /// What was framed (the poses' focus bounds, before the margin). `None`:
    /// none of the poses is in the scene, and the camera did not move.
    pub bounds: Option<BoundingSphere>,
    /// From the request's `at` to `present` returning for the first frame
    /// with the re-aimed camera.
    pub request_to_present_ms: f32,
    /// How far the framed centre lands from the viewport centre, in physical
    /// pixels.
    pub centring_error_px: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub frames_total: u64,
    pub fps: f32,
    /// Render-thread time per frame, including the wait for a swap-chain
    /// image (vsync), so not a GPU cost.
    pub cpu_frame_ms: f32,
    pub width: u32,
    pub height: u32,
}

/// The UI thread's side: the instance and device surfaces are created on,
/// and the channel to the render thread.
#[derive(Debug)]
pub struct RenderHost {
    instance: wgpu::Instance,
    device: wgpu::Device,
    config: wgpu::SurfaceConfiguration,
    commands: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
    pub adapter: String,
}

impl RenderHost {
    /// Creates the instance on `backends` (the viewport backend's, e.g. DX12
    /// on Windows), the device, and the render thread.
    pub fn new(backends: wgpu::Backends, events: Sender<Event>) -> Result<Self, String> {
        let (instance, gpu) = Gpu::create(backends, "mold viewport")
            .map_err(|e| format!("{e} (backends {backends:?})"))?;
        let adapter = gpu.adapter_name();
        let config = surface_config();
        let (commands, receiver) = mpsc::channel();
        let device = gpu.device.clone();
        let thread = std::thread::Builder::new()
            .name("mold-render".into())
            .spawn({
                let config = config.clone();
                move || {
                    let failures = events.clone();
                    gpu.device
                        .on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
                            eprintln!("wgpu error: {error}");
                            failures.send(Event::Failed(error.to_string())).ok();
                        }));
                    // Pipelines compile here, off the UI thread.
                    RenderLoop::new(gpu, config, events).run(receiver);
                }
            })
            .map_err(|e| format!("spawning the render thread: {e}"))?;
        Ok(Self {
            instance,
            device,
            config,
            commands,
            thread: Some(thread),
            adapter,
        })
    }

    pub fn instance(&self) -> &wgpu::Instance {
        &self.instance
    }

    /// Configures `surface` on this thread and hands it to the render thread.
    /// The first configure is what attaches the swap chain to the native
    /// surface, so the caller commits right after when its backend asks.
    pub fn attach(&self, surface: wgpu::Surface<'static>) {
        surface.configure(&self.device, &self.config);
        self.send(Msg::Attach(surface));
    }

    pub fn send(&self, msg: Msg) {
        self.commands.send(msg).ok();
    }

    pub fn sender(&self) -> Sender<Msg> {
        self.commands.clone()
    }
}

impl Drop for RenderHost {
    fn drop(&mut self) {
        self.send(Msg::Shutdown);
        if let Some(thread) = self.thread.take() {
            thread.join().ok();
        }
    }
}

fn surface_config() -> wgpu::SurfaceConfiguration {
    wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format: SURFACE_FORMAT,
        width: 1,
        height: 1,
        // vsync blocks only the render thread.
        present_mode: wgpu::PresentMode::Fifo,
        desired_maximum_frame_latency: 1,
        alpha_mode: wgpu::CompositeAlphaMode::Opaque,
        color_space: wgpu::SurfaceColorSpace::Auto,
        view_formats: Vec::new(),
    }
}

struct Press {
    button: Button,
    last: Vec2,
    dragged: bool,
}

/// A camera fit waiting for the next frame.
enum Fit {
    /// Everything drawn.
    Visible,
    /// These poses' focus bounds.
    Poses {
        poses: Vec<PoseId>,
        at: Instant,
        report: Option<Sender<FitReport>>,
    },
}

/// A [`Msg::FitPoses`] applied, waiting for its frame to be presented.
struct PendingFit {
    at: Instant,
    report: Sender<FitReport>,
    poses: usize,
    bounds: Option<BoundingSphere>,
}

/// A click waiting for the frame that shows its result.
struct PendingPick {
    at: Instant,
    hit: Pick,
    center: Vec3,
    pick_us: f32,
}

struct Loaded {
    arena: Arc<Arena>,
    scene: Scene,
}

struct RenderLoop {
    gpu: Gpu,
    config: wgpu::SurfaceConfiguration,
    surface: Option<wgpu::Surface<'static>>,
    events: Sender<Event>,
    renderer: Renderer,
    targets: Option<FrameTargets>,
    loaded: Option<Loaded>,
    camera: OrbitCamera,
    layers: Vec<Layer>,
    look: Look,
    selected: Option<u32>,
    fit: Option<Fit>,
    pending_fit: Option<PendingFit>,
    visible: bool,
    dirty: bool,
    spin: bool,
    frame_delay: Duration,
    commit_pending: bool,
    announced_ready: bool,
    press: Option<Press>,
    pending_pick: Option<PendingPick>,
    frames_total: u64,
    frames_since_report: u32,
    cpu_ms_since_report: f32,
    last_report: Instant,
}

impl RenderLoop {
    fn new(gpu: Gpu, config: wgpu::SurfaceConfiguration, events: Sender<Event>) -> Self {
        let renderer = Renderer::new(&gpu.device, config.format);
        Self {
            gpu,
            config,
            surface: None,
            events,
            renderer,
            targets: None,
            loaded: None,
            camera: OrbitCamera::default(),
            layers: preset::complex(),
            look: Look::default(),
            selected: None,
            fit: None,
            pending_fit: None,
            visible: true,
            dirty: true,
            spin: false,
            frame_delay: Duration::ZERO,
            commit_pending: true,
            announced_ready: false,
            press: None,
            pending_pick: None,
            frames_total: 0,
            frames_since_report: 0,
            cpu_ms_since_report: 0.0,
            last_report: Instant::now(),
        }
    }

    fn run(mut self, commands: Receiver<Msg>) {
        loop {
            if !self.wants_frame() {
                self.report(true);
                match commands.recv() {
                    Ok(msg) => {
                        if !self.handle(msg) {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
            while let Ok(msg) = commands.try_recv() {
                if !self.handle(msg) {
                    return;
                }
            }
            if self.wants_frame() {
                self.frame();
                self.report(false);
            }
        }
    }

    fn ready(&self) -> bool {
        self.surface.is_some() && self.config.width > 1 && self.config.height > 1
    }

    /// A frame is wanted when something changed, or while a still view is
    /// still converging (antialiasing samples, occlusion being baked).
    fn wants_frame(&self) -> bool {
        let converging =
            self.loaded.is_some() && self.targets.as_ref().is_none_or(|t| !t.converged());
        self.visible && self.ready() && (self.dirty || self.spin || converging)
    }

    fn size(&self) -> (f32, f32) {
        (self.config.width as f32, self.config.height as f32)
    }

    fn set_layers(&mut self, layers: Vec<Layer>) {
        if let Some(loaded) = &mut self.loaded {
            loaded
                .scene
                .set_layers(&self.gpu.device, &self.renderer, &loaded.arena, &layers);
        }
        self.layers = layers;
        self.dirty = true;
    }

    /// Returns false on shutdown.
    fn handle(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Attach(surface) => {
                self.surface = Some(surface);
                self.commit_pending = true;
                self.dirty = true;
            }
            Msg::Resize { width, height } => self.resize(width, height),
            Msg::Pointer(pointer) => self.pointer(pointer),
            Msg::LoadScene { arena } => {
                match Scene::with_layers(&self.gpu.device, &self.renderer, &arena, &self.layers) {
                    Ok(scene) => {
                        self.events
                            .send(Event::SceneLoaded {
                                atoms: scene.atom_count(),
                                bonds: scene.bond_count(),
                                poses: scene.pose_count(),
                            })
                            .ok();
                        self.loaded = Some(Loaded { arena, scene });
                        self.selected = None;
                        self.fit = Some(Fit::Visible);
                        self.dirty = true;
                    }
                    Err(error) => {
                        self.events.send(Event::Failed(error.to_string())).ok();
                    }
                }
            }
            Msg::SetLayers(layers) => self.set_layers(layers),
            Msg::SetRepresentation(representation) => {
                self.set_layers(preset::whole(representation));
            }
            Msg::SetLook(look) => {
                self.look = look;
                self.dirty = true;
            }
            Msg::SetOrthographic(orthographic) => {
                if self.camera.orthographic != orthographic {
                    self.camera.orthographic = orthographic;
                    // Keep the framing: refit what is shown, unless a fit
                    // is already on its way.
                    self.fit.get_or_insert(Fit::Visible);
                    self.dirty = true;
                }
            }
            Msg::ShowOnly(pose) => {
                if let Some(loaded) = &mut self.loaded {
                    loaded.scene.show_only(pose);
                    self.dirty = true;
                }
            }
            Msg::ShowPoses(poses) => {
                if let Some(loaded) = &mut self.loaded {
                    loaded.scene.show_poses(&poses);
                    self.dirty = true;
                }
            }
            Msg::Fit => {
                self.fit = Some(Fit::Visible);
                self.dirty = true;
            }
            Msg::FitPoses { poses, at, report } => {
                self.fit = Some(Fit::Poses { poses, at, report });
                self.dirty = true;
            }
            Msg::SetVisible(visible) => {
                self.visible = visible;
                self.press = None;
                if visible {
                    self.dirty = true;
                } else {
                    // A hidden viewport gives up its targets; the swap chain
                    // keeps the last frame for when it comes back.
                    self.targets = None;
                }
            }
            Msg::ClickAtom { atom, at } => {
                self.fit_if_pending();
                let (width, height) = self.size();
                let center = self
                    .loaded
                    .as_ref()
                    .and_then(|l| l.arena.positions().get(atom as usize).copied());
                let Some(center) = center else {
                    return true;
                };
                match self.camera.project(Vec3::from(center), width, height) {
                    Some(pixel) => self.click(pixel, at),
                    None => eprintln!("self-test: atom {atom} is behind the camera"),
                }
            }
            Msg::SetSpin(spin) => {
                self.spin = spin;
                self.dirty = true;
            }
            Msg::SetFrameDelay(delay) => self.frame_delay = delay,
            Msg::Shutdown => return false,
        }
        true
    }

    fn resize(&mut self, width: u32, height: u32) {
        let (width, height) = (width.max(1), height.max(1));
        if (width, height) == (self.config.width, self.config.height) {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        if let Some(surface) = &self.surface {
            surface.configure(&self.gpu.device, &self.config);
            self.commit_pending = true;
        }
        self.targets = None;
        self.dirty = true;
    }

    fn pointer(&mut self, pointer: Pointer) {
        let position = Vec2::new(pointer.x, pointer.y);
        match pointer.kind {
            PointerKind::Down(button) => {
                self.events.send(Event::Pressed).ok();
                match button {
                    Button::Left | Button::Middle => {
                        self.press = Some(Press {
                            button,
                            last: position,
                            dragged: false,
                        });
                        if button == Button::Left {
                            self.click(position, pointer.at);
                        }
                    }
                    Button::Right => {
                        self.events
                            .send(Event::ContextMenu {
                                window_x: pointer.window_x,
                                window_y: pointer.window_y,
                            })
                            .ok();
                    }
                }
            }
            PointerKind::Up(Button::Left | Button::Middle) | PointerKind::Leave => {
                self.press = None
            }
            PointerKind::Up(Button::Right) => {}
            PointerKind::Move => {
                let height = self.size().1;
                if let Some(press) = &mut self.press {
                    let delta = position - press.last;
                    if press.dragged || delta.length() > 3.0 {
                        press.dragged = true;
                        press.last = position;
                        match press.button {
                            Button::Middle => self.camera.pan(delta.x, delta.y, height),
                            _ => self.camera.orbit(delta.x, delta.y),
                        }
                        self.dirty = true;
                    }
                }
            }
            PointerKind::Scroll(lines) => {
                self.camera.zoom(lines);
                self.dirty = true;
            }
        }
    }

    /// Picks under `position` from the id target and, on a hit, re-aims at
    /// once: the next frame is the re-aimed one, and its present closes the
    /// latency measurement.
    fn click(&mut self, position: Vec2, at: Instant) {
        // The id target must show what the camera shows now.
        if self.dirty && self.visible && self.ready() {
            self.frame();
        }
        let started = Instant::now();
        let hit = match (&self.targets, &self.loaded) {
            (Some(targets), Some(loaded)) => pick(
                &self.gpu.device,
                &self.gpu.queue,
                targets,
                &loaded.scene,
                position.x,
                position.y,
            ),
            _ => None,
        };
        let pick_us = started.elapsed().as_secs_f32() * 1e6;
        let center = hit.and_then(|hit| {
            let loaded = self.loaded.as_ref()?;
            loaded
                .arena
                .positions()
                .get(hit.atom as usize)
                .map(|&p| Vec3::from(p))
        });
        match (hit, center) {
            (Some(hit), Some(center)) => {
                self.camera.re_aim(center);
                self.selected = Some(hit.atom);
                self.dirty = true;
                self.pending_pick = Some(PendingPick {
                    at,
                    hit,
                    center,
                    pick_us,
                });
            }
            _ => {
                self.events
                    .send(Event::Picked(PickReport {
                        hit: None,
                        pick_us,
                        click_to_present_ms: None,
                        centring_error_px: None,
                    }))
                    .ok();
            }
        }
    }

    /// Applies a pending fit once there is a viewport to fit into. A pose
    /// fit keeps the viewing direction and is reported after its frame is
    /// presented; one whose poses are all unknown leaves the camera alone.
    fn fit_if_pending(&mut self) {
        if !self.ready() {
            return;
        }
        let Some(fit) = self.fit.take() else { return };
        let (width, height) = self.size();
        let Some(loaded) = &self.loaded else { return };
        match fit {
            Fit::Visible => {
                if let Some(bounds) = loaded.scene.visible_bounds() {
                    self.camera.fit(bounds, width / height);
                }
            }
            Fit::Poses { poses, at, report } => {
                let bounds = loaded.scene.focus_bounds(&loaded.arena, &poses);
                if let Some(bounds) = bounds {
                    self.camera.fit(focus_framing(bounds), width / height);
                }
                self.pending_fit = report.map(|report| PendingFit {
                    at,
                    report,
                    poses: poses.len(),
                    bounds,
                });
            }
        }
    }

    fn frame(&mut self) {
        let started = Instant::now();
        self.fit_if_pending();
        if self.targets.is_none() {
            self.targets = Some(FrameTargets::new(
                &self.gpu.device,
                self.config.width,
                self.config.height,
            ));
        }
        let Some(surface) = &self.surface else {
            return;
        };
        let frame = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                surface.configure(&self.gpu.device, &self.config);
                self.commit_pending = true;
                return;
            }
            _ => {
                // Occluded or timed out: stay dirty and try again shortly.
                std::thread::sleep(Duration::from_millis(16));
                return;
            }
        };
        if self.spin {
            self.camera.orbit(2.0, 0.0);
        }
        if !self.frame_delay.is_zero() {
            std::thread::sleep(self.frame_delay);
        }
        let view = frame.texture.create_view(&Default::default());
        let mut encoder = self.gpu.device.create_command_encoder(&Default::default());
        let params = FrameParams {
            selected: self.selected,
            look: self.look,
            ..FrameParams::new(self.camera)
        };
        let targets = self.targets.as_mut().expect("created above");
        match &mut self.loaded {
            Some(loaded) => self.renderer.draw(
                &self.gpu.device,
                &self.gpu.queue,
                &mut encoder,
                &mut loaded.scene,
                &params,
                &view,
                targets,
            ),
            None => clear(&mut encoder, &view, self.look.background),
        }
        self.gpu.queue.submit([encoder.finish()]);
        self.gpu.queue.present(frame);
        self.dirty = false;
        self.frames_total += 1;
        self.frames_since_report += 1;
        self.cpu_ms_since_report += started.elapsed().as_secs_f32() * 1000.0;

        // wgpu attaches the swap chain but cannot commit a composition it does
        // not own; whoever owns it must, after the first present following
        // each configure.
        if std::mem::take(&mut self.commit_pending) {
            self.events.send(Event::CommitComposition).ok();
        }
        if !self.announced_ready {
            self.announced_ready = true;
            self.events.send(Event::Ready).ok();
        }
        if let Some(pending) = self.pending_fit.take() {
            let (width, height) = self.size();
            let centring_error_px = pending.bounds.and_then(|b| {
                self.camera
                    .project(b.center, width, height)
                    .map(|p| (p - Vec2::new(width, height) * 0.5).length())
            });
            pending
                .report
                .send(FitReport {
                    poses: pending.poses,
                    bounds: pending.bounds,
                    request_to_present_ms: pending.at.elapsed().as_secs_f32() * 1000.0,
                    centring_error_px,
                })
                .ok();
        }
        if let Some(pending) = self.pending_pick.take() {
            let (width, height) = self.size();
            let click_to_present_ms = pending.at.elapsed().as_secs_f32() * 1000.0;
            let centring_error_px = self
                .camera
                .project(pending.center, width, height)
                .map(|p| (p - Vec2::new(width, height) * 0.5).length());
            self.events
                .send(Event::Picked(PickReport {
                    hit: Some(pending.hit),
                    pick_us: pending.pick_us,
                    click_to_present_ms: Some(click_to_present_ms),
                    centring_error_px,
                }))
                .ok();
        }
    }

    fn report(&mut self, idle: bool) {
        let elapsed = self.last_report.elapsed().as_secs_f32();
        if self.frames_since_report == 0 || (!idle && elapsed < 0.5) {
            return;
        }
        let frames = self.frames_since_report as f32;
        self.events
            .send(Event::Stats(Stats {
                frames_total: self.frames_total,
                fps: if idle {
                    0.0
                } else {
                    frames / elapsed.max(1e-3)
                },
                cpu_frame_ms: self.cpu_ms_since_report / frames,
                width: self.config.width,
                height: self.config.height,
            }))
            .ok();
        self.frames_since_report = 0;
        self.cpu_ms_since_report = 0.0;
        self.last_report = Instant::now();
    }
}

/// An empty frame before a scene is loaded.
fn clear(encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView, background: [f32; 3]) {
    let [r, g, b] = background.map(f64::from);
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("clear"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color { r, g, b, a: 1.0 }),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
}

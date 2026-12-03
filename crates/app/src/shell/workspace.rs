//! The root view: owns the open document, the graph it edits, and the panels.
//!
//! The graph lives in one `ui-graph` [`GraphDoc`] (an `Editor` with undo), node
//! positions in the canvas; [`Document`] turns the two into a recipe and says whether
//! it differs from the file. Opening a recipe replaces the `GraphDoc` and the canvas
//! with new ones, so no state of the previous graph (selection, gesture, undo) leaks
//! into the next.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{AppMenuBar, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::resizable::{h_resizable, resizable_panel, v_resizable};
use gpui_kit::*;
use mold_graph::{Editor, Graph, ItemGraph, NodeId, Registry};
use mold_jobs::Workers;
use mold_session::envs::Install;
use mold_session::{Error, Host, Notice};
use mold_ui_graph::canvas::{GraphDoc, Renderers, Vec2};
use mold_ui_graph::view::{DefaultNodeRenderer, GraphCanvas};
use mold_ui_panels::scatter::ScatterModel;
use mold_ui_panels::table::PoseTableModel;
use mold_ui_panels::view::{PoseTableView, ScatterView, SelectionHub};

use super::Args;
use super::actions::*;
use super::chrome;
use super::theme;
use super::viewport::ViewportPanel;
use crate::document::{self, Document};
use crate::outputs::{self, NotShown, Shown};
use crate::runtime::{self, Cook, CookEvent, EnvInstall, InstallEvent, Summary};
use crate::settings::{Settings, Theme};
use polars::prelude::DataFrame;

pub struct Workspace {
    host: Host,
    /// Every node kind of this build, for editing: no network access. A run gets its
    /// own registry from `mold-session`.
    registry: Arc<Registry>,
    document: Document,
    graph: Entity<GraphDoc>,
    canvas: Entity<GraphCanvas>,
    viewport: Entity<ViewportPanel>,
    /// The one selection bus; every panel connects to it, none owns it. Held here
    /// so it outlives every panel.
    hub: Entity<SelectionHub>,
    table: Entity<PoseTableView>,
    /// The affinity-vs-confidence plot, beside the table and on the same hub.
    scatter: Entity<ScatterView>,
    menu_bar: Entity<AppMenuBar>,
    /// What the canvas observers are attached to; replaced with the graph.
    observers: Vec<Subscription>,
    modified: bool,
    title: String,
    status: SharedString,
    /// Set once the user agreed to close, so the close is not asked about twice.
    closing: bool,
    /// The cook in progress, if any. Dropping it cancels it and stops its workers.
    cook: Option<Cook>,
    /// Worker environments installing before a run, if any. Dropping it stops uv
    /// and removes what it built.
    install: Option<EnvInstall>,
    /// Bumped whenever the graph on screen is replaced or a run starts, so events
    /// of an older run never reach the badges of a newer graph.
    run_generation: u64,
    /// The items of the last run that ended, for inspecting outputs.
    last_run: Option<ItemGraph>,
    /// Which node the table shows, and how many rows.
    table_source: Option<(NodeId, usize)>,
    settings: Settings,
    /// Where `settings` are kept; none in the self-test, which never writes them.
    settings_path: Option<PathBuf>,
    /// Follows the system's light/dark while the theme is "Follow system".
    _appearance: Subscription,
}

impl std::fmt::Debug for Workspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workspace")
            .field("document", &self.document)
            .field("modified", &self.modified)
            .finish_non_exhaustive()
    }
}

impl Workspace {
    pub fn new(
        args: Args,
        settings: Settings,
        settings_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let (host, status) = match Host::discover(args.workers.as_deref()) {
            Ok(host) => {
                let names: Vec<&str> = host.workers.names().collect();
                let status = if names.is_empty() {
                    "no worker manifests found: nodes that need a worker cannot run".into()
                } else {
                    format!("workers: {}", names.join(", "))
                };
                (host, status)
            }
            Err(e) => {
                eprintln!("mold-app: {e}");
                let fallback = Host::new(
                    Arc::new(Workers::new()),
                    mold_nodes::NodeEnv::new().msa_providers(),
                );
                (fallback, format!("worker manifests: {e}"))
            }
        };
        let registry = host.registry();
        let graph = cx.new(|_| GraphDoc::empty(registry.clone()));
        let canvas = cx.new(|cx| GraphCanvas::new(graph.clone(), cx));
        let hub = cx.new(|_| SelectionHub::new());
        let viewport = cx.new(|cx| ViewportPanel::new(&hub, window, cx));
        let model = PoseTableModel::from_frame(&mold_mol::pose_table::empty())
            .expect("the empty pose table has the pose-table schema");
        let plot = ScatterModel::new(model.table().clone());
        let table = cx.new(|cx| PoseTableView::new(&hub, model, window, cx));
        let scatter = cx.new(|cx| ScatterView::new(&hub, plot, cx));
        let menu_bar = AppMenuBar::new(cx);

        let workspace = cx.new(|cx| {
            let mut this = Self {
                host,
                registry,
                document: Document::untitled(),
                graph: graph.clone(),
                canvas: canvas.clone(),
                viewport,
                hub,
                table,
                scatter,
                menu_bar,
                observers: Vec::new(),
                modified: false,
                title: String::new(),
                status: status.into(),
                closing: false,
                cook: None,
                install: None,
                run_generation: 0,
                last_run: None,
                table_source: None,
                settings,
                settings_path,
                _appearance: cx.observe_window_appearance(window, |this: &mut Self, window, cx| {
                    if this.settings.theme == Theme::System {
                        theme::apply(Theme::System, Some(window), cx);
                    }
                }),
            };
            this.adopt(graph, canvas, window, cx);
            this
        });

        let weak = workspace.downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.should_close(window, cx))
                .unwrap_or(true)
        });
        if let Some(path) = &args.recipe {
            workspace.update(cx, |this, cx| this.open_path(path, window, cx));
        }
        if args.self_test {
            workspace.update(cx, |_, cx| super::self_test::run(cx, window));
        }
        workspace
    }

    // ---- the graph and the document ---------------------------------------------------

    /// Make `graph`/`canvas` the ones on screen, and follow their changes.
    fn adopt(
        &mut self,
        graph: Entity<GraphDoc>,
        canvas: Entity<GraphCanvas>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A run belongs to the graph it was started on.
        self.cook = None;
        self.last_run = None;
        self.run_generation += 1;
        self.show_nothing(cx);
        // The "→" in a node's header: show its output (product principle #3).
        let this = cx.entity().downgrade();
        canvas.update(cx, |c, _| {
            c.on_inspect(move |id, _, cx| {
                let id = id.clone();
                this.update(cx, |this, cx| this.inspect(&id, cx)).ok();
            });
        });
        self.observers = vec![
            cx.observe_in(&graph, window, |this, _, window, cx| {
                this.refresh(window, cx)
            }),
            cx.observe_in(&canvas, window, |this, _, window, cx| {
                this.refresh(window, cx)
            }),
        ];
        let focus = canvas.read(cx).focus_handle().clone();
        window.focus(&focus, cx);
        self.graph = graph;
        self.canvas = canvas;
        self.refresh(window, cx);
    }

    /// Replace what is on screen with `graph` at `positions`, with an empty history.
    fn show(
        &mut self,
        graph: Graph,
        positions: BTreeMap<NodeId, Vec2>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let editor = Editor::from_graph(graph, self.registry.clone()).map_err(|e| e.to_string())?;
        let doc = cx.new(|_| GraphDoc::new(editor));
        let registry = self.registry.clone();
        let canvas = cx.new(|cx| {
            let mut c = GraphCanvas::new(doc.clone(), cx);
            for (id, p) in positions {
                c.state_mut().set_position(id, p);
            }
            // Place what the recipe did not, now rather than on the first frame, so
            // the document's baseline is the placement the user sees.
            let graph = doc.read(cx).graph().clone();
            let renderers = Renderers::new(Arc::new(DefaultNodeRenderer));
            c.state_mut().place_new_nodes(&graph, &registry, &renderers);
            c
        });
        self.adopt(doc, canvas, window, cx);
        Ok(())
    }

    fn positions(&self, cx: &App) -> BTreeMap<NodeId, Vec2> {
        self.canvas.read(cx).state().positions().clone()
    }

    /// Recompute "modified" and the window title after any change.
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let positions = self.positions(cx);
        let graph = self.graph.read(cx).graph();
        self.modified = self.document.is_modified(graph, &positions);
        let title = self.document.title(self.modified);
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }
        cx.notify();
    }

    pub(super) fn open_path(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        match Document::open(path, &self.registry) {
            Ok((document, recipe)) => {
                let positions = document::positions_of(&recipe.layout);
                match self.show(recipe.graph, positions, window, cx) {
                    Ok(()) => {
                        self.document = document;
                        for w in self
                            .host
                            .worker_warnings(self.graph.read(cx).graph(), &self.registry)
                        {
                            eprintln!("mold-app: warning: {w}");
                        }
                        self.status = format!("opened {}", mold_session::display(path)).into();
                        self.refresh(window, cx);
                    }
                    Err(e) => self.error("Cannot open the recipe", e, window, cx),
                }
            }
            Err(e) => self.error("Cannot open the recipe", e.message, window, cx),
        }
    }

    /// Write to `path` and make it this document's. `true` when it was written.
    pub(super) fn write_to(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let positions = self.positions(cx);
        let graph = self.graph.read(cx).graph().clone();
        match self.document.save_as(path, &graph, &positions) {
            Ok(()) => {
                self.status = format!("saved {}", mold_session::display(path)).into();
                self.refresh(window, cx);
                true
            }
            Err(Error { message, .. }) => {
                self.error("Cannot save the recipe", message, window, cx);
                false
            }
        }
    }

    /// Save where the document lives, or ask where. Resolves to `true` when saved.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
        match self.document.path().map(Path::to_path_buf) {
            Some(path) => Task::ready(self.write_to(&path, window, cx)),
            None => self.save_as(window, cx),
        }
    }

    fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
        let dir = self
            .document
            .path()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let name = match self.document.path() {
            Some(_) => self.document.name(),
            None => format!("recipe.{}", document::EXTENSION),
        };
        let chosen = cx.prompt_for_new_path(&dir, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else {
                return false;
            };
            let path = document::with_extension(path);
            this.update_in(cx, |this, window, cx| this.write_to(&path, window, cx))
                .unwrap_or(false)
        })
    }

    /// Before the graph on screen is replaced or the app closes: if it has unsaved
    /// changes, ask. Resolves to `true` when it is fine to go on.
    fn confirm_discard(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
        if !self.modified {
            return Task::ready(true);
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Save the changes to {}?", self.document.name()),
            Some("They are lost if you don't save them."),
            &["Save", "Don't save", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| match answer.await {
            Ok(0) => match this.update_in(cx, |this, window, cx| this.save(window, cx)) {
                Ok(saving) => saving.await,
                Err(_) => false,
            },
            Ok(1) => true,
            _ => false,
        })
    }

    /// The window's close button. Unsaved changes are asked about first; the window
    /// then closes itself once the answer allows it.
    fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.closing || !self.modified {
            return true;
        }
        let go = self.confirm_discard(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if go.await {
                this.update_in(cx, |this, window, _| {
                    this.closing = true;
                    window.remove_window();
                })
                .ok();
            }
        })
        .detach();
        false
    }

    fn error(
        &mut self,
        what: &str,
        detail: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let detail = detail.into();
        eprintln!("mold-app: {what}: {detail}");
        self.status = format!("{what}: {detail}").into();
        // The answer is the only button; nothing waits for it.
        drop(window.prompt(PromptLevel::Critical, what, Some(&detail), &["OK"], cx));
        cx.notify();
    }

    // ---- actions ----------------------------------------------------------------------

    pub(super) fn on_new(&mut self, _: &NewRecipe, window: &mut Window, cx: &mut Context<Self>) {
        let go = self.confirm_discard(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if !go.await {
                return;
            }
            this.update_in(cx, |this, window, cx| {
                if let Err(e) = this.show(Graph::new(), BTreeMap::new(), window, cx) {
                    this.error("Cannot start a new recipe", e, window, cx);
                    return;
                }
                this.document = Document::untitled();
                this.status = "new recipe".into();
                this.refresh(window, cx);
            })
            .ok();
        })
        .detach();
    }

    fn on_open(&mut self, _: &OpenRecipe, window: &mut Window, cx: &mut Context<Self>) {
        let go = self.confirm_discard(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if !go.await {
                return;
            }
            let Ok(chosen) = this.update(cx, |_, cx| {
                cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: Some("Open recipe".into()),
                })
            }) else {
                return;
            };
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |this, window, cx| this.open_path(&path, window, cx))
                .ok();
        })
        .detach();
    }

    fn on_save(&mut self, _: &SaveRecipe, window: &mut Window, cx: &mut Context<Self>) {
        self.save(window, cx).detach();
    }

    fn on_save_as(&mut self, _: &SaveRecipeAs, window: &mut Window, cx: &mut Context<Self>) {
        self.save_as(window, cx).detach();
    }

    fn on_quit(&mut self, _: &Quit, window: &mut Window, cx: &mut Context<Self>) {
        let go = self.confirm_discard(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if go.await {
                this.update(cx, |this, cx| {
                    this.closing = true;
                    cx.quit();
                })
                .ok();
            }
        })
        .detach();
    }

    pub(super) fn on_undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        self.canvas.update(cx, |c, cx| c.undo(cx));
    }

    fn on_redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        self.canvas.update(cx, |c, cx| c.redo(cx));
    }

    fn on_delete(&mut self, _: &DeleteSelection, _: &mut Window, cx: &mut Context<Self>) {
        self.canvas.update(cx, |c, cx| c.delete_selection(cx));
    }

    fn on_fit(&mut self, _: &FitView, _: &mut Window, cx: &mut Context<Self>) {
        self.viewport.read(cx).fit();
    }

    pub(super) fn add_node(&mut self, kind: &str, cx: &mut Context<Self>) {
        let added = self.canvas.update(cx, |c, cx| c.add_node(kind, None, cx));
        if let Err(e) = added {
            self.status = format!("cannot add `{kind}`: {e}").into();
            cx.notify();
        }
    }

    // ---- running the graph ------------------------------------------------------------

    /// A cook or an install is in progress: Run is Cancel.
    pub(super) fn is_running(&self) -> bool {
        self.cook.is_some() || self.install.is_some()
    }

    /// Run every node of the graph on screen, as `mold run` would. Asks first to
    /// install a worker environment the graph needs and this machine lacks
    /// (ADR-0015), and if a node would send a sequence off this machine (ADR-0014):
    /// the app's answer is the command line's `--allow-network`, for this run only.
    pub(super) fn on_run(&mut self, _: &RunGraph, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_running() {
            return;
        }
        let graph = self.graph.read(cx).graph().clone();
        if graph.nodes.is_empty() {
            self.status = "nothing to run: the graph is empty".into();
            cx.notify();
            return;
        }
        let unbound = graph.unbound_inputs(&self.registry);
        if !unbound.is_empty() {
            let list: Vec<String> = unbound
                .iter()
                .map(|(node, input)| format!("`{node}.{input}`"))
                .collect();
            let detail = format!(
                "Connect {} before running. A half-wired graph can be saved, not run.",
                list.join(", ")
            );
            self.error("Some inputs are not connected", detail, window, cx);
            return;
        }
        // A worker environment the graph needs is not installed: ask to install it,
        // then come back here (ADR-0015 §4).
        let missing = self.host.missing_environments(&graph, &self.registry, None);
        if !missing.is_empty() {
            self.offer_install(&missing, window, cx);
            return;
        }
        let destinations = self.host.network_destinations(&graph, &self.registry, None);
        if destinations.is_empty() {
            self.start_run(graph, false, window, cx);
            return;
        }
        let (headline, detail) = runtime::consent_question(&destinations);
        let answer = window.prompt(
            PromptLevel::Warning,
            &headline,
            Some(&detail),
            &["Send and run", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                this.update_in(cx, |this, window, cx| {
                    this.start_run(graph, true, window, cx)
                })
                .ok();
            } else {
                this.update(cx, |this, cx| {
                    this.status = "run cancelled: nothing was sent".into();
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    /// Prepare through `mold-session` (the same path as `mold run`), confirm a remote
    /// executor, then cook on a background thread.
    fn start_run(
        &mut self,
        graph: Graph,
        allow_network: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let opts = runtime::run_options(self.document.path(), allow_network);
        let mut notices = Vec::new();
        let prepared = mold_session::prepare(&self.host, &graph, &opts, &mut |n| notices.push(n));
        let run = match prepared {
            Ok(run) => run,
            Err(e) => {
                self.error("Cannot run the graph", e.message, window, cx);
                return;
            }
        };
        for n in &notices {
            eprintln!("mold-app: {}", n.text());
        }
        if let Some(n) = notices.iter().find(|n| matches!(n, Notice::Warning(_))) {
            self.status = format!("warning: {}", n.text()).into();
        }
        // Product principle #4 for executors: the MSA destinations were already asked
        // about; a remote executor is asked about here, before anything is sent.
        if run.executors.remote_keys(&run.graph).is_empty() {
            self.cook(run, cx);
            return;
        }
        let detail = notices
            .iter()
            .filter(|n| matches!(n, Notice::Leaves(t) if t.starts_with("executor")))
            .map(Notice::text)
            .collect::<Vec<_>>()
            .join("\n");
        let answer = window.prompt(
            PromptLevel::Warning,
            "Run on another machine?",
            Some(&detail),
            &["Run", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let go = answer.await == Ok(0);
            this.update(cx, |this, cx| {
                if go {
                    this.cook(run, cx);
                } else {
                    this.status = "run cancelled: nothing was sent".into();
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn cook(&mut self, run: mold_session::Run, cx: &mut Context<Self>) {
        self.run_generation += 1;
        let generation = self.run_generation;
        self.graph.update(cx, |d, cx| {
            d.eval_mut().clear();
            cx.notify();
        });
        let mut cook = Cook::start(run);
        let events = cook.take_events().expect("a new cook has its events");
        self.cook = Some(cook);
        self.status = "running…".into();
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
                let done = matches!(event, CookEvent::Done { .. });
                let alive = this
                    .update(cx, |this, cx| this.on_cook_event(generation, event, cx))
                    .is_ok();
                if done || !alive {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn on_cook_event(&mut self, generation: u64, event: CookEvent, cx: &mut Context<Self>) {
        if generation != self.run_generation {
            return;
        }
        match event {
            CookEvent::Item(item) => self.graph.update(cx, |d, cx| {
                d.eval_mut().observe(&item);
                cx.notify();
            }),
            CookEvent::Done { result, warnings } => {
                let cancelled = self.cook.take().is_some_and(|c| c.is_cancelled());
                for w in &warnings {
                    eprintln!("mold-app: warning: {w}");
                }
                self.status = match result {
                    Ok(items) => {
                        let summary = Summary::of(&items);
                        self.last_run = Some(items);
                        self.show_after_run(cx);
                        match (cancelled, summary.is_ok()) {
                            (true, _) => format!("run cancelled: {summary}"),
                            (false, true) => format!("ran: {summary}"),
                            (false, false) => format!("run failed: {summary}"),
                        }
                    }
                    Err(e) => format!("run failed: {}", e.message),
                }
                .into();
                cx.notify();
            }
        }
    }

    pub(super) fn on_cancel_run(&mut self, _: &CancelRun, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(cook) = &self.cook {
            cook.cancel();
            self.status = "cancelling…".into();
            cx.notify();
        }
        if let Some(install) = &self.install {
            install.cancel();
            self.status = "cancelling the install…".into();
            cx.notify();
        }
    }

    /// The Run / Cancel button for the graph panel's header.
    fn run_button(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.is_running() {
            Button::new("cancel-run")
                .xsmall()
                .danger()
                .label("Cancel  ⇧F5")
                .on_click(
                    cx.listener(|this, _, window, cx| this.on_cancel_run(&CancelRun, window, cx)),
                )
                .into_any_element()
        } else {
            Button::new("run")
                .xsmall()
                .primary()
                .label("Run ▶  F5")
                .on_click(cx.listener(|this, _, window, cx| this.on_run(&RunGraph, window, cx)))
                .into_any_element()
        }
    }

    // ---- showing outputs ----------------------------------------------------------------

    /// After a run: show the end of the pose pipeline, if there is one.
    fn show_after_run(&mut self, cx: &mut Context<Self>) {
        let node = self.last_run.as_ref().and_then(|items| {
            outputs::default_node(self.graph.read(cx).graph(), &self.registry, items)
        });
        if let Some(node) = node {
            // A node with nothing to draw just leaves the panels as they are.
            self.show_output(&node, cx).ok();
        }
    }

    /// The canvas's inspect button: show `node`'s output, or say why not.
    pub(super) fn inspect(&mut self, node: &NodeId, cx: &mut Context<Self>) {
        if let Err(why) = self.show_output(node, cx) {
            self.status = format!("`{node}`: {why}").into();
            cx.notify();
        }
    }

    fn show_output(&mut self, node: &NodeId, cx: &mut Context<Self>) -> Result<(), NotShown> {
        let items = self.last_run.as_ref().ok_or(NotShown::NotCooked)?;
        let shown = outputs::output_of(self.graph.read(cx).graph(), &self.registry, items, node)?;
        let source = node.to_string();
        match shown {
            Shown::Poses(view) => {
                self.set_table(Some(node), &view.table, cx);
                self.viewport
                    .update(cx, |v, cx| v.show_poses(&source, view, cx));
            }
            Shown::Structure(arena) => {
                self.set_table(None, &mold_mol::pose_table::empty(), cx);
                self.viewport
                    .update(cx, |v, cx| v.show_structure(&source, arena, cx));
            }
            // A table alone: the 3D view keeps what it shows.
            Shown::Table(frame) => self.set_table(Some(node), &frame, cx),
        }
        self.status = format!("showing `{node}`").into();
        cx.notify();
        Ok(())
    }

    fn set_table(&mut self, node: Option<&NodeId>, frame: &DataFrame, cx: &mut Context<Self>) {
        let model = PoseTableModel::from_frame(frame).or_else(|e| {
            eprintln!("mold-app: the pose table cannot show this frame: {e}");
            PoseTableModel::from_frame(&mold_mol::pose_table::empty())
        });
        let Ok(model) = model else { return };
        self.table_source = node.map(|n| (n.clone(), model.row_count()));
        // The one place a new pose table arrives: both linked views read it here.
        let plot = ScatterModel::new(model.table().clone());
        self.table.update(cx, |t, cx| t.set_model(model, cx));
        self.scatter.update(cx, |s, cx| s.set_model(plot, cx));
    }

    /// The graph was replaced: nothing it showed belongs to the new one.
    fn show_nothing(&mut self, cx: &mut Context<Self>) {
        self.set_table(None, &mold_mol::pose_table::empty(), cx);
        self.viewport.update(cx, |v, cx| v.clear(cx));
    }

    // ---- installing worker environments ------------------------------------------------

    /// The graph needs `uv` worker environments this machine lacks (ADR-0015 §4): ask
    /// once per environment, naming the sources and the size, then install them on a
    /// background thread and run. A run never installs anything by itself; this is the
    /// user's yes, as `mold workers sync` is on the command line.
    fn offer_install(
        &mut self,
        missing: &[(NodeId, String)],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        const CANNOT: &str = "Cannot install the worker environment";
        let pending = match runtime::pending_installs(&self.host.workers, missing) {
            Ok(p) => p,
            Err(e) => return self.error(CANNOT, e.message, window, cx),
        };
        if pending.is_empty() {
            // Installed since the graph was checked (by `mold workers sync`, say).
            return self.on_run(&RunGraph, window, cx);
        }
        let workers: Vec<&str> = pending.iter().map(|p| p.install.worker.as_str()).collect();
        let uv = match mold_session::envs::find_uv() {
            Ok(uv) => uv,
            Err(e) => {
                let detail = format!(
                    "{}. The graph needs the environment of {}; once uv is there, Run asks \
                     to install it, or run `mold workers sync {}`.",
                    e.message,
                    workers.join(", "),
                    workers.join(" ")
                );
                return self.error(CANNOT, detail, window, cx);
            }
        };
        let installs: Vec<Install> = pending.iter().map(|p| p.install.clone()).collect();
        if installs
            .iter()
            .all(|i| self.settings.installs_allowed.contains(&i.lock))
        {
            // Asked before, for these very locks: a reinstall after a cleanup.
            return self.start_install(installs, uv, window, cx);
        }
        let (headline, detail) = runtime::install_question(&pending);
        let answer = window.prompt(
            PromptLevel::Warning,
            &headline,
            Some(&detail),
            &["Install and run", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let yes = answer.await == Ok(0);
            this.update_in(cx, |this, window, cx| {
                if yes {
                    this.allow_installs(&installs);
                    this.start_install(installs, uv, window, cx);
                } else {
                    this.status = "run cancelled: nothing was installed".into();
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Keep the user's yes, per lock hash, in the settings.
    fn allow_installs(&mut self, installs: &[Install]) {
        self.settings
            .installs_allowed
            .extend(installs.iter().map(|i| i.lock.clone()));
        if let Some(path) = &self.settings_path
            && let Err(e) = self.settings.save(path)
        {
            eprintln!("mold-app: the install answer is not kept: {e}");
        }
    }

    /// Install on a background thread (Cancel stops it and removes what it built),
    /// then run the graph, if it is still the graph on screen.
    fn start_install(
        &mut self,
        installs: Vec<Install>,
        uv: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.run_generation;
        let names: Vec<String> = installs.iter().map(|i| format!("`{}`", i.worker)).collect();
        let names = names.join(", ");
        let mut install = EnvInstall::start(installs, uv);
        let events = install.take_events().expect("a new install has its events");
        self.install = Some(install);
        self.status = format!("installing {names}…").into();
        cx.spawn_in(window, async move |this, cx| {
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
                let done = matches!(event, InstallEvent::Done(_));
                let alive = this
                    .update_in(cx, |this, window, cx| {
                        this.on_install_event(generation, &names, event, window, cx)
                    })
                    .is_ok();
                if done || !alive {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn on_install_event(
        &mut self,
        generation: u64,
        names: &str,
        event: InstallEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InstallEvent::Line { worker, line } => {
                self.status = format!("installing `{worker}`: {}", line.trim()).into();
                cx.notify();
            }
            InstallEvent::Done(result) => {
                let cancelled = self.install.take().is_some_and(|i| i.is_cancelled());
                match result {
                    Ok(()) if generation == self.run_generation => {
                        self.status = format!("installed {names}").into();
                        self.on_run(&RunGraph, window, cx);
                    }
                    // Another graph is on screen now: installed, but not run.
                    Ok(()) => self.status = format!("installed {names}").into(),
                    Err(_) if cancelled => {
                        self.status = "install cancelled: nothing was installed".into();
                    }
                    Err(e) => self.error("Cannot install the worker environment", e, window, cx),
                }
                cx.notify();
            }
        }
    }

    // ---- the theme --------------------------------------------------------------------

    /// View → Theme: apply it, check it in the menu, and keep it in the settings.
    pub(super) fn set_theme(&mut self, choice: Theme, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.theme = choice;
        theme::apply(choice, Some(window), cx);
        set_menus(choice, cx);
        self.menu_bar.update(cx, |bar, cx| bar.reload(cx));
        let saved = match &self.settings_path {
            Some(path) => self.settings.save(path),
            None => Ok(()),
        };
        self.status = match saved {
            Ok(()) => format!("theme: {}", choice.label().to_lowercase()).into(),
            Err(e) => format!("theme: {} (not kept: {e})", choice.label().to_lowercase()).into(),
        };
        cx.notify();
    }

    // ---- for the self-test ------------------------------------------------------------

    pub(super) fn viewport_state(&self, cx: &App) -> (bool, Option<String>) {
        let v = self.viewport.read(cx);
        (v.is_ready(), v.failure().map(str::to_owned))
    }

    /// Publish a selection of table poses as a panel would (the table, a plot).
    pub(super) fn select_for_test(&mut self, poses: &[u32], cx: &mut Context<Self>) {
        let selection = mold_mol::Selection {
            poses: poses.iter().map(|&p| mold_mol::PoseId(p)).collect(),
            ..Default::default()
        };
        self.hub.update(cx, |h, cx| {
            let panel = h.register("self-test");
            h.publish(panel, selection, cx);
        });
    }

    /// What the plot shows, for the self-test: a line describing it, and one
    /// pose per **distinct plotted position**, in table order.
    ///
    /// Poses stacked on one position are one click, not several: the hit test
    /// picks the first of them in table order, so asking for a later one would
    /// measure a click on its neighbour. Keeping the first of each position
    /// means a click lands on the pose it asks for.
    pub(super) fn plot_targets(&self, cx: &App) -> (String, Vec<mold_mol::PoseId>) {
        let plot = self.scatter.read(cx).model();
        let axes = match (plot.x_axis(), plot.y_axis()) {
            (Some(x), Some(y)) => format!("x {}, y {}", x.name, y.name),
            _ => "no axes".to_string(),
        };
        let mut seen = std::collections::HashSet::new();
        let targets: Vec<mold_mol::PoseId> = plot
            .points()
            .iter()
            .filter(|p| seen.insert((p.x.to_bits(), p.y.to_bits())))
            .map(|p| p.pose)
            .collect();
        let what = format!(
            "the plot shows {} of {} poses on {axes}, at {} distinct positions",
            plot.points().len(),
            plot.table().len(),
            targets.len()
        );
        (what, targets)
    }

    /// Click `pose`'s point in the real plot, through `ScatterView`'s own mouse
    /// path (its one test seam). Returns the pose the click selected, which is
    /// `pose` unless another point sits on the same pixel; `None` if the pose is
    /// not plotted or the plot has not painted a frame yet.
    pub(super) fn click_plot_pose(
        &mut self,
        pose: mold_mol::PoseId,
        cx: &mut Context<Self>,
    ) -> Option<mold_mol::PoseId> {
        self.scatter
            .update(cx, |s, cx| s.click_pose_for_test(pose, cx))
    }

    /// When the selection of the last pose fit reached the 3D view: the instant
    /// `FitReport::request_to_present_ms` starts from.
    pub(super) fn last_fit_at(&self, cx: &App) -> Option<std::time::Instant> {
        self.viewport.read(cx).last_fit_at()
    }

    /// Pose fits from now on report their re-aimed frame on the returned channel.
    pub(super) fn measure_fits(
        &mut self,
        cx: &mut Context<Self>,
    ) -> std::sync::mpsc::Receiver<mold_render::host::FitReport> {
        self.viewport.update(cx, |v, _| v.measure_fits())
    }

    /// The first node (by id) with an output of type `ty`: what the self-test
    /// inspects, whatever the recipe calls its nodes.
    pub(super) fn node_with_output(&self, ty: mold_graph::PortType, cx: &App) -> Option<NodeId> {
        let doc = self.graph.read(cx);
        doc.graph()
            .nodes
            .iter()
            .find(|(_, n)| {
                self.registry
                    .spec(&n.kind)
                    .is_some_and(|s| s.outputs.iter().any(|p| p.ty == ty))
            })
            .map(|(id, _)| id.clone())
    }

    pub(super) fn facts(&self, cx: &App) -> super::self_test::Facts {
        super::self_test::Facts {
            title: self.title.clone(),
            nodes: self.graph.read(cx).graph().nodes.len(),
            modified: self.modified,
            status: self.status.to_string(),
            scene: self.viewport.read(cx).scene_size(),
            focused: self.viewport.read(cx).focused().map(|p| p.0),
            selected: self
                .viewport
                .read(cx)
                .selected()
                .iter()
                .map(|p| p.0)
                .collect(),
            table_rows: self.table_source.as_ref().map(|(_, rows)| *rows),
            dark: cx.theme().is_dark(),
            canvas_dark: *mold_ui_graph::view::Palette::current(cx)
                == mold_ui_graph::view::Palette::DARK,
            background: self.viewport.read(cx).background(),
            badges: {
                let doc = self.graph.read(cx);
                doc.graph()
                    .nodes
                    .keys()
                    .filter_map(|id| doc.eval().get(id))
                    .map(|s| format!("{s:?}"))
                    .collect()
            },
        }
    }

    // ---- rendering --------------------------------------------------------------------

    fn graph_panel(&self, cx: &mut Context<Self>) -> Div {
        let kinds: Vec<String> = self.registry.kinds().map(|s| s.kind.clone()).collect();
        let this = cx.entity();
        let add = Button::new("add-node")
            .xsmall()
            .ghost()
            .label("Add node ▾")
            .dropdown_menu(move |mut menu, _, _| {
                for kind in &kinds {
                    let this = this.clone();
                    let k = kind.clone();
                    menu = menu.item(PopupMenuItem::new(kind.clone()).on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| this.add_node(&k, cx));
                    }));
                }
                menu
            })
            .into_any_element();
        let count = self.graph.read(cx).graph().nodes.len();
        let title = format!(
            "Graph · {count} {}",
            if count == 1 { "node" } else { "nodes" }
        );
        let body: AnyElement = if count == 0 {
            div()
                .size_full()
                .relative()
                .child(self.canvas.clone())
                .child(div().absolute().inset_0().child(chrome::empty_state(
                    "Empty graph: add a node, or open a recipe (Ctrl+O)",
                    cx,
                )))
                .into_any_element()
        } else {
            self.canvas.clone().into_any_element()
        };
        let run = self.run_button(cx);
        chrome::panel(title, [add, run], body, cx)
    }

    fn status_bar(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let place = match self.document.path() {
            Some(path) => mold_session::display(path),
            None => "not saved yet".to_string(),
        };
        let adapter = self
            .viewport
            .read(cx)
            .adapter()
            .unwrap_or("no 3D view")
            .to_string();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(16.0))
            .h(px(24.0))
            .px(px(10.0))
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .text_size(px(11.0))
            .text_color(theme.muted_foreground)
            .child(div().child(place))
            .child(div().flex_1().truncate().child(self.status.clone()))
            .child(div().child(adapter))
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let graph_panel = self.graph_panel(cx);
        let table_title = match &self.table_source {
            Some((node, rows)) => format!(
                "Poses · {node} · {rows} {}",
                if *rows == 1 { "row" } else { "rows" }
            ),
            None => "Poses".to_string(),
        };
        let table_panel = chrome::panel(table_title, [], self.table.clone(), cx);
        // The axes are the user's, so the title says what is actually plotted.
        let plot_title = {
            let plot = self.scatter.read(cx).model();
            match (plot.y_axis(), plot.x_axis()) {
                (Some(y), Some(x)) => format!("Plot · {} vs {}", y.title, x.title),
                _ => "Poses · plot".to_string(),
            }
        };
        let plot_panel = chrome::panel(plot_title, [], self.scatter.clone(), cx);
        let status = self.status_bar(cx);
        let theme = cx.theme();
        div()
            .id("workspace")
            .key_context("Workspace")
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_action(cx.listener(Self::on_new))
            .on_action(cx.listener(Self::on_open))
            .on_action(cx.listener(Self::on_save))
            .on_action(cx.listener(Self::on_save_as))
            .on_action(cx.listener(Self::on_quit))
            .on_action(cx.listener(Self::on_undo))
            .on_action(cx.listener(Self::on_redo))
            .on_action(cx.listener(Self::on_delete))
            .on_action(cx.listener(Self::on_fit))
            .on_action(cx.listener(Self::on_run))
            .on_action(cx.listener(Self::on_cancel_run))
            .on_action(cx.listener(|this, _: &ThemeDark, w, cx| this.set_theme(Theme::Dark, w, cx)))
            .on_action(
                cx.listener(|this, _: &ThemeLight, w, cx| this.set_theme(Theme::Light, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ThemeSystem, w, cx| this.set_theme(Theme::System, w, cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(px(30.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(self.menu_bar.clone()),
            )
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("main")
                        .child(resizable_panel().size(px(640.)).child(graph_panel))
                        .child(
                            resizable_panel().child(
                                v_resizable("right")
                                    .child(
                                        resizable_panel()
                                            .size(px(560.))
                                            .child(self.viewport.clone()),
                                    )
                                    .child(
                                        resizable_panel().child(
                                            // Table and plot side by side: both
                                            // stay visible with the 3D view, and
                                            // a plot reads badly as a wide strip.
                                            h_resizable("bottom")
                                                .child(resizable_panel().child(table_panel))
                                                .child(resizable_panel().child(plot_panel)),
                                        ),
                                    ),
                            ),
                        ),
                ),
            )
            .child(status)
    }
}

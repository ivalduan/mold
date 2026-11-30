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
use mold_graph::{Editor, Graph, NodeId, Registry};
use mold_jobs::Workers;
use mold_session::{Error, Host};
use mold_ui_graph::canvas::{GraphDoc, Renderers, Vec2};
use mold_ui_graph::view::{DefaultNodeRenderer, GraphCanvas};
use mold_ui_panels::table::PoseTableModel;
use mold_ui_panels::view::{PoseTableView, SelectionHub};

use super::Args;
use super::actions::*;
use super::chrome;
use super::viewport::ViewportPanel;
use crate::document::{self, Document};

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
    _hub: Entity<SelectionHub>,
    table: Entity<PoseTableView>,
    menu_bar: Entity<AppMenuBar>,
    /// What the canvas observers are attached to; replaced with the graph.
    observers: Vec<Subscription>,
    modified: bool,
    title: String,
    status: SharedString,
    /// Set once the user agreed to close, so the close is not asked about twice.
    closing: bool,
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
    pub fn new(args: Args, window: &mut Window, cx: &mut App) -> Entity<Self> {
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
        let viewport = cx.new(|cx| ViewportPanel::new(window, cx));
        let hub = cx.new(|_| SelectionHub::new());
        let model = PoseTableModel::from_frame(&mold_mol::pose_table::empty())
            .expect("the empty pose table has the pose-table schema");
        let table = cx.new(|cx| PoseTableView::new(&hub, model, window, cx));
        let menu_bar = AppMenuBar::new(cx);

        let workspace = cx.new(|cx| {
            let mut this = Self {
                host,
                registry,
                document: Document::untitled(),
                graph: graph.clone(),
                canvas: canvas.clone(),
                viewport,
                _hub: hub,
                table,
                menu_bar,
                observers: Vec::new(),
                modified: false,
                title: String::new(),
                status: status.into(),
                closing: false,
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
        canvas.update(cx, |c, _| {
            c.on_inspect(|id, _, _| {
                // Inspecting a node's output needs a run; wired with the runtime.
                eprintln!("mold-app: inspect `{id}`: run the graph first");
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

    // ---- for the self-test ------------------------------------------------------------

    pub(super) fn viewport_state(&self, cx: &App) -> (bool, Option<String>) {
        let v = self.viewport.read(cx);
        (v.is_ready(), v.failure().map(str::to_owned))
    }

    pub(super) fn facts(&self, cx: &App) -> super::self_test::Facts {
        super::self_test::Facts {
            title: self.title.clone(),
            nodes: self.graph.read(cx).graph().nodes.len(),
            modified: self.modified,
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
        chrome::panel(title, [add], body, cx)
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
        let table_panel = chrome::panel("Poses", [], self.table.clone(), cx);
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
                                    .child(resizable_panel().child(table_panel)),
                            ),
                        ),
                ),
            )
            .child(status)
    }
}

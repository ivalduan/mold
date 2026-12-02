//! The pose table and the affinity-vs-confidence scatter side by side on one
//! selection bus, on a synthetic pose table, to check table ⇄ plot sync by hand.
//!
//! ```text
//! cargo run -p mold-ui-panels --example scatter --release
//! cargo run -p mold-ui-panels --example scatter --release -- --rows 10000
//! ```
//!
//! Plot: click a point to select its pose, Ctrl-click to toggle one, Shift-click
//! to add one; drag a box to select the poses in it (Ctrl/Shift-drag adds);
//! click empty space to clear. Pick the axes in the toolbar.
//! Table: click / Ctrl-click / Shift-click rows as usual; the "gate pass"
//! filter hides failing poses, which stay selectable from the plot.

#[cfg(not(windows))]
fn main() {
    eprintln!("The panel views are built on Windows only for now (like ui-viewport, ADR-0003).");
}

#[cfg(windows)]
fn main() {
    app::run();
}

#[cfg(windows)]
mod app {
    use gpui_kit::component::ActiveTheme as _;
    use gpui_kit::component::Sizable as _;
    use gpui_kit::component::button::Button;
    use gpui_kit::*;
    use mold_mol::pose_columns as col;
    use mold_ui_panels::scatter::ScatterModel;
    use mold_ui_panels::synthetic;
    use mold_ui_panels::table::{Filter, PoseTableModel, Predicate};
    use mold_ui_panels::view::{PoseTableView, ScatterView, SelectionHub};

    fn rows_from_args() -> usize {
        let args: Vec<String> = std::env::args().collect();
        args.iter()
            .position(|a| a == "--rows")
            .and_then(|i| args.get(i + 1))
            .and_then(|n| n.parse().ok())
            .unwrap_or(300)
    }

    struct Demo {
        table: Entity<PoseTableView>,
        plot: Entity<ScatterView>,
        status: SharedString,
    }

    impl Demo {
        fn new(window: &mut Window, cx: &mut App) -> Entity<Self> {
            let rows = rows_from_args();
            let df = synthetic::pose_table(rows, 42);
            let model = PoseTableModel::from_frame(&df).expect("synthetic table is valid");
            // Both panels read the same pose-table snapshot.
            let scatter = ScatterModel::new(model.table().clone());
            // The app owns the one hub; panels get the entity.
            let hub = cx.new(|_| SelectionHub::new());
            let table = cx.new(|cx| PoseTableView::new(&hub, model, window, cx));
            let plot = cx.new(|cx| ScatterView::new(&hub, scatter, cx));
            cx.new(|_| Demo {
                table,
                plot,
                status: format!("{rows} synthetic poses (seed 42)").into(),
            })
        }

        fn filter(&mut self, label: &str, filter: Filter, cx: &mut Context<Self>) {
            let r = self.table.update(cx, |t, cx| t.set_filter(filter, cx));
            self.status = match r {
                Ok(()) => format!("table filter: {label}").into(),
                Err(e) => format!("filter refused: {e}").into(),
            };
            cx.notify();
        }
    }

    impl Render for Demo {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = cx.theme();
            let (bg, fg, muted, border) = (
                theme.background,
                theme.foreground,
                theme.muted_foreground,
                theme.border,
            );
            let toolbar = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .p(px(8.0))
                .border_b_1()
                .border_color(border)
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(muted)
                        .child("table filter:"),
                )
                .child(Button::new("f-all").small().label("all rows").on_click(
                    cx.listener(|this, _, _, cx| this.filter("all rows", Filter::none(), cx)),
                ))
                .child(
                    Button::new("f-gate")
                        .small()
                        .label("gate pass")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let f = Filter::none().and(Predicate::is(col::GATE_PASS, true));
                            this.filter("gate pass", f, cx)
                        })),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(muted)
                        .child(self.status.clone()),
                );
            div()
                .size_full()
                .flex()
                .flex_col()
                .bg(bg)
                .text_color(fg)
                .child(toolbar)
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .child(div().flex_1().min_w_0().h_full().child(self.table.clone()))
                        .child(
                            div()
                                .w(px(620.0))
                                .h_full()
                                .border_l_1()
                                .border_color(border)
                                .child(self.plot.clone()),
                        ),
                )
        }
    }

    pub fn run() {
        application().run(|cx: &mut App| {
            gpui_kit::init(cx);
            let bounds = Bounds::centered(None, size(px(1500.), px(860.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Mold · pose table + scatter on one selection bus (WS-10)".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            if let Err(error) = gpui_kit::open_window(options, cx, Demo::new) {
                eprintln!("failed to open the window: {error:#}");
                std::process::exit(2);
            }
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            cx.activate(true);
        });
    }
}

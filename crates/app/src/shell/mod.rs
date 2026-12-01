//! The window: menus, the resizable layout and the panels in it. Windows only for now,
//! like every UI crate's view (ADR-0002/0003).
//!
//! ```text
//! ┌ menu bar ─────────────────────────────────────────────────────────────┐
//! │ node canvas (ui-graph)          │ 3D viewport (ui-viewport + render)   │
//! │                                 ├──────────────────────────────────────┤
//! │                                 │ pose table (ui-panels)               │
//! ├ status bar ───────────────────────────────────────────────────────────┤
//! ```
//!
//! Every split is resizable. The viewport is a native surface below GPUI's overlay
//! layer (ADR-0003): anything that must paint over it — menus, popovers, hints — uses
//! `deferred(..)`.

mod actions;
mod chrome;
mod self_test;
mod theme;
mod viewport;
mod workspace;

use std::path::PathBuf;

use gpui_kit::*;

pub use actions::*;
pub use workspace::Workspace;

/// The command line: `mold-app [recipe.toml] [--workers DIR] [--self-test]`.
#[derive(Debug, Default, Clone)]
pub struct Args {
    pub recipe: Option<PathBuf>,
    pub workers: Option<PathBuf>,
    /// Drive the window through its checks and exit (see `self_test`).
    pub self_test: bool,
}

impl Args {
    /// Parse `args` (without the program name). Unknown flags are reported, not fatal.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Self {
        let mut out = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--workers" => out.workers = args.next().map(PathBuf::from),
                "--self-test" => out.self_test = true,
                flag if flag.starts_with("--") => {
                    eprintln!("mold-app: ignoring unknown option {flag}");
                }
                path => out.recipe = Some(PathBuf::from(path)),
            }
        }
        out
    }
}

/// Open the main window and run until it closes.
pub fn run(args: Args) {
    // GPUI Kit's component icons (menu check marks, chevrons): without them they draw blank.
    application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            let (settings, settings_path) = theme::load(args.self_test);
            theme::apply(settings.theme, None, cx);
            actions::install(cx, settings.theme);
            let bounds = Bounds::centered(None, size(px(1600.), px(960.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Mold".into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(900.), px(600.))),
                ..Default::default()
            };
            let opened = gpui_kit::open_window(options, cx, move |window, cx| {
                Workspace::new(args, settings, settings_path, window, cx)
            });
            if let Err(error) = opened {
                eprintln!("mold-app: failed to open the window: {error:#}");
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

//! Shared by the headless tests: the CLI's fixture recipe, runnable from anywhere,
//! and a cook of it through the app's runtime.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mold_graph::{Graph, ItemGraph, Registry};
use mold_session::Host;

use crate::runtime::{Cook, CookEvent, run_options};

pub fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn workers_dir() -> PathBuf {
    repo().join("workers")
}

fn slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// A temporary directory, removed when dropped.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mold-app-t-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `crates/cli`'s fixture recipe (receptor + ligand → mock co-fold → gate), copied
/// into `dir` with its two fixture paths made absolute, so it runs from anywhere.
pub fn fixture_recipe_in(dir: &Path) -> PathBuf {
    let text =
        std::fs::read_to_string(repo().join("crates/cli/tests/fixtures/egfr_mock_cofold.toml"))
            .expect("the CLI's fixture recipe");
    let text = text.replace(
        "\"fixtures/",
        &format!("\"{}/", slashes(&repo().join("fixtures"))),
    );
    let path = dir.join("egfr_mock_cofold.toml");
    std::fs::write(&path, text).expect("written");
    path
}

/// What a finished cook of the fixture leaves: the graph as it ran, the run's
/// registry, and every item.
pub struct Cooked {
    pub graph: Graph,
    pub registry: Arc<Registry>,
    pub items: ItemGraph,
    /// How many `Item` events the badges would have received.
    pub observed: usize,
}

/// Open the fixture recipe in `dir` as the app does and cook it on the runtime's
/// thread, with the run directory `dir/app-run`.
pub fn cook_fixture(dir: &Path) -> Cooked {
    let recipe = fixture_recipe_in(dir);
    let host = Host::discover(Some(&workers_dir())).expect("the shipped manifests");
    let (_, opened) = crate::document::Document::open(&recipe, &host.registry()).expect("opened");
    let mut opts = run_options(Some(&recipe), false);
    opts.run_dir = Some(dir.join("app-run"));
    let mut notices = Vec::new();
    let run = mold_session::prepare(&host, &opened.graph, &opts, &mut |n| notices.push(n))
        .expect("prepared");
    assert_eq!(
        notices,
        [],
        "nothing leaves this machine, nothing to warn about"
    );
    let (graph, registry) = (run.graph.clone(), run.registry.clone());
    let mut cook = Cook::start(run);
    let events = cook.take_events().expect("events");
    let mut observed = 0;
    let items = loop {
        match events.recv().expect("the cook ends with Done") {
            CookEvent::Item(_) => observed += 1,
            CookEvent::Done { result, warnings } => {
                assert_eq!(warnings, Vec::<String>::new());
                break result.expect("cooked");
            }
        }
    };
    Cooked {
        graph,
        registry,
        items,
        observed,
    }
}

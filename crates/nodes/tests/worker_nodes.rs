//! Node kinds declared in a worker's manifest (ADR-0015 §6), cooked end to end with
//! **no Python**: `mock-cofold` serves any declared kind by copying input files to
//! outputs as its `route` parameter says.
//!
//! ```text
//! load_ligands (2 records) ─► gather_ligands ─► echo (declared by `mock-py`)
//! ```

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mold_graph::{
    Editor, Engine, Graph, ItemGraph, ItemState, MemoryCache, NodeId, OutputRef, ParamValue,
    Registry,
};
use mold_jobs::{Executors, Profiles, Workers};
use mold_nodes::{LigandSet, kinds};

const MANIFEST: &str = r#"
name = "mock-py"
executable = "mock-cofold"
environment = "none"
needs_gpu = false
model = "echo"
model_version = "1"

[[node]]
kind = "echo"
label = "Echo"
inputs = [{ name = "ligands", type = "LigandSet" }]
outputs = [{ name = "copy", type = "LigandSet" }]

[node.params]
route = "copy=ligands"
skip = ""
extra = ""
twice = ""
"#;

fn id(s: &str) -> NodeId {
    NodeId::new(s)
}

/// `mock-py` (declaring `echo`) in `root/workers`, with the freshly built mock on the
/// search path. `manifest` replaces the default text.
fn workers(root: &Path, manifest: &str) -> Arc<Workers> {
    let dir = root.join("workers").join("mock-py");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("manifest.toml"), manifest).unwrap();
    let exe = std::env::current_exe().unwrap();
    Arc::new(
        Workers::load_dir(&root.join("workers"))
            .unwrap()
            .with_search_path(
                exe.ancestors()
                    .map(Path::to_path_buf)
                    .collect::<Vec<PathBuf>>(),
            ),
    )
}

fn graph(reg: &Arc<Registry>, root: &Path, params: &[(&str, &str)]) -> Graph {
    let mut ed = Editor::new(reg.clone());
    ed.add_node_with_id("ligands", kinds::LOAD_LIGANDS).unwrap();
    ed.add_node_with_id("all", kinds::GATHER_LIGANDS).unwrap();
    ed.add_node_with_id("echo", "echo").unwrap();
    ed.set_param(
        &id("ligands"),
        "path",
        common::ligands_file(root).to_str().unwrap(),
    )
    .unwrap();
    for (k, v) in params {
        ed.set_param(&id("echo"), k, *v).unwrap();
    }
    ed.connect(OutputRef::new("ligands", "ligands"), &id("all"), "in")
        .unwrap();
    ed.connect(OutputRef::new("all", "out"), &id("echo"), "ligands")
        .unwrap();
    let mut g = ed.into_graph();
    g.executor = Some(mold_jobs::LOCAL.to_string());
    g.nodes.get_mut(&id("echo")).unwrap().timeout = Some(120.0);
    g
}

fn cook(workers: Arc<Workers>, root: &Path, params: &[(&str, &str)]) -> ItemGraph {
    let reg = Arc::new(mold_nodes::registry_with_workers(workers.clone()));
    let g = graph(&reg, root, params);
    let executors = Executors::new(Profiles::builtin(), workers, root.join("runs"));
    executors
        .attach(Engine::new(reg, Arc::new(MemoryCache::new())), &g)
        .unwrap()
        .cook(&g, &[])
        .unwrap()
}

#[test]
fn a_declared_node_takes_the_gathered_set_in_one_worker_run() {
    let tmp = common::TempDir::new("declared");
    let items = cook(workers(tmp.path(), MANIFEST), tmp.path(), &[]);
    assert_eq!(items.count(&id("ligands"), ItemState::Cooked), 2);
    let echo = items.items(&id("echo"));
    assert_eq!(
        echo.len(),
        1,
        "one item behind the partition: one worker run"
    );
    let it = &echo[0];
    let out = it
        .result
        .as_ref()
        .unwrap_or_else(|| panic!("{:?}: {:?}", it.state, it.error));
    let copy: &LigandSet = out.get("copy").unwrap().downcast_ref().unwrap();
    let ids: Vec<&str> = copy.ligands.iter().map(|l| l.id.as_str()).collect();
    assert_eq!(
        ids,
        ["4WKQ_IRE", "IRE-COPY"],
        "both ligands, in order, ids kept"
    );
    assert!(
        copy.arena
            .pose_bonds(copy.ligands[1].pose)
            .is_some_and(|b| !b.is_empty()),
        "bonds survive the round trip"
    );
    assert_eq!(common::worker_runs(&tmp.path().join("runs")), 1);

    // What the worker was sent: the kind, the gathered file, every declared param.
    let job: serde_json::Value = serde_json::from_slice(
        &std::fs::read(find(&tmp.path().join("runs"), "job.json").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(job["kind"], "echo");
    assert_eq!(job["inputs"]["ligands"], "ligands.sdf");
    assert_eq!(
        job["params"],
        serde_json::json!({"extra": "", "route": "copy=ligands", "skip": "", "twice": ""})
    );
}

#[test]
fn a_worker_that_breaks_the_output_rules_fails_the_item() {
    for (params, want) in [
        (
            vec![("skip", "copy")],
            "without an `output` event for `copy`",
        ),
        (
            vec![("extra", "bonus")],
            "output `bonus`, which `echo` does not declare",
        ),
        (vec![("twice", "copy")], "output `copy` twice"),
    ] {
        let tmp = common::TempDir::new("declared-bad");
        let items = cook(workers(tmp.path(), MANIFEST), tmp.path(), &params);
        let it = &items.items(&id("echo"))[0];
        assert_eq!(it.state, ItemState::Failed, "{params:?}");
        let e = it.error.as_ref().unwrap().to_string();
        assert!(
            e.contains(want),
            "{params:?}: {e:?} should mention {want:?}"
        );
    }
}

/// ADR-0015 §5: the worker's identity is in the cache key, so a new model version
/// (or a new lock, for a `uv` worker) re-cooks instead of serving old results.
#[test]
fn the_worker_is_part_of_the_cache_key() {
    let tmp = common::TempDir::new("declared-key");
    let key = |manifest: &str| {
        let w = workers(tmp.path(), manifest);
        let reg = Arc::new(mold_nodes::registry_with_workers(w));
        // Straight from the loader (items behind a partition exist only after their
        // members cook), on no executor: keys are generated, not cooked.
        let mut ed = Editor::new(reg.clone());
        ed.add_node_with_id("ligands", kinds::LOAD_LIGANDS).unwrap();
        ed.add_node_with_id("echo", "echo").unwrap();
        ed.set_param(
            &id("ligands"),
            "path",
            common::ligands_file(tmp.path()).to_str().unwrap(),
        )
        .unwrap();
        ed.connect(OutputRef::new("ligands", "ligands"), &id("echo"), "ligands")
            .unwrap();
        let g = ed.into_graph();
        let items = Engine::new(reg, Arc::new(MemoryCache::new()))
            .generate(&g, &[])
            .unwrap();
        items.items(&id("echo"))[0].key
    };
    let v1 = key(MANIFEST);
    assert_eq!(v1, key(MANIFEST), "stable");
    assert_ne!(
        v1,
        key(&MANIFEST.replace("model_version = \"1\"", "model_version = \"2\""))
    );
    // Parameters are in the key as for any node.
    let reg = Arc::new(mold_nodes::registry_with_workers(workers(
        tmp.path(),
        MANIFEST,
    )));
    assert_eq!(
        reg.default_params("echo").unwrap().get("route"),
        Some(&ParamValue::Str("copy=ligands".into()))
    );
}

#[test]
fn a_declared_kind_that_clashes_with_a_built_in_is_reported() {
    let tmp = common::TempDir::new("declared-clash");
    let w = workers(
        tmp.path(),
        &MANIFEST.replace("kind = \"echo\"", "kind = \"pose_gate\""),
    );
    let problems = mold_nodes::check_workers(&w);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("`pose_gate`, which is built into Mold"),
        "{problems:?}"
    );
    // The registry keeps the built-in.
    let reg = mold_nodes::registry_with_workers(w.clone());
    assert!(
        reg.spec("pose_gate")
            .unwrap()
            .inputs
            .iter()
            .any(|p| p.name == "poses")
    );
    assert!(mold_nodes::check_workers(&workers(tmp.path(), MANIFEST)).is_empty());
    assert_eq!(
        mold_nodes::declared_worker(&w, "pose_gate"),
        Some("mock-py")
    );
}

/// The first file named `name` under `dir`.
fn find(dir: &Path, name: &str) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find(&p, name) {
                return Some(f);
            }
        } else if p.file_name().is_some_and(|n| n == name) {
            return Some(p);
        }
    }
    None
}

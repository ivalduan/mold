//! The MSA Query node's **offline** path, end to end: `.a3m` import, through a graph,
//! into co-fold.
//!
//! ```text
//! load_structure (4WKQ receptor) ──┬─► msa_query (a3m import) ──┐
//!                                  │                            ├─► cofold ─► pose_gate
//! load_ligands ────────────────────┴────────────────────────────┘
//! ```
//!
//! Nothing here touches the network, which is the point: CI has none, and the
//! `.a3m` import provider is the path that must work on an air-gapped machine
//! (ADR-0014). The alignment is `fixtures/egfr/receptor.a3m`.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mold_graph::{Cache, Editor, Engine, ItemState, MemoryCache, NodeId, OutputRef, Registry};
use mold_jobs::{Executors, Notice, Profiles};
use mold_nodes::{Msa, kinds};

const SAMPLES: i64 = 2;

fn id(s: &str) -> NodeId {
    NodeId::new(s)
}

fn alignment() -> PathBuf {
    common::fixture("egfr/receptor.a3m")
}

/// `receptor -> msa -> cofold <- ligands`, plus the gate. `msa_path` empty leaves the
/// MSA node out entirely, which is the graph every recipe written before this node
/// existed describes.
fn graph(reg: &Arc<Registry>, root: &Path, msa_path: Option<&Path>) -> mold_graph::Graph {
    let mut ed = Editor::new(reg.clone());
    for (node, kind) in [
        ("receptor", kinds::LOAD_STRUCTURE),
        ("ligands", kinds::LOAD_LIGANDS),
        ("cofold", kinds::COFOLD),
        ("gate", kinds::POSE_GATE),
    ] {
        ed.add_node_with_id(node, kind).expect(kind);
    }
    ed.set_param(
        &id("receptor"),
        "path",
        common::fixture("egfr/receptor.cif")
            .to_str()
            .expect("utf-8"),
    )
    .expect("a path");
    ed.set_param(
        &id("ligands"),
        "path",
        common::ligands_file(root).to_str().expect("utf-8"),
    )
    .expect("a path");
    ed.set_param(&id("cofold"), "samples", SAMPLES)
        .expect("samples");
    ed.connect(
        OutputRef::new("ligands", "ligands"),
        &id("cofold"),
        "ligands",
    )
    .expect("ligands");
    ed.connect(
        OutputRef::new("receptor", "structure"),
        &id("cofold"),
        "receptor",
    )
    .expect("receptor");
    ed.connect(OutputRef::new("cofold", "poses"), &id("gate"), "poses")
        .expect("poses");

    if let Some(path) = msa_path {
        ed.add_node_with_id("msa", kinds::MSA_QUERY).expect("msa");
        ed.set_param(&id("msa"), "path", path.to_str().expect("utf-8"))
            .expect("a path");
        ed.connect(
            OutputRef::new("receptor", "sequence"),
            &id("msa"),
            "sequence",
        )
        .expect("sequence");
        ed.connect(OutputRef::new("msa", "msa"), &id("cofold"), "msa")
            .expect("msa");
    }

    let mut g = ed.into_graph();
    g.executor = Some(mold_jobs::LOCAL.to_string());
    g.nodes.get_mut(&id("cofold")).expect("cofold").timeout = Some(120.0);
    g
}

fn registry() -> Arc<Registry> {
    Arc::new(mold_nodes::registry_with_workers(common::workers()))
}

/// The engine and the executors behind it, so a test can read the executors' notices.
fn engine(
    reg: &Arc<Registry>,
    root: &Path,
    cache: Arc<dyn Cache>,
    g: &mold_graph::Graph,
) -> (Engine, Executors) {
    let executors = Executors::new(Profiles::builtin(), common::workers(), root.join("runs"));
    let engine = executors
        .attach(Engine::new(reg.clone(), cache), g)
        .expect("the built-in `local` executor");
    (engine, executors)
}

// ---- The fixture --------------------------------------------------------------------

/// The committed alignment really is an alignment of the committed receptor. If
/// `fixtures/scripts/make_msa.py` or `seq.rs` ever drift apart, this fails rather than
/// the node silently refusing the fixture.
#[test]
fn the_fixture_alignment_is_an_alignment_of_the_fixture_receptor() {
    let arena = common::receptor("egfr/receptor.cif");
    let sequence = mold_nodes::sequence(&arena, mold_mol::PoseId(0));
    let text = std::fs::read_to_string(alignment()).expect("the committed alignment");
    let msa = Msa::parse(&text, "a3m", "receptor.a3m", &sequence).expect("a valid a3m");

    assert_eq!(
        msa.query, sequence,
        "the query row is the receptor sequence"
    );
    assert_eq!(msa.query.len(), 297);
    assert_eq!(msa.query.matches('X').count(), 1, "CSX 797");
    assert_eq!(msa.depth, 3, "the query plus two other EGFR constructs");
    assert_eq!(msa.hash, mold_nodes::sequence_hash(&sequence));

    let records = mold_nodes::parse_a3m(&text).expect("a valid a3m");
    assert!(
        records[1].sequence.chars().any(char::is_lowercase),
        "the fixture exercises insertion columns"
    );
    assert!(records[1].sequence.contains('-'), "and deletions");
}

// ---- The headline test --------------------------------------------------------------

#[test]
fn the_a3m_import_path_cooks_end_to_end_and_reaches_the_worker() {
    let tmp = common::TempDir::new("msa-a3m");
    let reg = registry();
    let path = alignment();
    let g = graph(&reg, tmp.path(), Some(&path));
    let (engine, executors) = engine(&reg, tmp.path(), Arc::new(MemoryCache::new()), &g);
    let items = engine.cook(&g, &[]).expect("the graph cooks");

    // One sequence, so one MSA: the node fans out over nothing, whatever the ligands do.
    assert_eq!(items.count(&id("msa"), ItemState::Cooked), 1, "{items:#?}");
    assert_eq!(items.count(&id("ligands"), ItemState::Cooked), 2);
    assert_eq!(items.count(&id("cofold"), ItemState::Cooked), 2);
    assert_eq!(items.count(&id("gate"), ItemState::Cooked), 2);

    let item = &items.items(&id("msa"))[0];
    let out = item.result.as_ref().expect("a result");
    let msa: &Msa = out
        .get("msa")
        .expect("the msa port")
        .downcast_ref()
        .expect("an Msa");
    assert_eq!(msa.provider, "a3m");
    assert_eq!(msa.depth, 3);
    assert!(msa.source.ends_with("receptor.a3m"), "{}", msa.source);

    // The attributes the CLI lifts into `[provenance.<id>]`.
    let attr = |name: &str| out.attrs.get(name).cloned();
    assert_eq!(attr("provider"), Some("a3m".into()));
    assert_eq!(attr("depth"), Some(3i64.into()));
    assert_eq!(attr("sequence_hash"), Some(msa.hash.clone().into()));
    assert_eq!(
        attr("endpoint"),
        None,
        "an import has no endpoint, so there is nothing to announce"
    );

    // The alignment reached the worker: co-fold staged it under its run directory and
    // named it in the `JobSpec`.
    let staged = find(&tmp.path().join("runs"), "msa.a3m");
    assert_eq!(staged.len(), 2, "one per ligand item: {staged:?}");
    assert_eq!(
        std::fs::read_to_string(&staged[0]).expect("the staged alignment"),
        msa.a3m
    );
    let spec = find(&tmp.path().join("runs"), mold_jobs::SPEC_FILE);
    let text = std::fs::read_to_string(&spec[0]).expect("a job spec");
    assert!(text.contains("msa.a3m"), "{text}");

    // Product principle #4, and ADR-0009 §2: the MSA node has no command path, so
    // even on the subprocess executor its items cook in this process. The sequence
    // cannot leave twice because there is no code path that sends it to a worker host.
    let notices: Vec<String> = executors
        .take_notices()
        .iter()
        .map(|n| match n {
            Notice::NativeItemsCookInApp { kind, .. } => kind.clone(),
        })
        .collect();
    assert!(
        notices.contains(&kinds::MSA_QUERY.to_string()),
        "the MSA node must cook in the app: {notices:?}"
    );
}

#[test]
fn a_second_cook_is_a_cache_hit_and_reads_nothing() {
    let tmp = common::TempDir::new("msa-a3m-cache");
    let reg = registry();
    let path = alignment();
    let g = graph(&reg, tmp.path(), Some(&path));
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());
    let first = engine(&reg, tmp.path(), cache.clone(), &g).0.cook(&g, &[]);
    first.expect("the first cook");
    let items = engine(&reg, tmp.path(), cache, &g)
        .0
        .cook(&g, &[])
        .expect("the second cook");
    assert_eq!(items.count(&id("msa"), ItemState::Cached), 1);
    assert_eq!(items.count(&id("msa"), ItemState::Cooked), 0);
    assert_eq!(
        common::worker_runs(&tmp.path().join("runs")),
        2,
        "co-fold did not run again either"
    );
}

/// Editing the alignment on disk re-cooks the node and its dependants, and nothing
/// else — the provider's fingerprint is the file's bytes, as Load Structure's is.
#[test]
fn editing_the_alignment_re_cooks_the_msa_node_and_co_fold() {
    let tmp = common::TempDir::new("msa-a3m-edit");
    let reg = registry();
    let path = tmp.path().join("imported.a3m");
    let text = std::fs::read_to_string(alignment()).expect("the fixture");
    std::fs::write(&path, &text).expect("a writable copy");
    let g = graph(&reg, tmp.path(), Some(&path));
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());
    let before = engine(&reg, tmp.path(), cache.clone(), &g)
        .0
        .cook(&g, &[])
        .expect("the first cook");
    let keys = |items: &mold_graph::ItemGraph, node: &str| -> Vec<String> {
        items
            .items(&id(node))
            .iter()
            .map(|it| it.key.to_string())
            .collect()
    };
    let (msa_key, cofold_key, receptor_key) = (
        keys(&before, "msa"),
        keys(&before, "cofold"),
        keys(&before, "receptor"),
    );

    // One more homolog: the same query, a deeper alignment.
    std::fs::write(
        &path,
        format!("{text}>extra homolog\n{}\n", "A".repeat(297)),
    )
    .expect("rewrite");
    let after = engine(&reg, tmp.path(), cache, &g)
        .0
        .cook(&g, &[])
        .expect("the second cook");
    assert_ne!(keys(&after, "msa"), msa_key, "the MSA node re-cooks");
    assert_ne!(keys(&after, "cofold"), cofold_key, "and so does co-fold");
    assert_eq!(
        keys(&after, "receptor"),
        receptor_key,
        "upstream is untouched"
    );
    assert_eq!(after.count(&id("msa"), ItemState::Cooked), 1);
    let out = after.items(&id("msa"))[0]
        .result
        .as_ref()
        .expect("a result");
    assert_eq!(out.attrs.get("depth"), Some(&4i64.into()));
}

// ---- Failure modes ------------------------------------------------------------------

#[test]
fn an_alignment_of_another_target_is_refused_unless_the_check_is_turned_off() {
    let tmp = common::TempDir::new("msa-a3m-wrong");
    let reg = registry();
    let path = tmp.path().join("other.a3m");
    std::fs::write(&path, ">another target\nMKVLAA\n>h\nMKVLA-\n").expect("write");
    let g = graph(&reg, tmp.path(), Some(&path));
    let items = engine(&reg, tmp.path(), Arc::new(MemoryCache::new()), &g)
        .0
        .cook(&g, &[])
        .expect("the cook runs");
    let item = &items.items(&id("msa"))[0];
    assert_eq!(item.state, ItemState::Failed);
    let e = item.error.as_ref().expect("an error").to_string();
    assert!(e.contains("6 residues") && e.contains("297"), "{e}");
    assert!(e.contains("verify_query = false"), "{e}");
    // A failed MSA cancels co-fold rather than co-folding without an alignment.
    assert_eq!(items.count(&id("cofold"), ItemState::Cancelled), 2);

    // Deliberately importing an alignment of something else is allowed, loudly.
    let mut g = g;
    g.nodes
        .get_mut(&id("msa"))
        .expect("msa")
        .params
        .0
        .insert("verify_query".into(), false.into());
    let items = engine(&reg, tmp.path(), Arc::new(MemoryCache::new()), &g)
        .0
        .cook(&g, &[])
        .expect("the cook runs");
    assert_eq!(items.count(&id("msa"), ItemState::Cooked), 1);
}

#[test]
fn a_missing_or_empty_path_fails_the_msa_node_and_says_what_to_do() {
    let tmp = common::TempDir::new("msa-a3m-missing");
    let reg = registry();
    for (path, want) in [
        (tmp.path().join("nope.a3m"), "cannot read"),
        (PathBuf::new(), "name an .a3m file"),
    ] {
        let g = graph(&reg, tmp.path(), Some(&path));
        let items = engine(&reg, tmp.path(), Arc::new(MemoryCache::new()), &g)
            .0
            .cook(&g, &[])
            .expect("the cook runs");
        let e = items.items(&id("msa"))[0]
            .error
            .as_ref()
            .expect("an error")
            .to_string();
        assert!(e.contains(want), "{e:?} should mention {want:?}");
    }
}

/// Every file named `name` under `root`, sorted: the evidence that something reached a
/// worker's run directory.
fn find(root: &Path, name: &str) -> Vec<PathBuf> {
    fn walk(dir: &Path, name: &str, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, name, out);
            } else if p.file_name().is_some_and(|n| n == name) {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, name, &mut out);
    out.sort();
    out
}

// ---- Co-fold's optional `Msa` port ---------------------------------------------------

/// The claim `NodeSpec::optional_broadcast_input` was landed for (graph #33): a graph
/// with no MSA node cooks exactly as it did before co-fold grew the port, connecting
/// MSA Query re-cooks co-fold and its dependants **and nothing else**, and
/// disconnecting it comes straight back out of the cache.
#[test]
fn co_folds_msa_port_is_optional_and_is_part_of_its_cache_key() {
    let tmp = common::TempDir::new("msa-optional");
    let reg = registry();
    let path = alignment();
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());
    let keys = |items: &mold_graph::ItemGraph, node: &str| -> Vec<String> {
        items
            .items(&id(node))
            .iter()
            .map(|it| it.key.to_string())
            .collect()
    };

    // 1. No MSA node at all: the four-node graph of every recipe written so far.
    let bare = graph(&reg, tmp.path(), None);
    let before = engine(&reg, tmp.path(), cache.clone(), &bare)
        .0
        .cook(&bare, &[])
        .expect("a graph without an MSA node still cooks");
    assert!(before.items(&id("msa")).is_empty(), "there is no MSA node");
    assert_eq!(before.count(&id("cofold"), ItemState::Cooked), 2);
    assert_eq!(before.count(&id("gate"), ItemState::Cooked), 2);
    let (cofold, gate, ligands) = (
        keys(&before, "cofold"),
        keys(&before, "gate"),
        keys(&before, "ligands"),
    );
    let runs = common::worker_runs(&tmp.path().join("runs"));
    assert_eq!(runs, 2);
    assert!(
        find(&tmp.path().join("runs"), "msa.a3m").is_empty(),
        "nothing about an MSA is written when no MSA node is connected"
    );

    // 2. Connect one: co-fold and the gate re-cook, the loaders do not.
    let wired = graph(&reg, tmp.path(), Some(&path));
    let after = engine(&reg, tmp.path(), cache.clone(), &wired)
        .0
        .cook(&wired, &[])
        .expect("the wired graph cooks");
    assert_ne!(
        keys(&after, "cofold"),
        cofold,
        "a connected input is in the key"
    );
    assert_ne!(keys(&after, "gate"), gate, "and so the gate re-cooks too");
    assert_eq!(
        keys(&after, "ligands"),
        ligands,
        "the loaders are untouched"
    );
    assert_eq!(after.count(&id("ligands"), ItemState::Cached), 2);
    assert_eq!(after.count(&id("cofold"), ItemState::Cooked), 2);
    assert_eq!(
        common::worker_runs(&tmp.path().join("runs")),
        runs + 2,
        "the worker ran again, with the alignment"
    );

    // 3. Disconnect it again: the earlier keys come back, and they are cache hits.
    let again = engine(&reg, tmp.path(), cache, &bare)
        .0
        .cook(&bare, &[])
        .expect("the bare graph cooks again");
    assert_eq!(keys(&again, "cofold"), cofold);
    assert_eq!(keys(&again, "gate"), gate);
    assert_eq!(again.count(&id("cofold"), ItemState::Cached), 2);
    assert_eq!(again.count(&id("gate"), ItemState::Cached), 2);
    assert_eq!(
        common::worker_runs(&tmp.path().join("runs")),
        runs + 2,
        "and the worker did not run a third time"
    );
}

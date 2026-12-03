//! `mold run` replays a recipe end to end, with **no GPU, no Python and no network**:
//! the real node kinds of `mold_nodes`, the deterministic `mock-cofold` worker, and
//! the `mold-jobs` local executor.
//!
//! The headline test is `the_cli_writes_the_same_bytes_as_the_same_graph_cooked_in_process`:
//! "the in-app run" is the same recipe cooked through the same `Engine` API in
//! process, as `crates/nodes/tests/fixture_graph.rs` does it (there is no app yet),
//! and every artefact must match byte for byte.

mod common;

use std::path::Path;
use std::sync::Arc;

use mold_graph::{Engine, ItemState, NodeId, RunDirCache};
use mold_jobs::{Executors, Profiles};

const SAMPLES: usize = 3;

fn registry() -> Arc<mold_graph::Registry> {
    Arc::new(mold_nodes::registry_with_workers(common::workers()))
}

/// The recipe's graph, as the CLI loads it.
fn graph_of(recipe: &Path, registry: &mold_graph::Registry) -> mold_graph::Graph {
    let text = std::fs::read_to_string(recipe).expect("the recipe");
    mold_recipe::from_toml_with(&text, registry)
        .expect("a recipe this build validates")
        .graph
}

#[test]
fn the_committed_fixture_is_a_valid_recipe_for_this_build() {
    let reg = registry();
    let graph = graph_of(&common::fixture_recipe(), &reg);
    assert_eq!(
        graph.nodes.keys().map(|k| k.as_str()).collect::<Vec<_>>(),
        ["cofold", "gate", "ligands", "receptor"],
        "sorted by id, as the canonical form writes them"
    );
    assert_eq!(graph.executor.as_deref(), Some("local"));
    assert_eq!(
        mold_cli::terminal_nodes(&graph),
        [NodeId::new("gate")],
        "the gate is what a replay is for"
    );
    assert_eq!(graph.unbound_inputs(&reg), [], "every input is connected");
    // The fixture is canonical text, so the app could save it back unchanged.
    let text = std::fs::read_to_string(common::fixture_recipe()).unwrap();
    let recipe = mold_recipe::from_toml_with(&text, &reg).unwrap();
    assert_eq!(
        mold_recipe::from_toml_with(&recipe.to_toml(), &reg).unwrap(),
        recipe,
        "the fixture round-trips through the writer"
    );
}

#[test]
fn the_cli_replays_the_fixture_recipe_on_the_mock_worker() {
    let tmp = common::TempDir::new("replay");
    let recipe = common::recipe_in(tmp.path());
    let run_dir = tmp.path().join("run");
    let out_dir = tmp.path().join("out");

    let r = common::mold(
        tmp.path(),
        [
            "run".as_ref(),
            recipe.as_os_str(),
            "--run-dir".as_ref(),
            run_dir.as_os_str(),
            "-o".as_ref(),
            out_dir.as_os_str(),
        ],
    );
    r.expect(0);

    // Results on stdout, progress on stderr.
    assert!(
        r.stdout.contains("ok: 4 items (4 cooked, 0 cached)"),
        "one item per node: {r:#?}"
    );
    assert!(r.stdout.contains("gate.table.csv"), "{r:#?}");
    assert!(r.stderr.contains("cooked gate[0.0.0]"), "{r:#?}");
    assert!(
        !r.stdout.contains("cooked gate"),
        "progress belongs on stderr: {r:#?}"
    );
    assert_eq!(common::worker_runs(&run_dir.join("runs")), 1, "{r:#?}");

    // Exactly the artefacts the gate's two output ports describe.
    assert_eq!(
        common::listing(&out_dir),
        [
            "gate.poses.receptor.cif",
            "gate.poses.sdf",
            "gate.table.csv"
        ]
    );
    let csv = std::fs::read_to_string(out_dir.join("gate.table.csv")).unwrap();
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines.len(), 1 + SAMPLES, "a header and one row per pose");
    assert!(lines[0].starts_with("pose_id,ligand_id,model_rank,plddt,"));
    // By header name, not by position: inserting a contract column must not
    // quietly move this test onto a different one.
    let header: Vec<&str> = lines[0].split(',').collect();
    let at = |name: &str| {
        header
            .iter()
            .position(|c| *c == name)
            .unwrap_or_else(|| panic!("the CSV has a `{name}` column: {}", lines[0]))
    };
    let (pose_id, ligand_id) = (at("pose_id"), at("ligand_id"));
    let (plddt, clash_count, gate_pass) = (at("plddt"), at("clash_count"), at("gate_pass"));
    let mut passed = 0;
    for (i, line) in lines[1..].iter().enumerate() {
        let cells: Vec<&str> = line.split(',').collect();
        assert_eq!(cells.len(), header.len(), "one cell per column: {line}");
        assert_eq!(cells[pose_id], i.to_string(), "pose_id is the row number");
        assert_eq!(cells[ligand_id], "4WKQ_IRE", "the SDF record's title");
        // The gate judged it, and the co-fold scores survived: `plddt` and
        // `clash_count` are both filled in.
        assert!(!cells[plddt].is_empty(), "plddt: {line}");
        cells[clash_count]
            .parse::<u32>()
            .unwrap_or_else(|_| panic!("clash_count is a number: {line}"));
        assert!(
            cells[gate_pass] == "true" || cells[gate_pass] == "false",
            "gate_pass is a verdict: {line}"
        );
        passed += u32::from(cells[gate_pass] == "true");
    }
    // The mock places a pose as a **rigid** move of the ligand, so its chemistry is
    // always valid and the gate is judging where the pose sits. A column that was
    // entirely `fail` would mean the placement had regressed to deforming the
    // ligand, which is what this fixture is here to catch
    // (`workers/mock-cofold/src/place.rs`).
    assert!(
        passed > 0,
        "a rigidly placed pose can pass the gate:
{csv}"
    );

    let sdf = std::fs::read_to_string(out_dir.join("gate.poses.sdf")).unwrap();
    assert_eq!(sdf.matches("$$$$").count(), SAMPLES, "one record per pose");
    assert_eq!(sdf.matches("> <gate_pass>").count(), SAMPLES);
    assert!(sdf.contains("4WKQ_IRE pose 0"), "the pose's own title");
    let cif = std::fs::read_to_string(out_dir.join("gate.poses.receptor.cif")).unwrap();
    assert!(cif.contains("_atom_site."), "an mmCIF with atoms");
}

/// The acceptance test from `crates/recipe/CLAUDE.md`: a CLI replay produces
/// byte-identical tables to the in-app run. Two independent cooks, in two run
/// directories, in two processes.
#[test]
fn the_cli_writes_the_same_bytes_as_the_same_graph_cooked_in_process() {
    let tmp = common::TempDir::new("identical");
    let recipe = common::recipe_in(tmp.path());

    let cli_out = tmp.path().join("cli-out");
    common::mold(
        tmp.path(),
        [
            "run".as_ref(),
            recipe.as_os_str(),
            "--run-dir".as_ref(),
            tmp.path().join("cli-run").as_os_str(),
            "-o".as_ref(),
            cli_out.as_os_str(),
            "-q".as_ref(),
        ],
    )
    .expect(0);

    // The in-app run: the same recipe, through the same `Engine` API, in process.
    let reg = registry();
    let graph = graph_of(&recipe, &reg);
    let run_dir = tmp.sub("app-run");
    let cache = Arc::new(
        RunDirCache::open(&run_dir, Arc::new(mold_nodes::codecs())).expect("a run directory"),
    );
    let executors = Executors::new(Profiles::builtin(), common::workers(), run_dir.join("runs"));
    let engine = executors
        .attach(Engine::new(reg.clone(), cache), &graph)
        .expect("the built-in `local` executor");
    let items = engine.cook(&graph, &[]).expect("a cookable graph");
    assert_eq!(items.count(&NodeId::new("gate"), ItemState::Cooked), 1);

    let app_out = tmp.path().join("app-out");
    let written = mold_cli::write_outputs(
        &app_out,
        &graph,
        &reg,
        &items,
        &mold_cli::terminal_nodes(&graph),
    )
    .expect("writable artefacts");

    assert_eq!(written.len(), 3, "{written:#?}");
    assert_eq!(common::listing(&app_out), common::listing(&cli_out));
    for w in &written {
        let name = w.path.file_name().expect("a file name");
        let (app, cli) = (
            std::fs::read(&w.path).unwrap(),
            std::fs::read(cli_out.join(name)).unwrap(),
        );
        assert_eq!(
            app,
            cli,
            "{} is not byte-identical between the CLI and the in-process run",
            name.to_string_lossy()
        );
    }
}

/// Determinism and the cache: a second run over the same run directory writes the
/// same bytes and cooks nothing.
#[test]
fn a_second_run_over_the_same_run_directory_is_identical_and_cooks_nothing() {
    let tmp = common::TempDir::new("cached");
    let recipe = common::recipe_in(tmp.path());
    let run_dir = tmp.path().join("run");
    let runs = run_dir.join("runs");

    let out = |n: &str| tmp.path().join(n);
    let go = |dir: &Path| {
        common::mold(
            tmp.path(),
            [
                "run".as_ref(),
                recipe.as_os_str(),
                "--run-dir".as_ref(),
                run_dir.as_os_str(),
                "-o".as_ref(),
                dir.as_os_str(),
            ],
        )
    };

    let first = go(&out("out1"));
    first.expect(0).says("(4 cooked, 0 cached)");
    assert_eq!(common::worker_runs(&runs), 1);

    let second = go(&out("out2"));
    second.expect(0).says("(0 cooked, 4 cached)");
    assert_eq!(
        common::worker_runs(&runs),
        1,
        "the worker did not run again: {second:#?}"
    );
    assert!(
        second.stderr.trim().is_empty(),
        "nothing cooked, so there is no progress to report: {second:#?}"
    );

    let names = common::listing(&out("out1"));
    assert_eq!(names, common::listing(&out("out2")));
    for name in names {
        assert_eq!(
            std::fs::read(out("out1").join(&name)).unwrap(),
            std::fs::read(out("out2").join(&name)).unwrap(),
            "{name} differs between two runs"
        );
    }
}

#[test]
fn targets_cook_and_write_a_subset() {
    let tmp = common::TempDir::new("targets");
    let recipe = common::recipe_in(tmp.path());
    let run_dir = tmp.path().join("run");
    let out_dir = tmp.path().join("out");

    let r = common::mold(
        tmp.path(),
        [
            "run".as_ref(),
            recipe.as_os_str(),
            "--run-dir".as_ref(),
            run_dir.as_os_str(),
            "-o".as_ref(),
            out_dir.as_os_str(),
            "--targets".as_ref(),
            "receptor".as_ref(),
        ],
    );
    r.expect(0).says("ok: 1 item");
    assert_eq!(
        common::worker_runs(&run_dir.join("runs")),
        0,
        "co-fold is not a target: {r:#?}"
    );
    assert_eq!(
        common::listing(&out_dir),
        ["receptor.sequence.txt", "receptor.structure.cif"]
    );
    let sequence = std::fs::read_to_string(out_dir.join("receptor.sequence.txt")).unwrap();
    assert_eq!(sequence.trim_end().len(), 297, "4WKQ chain A");
    assert!(!r.stdout.contains("cofold"), "{r:#?}");
}

#[test]
fn no_outputs_cooks_and_reports_but_writes_nothing() {
    let tmp = common::TempDir::new("nooutputs");
    let recipe = common::recipe_in(tmp.path());
    let run_dir = tmp.path().join("run");
    let r = common::mold(
        tmp.path(),
        [
            "run".as_ref(),
            recipe.as_os_str(),
            "--run-dir".as_ref(),
            run_dir.as_os_str(),
            "--targets".as_ref(),
            "ligands".as_ref(),
            "--no-outputs".as_ref(),
        ],
    );
    r.expect(0).says("0 files written");
    assert!(!run_dir.join("out").exists(), "{r:#?}");
}

#[test]
fn save_provenance_records_the_worker_and_the_model_it_pins() {
    let tmp = common::TempDir::new("provenance");
    let recipe = common::recipe_in(tmp.path());
    let saved = tmp.path().join("replayed.toml");
    let r = common::mold(
        tmp.path(),
        [
            "run".as_ref(),
            recipe.as_os_str(),
            "--run-dir".as_ref(),
            tmp.path().join("run").as_os_str(),
            "--no-outputs".as_ref(),
            "--save-provenance".as_ref(),
            saved.as_os_str(),
        ],
    );
    r.expect(0).says("recipe with provenance");

    let text = std::fs::read_to_string(&saved).expect("the saved recipe");
    assert!(text.contains("[provenance.cofold]"), "{text}");
    assert!(text.contains("worker = \"mock-cofold\""), "{text}");
    assert!(
        text.contains("model = \"mock-cofold\""),
        "the model its manifest pins: {text}"
    );
    // It is a recipe: it loads back, with the same graph, and replays again.
    let reg = registry();
    let back = mold_recipe::from_toml_with(&text, &reg).expect("a valid recipe");
    assert_eq!(
        back.graph,
        graph_of(&recipe, &reg),
        "the graph is unchanged"
    );
    assert_eq!(
        back.layout,
        mold_recipe::from_toml_with(&std::fs::read_to_string(&recipe).unwrap(), &reg)
            .unwrap()
            .layout,
        "the canvas positions survive"
    );
}

use super::*;
use crate::test_support::{Scratch, cook_fixture};

/// What the table shows for the gate is exactly the CSV `mold run` writes for it:
/// same rows, same order, same `pose_id`s.
#[test]
fn the_gate_shows_the_rows_mold_run_writes() {
    let tmp = Scratch::new("outputs-csv");
    let cooked = cook_fixture(&tmp.0);
    let gate = NodeId::new("gate");
    let Ok(Shown::Poses(view)) = output_of(&cooked.graph, &cooked.registry, &cooked.items, &gate)
    else {
        panic!("the gate's output is poses");
    };
    assert_eq!(view.len(), 3, "the fixture co-folds 3 samples");

    let out = tmp.0.join("out");
    mold_cli::write_outputs(
        &out,
        &cooked.graph,
        &cooked.registry,
        &cooked.items,
        &[gate],
    )
    .expect("written");
    let shown = mold_cli::out::pose_table_csv(&table::from_frame(&view.table).expect("rows"));
    assert_eq!(
        shown,
        std::fs::read_to_string(out.join("gate.table.csv")).expect("mold run's CSV"),
    );
}

#[test]
fn the_scene_holds_the_receptor_first_then_every_pose_and_ids_map_both_ways() {
    let tmp = Scratch::new("outputs-scene");
    let cooked = cook_fixture(&tmp.0);
    let Ok(Shown::Poses(view)) = output_of(
        &cooked.graph,
        &cooked.registry,
        &cooked.items,
        &NodeId::new("gate"),
    ) else {
        panic!("poses");
    };
    assert_eq!(view.receptor, Some(PoseId(0)));
    assert_eq!(view.scene.pose_count(), 1 + view.len());
    for row in 0..view.len() as u32 {
        let scene = view.scene_pose(PoseId(row));
        assert_eq!(scene, PoseId(row + 1));
        assert_eq!(view.table_pose(scene), Some(PoseId(row)));
    }
    assert_eq!(
        view.table_pose(PoseId(0)),
        None,
        "the receptor is not a row"
    );
    assert_eq!(
        view.table_pose(PoseId(1 + view.len() as u32)),
        None,
        "past the last pose"
    );
}

#[test]
fn what_each_fixture_node_shows_and_which_one_a_run_shows_first() {
    let tmp = Scratch::new("outputs-kinds");
    let cooked = cook_fixture(&tmp.0);
    let show = |id: &str| {
        output_of(
            &cooked.graph,
            &cooked.registry,
            &cooked.items,
            &NodeId::new(id),
        )
    };
    assert!(matches!(show("receptor"), Ok(Shown::Structure(_))));
    assert!(matches!(show("cofold"), Ok(Shown::Poses(_))));
    assert!(
        matches!(show("ligands"), Err(NotShown::NothingToDraw(_))),
        "a ligand set is not drawn yet"
    );
    assert_eq!(
        default_node(&cooked.graph, &cooked.registry, &cooked.items),
        Some(NodeId::new("gate")),
        "the end of the pose pipeline"
    );
    let empty = ItemGraph::default();
    assert_eq!(
        output_of(
            &cooked.graph,
            &cooked.registry,
            &empty,
            &NodeId::new("gate")
        )
        .unwrap_err(),
        NotShown::NotCooked
    );
    assert_eq!(default_node(&cooked.graph, &cooked.registry, &empty), None);
}

#[test]
fn a_set_without_a_receptor_maps_rows_to_poses_directly() {
    let view = PoseView::merge(&[]);
    assert!(view.is_empty());
    assert_eq!(view.receptor, None);
    assert_eq!(view.scene_pose(PoseId(2)), PoseId(2));
    assert_eq!(view.table_pose(PoseId(0)), None, "no rows");
}

/// `demo/all_node_kinds.toml` wires **every kind this build registers**, the ones a
/// worker manifest declares included, so a new kind has to be added to it — which is
/// the point: the recipe is how we show each kind still loads and cooks. Cooking it
/// needs the RDKit environment, so that part is by hand (`crates/nodes/CLAUDE.md`);
/// this test is the half that runs with no Python.
#[test]
fn the_all_kinds_recipe_uses_every_kind_this_build_registers() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("demo/all_node_kinds.toml");
    let host = mold_session::Host::discover(Some(&crate::test_support::workers_dir()))
        .expect("the shipped manifests");
    let registry = host.registry();
    let (_, recipe) = crate::document::Document::open(&path, &registry).expect("the recipe");

    let mut used: Vec<&str> = recipe
        .graph
        .nodes
        .values()
        .map(|d| d.kind.as_str())
        .collect();
    used.sort_unstable();
    used.dedup();
    let mut registered: Vec<&str> = registry.kinds().map(|s| s.kind.as_str()).collect();
    registered.sort_unstable();
    assert_eq!(
        used, registered,
        "a kind this build registers is missing from demo/all_node_kinds.toml (or the \
         recipe names one that is gone)"
    );
    assert_eq!(
        recipe.graph.unbound_inputs(&registry),
        [],
        "every input is connected"
    );
    for (id, data) in &recipe.graph.nodes {
        if let Some(mold_graph::ParamValue::Str(file)) = data.params.get("path") {
            assert!(
                crate::test_support::repo().join(file).is_file(),
                "`{id}` reads {file}, which must be committed so a fresh clone has it"
            );
        }
    }
}

/// `scripts/demo.ps1` opens this recipe; a node change that breaks it should fail
/// here, not in front of someone trying Mold for the first time.
#[test]
fn the_demo_recipe_is_valid_for_this_build() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("demo/egfr_mock_300.toml");
    let registry = mold_nodes::registry();
    let (_, recipe) = crate::document::Document::open(&path, &registry).expect("the demo recipe");
    assert_eq!(recipe.graph.nodes.len(), 4);
    assert_eq!(
        recipe.graph.unbound_inputs(&registry),
        [],
        "every input is connected"
    );
    assert_eq!(
        recipe.graph.nodes[&NodeId::new("cofold")]
            .params
            .get("samples"),
        Some(&mold_graph::ParamValue::Int(300)),
        "300 poses: the size of the frame budget"
    );
    for node in ["ligands", "receptor"] {
        let Some(mold_graph::ParamValue::Str(file)) =
            recipe.graph.nodes[&NodeId::new(node)].params.get("path")
        else {
            panic!("`{node}` reads a file");
        };
        assert!(
            crate::test_support::repo().join(file).is_file(),
            "{file} is committed, so a fresh clone has it"
        );
    }
}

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

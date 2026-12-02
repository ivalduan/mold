//! Scatter plot view model, headless (every OS): axes, nulls/NaN, ranges,
//! transform, hit test, box selection, clicks, Selection → points, and table ⇄
//! plot sync through the selection bus.

use mold_mol::pose_columns as col;
use mold_mol::{PoseId, Selection};
use mold_ui_panels::SelectionBus;
use mold_ui_panels::scatter::{
    AxisError, AxisRange, DEFAULT_X, DEFAULT_Y, HIT_RADIUS_PX, PickMode, PlotRect, ScatterModel,
    Transform, is_drag,
};
use mold_ui_panels::synthetic;
use mold_ui_panels::table::{ClickKind, Filter, PoseTable, PoseTableModel, Predicate, RowLookup};
use polars::prelude::{Column, DataFrame};

/// Seven poses: two exactly overlapping, a null, a NaN, an infinity.
///
/// | pose | affinity | iptm | plddt | gate  |
/// |------|----------|------|-------|-------|
/// | 20   | 0.0      | 0.0  | 50    | true  |
/// | 21   | 10.0     | 1.0  | 60    | false |
/// | 22   | 5.0      | 0.5  | 70    | null  |
/// | 23   | 5.0      | 0.5  | 80    | true  |   (on top of 22)
/// | 24   | null     | 0.3  | 90    | true  |
/// | 25   | 2.0      | NaN  | null  | false |
/// | 26   | inf      | 0.2  | 40    | true  |
fn small_table() -> PoseTable {
    let df = DataFrame::new(
        7,
        vec![
            Column::new(col::POSE_ID.into(), vec![20u32, 21, 22, 23, 24, 25, 26]),
            Column::new(
                col::LIGAND_ID.into(),
                vec!["A", "B", "C", "D", "E", "F", "G"],
            ),
            Column::new(
                col::AFFINITY_PRED.into(),
                vec![
                    Some(0.0),
                    Some(10.0),
                    Some(5.0),
                    Some(5.0),
                    None,
                    Some(2.0),
                    Some(f64::INFINITY),
                ],
            ),
            Column::new(
                col::IPTM.into(),
                vec![
                    Some(0.0),
                    Some(1.0),
                    Some(0.5),
                    Some(0.5),
                    Some(0.3),
                    Some(f64::NAN),
                    Some(0.2),
                ],
            ),
            Column::new(
                col::PLDDT.into(),
                vec![
                    Some(50.0),
                    Some(60.0),
                    Some(70.0),
                    Some(80.0),
                    Some(90.0),
                    None,
                    Some(40.0),
                ],
            ),
            Column::new(col::CLASH_COUNT.into(), vec![0u32, 1, 2, 3, 4, 5, 6]),
            Column::new(
                col::GATE_PASS.into(),
                vec![
                    Some(true),
                    Some(false),
                    None,
                    Some(true),
                    Some(true),
                    Some(false),
                    Some(true),
                ],
            ),
        ],
    )
    .unwrap();
    PoseTable::from_frame(&df).unwrap()
}

fn small() -> ScatterModel {
    ScatterModel::new(small_table())
}

/// 400 × 300 px plot area at (50, 20).
fn rect() -> PlotRect {
    PlotRect::new(50.0, 20.0, 400.0, 300.0)
}

fn sel(ids: &[u32]) -> Selection {
    Selection {
        poses: ids.iter().map(|&i| PoseId(i)).collect(),
        atom_mask: None,
    }
}

fn plotted(m: &ScatterModel) -> Vec<u32> {
    m.points().iter().map(|p| p.pose.0).collect()
}

fn screen_of(m: &ScatterModel, t: &Transform, pose: u32) -> (f32, f32) {
    let p = m.points()[m.point_of(PoseId(pose)).unwrap()];
    t.to_screen(p.x, p.y)
}

#[test]
fn default_axes_are_affinity_vs_iptm() {
    let m = small();
    assert_eq!(m.x_axis().unwrap().name, DEFAULT_X);
    assert_eq!(m.y_axis().unwrap().name, DEFAULT_Y);
    assert_eq!(DEFAULT_X, col::AFFINITY_PRED);
    assert_eq!(DEFAULT_Y, col::IPTM);
    let choices: Vec<_> = m.axis_choices().iter().map(|c| c.name).collect();
    assert_eq!(choices, [col::PLDDT, col::IPTM, col::AFFINITY_PRED]);
}

#[test]
fn null_nan_and_infinite_values_are_not_plotted_and_are_counted() {
    let m = small();
    assert_eq!(plotted(&m), [20, 21, 22, 23]);
    assert_eq!(m.unplotted(), 3);
    assert_eq!(m.point_of(PoseId(24)), None);
    assert_eq!(m.point_of(PoseId(99)), None);
    assert!(m.status(&Selection::default()).contains("3 without values"));
}

#[test]
fn ranges_cover_the_points_with_padding() {
    let m = small();
    // x data 0..10, y data 0..1, padded by 5 % of the span.
    assert_eq!(
        m.x_range(),
        AxisRange {
            min: -0.5,
            max: 10.5
        }
    );
    let y = m.y_range();
    assert!((y.min + 0.05).abs() < 1e-12 && (y.max - 1.05).abs() < 1e-12);
    for p in m.points() {
        assert!(m.x_range().contains(p.x) && m.y_range().contains(p.y));
    }
}

#[test]
fn degenerate_ranges_single_point_and_empty() {
    let df = DataFrame::new(
        2,
        vec![
            Column::new(col::POSE_ID.into(), vec![1u32, 2]),
            Column::new(col::AFFINITY_PRED.into(), vec![Some(-1.5), None]),
            Column::new(col::IPTM.into(), vec![Some(0.8), Some(0.8)]),
        ],
    )
    .unwrap();
    let m = ScatterModel::new(PoseTable::from_frame(&df).unwrap());
    assert_eq!(plotted(&m), [1]);
    let (x, y) = (m.x_range(), m.y_range());
    assert!(x.min < -1.5 && -1.5 < x.max && x.span() > 0.0);
    assert!(y.min < 0.8 && 0.8 < y.max && y.span() > 0.0);
    // The lone point lands in the middle of the plot and can be clicked.
    let t = m.transform(rect());
    let (sx, sy) = t.to_screen(-1.5, 0.8);
    assert!((sx - 250.0).abs() < 1e-3 && (sy - 170.0).abs() < 1e-3);
    assert_eq!(m.hit_test(&t, (sx, sy), HIT_RADIUS_PX), Some(0));

    // Nothing plottable: a unit range, no points, everything counted.
    let df = DataFrame::new(
        1,
        vec![
            Column::new(col::POSE_ID.into(), vec![1u32]),
            Column::new(col::AFFINITY_PRED.into(), vec![None::<f64>]),
            Column::new(col::IPTM.into(), vec![Some(0.8)]),
        ],
    )
    .unwrap();
    let m = ScatterModel::new(PoseTable::from_frame(&df).unwrap());
    assert!(m.points().is_empty());
    assert_eq!(m.unplotted(), 1);
    assert_eq!(m.x_range(), AxisRange::UNIT);
    assert_eq!(m.hit_test(&m.transform(rect()), (250.0, 170.0), 50.0), None);
}

#[test]
fn a_table_without_float_columns_has_no_axes() {
    let df = DataFrame::new(1, vec![Column::new(col::POSE_ID.into(), vec![1u32])]).unwrap();
    let m = ScatterModel::new(PoseTable::from_frame(&df).unwrap());
    assert!(m.x_axis().is_none() && m.y_axis().is_none());
    assert!(m.points().is_empty());
    assert_eq!(m.unplotted(), 1);
    assert_eq!(m.describe(0), None);
}

#[test]
fn missing_default_axes_fall_back_to_present_float_columns() {
    let df = DataFrame::new(
        2,
        vec![
            Column::new(col::POSE_ID.into(), vec![1u32, 2]),
            Column::new(col::PLDDT.into(), vec![70.0, 80.0]),
            Column::new(col::POCKET_RMSD.into(), vec![1.0, 2.0]),
        ],
    )
    .unwrap();
    let m = ScatterModel::new(PoseTable::from_frame(&df).unwrap());
    assert_eq!(m.x_axis().unwrap().name, col::PLDDT);
    assert_eq!(m.y_axis().unwrap().name, col::POCKET_RMSD);
}

#[test]
fn changing_an_axis_replots_and_refusals_keep_the_old_axes() {
    let mut m = small();
    m.set_y(col::PLDDT).unwrap();
    assert_eq!(m.y_axis().unwrap().name, col::PLDDT);
    assert_eq!(m.x_axis().unwrap().name, col::AFFINITY_PRED);
    // 25 has no pLDDT and an affinity; 24 has no affinity; 26 inf affinity.
    assert_eq!(plotted(&m), [20, 21, 22, 23]);
    assert_eq!(m.y_range().min, 50.0 - 1.5);

    m.set_axes(col::PLDDT, col::IPTM).unwrap();
    // pLDDT vs ipTM: 24 and 26 now plotted, 25 (NaN ipTM, null pLDDT) not.
    assert_eq!(plotted(&m), [20, 21, 22, 23, 24, 26]);
    assert_eq!(m.unplotted(), 1);

    let before = plotted(&m);
    assert_eq!(
        m.set_x(col::CLASH_COUNT),
        Err(AxisError::NotFloat {
            column: col::CLASH_COUNT.into(),
            ty: mold_mol::pose_table::ColumnType::UInt32
        })
    );
    assert_eq!(
        m.set_y(col::BINDER_PROB),
        Err(AxisError::UnknownColumn(col::BINDER_PROB.into()))
    );
    assert_eq!(m.x_axis().unwrap().name, col::PLDDT);
    assert_eq!(plotted(&m), before);
}

#[test]
fn hit_test_exact_hit_and_near_miss() {
    let m = small();
    let t = m.transform(rect());
    let (sx, sy) = screen_of(&m, &t, 21);
    assert_eq!(
        m.points()[m.hit_test(&t, (sx, sy), 6.0).unwrap()].pose,
        PoseId(21)
    );
    // Inside the radius.
    assert_eq!(
        m.points()[m.hit_test(&t, (sx - 4.0, sy + 3.0), 6.0).unwrap()].pose,
        PoseId(21)
    );
    // Just outside the radius.
    assert_eq!(m.hit_test(&t, (sx - 4.5, sy + 4.5), 6.0), None);
    // Far from everything.
    assert_eq!(m.hit_test(&t, (60.0, 30.0), 6.0), None);
}

#[test]
fn hit_test_picks_the_nearest_then_the_first_in_table_order() {
    let m = small();
    let t = m.transform(rect());
    // 22 and 23 are on the same spot: 22 comes first in the table.
    let (sx, sy) = screen_of(&m, &t, 23);
    assert_eq!(
        m.points()[m.hit_test(&t, (sx, sy), 6.0).unwrap()].pose,
        PoseId(22)
    );
    // A large radius covering two distinct points picks the nearer one.
    let (ax, ay) = screen_of(&m, &t, 20);
    assert_eq!(
        m.points()[m.hit_test(&t, (ax + 1.0, ay), 1000.0).unwrap()].pose,
        PoseId(20)
    );
}

#[test]
fn hit_test_follows_an_axis_change() {
    let mut m = small();
    let t = m.transform(rect());
    let old = screen_of(&m, &t, 21);
    m.set_y(col::PLDDT).unwrap();
    let t = m.transform(rect());
    let new = screen_of(&m, &t, 21);
    assert_ne!(old, new);
    assert_eq!(
        m.points()[m.hit_test(&t, new, 3.0).unwrap()].pose,
        PoseId(21)
    );
    // 21 moved: its old spot now hits whatever is there, not 21.
    assert!(
        m.hit_test(&t, old, 3.0)
            .is_none_or(|i| m.points()[i].pose != PoseId(21))
    );
}

#[test]
fn box_selection_any_corner_order_edges_included() {
    let m = small();
    let t = m.transform(rect());
    // A box around the middle (5, 0.5): 22 and 23.
    let (cx, cy) = screen_of(&m, &t, 22);
    let a = (cx - 10.0, cy - 10.0);
    let b = (cx + 10.0, cy + 10.0);
    let ids = |pts: Vec<usize>| -> Vec<u32> { pts.iter().map(|&i| m.points()[i].pose.0).collect() };
    assert_eq!(ids(m.in_box(&t, a, b)), [22, 23]);
    assert_eq!(ids(m.in_box(&t, b, a)), [22, 23]);
    assert_eq!(ids(m.in_box(&t, (a.0, b.1), (b.0, a.1))), [22, 23]);
    // The whole plot: every plotted pose.
    assert_eq!(
        ids(m.in_box(&t, (50.0, 20.0), (450.0, 320.0))),
        [20, 21, 22, 23]
    );
    // Empty corner.
    assert!(m.in_box(&t, (52.0, 22.0), (60.0, 30.0)).is_empty());
}

#[test]
fn clicks_produce_the_right_selection() {
    let m = small();
    let i21 = m.point_of(PoseId(21));
    let i20 = m.point_of(PoseId(20));
    // 24 is selected but not plotted, 99 is not in the table.
    let current = sel(&[20, 24, 99]);

    assert_eq!(m.click(&current, i21, PickMode::Replace), sel(&[21]));
    assert_eq!(
        m.click(&current, i21, PickMode::Toggle),
        sel(&[20, 21, 24, 99])
    );
    assert_eq!(m.click(&current, i20, PickMode::Toggle), sel(&[24, 99]));
    assert_eq!(
        m.click(&current, i21, PickMode::Add),
        sel(&[20, 21, 24, 99])
    );
    assert_eq!(m.click(&current, i20, PickMode::Add), current);
    // Empty space: a plain click clears, a modified one changes nothing.
    assert_eq!(
        m.click(&current, None, PickMode::Replace),
        Selection::default()
    );
    assert_eq!(m.click(&current, None, PickMode::Toggle), current);
    assert_eq!(m.click(&current, None, PickMode::Add), current);

    assert_eq!(PickMode::from_modifiers(false, false), PickMode::Replace);
    assert_eq!(PickMode::from_modifiers(true, false), PickMode::Toggle);
    assert_eq!(PickMode::from_modifiers(false, true), PickMode::Add);
    assert_eq!(PickMode::from_modifiers(true, true), PickMode::Add);
}

#[test]
fn press_and_release_make_a_click_or_a_box() {
    let m = small();
    let t = m.transform(rect());
    let current = sel(&[24]);
    let p21 = screen_of(&m, &t, 21);
    // Barely moving is a click.
    assert!(!is_drag(p21, (p21.0 + 2.0, p21.1 + 2.0)));
    assert_eq!(
        m.release(&current, &t, p21, (p21.0 + 2.0, p21.1), PickMode::Replace),
        sel(&[21])
    );
    // A drag around 22/23 is a box; Replace drops 24, Toggle/Add keep it.
    let (cx, cy) = screen_of(&m, &t, 22);
    let (a, b) = ((cx - 10.0, cy - 10.0), (cx + 10.0, cy + 10.0));
    assert!(is_drag(a, b));
    assert_eq!(
        m.release(&current, &t, a, b, PickMode::Replace),
        sel(&[22, 23])
    );
    assert_eq!(
        m.release(&current, &t, a, b, PickMode::Toggle),
        sel(&[22, 23, 24])
    );
    assert_eq!(
        m.release(&current, &t, a, b, PickMode::Add),
        sel(&[22, 23, 24])
    );
    // A plain drag over empty space clears.
    assert_eq!(
        m.release(&current, &t, (52.0, 22.0), (62.0, 32.0), PickMode::Replace),
        Selection::default()
    );
}

#[test]
fn selection_maps_to_emphasised_dimmed_and_uncounted_points() {
    let m = small();
    let s = m.map_selection(&sel(&[23, 20, 24, 99]));
    assert_eq!(s.selected, [0, 3]); // 20 and 23, as point indices ascending
    assert_eq!(s.unplotted, [PoseId(24)]);
    assert_eq!(s.absent, [PoseId(99)]);
    assert!(s.is_selected(3) && !s.is_selected(1));
    assert_eq!(s.mask(4), [true, false, false, true]);
    assert!(s.dims_others());
    let status = m.status(&sel(&[23, 20, 24, 99]));
    assert!(
        status.contains("selected 4, 1 not plotted, 1 not in this table"),
        "{status}"
    );

    // Nothing selected: nothing dimmed.
    assert!(!m.map_selection(&Selection::default()).dims_others());
    // Only an unplotted pose selected: the plotted ones are still dimmed.
    let s = m.map_selection(&sel(&[24]));
    assert!(s.selected.is_empty() && s.dims_others());
}

#[test]
fn gate_colouring_and_tooltips() {
    let m = small();
    assert!(m.has_gate());
    let gates: Vec<_> = m.points().iter().map(|p| p.gate).collect();
    assert_eq!(gates, [Some(true), Some(false), None, Some(true)]);
    let [title, values] = m.describe(m.point_of(PoseId(21)).unwrap()).unwrap();
    assert_eq!(title, "B · pose 21");
    assert_eq!(values, "affinity 10.00 · ipTM 1.000");

    let df = DataFrame::new(
        1,
        vec![
            Column::new(col::POSE_ID.into(), vec![1u32]),
            Column::new(col::AFFINITY_PRED.into(), vec![1.0]),
            Column::new(col::IPTM.into(), vec![0.5]),
        ],
    )
    .unwrap();
    let m = ScatterModel::new(PoseTable::from_frame(&df).unwrap());
    assert!(!m.has_gate());
    assert_eq!(m.points()[0].gate, None);
    assert_eq!(m.describe(0).unwrap()[0], "pose 1");
}

/// The table and the plot on one bus, as the app wires them: each takes its
/// delivery, ignores its echo, and only publishes on a user click. A click in
/// either reaches the other; nothing loops.
#[test]
fn table_and_plot_stay_in_sync_both_directions_through_the_bus() {
    let df = synthetic::pose_table(300, 11);
    let mut table = PoseTableModel::from_frame(&df).unwrap();
    let plot = ScatterModel::new(table.table().clone());
    // The table hides failing poses; the plot shows them all.
    table
        .set_filter(Filter::none().and(Predicate::is(col::GATE_PASS, true)))
        .unwrap();

    let mut bus = SelectionBus::new();
    let table_id = bus.register("pose table");
    let plot_id = bus.register("plot");
    let t = plot.transform(rect());

    // Plot → table: click a passing pose's point.
    let pass = plot
        .points()
        .iter()
        .position(|p| p.gate == Some(true))
        .unwrap();
    let pose = plot.points()[pass].pose;
    let (sx, sy) = t.to_screen(plot.points()[pass].x, plot.points()[pass].y);
    let click = plot.release(bus.current(), &t, (sx, sy), (sx, sy), PickMode::Replace);
    assert!(click.poses.contains(&pose));
    bus.publish(plot_id, click.clone()).unwrap();

    let delivered = bus.take(table_id).expect("the table hears the plot");
    assert!(!delivered.is_from(table_id));
    let rows = table.map_selection(&delivered.selection);
    assert!(matches!(table.row_of(pose), RowLookup::Visible(r) if rows.visible.contains(&r)));
    // The plot's own echo: draws the highlight, publishes nothing.
    let echo = bus.take(plot_id).unwrap();
    assert!(echo.is_from(plot_id));
    assert!(plot.map_selection(&echo.selection).selected.contains(&pass));

    // Table → plot: Ctrl-click another row; the plot point it maps to lights up,
    // and the pose the plot published stays selected.
    let other_row = (0..table.row_count())
        .find(|&r| table.pose_at(r) != Some(pose))
        .unwrap();
    let other = table.pose_at(other_row).unwrap();
    let (s, _) = table
        .click(bus.current(), None, other_row, ClickKind::Toggle)
        .unwrap();
    bus.publish(table_id, s).unwrap();
    let delivered = bus.take(plot_id).expect("the plot hears the table");
    let points = plot.map_selection(&delivered.selection);
    assert_eq!(points.selected, {
        let mut v = vec![pass, plot.point_of(other).unwrap()];
        v.sort();
        v
    });
    assert!(bus.take(table_id).unwrap().is_from(table_id));

    // A plot box selects failing poses too; the table counts them as hidden.
    let all = plot.release(
        bus.current(),
        &t,
        (rect().left, rect().top),
        (rect().left + rect().width, rect().top + rect().height),
        PickMode::Replace,
    );
    assert_eq!(all.poses.len(), plot.points().len());
    bus.publish(plot_id, all).unwrap();
    let rows = table.map_selection(&bus.take(table_id).unwrap().selection);
    assert!(!rows.hidden.is_empty());
    assert_eq!(rows.visible.len(), table.row_count());
    bus.take(plot_id);

    // Quiet: nobody has anything pending, and three publishes made three revisions.
    assert!(!bus.has_pending(table_id) && !bus.has_pending(plot_id));
    assert_eq!(bus.revision(), 3);
}

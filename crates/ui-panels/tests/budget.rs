//! The ui-panels share of "load and show 300 ligands from cache in < 2 s"
//! (CLAUDE.md). mol's cache load takes ~25 ms of it; building the table view
//! model (read the pose table, sort, filter, format the first visible window)
//! must stay a small slice of the rest, at 300 and at 10,000 poses.
//!
//! The limits are generous on purpose: this runs unoptimized on CI. The real
//! numbers come from `cargo bench -p mold-ui-panels --bench table` (release).

use std::time::{Duration, Instant};

use mold_mol::pose_columns as col;
use mold_ui_panels::synthetic;
use mold_ui_panels::table::{Filter, PoseTableModel, Predicate, visible_rows};

/// Everything between "the pose table is in memory" and "the first frame of
/// the table can be painted". Returns the number of cells formatted.
fn build_view_model(df: &polars::prelude::DataFrame) -> usize {
    let mut m = PoseTableModel::from_frame(df).expect("synthetic table is valid");
    m.sort_by(col::AFFINITY_PRED, false);
    m.set_filter(Filter::none().and(Predicate::is(col::GATE_PASS, true)))
        .unwrap();
    // A 900 px tall panel with 32 px rows, scrolled to the top, 4 rows overscan.
    let window = visible_rows(0.0, 900.0, 32.0, m.row_count(), 4);
    m.window(window).iter().map(Vec::len).sum()
}

fn median_of(runs: usize, mut f: impl FnMut()) -> Duration {
    let mut t: Vec<Duration> = (0..runs)
        .map(|_| {
            let start = Instant::now();
            f();
            start.elapsed()
        })
        .collect();
    t.sort();
    t[runs / 2]
}

#[test]
fn building_the_table_view_model_fits_the_budget_share() {
    for (rows, limit) in [
        (300, Duration::from_millis(100)),
        (10_000, Duration::from_millis(1_000)),
    ] {
        let df = synthetic::pose_table(rows, 7);
        let cells = build_view_model(&df);
        assert!(cells > 0, "the first window has cells");
        let t = median_of(5, || {
            std::hint::black_box(build_view_model(&df));
        });
        eprintln!("view model, {rows} poses: {t:?} (limit {limit:?})");
        assert!(t < limit, "{rows} poses took {t:?}, limit {limit:?}");
    }
}

/// The scatter's share of "click a point → viewport re-aimed in < 100 ms":
/// building the plot model, then a click (hit test + new selection), a box
/// and mapping an incoming selection. All of it must be a small slice.
#[test]
fn scatter_model_and_click_path_fit_the_budget_share() {
    use mold_mol::Selection;
    use mold_ui_panels::scatter::{PickMode, PlotRect, ScatterModel};
    use mold_ui_panels::table::PoseTable;

    let rect = PlotRect::new(52.0, 22.0, 560.0, 600.0);
    for (rows, build_limit, click_limit) in [
        (300, Duration::from_millis(50), Duration::from_millis(5)),
        (
            10_000,
            Duration::from_millis(500),
            Duration::from_millis(20),
        ),
    ] {
        let table = PoseTable::from_frame(&synthetic::pose_table(rows, 7)).unwrap();
        let build = median_of(5, || {
            std::hint::black_box(ScatterModel::new(table.clone()));
        });
        let m = ScatterModel::new(table);
        let t = m.transform(rect);
        let p = m.points()[m.points().len() / 2];
        let at = t.to_screen(p.x, p.y);
        let current = Selection::default();
        let picked = m.release(&current, &t, at, at, PickMode::Replace);
        assert_eq!(picked.poses.len(), 1, "a click on a point selects one pose");
        let click = median_of(9, || {
            let s = m.release(&current, &t, at, at, PickMode::Replace);
            std::hint::black_box(m.map_selection(&s));
        });
        let boxed = median_of(9, || {
            let s = m.release(
                &current,
                &t,
                (200.0, 200.0),
                (420.0, 480.0),
                PickMode::Replace,
            );
            std::hint::black_box(m.map_selection(&s));
        });
        eprintln!(
            "scatter, {rows} poses: build {build:?} (limit {build_limit:?}), click {click:?}, box {boxed:?} (limit {click_limit:?})"
        );
        assert!(build < build_limit, "{rows} poses: build took {build:?}");
        assert!(click < click_limit, "{rows} poses: click took {click:?}");
        assert!(boxed < click_limit, "{rows} poses: box took {boxed:?}");
    }
}

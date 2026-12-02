//! The scatter's share of "click a point → viewport re-aimed in < 100 ms": the
//! plot side must be a tiny fraction of it.
//!
//! - `build/{300,10000}`: read the axis columns, ranges, gate (what a new pose
//!   table or the first frame needs);
//! - `set_axes/{300,10000}`: change an axis on a built model;
//! - `click/{300,10000}`: hit test at a point + the click → `Selection`;
//! - `box/{300,10000}`: box over the middle of the plot → `Selection`;
//! - `map_selection/{300,10000}`: an incoming selection → emphasised points.
//!
//! Run with `cargo bench -p mold-ui-panels --bench scatter`.

use std::time::Duration;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use mold_mol::{Selection, pose_columns as col};
use mold_ui_panels::scatter::{PickMode, PlotRect, ScatterModel};
use mold_ui_panels::synthetic;
use mold_ui_panels::table::PoseTable;

fn scatter(c: &mut Criterion) {
    let mut group = c.benchmark_group("scatter_view_model");
    group.measurement_time(Duration::from_secs(3));
    let rect = PlotRect::new(52.0, 22.0, 560.0, 600.0);
    for rows in [300usize, 10_000] {
        let table = PoseTable::from_frame(&synthetic::pose_table(rows, 7)).unwrap();
        group.bench_with_input(BenchmarkId::new("build", rows), &table, |b, t| {
            b.iter(|| ScatterModel::new(t.clone()))
        });
        let mut m = ScatterModel::new(table.clone());
        let mut flip = false;
        group.bench_function(BenchmarkId::new("set_axes", rows), |b| {
            b.iter(|| {
                flip = !flip;
                let y = if flip { col::PLDDT } else { col::IPTM };
                m.set_axes(col::AFFINITY_PRED, y).unwrap();
            })
        });
        let m = ScatterModel::new(table);
        let t = m.transform(rect);
        let p = m.points()[m.points().len() / 2];
        let at = t.to_screen(p.x, p.y);
        let current = Selection::default();
        group.bench_function(BenchmarkId::new("click", rows), |b| {
            b.iter(|| m.release(&current, &t, at, at, PickMode::Replace))
        });
        let (a, z) = ((200.0, 200.0), (420.0, 480.0));
        group.bench_function(BenchmarkId::new("box", rows), |b| {
            b.iter(|| m.release(&current, &t, a, z, PickMode::Replace))
        });
        let big = m.release(&current, &t, a, z, PickMode::Replace);
        group.bench_function(BenchmarkId::new("map_selection", rows), |b| {
            b.iter(|| m.map_selection(&big))
        });
    }
    group.finish();
}

criterion_group!(benches, scatter);
criterion_main!(benches);

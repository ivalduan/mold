//! `mold-app --self-test [recipe.toml]`: drive the real window through what a user
//! does, without a mouse, and exit non-zero if a check fails. Prints `PHASE <name>`
//! as it goes and `SELF-TEST PASSED` at the end. It needs no screen capture, so it
//! also runs on a locked workstation.
//!
//! Checks: the 3D view presents a frame; the recipe opens unmodified with the file
//! name in the title; Save As writes canonical text that re-opens to the same graph;
//! an edit marks the document modified and undo clears it; New gives an empty graph;
//! switching the theme to light and back reaches the panels, the canvas and the 3D
//! background (the user's settings file is not touched). After a run: selecting a row
//! shows that pose alone and frames it, the re-aimed frame presented within 100 ms of
//! the selection reaching the 3D view, and so does selecting several rows.

use std::time::{Duration, Instant};

use gpui_kit::*;

use super::workspace::Workspace;
use crate::settings::Theme;

pub fn run(cx: &mut Context<Workspace>, window: &mut Window) {
    cx.spawn_in(window, async move |this, cx| {
        let started = Instant::now();
        let phase =
            |name: &str| println!("PHASE {name} at {:.1} s", started.elapsed().as_secs_f32());
        let executor = cx.background_executor().clone();
        let wait = move |ms: u64| executor.timer(Duration::from_millis(ms));
        let mut failures: Vec<String> = Vec::new();

        phase("first-frame");
        let mut ready = false;
        while started.elapsed() < Duration::from_secs(15) {
            let state = this
                .update(cx, |this, cx| this.viewport_state(cx))
                .unwrap_or((false, Some("the window is gone".into())));
            match state {
                (_, Some(failure)) => {
                    failures.push(format!("3D view: {failure}"));
                    break;
                }
                (true, None) => {
                    ready = true;
                    break;
                }
                (false, None) => wait(200).await,
            }
        }
        if !ready && failures.is_empty() {
            failures.push("the 3D view presented no frame within 15 s".into());
        }

        phase("opened");
        let opened = this
            .update(cx, |this, cx| this.facts(cx))
            .expect("the workspace is alive");
        println!(
            "title {:?}, {} nodes, modified {}",
            opened.title, opened.nodes, opened.modified
        );
        if opened.modified {
            failures.push("a freshly opened recipe shows as modified".into());
        }

        if opened.nodes > 0 {
            phase("run");
            this.update_in(cx, |this, window, cx| {
                this.on_run(&super::RunGraph, window, cx)
            })
            .ok();
            let started_run = Instant::now();
            while this
                .update(cx, |this, _| this.is_running())
                .unwrap_or(false)
                // The RDKit demo cooks 395 ligands through two worker runs and 790
                // poses: about 45 s on a laptop, so this leaves room.
                && started_run.elapsed() < Duration::from_secs(300)
            {
                wait(100).await;
            }
            let ran = this.update(cx, |this, cx| this.facts(cx)).expect("alive");
            println!(
                "status {:?} after {:.1} s; badges {:?}",
                ran.status,
                started_run.elapsed().as_secs_f32(),
                ran.badges
            );
            if !ran.status.starts_with("ran: ") {
                failures.push(format!("the run did not succeed: {:?}", ran.status));
            }
            if ran.badges.len() != ran.nodes || ran.badges.iter().any(|b| b != "Cached") {
                failures.push(format!(
                    "after the run every node should be done: {:?}",
                    ran.badges
                ));
            }
            if ran.modified {
                failures.push("running the graph marked the document modified".into());
            }

            // The run shows the end of the pose pipeline: the receptor plus one pose
            // per row, in the 3D view and the table.
            phase("outputs");
            let shown = settle(&this, cx, &wait, |f| f.scene.is_some()).await;
            println!("scene {:?}, table rows {:?}", shown.scene, shown.table_rows);
            match (shown.scene, shown.table_rows) {
                (Some((_, poses)), Some(rows)) if rows > 0 && poses == rows + 1 => {}
                other => failures.push(format!(
                    "after the run, expected the receptor + one pose per row: {other:?}"
                )),
            }

            // Another panel selects row 1: the 3D view shows that pose alone.
            phase("select");
            let fits = this.update(cx, |this, cx| this.measure_fits(cx)).ok();
            this.update(cx, |this, cx| this.select_for_test(&[1], cx))
                .ok();
            let selected = settle(&this, cx, &wait, |f| f.focused.is_some()).await;
            if selected.focused != Some(1) {
                failures.push(format!(
                    "selecting row 1 focused {:?} in the 3D view",
                    selected.focused
                ));
            }

            // ... and frames it: selection delivered → re-aimed frame presented
            // within the 100 ms budget, the pose's centre in the middle of the view.
            // Then other single rows, then several rows framed together.
            if let (true, Some(fits), Some((_, poses))) = (ready, fits, selected.scene) {
                phase("fit-pose");
                let rows = (poses.max(2) - 1) as u32;
                let mut selections: Vec<Vec<u32>> = vec![vec![1]];
                selections.extend((1..10).map(|i| vec![(1 + i * 7) % rows]));
                selections.push((0..rows.min(4)).collect());
                // The bus delivers only changes.
                selections.dedup();
                let mut latencies: Vec<f32> = Vec::new();
                for (i, rows) in selections.iter().enumerate() {
                    if i > 0 {
                        this.update(cx, |this, cx| this.select_for_test(rows, cx))
                            .ok();
                    }
                    let mut report = None;
                    let waiting = Instant::now();
                    while report.is_none() && waiting.elapsed() < Duration::from_secs(5) {
                        report = fits.try_recv().ok();
                        if report.is_none() {
                            wait(5).await;
                        }
                    }
                    let Some(report) = report else {
                        failures.push(format!("selecting rows {rows:?} reported no fit"));
                        continue;
                    };
                    let ms = report.request_to_present_ms;
                    latencies.push(ms);
                    println!(
                        "fit rows {rows:?}: {} poses, framed radius {:.1} Å, selection \
                         delivered -> re-aimed frame presented {ms:.1} ms (budget 100 ms), \
                         centring error {:.2} px",
                        report.poses,
                        report.bounds.map_or(f32::NAN, |b| b.radius),
                        report.centring_error_px.unwrap_or(f32::NAN),
                    );
                    if report.poses != rows.len() || report.bounds.is_none() {
                        failures.push(format!("rows {rows:?}: fitted {report:?}"));
                    }
                    if ms >= 100.0 {
                        failures.push(format!("rows {rows:?}: re-aimed frame after {ms:.1} ms"));
                    }
                    if report.centring_error_px.is_none_or(|e| e > 2.0) {
                        failures.push(format!(
                            "rows {rows:?}: framed centre off by {:?} px",
                            report.centring_error_px
                        ));
                    }
                }
                let several = this.update(cx, |this, cx| this.facts(cx)).expect("alive");
                if Some(&several.selected) != selections.last() {
                    failures.push(format!(
                        "several rows selected, the 3D view shows {:?}",
                        several.selected
                    ));
                }
                latencies.sort_by(f32::total_cmp);
                if let (Some(min), Some(max)) = (latencies.first(), latencies.last()) {
                    println!(
                        "fit: selection -> re-aimed frame presented min {min:.1} / median \
                         {:.1} / max {max:.1} ms over {} fits",
                        latencies[latencies.len() / 2],
                        latencies.len()
                    );
                }
            }

            // Inspect: a structure goes to the 3D view alone; a ligand set says why
            // it is not drawn.
            phase("inspect");
            let mut of_type = |ty| {
                this.update(cx, |this, cx| this.node_with_output(ty, cx))
                    .ok()
                    .flatten()
            };
            let structure = of_type(mold_graph::PortType::Structure);
            let ligand_set = of_type(mold_graph::PortType::LigandSet);
            println!("inspecting {structure:?} and {ligand_set:?}");
            if let Some(node) = &structure {
                this.update(cx, |this, cx| this.inspect(node, cx)).ok();
            }
            let receptor = settle(&this, cx, &wait, |f| {
                f.scene.is_some_and(|(_, poses)| poses == 1)
            })
            .await;
            if receptor.scene.map(|s| s.1) != Some(1) || receptor.table_rows.is_some() {
                failures.push(format!(
                    "inspecting the receptor: scene {:?}, table {:?}",
                    receptor.scene, receptor.table_rows
                ));
            }
            if let Some(node) = &ligand_set {
                this.update(cx, |this, cx| this.inspect(node, cx)).ok();
            }
            let ligands = this.update(cx, |this, cx| this.facts(cx)).expect("alive");
            if !ligands.status.contains("not drawn") {
                failures.push(format!(
                    "inspecting a ligand set should say why: {:?}",
                    ligands.status
                ));
            }
        }

        phase("save-as");
        let dir = std::env::temp_dir().join(format!("mold-app-self-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("saved.toml");
        let saved = this
            .update_in(cx, |this, window, cx| this.write_to(&path, window, cx))
            .unwrap_or(false);
        let after = this.update(cx, |this, cx| this.facts(cx)).expect("alive");
        if !saved {
            failures.push(format!("Save As to {} failed", path.display()));
        } else if !after.title.starts_with("saved.toml") || after.modified {
            failures.push(format!("after Save As the title is {:?}", after.title));
        }

        phase("reopen");
        let first = std::fs::read(&path).unwrap_or_default();
        this.update_in(cx, |this, window, cx| this.open_path(&path, window, cx))
            .ok();
        let reopened = this.update(cx, |this, cx| this.facts(cx)).expect("alive");
        if reopened.nodes != opened.nodes || reopened.modified {
            failures.push(format!(
                "re-opened: {} nodes (saved {}), modified {}",
                reopened.nodes, opened.nodes, reopened.modified
            ));
        }
        this.update_in(cx, |this, window, cx| this.write_to(&path, window, cx))
            .ok();
        if std::fs::read(&path).unwrap_or_default() != first {
            failures.push("saving the re-opened recipe changed the file".into());
        }

        phase("edit-undo");
        this.update(cx, |this, cx| {
            this.add_node(mold_nodes::kinds::POSE_GATE, cx)
        })
        .ok();
        wait(100).await;
        let edited = this.update(cx, |this, cx| this.facts(cx)).expect("alive");
        if edited.nodes != opened.nodes + 1 || !edited.modified || !edited.title.contains('•') {
            failures.push(format!(
                "after adding a node: {} nodes, modified {}, title {:?}",
                edited.nodes, edited.modified, edited.title
            ));
        }
        this.update_in(cx, |this, window, cx| {
            this.on_undo(&super::Undo, window, cx)
        })
        .ok();
        wait(100).await;
        let undone = this.update(cx, |this, cx| this.facts(cx)).expect("alive");
        if undone.nodes != opened.nodes || undone.modified {
            failures.push(format!(
                "after undo: {} nodes, modified {}",
                undone.nodes, undone.modified
            ));
        }

        phase("new");
        this.update_in(cx, |this, window, cx| {
            this.on_new(&super::NewRecipe, window, cx)
        })
        .ok();
        wait(300).await;
        let fresh = this.update(cx, |this, cx| this.facts(cx)).expect("alive");
        if fresh.nodes != 0 || fresh.modified || !fresh.title.starts_with("Untitled") {
            failures.push(format!(
                "after New: {} nodes, modified {}, title {:?}",
                fresh.nodes, fresh.modified, fresh.title
            ));
        }
        let _ = std::fs::remove_dir_all(&dir);

        phase("theme");
        for (choice, dark, background) in [
            (Theme::Light, false, 0xffffff),
            (Theme::Dark, true, 0x0a0a0a),
        ] {
            this.update_in(cx, |this, window, cx| this.set_theme(choice, window, cx))
                .ok();
            let want = ready.then_some(background);
            let f = settle(&this, cx, &wait, |f| f.dark == dark && f.background == want).await;
            println!(
                "{choice:?}: dark {}, canvas dark {}, 3D background {:06x?}",
                f.dark, f.canvas_dark, f.background
            );
            if f.dark != dark || f.canvas_dark != dark || f.background != want {
                failures.push(format!(
                    "theme {choice:?}: panels dark {}, canvas dark {}, 3D background {:06x?}",
                    f.dark, f.canvas_dark, f.background
                ));
            }
        }

        if failures.is_empty() {
            println!("SELF-TEST PASSED");
            std::process::exit(0);
        }
        for failure in &failures {
            println!("FAILED: {failure}");
        }
        std::process::exit(1);
    })
    .detach();
}

/// The facts once `ready` holds, or after 5 s (the render thread answers
/// asynchronously).
async fn settle<W>(
    this: &WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
    wait: &W,
    ready: impl Fn(&Facts) -> bool,
) -> Facts
where
    W: Fn(u64) -> Task<()>,
{
    let started = Instant::now();
    loop {
        let facts = this.update(cx, |this, cx| this.facts(cx)).expect("alive");
        if ready(&facts) || started.elapsed() > Duration::from_secs(5) {
            return facts;
        }
        wait(50).await;
    }
}

/// What the self-test checks after each step.
#[derive(Debug, Clone)]
pub struct Facts {
    pub title: String,
    pub nodes: usize,
    pub modified: bool,
    pub status: String,
    /// Each node's evaluation badge, in node-id order.
    pub badges: Vec<String>,
    /// Atoms and poses on the GPU.
    pub scene: Option<(u32, usize)>,
    /// The table pose the 3D view shows alone.
    pub focused: Option<u32>,
    /// The table poses the 3D view shows (and framed) for another panel's selection.
    pub selected: Vec<u32>,
    /// Rows in the pose table, when it shows a node.
    pub table_rows: Option<usize>,
    /// GPUI Kit's theme is dark.
    pub dark: bool,
    /// The node canvas uses its dark palette.
    pub canvas_dark: bool,
    /// The 3D background last sent to the render thread.
    pub background: Option<u32>,
}

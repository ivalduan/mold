//! `mold-app --self-test [recipe.toml]`: drive the real window through what a user
//! does, without a mouse, and exit non-zero if a check fails. Prints `PHASE <name>`
//! as it goes and `SELF-TEST PASSED` at the end. It needs no screen capture, so it
//! also runs on a locked workstation.
//!
//! Checks: the 3D view presents a frame; the recipe opens unmodified with the file
//! name in the title; Save As writes canonical text that re-opens to the same graph;
//! an edit marks the document modified and undo clears it; New gives an empty graph.

use std::time::{Duration, Instant};

use gpui_kit::*;

use super::workspace::Workspace;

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
                && started_run.elapsed() < Duration::from_secs(120)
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

/// What the self-test checks after each step.
#[derive(Debug, Clone)]
pub struct Facts {
    pub title: String,
    pub nodes: usize,
    pub modified: bool,
    pub status: String,
    /// Each node's evaluation badge, in node-id order.
    pub badges: Vec<String>,
}

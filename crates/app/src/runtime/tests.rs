use std::path::Path;

use super::*;
use crate::test_support::{Scratch, cook_fixture, fixture_recipe_in, workers_dir};
use mold_graph::NodeId;
use mold_session::Host;

fn destination(node: &str) -> MsaDestination {
    MsaDestination {
        node: NodeId::new(node),
        provider: "colabfold".into(),
        endpoint: "https://api.colabfold.com".into(),
    }
}

#[test]
fn the_consent_question_says_what_would_leave_and_that_nothing_has() {
    let (headline, detail) = consent_question(&[destination("msa")]);
    assert!(headline.contains("off this machine"), "{headline}");
    for want in [
        "`msa`",
        "`colabfold`",
        "https://api.colabfold.com",
        "Nothing has been sent",
        "a3m",
    ] {
        assert!(detail.contains(want), "{detail:?} should mention {want:?}");
    }
    let (two, _) = consent_question(&[destination("a"), destination("b")]);
    assert!(two.contains("2 MSA servers"), "{two}");
}

#[test]
fn a_saved_recipe_runs_beside_itself_and_an_untitled_one_in_its_own_directory() {
    let saved = run_options(Some(Path::new("r/egfr.toml")), false);
    assert_eq!(saved.recipe.as_deref(), Some(Path::new("r/egfr.toml")));
    assert_eq!(saved.run_dir, None, "mold-session's default, as `mold run`");
    assert!(!saved.allow_network);

    let untitled = run_options(None, true);
    assert_eq!(untitled.recipe, None);
    assert_eq!(untitled.run_dir, Some(untitled_run_dir()));
    assert!(untitled.allow_network);
}

/// App acceptance test 3, the runtime half: a graph cooked through the app's
/// runtime writes the **same bytes** as `mold run` on the same recipe. Both go
/// through `mold-session`; this proves nothing on the app's side changes a result.
#[test]
fn the_app_runtime_writes_the_same_bytes_as_mold_run() {
    let tmp = Scratch::new("parity");
    let recipe = fixture_recipe_in(&tmp.0);
    let workers = workers_dir();

    // `mold run`, in process.
    let cli_out = tmp.0.join("cli-out");
    let cli_run = tmp.0.join("cli-run");
    let args = [
        "mold".as_ref(),
        "run".as_ref(),
        recipe.as_os_str(),
        "--run-dir".as_ref(),
        cli_run.as_os_str(),
        "--out-dir".as_ref(),
        cli_out.as_os_str(),
        "--workers".as_ref(),
        workers.as_os_str(),
        "-q".as_ref(),
    ];
    let cmd = mold_cli::parse(args).expect("a valid command line");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = mold_cli::run(&cmd, &mut out, &mut err);
    assert_eq!(
        exit,
        mold_cli::Exit::Ok,
        "mold run failed:\n{}",
        String::from_utf8_lossy(&err)
    );

    // The app: open the document, prepare as the app does, cook on the thread.
    let cooked = cook_fixture(&tmp.0);
    assert!(cooked.observed > 0, "the badges were fed");
    let summary = Summary::of(&cooked.items);
    assert!(summary.is_ok(), "{summary}");
    assert_eq!(
        summary.cooked, summary.total,
        "a fresh run directory cooks everything"
    );

    let app_out = tmp.0.join("app-out");
    let nodes = mold_cli::terminal_nodes(&cooked.graph);
    let written = mold_cli::write_outputs(
        &app_out,
        &cooked.graph,
        &cooked.registry,
        &cooked.items,
        &nodes,
    )
    .expect("written");
    assert!(!written.is_empty());
    for w in &written {
        let name = w.path.file_name().expect("a file name");
        assert_eq!(
            std::fs::read(&w.path).expect("the app's artefact"),
            std::fs::read(cli_out.join(name)).expect("mold run wrote it too"),
            "{} differs between the app and `mold run`",
            name.to_string_lossy()
        );
    }
}

#[test]
fn a_cancelled_cook_ends_and_says_so() {
    let tmp = Scratch::new("cancel");
    let recipe = fixture_recipe_in(&tmp.0);
    let host = Host::discover(Some(&workers_dir())).expect("manifests");
    let (_, opened) = crate::document::Document::open(&recipe, &host.registry()).expect("opened");
    let mut opts = run_options(Some(&recipe), false);
    opts.run_dir = Some(tmp.0.join("run"));
    let run = mold_session::prepare(&host, &opened.graph, &opts, &mut |_| {}).expect("prepared");
    let mut cook = Cook::start(run);
    cook.cancel();
    assert!(cook.is_cancelled());
    let events = cook.take_events().expect("events");
    let done = events
        .iter()
        .find_map(|e| match e {
            CookEvent::Done { result, .. } => Some(result),
            CookEvent::Item(_) => None,
        })
        .expect("Done arrives after a cancel too");
    let items = done.expect("a cancelled cook still returns its items");
    let summary = Summary::of(&items);
    assert!(
        items.cancelled || summary.cancelled > 0 || summary.is_ok(),
        "either cancelled, or it had already finished: {summary}"
    );
}

#[test]
fn the_summary_counts_and_names_the_first_failure() {
    let s = Summary {
        total: 4,
        cooked: 2,
        cached: 1,
        failed: 1,
        first_error: Some("cofold#0: worker exited 3".into()),
        ..Summary::default()
    };
    assert!(!s.is_ok());
    assert_eq!(
        s.to_string(),
        "4 items: 2 cooked, 1 cached, 1 failed — cofold#0: worker exited 3"
    );
    let ok = Summary {
        total: 1,
        cached: 1,
        ..Summary::default()
    };
    assert_eq!(ok.to_string(), "1 item: 0 cooked, 1 cached");
}

/// The shipped workers (the RDKit one among them), with environments under `root`.
fn shipped_workers(root: &Path) -> Workers {
    Workers::load_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../workers"))
        .unwrap()
        .with_env_root(root.to_path_buf())
}

fn rdkit_missing() -> Vec<(NodeId, String)> {
    vec![
        (NodeId::new("to3d"), "rdkit".into()),
        (NodeId::new("prep"), "rdkit".into()),
    ]
}

/// ADR-0015 §4: before the first install, one question names the sources and the size,
/// which nodes need it, where it goes, and the command that does the same.
#[test]
fn the_install_question_names_the_sources_the_size_and_the_nodes() {
    let dir = Scratch::new("install-question");
    let workers = shipped_workers(&dir.0);
    let pending = pending_installs(&workers, &rdkit_missing()).unwrap();
    assert_eq!(pending.len(), 1, "one install per worker");
    assert_eq!(pending[0].nodes.len(), 2);
    let (headline, detail) = install_question(&pending);
    assert_eq!(headline, "Install the Python environment for `rdkit`?");
    for want in [
        "`to3d`, `prep`",
        " MB in 3 packages",
        "pypi.org",
        "no structure or sequence data is sent",
        "Nothing has been downloaded yet",
        "mold workers sync rdkit",
    ] {
        assert!(detail.contains(want), "{detail:?} should mention {want:?}");
    }
    assert!(
        detail.contains(&pending[0].install.dir.display().to_string()),
        "{detail}"
    );
    assert!(!dir.0.join("rdkit").exists() && std::fs::read_dir(&dir.0).unwrap().next().is_none());
}

#[test]
fn an_environment_installed_meanwhile_is_not_asked_about() {
    let dir = Scratch::new("install-meanwhile");
    let workers = shipped_workers(&dir.0);
    let env = workers.env_dir(workers.get("rdkit").unwrap()).unwrap();
    std::fs::create_dir_all(&env).unwrap();
    std::fs::write(env.join(mold_jobs::ENV_MARKER_FILE), "").unwrap();
    assert!(
        pending_installs(&workers, &rdkit_missing())
            .unwrap()
            .is_empty()
    );

    let e =
        pending_installs(&workers, &[(NodeId::new("cofold"), "mock-cofold".into())]).unwrap_err();
    assert!(e.message.contains("does not use a uv environment"), "{e}");
}

/// The thread's events end in `Done`, naming the worker; a failed install leaves no
/// environment behind. (A real install and a cancelled one are `mold-session`'s tests.)
#[test]
fn an_install_that_cannot_start_uv_says_so_and_leaves_nothing() {
    let dir = Scratch::new("install-no-uv");
    let workers = shipped_workers(&dir.0.join("envs"));
    let pending = pending_installs(&workers, &rdkit_missing()).unwrap();
    let env = pending[0].install.dir.clone();
    let mut install = EnvInstall::start(
        pending.into_iter().map(|p| p.install).collect(),
        dir.0.join("no-uv-here.exe"),
    );
    let events = install.take_events().unwrap();
    let last = events.iter().last().unwrap();
    let InstallEvent::Done(Err(e)) = last else {
        panic!("{last:?}");
    };
    assert!(e.starts_with("installing `rdkit`: cannot start"), "{e}");
    assert!(!install.is_cancelled());
    assert!(!env.exists());
}

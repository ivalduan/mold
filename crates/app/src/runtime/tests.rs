use std::path::{Path, PathBuf};

use super::*;
use mold_graph::NodeId;
use mold_session::Host;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mold-app-rt-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `crates/cli`'s fixture recipe (receptor + ligand → mock co-fold → gate), copied
/// into `dir` with its two fixture paths made absolute, so it runs from anywhere.
fn fixture_recipe_in(dir: &Path) -> PathBuf {
    let text =
        std::fs::read_to_string(repo().join("crates/cli/tests/fixtures/egfr_mock_cofold.toml"))
            .expect("the CLI's fixture recipe");
    let text = text.replace(
        "\"fixtures/",
        &format!("\"{}/", slashes(&repo().join("fixtures"))),
    );
    let path = dir.join("egfr_mock_cofold.toml");
    std::fs::write(&path, text).expect("written");
    path
}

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
    let workers = repo().join("workers");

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
    let host = Host::discover(Some(&workers)).expect("the shipped manifests");
    let registry = host.registry();
    let (_, opened) = crate::document::Document::open(&recipe, &registry).expect("opened");
    let mut opts = run_options(Some(&recipe), false);
    opts.run_dir = Some(tmp.0.join("app-run"));
    let mut notices = Vec::new();
    let run = mold_session::prepare(&host, &opened.graph, &opts, &mut |n| notices.push(n))
        .expect("prepared");
    assert_eq!(
        notices,
        [],
        "nothing leaves this machine, nothing to warn about"
    );
    let (graph, run_registry) = (run.graph.clone(), run.registry.clone());
    let mut cook = Cook::start(run);
    let events = cook.take_events().expect("events");
    let mut observed = 0;
    let items = loop {
        match events.recv().expect("the cook ends with Done") {
            CookEvent::Item(_) => observed += 1,
            CookEvent::Done { result, warnings } => {
                assert_eq!(warnings, Vec::<String>::new());
                break result.expect("cooked");
            }
        }
    };
    assert!(observed > 0, "the badges were fed");
    let summary = Summary::of(&items);
    assert!(summary.is_ok(), "{summary}");
    assert_eq!(
        summary.cooked, summary.total,
        "a fresh run directory cooks everything"
    );

    let app_out = tmp.0.join("app-out");
    let nodes = mold_cli::terminal_nodes(&graph);
    let written =
        mold_cli::write_outputs(&app_out, &graph, &run_registry, &items, &nodes).expect("written");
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
    let host = Host::discover(Some(&repo().join("workers"))).expect("manifests");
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

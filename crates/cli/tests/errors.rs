//! What `mold` does when something is wrong: one exit code per class of problem, and
//! a message that says which. A script must be able to tell "this recipe is wrong"
//! (3) from "this machine is wrong" (4) from "an item failed" (1).

mod common;

use std::path::Path;

/// A recipe in `dir` built from `text`, named `<name>.toml`.
fn recipe(dir: &Path, name: &str, text: &str) -> std::path::PathBuf {
    let path = dir.join(format!("{name}.toml"));
    std::fs::write(&path, text).expect("a writable temp directory");
    path
}

/// `mold run <recipe>` with the run directory inside `dir`.
fn run(dir: &Path, path: &Path) -> common::Run {
    common::mold(
        dir,
        [
            "run".as_ref(),
            path.as_os_str(),
            "--run-dir".as_ref(),
            dir.join("run").as_os_str(),
        ],
    )
}

#[test]
fn an_invalid_recipe_exits_3_with_its_line_and_column() {
    let tmp = common::TempDir::new("invalid");
    for (name, text, want) in [
        (
            "syntax",
            "[recipe]\nformat = 1\n[node.a\n",
            vec!["3:", "invalid"],
        ),
        (
            "no-kind",
            "[recipe]\nformat = 1\n\n[node.a]\nlabel = \"x\"\n",
            vec!["4:7", "kind"],
        ),
        (
            "unknown-kind",
            "[recipe]\nformat = 1\n\n[node.a]\nkind = \"fold_it_please\"\n",
            vec!["5:8", "fold_it_please"],
        ),
        (
            "unknown-param",
            "[recipe]\nformat = 1\n\n[node.a]\nkind = \"load_structure\"\n\n\
             [node.a.params]\nsamples = 3\n",
            vec!["8:1", "samples"],
        ),
        (
            "dangling",
            "[recipe]\nformat = 1\n\n[node.a]\nkind = \"pose_gate\"\n\
             inputs = { poses = \"nowhere.poses\" }\n",
            vec!["6:", "nowhere"],
        ),
        (
            "bad-format",
            "[recipe]\nformat = 99\n",
            vec!["2:10", "format"],
        ),
    ] {
        let path = recipe(tmp.path(), name, text);
        let r = run(tmp.path(), &path);
        r.expect(3);
        assert!(
            r.stderr.contains(&format!("{name}.toml:")),
            "{name}: the message names the file: {r:#?}"
        );
        for w in want {
            r.says(w);
        }
        assert!(r.stdout.is_empty(), "{name}: nothing on stdout: {r:#?}");
    }
}

/// An unbound input is legal in a saved recipe (the app saves half-wired graphs) but
/// not cookable, so it is still the recipe that is wrong.
#[test]
fn a_recipe_with_an_unconnected_input_exits_3_and_names_the_port() {
    let tmp = common::TempDir::new("unbound");
    let path = recipe(
        tmp.path(),
        "unbound",
        "[recipe]\nformat = 1\n\n[node.gate]\nkind = \"pose_gate\"\n",
    );
    run(tmp.path(), &path)
        .expect(3)
        .says("`gate.poses` is not connected");
    // `check` says the same without cooking.
    common::mold(tmp.path(), ["check".as_ref(), path.as_os_str()])
        .expect(3)
        .says("`gate.poses` is not connected");
}

#[test]
fn an_unknown_executor_key_exits_4_and_says_where_to_define_it() {
    let tmp = common::TempDir::new("executor");
    let path = recipe(
        tmp.path(),
        "gpu-box",
        "[recipe]\nformat = 1\nexecutor = \"gpu-box\"\n\n\
         [node.a]\nkind = \"load_structure\"\n",
    );
    let r = run(tmp.path(), &path);
    r.expect(4)
        .says("unknown executor `gpu-box`")
        .says("the graph default")
        .says("`local` (built in)")
        .says("[executor.gpu-box]");
    assert!(
        !tmp.path().join("run").exists(),
        "nothing ran: the run directory was never opened: {r:#?}"
    );

    // The same with a per-node override, named as such.
    let node = recipe(
        tmp.path(),
        "node-override",
        "[recipe]\nformat = 1\n\n[node.a]\nkind = \"load_structure\"\n\
         executor = \"gpu-box\"\n",
    );
    run(tmp.path(), &node).expect(4).says("node `a`");
}

#[test]
fn a_failed_item_exits_1_names_the_item_and_cancels_what_depended_on_it() {
    let tmp = common::TempDir::new("failure");
    let text = std::fs::read_to_string(common::fixture_recipe()).unwrap();
    // A receptor path that is not there: `load_structure` fails, and the two nodes
    // downstream of it are cancelled.
    let text = text.replace(
        "\"fixtures/egfr/receptor.cif\"",
        &format!("\"{}/no-such-receptor.cif\"", common::slashes(tmp.path())),
    );
    let text = text.replace(
        "\"fixtures/egfr/reference_ligand.sdf\"",
        &format!(
            "\"{}/fixtures/egfr/reference_ligand.sdf\"",
            common::slashes(&common::repo())
        ),
    );
    let path = recipe(tmp.path(), "missing-receptor", &text);

    let r = run(tmp.path(), &path);
    r.expect(1)
        .says("receptor[0] failed")
        .says("no-such-receptor.cif")
        .says("cofold[0.0] was cancelled")
        .says("did not finish");
    assert!(
        r.stdout.contains("failed: 3 of 4 items"),
        "the summary counts them: {r:#?}"
    );
    assert_eq!(
        common::worker_runs(&tmp.path().join("run/runs")),
        0,
        "the worker never ran: {r:#?}"
    );
}

#[test]
fn a_missing_recipe_file_exits_5() {
    let tmp = common::TempDir::new("missing");
    let r = run(tmp.path(), &tmp.path().join("nope.toml"));
    r.expect(5).says("cannot read").says("nope.toml");
}

#[test]
fn an_unknown_target_is_a_usage_error() {
    let tmp = common::TempDir::new("target");
    let path = recipe(
        tmp.path(),
        "one-node",
        "[recipe]\nformat = 1\n\n[node.a]\nkind = \"load_structure\"\n",
    );
    common::mold(
        tmp.path(),
        [
            "run".as_ref(),
            path.as_os_str(),
            "--targets".as_ref(),
            "b".as_ref(),
        ],
    )
    .expect(2)
    .says("--targets `b`: no such node")
    .says("`a`");
}

#[test]
fn help_version_and_a_bad_command_line_behave_like_a_unix_tool() {
    let tmp = common::TempDir::new("help");
    let help = common::mold(tmp.path(), ["--help"]);
    help.expect(0);
    assert!(help.stderr.is_empty(), "help goes to stdout: {help:#?}");
    for want in ["run", "check", "headless"] {
        assert!(
            help.stdout.contains(want),
            "`mold --help` should mention {want:?}: {help:#?}"
        );
    }
    common::mold(tmp.path(), ["run", "--help"])
        .expect(0)
        .says("EXIT CODES")
        .says("--run-dir");
    common::mold(tmp.path(), ["--version"])
        .expect(0)
        .says("mold");
    // No arguments: usage, on stderr, exit 2.
    let bare = common::mold(tmp.path(), Vec::<&str>::new());
    bare.expect(2);
    assert!(bare.stdout.is_empty(), "{bare:#?}");
    common::mold(tmp.path(), ["run", "r.toml", "--nope"]).expect(2);
    common::mold(tmp.path(), ["sprint"]).expect(2);
}

#[test]
fn check_validates_a_recipe_without_cooking_it() {
    let tmp = common::TempDir::new("check");
    let path = common::recipe_in(tmp.path());
    let r = common::mold(tmp.path(), ["check".as_ref(), path.as_os_str()]);
    r.expect(0)
        .says("executor `local`")
        .says("this machine")
        .says("4 nodes, 1 terminal");
    assert_eq!(
        common::worker_runs(tmp.path()),
        0,
        "check cooks nothing: {r:#?}"
    );
    assert!(
        !tmp.path().join(".mold-cache").exists(),
        "and opens no run directory: {r:#?}"
    );
}

/// With no `--workers` and no `$MOLD_WORKERS`, the binary finds the repository's
/// `workers/` directory above its own location (a development build).
#[test]
fn the_workers_directory_is_found_beside_the_executable() {
    let tmp = common::TempDir::new("workers");
    let path = common::recipe_in(tmp.path());
    let r = common::mold_env(
        tmp.path(),
        ["check".as_ref(), path.as_os_str()],
        &[(mold_cli::WORKERS_VAR, "".as_ref())],
    );
    r.expect(0);
    assert!(
        !r.stderr.contains("mock-cofold"),
        "the worker was found, so nothing is warned about: {r:#?}"
    );
}

/// A recipe naming a worker this machine does not define is a warning before the
/// cook, and the item's own failure after it.
#[test]
fn an_unknown_worker_is_warned_about_up_front() {
    let tmp = common::TempDir::new("worker");
    let text = std::fs::read_to_string(common::fixture_recipe()).unwrap();
    let path = recipe(
        tmp.path(),
        "unknown-worker",
        &text.replace("worker = \"mock-cofold\"", "worker = \"boltz-9000\""),
    );
    common::mold(tmp.path(), ["check".as_ref(), path.as_os_str()])
        .expect(0)
        .says("node `cofold` asks for worker `boltz-9000`")
        .says("mock-cofold");
}

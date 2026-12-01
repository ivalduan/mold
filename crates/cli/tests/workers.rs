//! `mold workers` and the `uv` environments behind it (ADR-0015): what is listed, what
//! `sync` refuses before it downloads anything, and `check`/`run` refusing a recipe
//! whose worker is not installed. No test here runs uv: installing for real is
//! `mold_session::envs`'s test, where uv and a cached Python exist.

mod common;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use mold_session::envs::{ENVS_VAR, UV_VAR};

/// A workers directory with the shipped `mock-cofold` manifest and a `uv` worker
/// `pychem`, and the environment root next to it. Returns (workers dir, env dir of
/// `pychem`).
fn setup(root: &Path) -> (PathBuf, PathBuf) {
    let workers = root.join("workers");
    let mock = workers.join("mock-cofold");
    std::fs::create_dir_all(&mock).unwrap();
    std::fs::copy(
        common::repo().join("workers/mock-cofold/manifest.toml"),
        mock.join("manifest.toml"),
    )
    .unwrap();
    let py = workers.join("pychem");
    std::fs::create_dir_all(&py).unwrap();
    std::fs::write(
        py.join("manifest.toml"),
        "name = \"pychem\"\nexecutable = \"python -m x\"\nenvironment = \"uv\"\n\
         needs_gpu = false\nmodel = \"rdkit\"\n",
    )
    .unwrap();
    std::fs::write(py.join("pyproject.toml"), "[project]\n").unwrap();
    std::fs::write(py.join("uv.lock"), "version = 1\n").unwrap();
    let env = root
        .join("envs")
        .join(mold_jobs::env_dir_name(&mold_jobs::lock_hash(
            b"version = 1\n",
        )));
    (workers, env)
}

/// `mold <args>` against `setup`'s workers and environment root, with `uv` pointed
/// at a path that does not exist: anything that reaches uv says so.
fn mold(root: &Path, workers: &Path, args: &[&OsStr]) -> common::Run {
    let envs = root.join("envs");
    let no_uv = root.join("no-uv-here");
    common::mold_env(
        root,
        args,
        &[
            (mold_cli::WORKERS_VAR, workers.as_os_str()),
            (ENVS_VAR, envs.as_os_str()),
            (UV_VAR, no_uv.as_os_str()),
        ],
    )
}

fn os(s: &str) -> &OsStr {
    OsStr::new(s)
}

#[test]
fn list_shows_each_environment_and_whether_it_is_installed() {
    let tmp = common::TempDir::new("workers-list");
    let (workers, env) = setup(tmp.path());
    let r = mold(tmp.path(), &workers, &[os("workers"), os("list")]);
    r.expect(0).says("mock-cofold: environment \"none\"").says(
        "pychem: uv environment, installed by Mold: not installed (`mold workers sync pychem`)",
    );

    std::fs::create_dir_all(&env).unwrap();
    std::fs::write(env.join(mold_jobs::ENV_MARKER_FILE), "").unwrap();
    mold(tmp.path(), &workers, &[os("workers"), os("list")])
        .expect(0)
        .says("pychem: uv environment, installed by Mold: installed at");
    // Installed: `sync` has nothing to do and never looks for uv.
    mold(tmp.path(), &workers, &[os("workers"), os("sync")])
        .expect(0)
        .says("nothing to install");
}

#[test]
fn sync_refuses_before_downloading_anything() {
    let tmp = common::TempDir::new("workers-sync");
    let (workers, env) = setup(tmp.path());
    let sync = |names: &[&str]| {
        let mut args = vec![os("workers"), os("sync")];
        args.extend(names.iter().map(|n| os(n)));
        mold(tmp.path(), &workers, &args)
    };
    sync(&["mock-cofold"])
        .expect(2)
        .says("does not use a uv environment");
    sync(&["nope"])
        .expect(4)
        .says("worker `nope` is not defined")
        .says("mock-cofold, pychem");
    // A bad name among good ones: nothing is attempted.
    sync(&["pychem", "nope"]).expect(4);
    // No uv: a machine problem, named, and the environment is untouched.
    sync(&["pychem"])
        .expect(4)
        .says(UV_VAR)
        .says("is not a file");
    sync(&[]).expect(4).says(UV_VAR);
    assert!(!env.exists());
}

/// ADR-0015 §4: `check` reports it and `run` refuses it, both exit 4 like any other
/// machine problem, both naming the command that installs it; `run` touches nothing.
#[test]
fn check_and_run_refuse_a_recipe_whose_environment_is_missing() {
    let tmp = common::TempDir::new("workers-run");
    let (workers, _) = setup(tmp.path());
    let path = common::recipe_in(tmp.path());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("worker = \"mock-cofold\""), "{text}");
    std::fs::write(
        &path,
        text.replace("worker = \"mock-cofold\"", "worker = \"pychem\""),
    )
    .unwrap();

    mold(tmp.path(), &workers, &[os("check"), path.as_os_str()])
        .expect(4)
        .says("(worker `pychem`)")
        .says("mold workers sync pychem");
    let run_dir = tmp.path().join("run");
    mold(
        tmp.path(),
        &workers,
        &[
            os("run"),
            path.as_os_str(),
            os("--run-dir"),
            run_dir.as_os_str(),
        ],
    )
    .expect(4)
    .says("mold workers sync pychem")
    .says("Nothing was run");
    assert!(!run_dir.exists(), "refused before the run directory");
}

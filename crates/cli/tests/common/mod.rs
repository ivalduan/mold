//! Test-only helpers: the repository, temporary directories, a run of the `mold`
//! binary with a controlled environment, and the fixture recipe with absolute paths.
//!
//! The environment is **established, never inherited**: every run gets a private home
//! directory (so this machine's `~/.mold/executors.toml` cannot change what the test
//! does), no site profile file, and the repository's `workers/` directory.

#![allow(dead_code)]

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use mold_jobs::Workers;

pub fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The committed recipe the CLI acceptance tests replay.
pub fn fixture_recipe() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/egfr_mock_cofold.toml")
}

/// A path with forward slashes: safe inside a TOML basic string on Windows too.
pub fn slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The fixture recipe in `dir`, with its two relative fixture paths made absolute so
/// the replay does not depend on the working directory.
pub fn recipe_in(dir: &Path) -> PathBuf {
    let text = std::fs::read_to_string(fixture_recipe()).expect("the fixture recipe");
    assert_eq!(
        text.matches("\"fixtures/").count(),
        2,
        "the fixture's two relative paths"
    );
    let text = text.replace(
        "\"fixtures/",
        &format!("\"{}/", slashes(&repo().join("fixtures"))),
    );
    let path = dir.join("egfr_mock_cofold.toml");
    std::fs::write(&path, text).expect("a writable temp directory");
    path
}

/// The shipped worker manifests, with every ancestor of this test binary on the
/// search path, so the freshly built `mock-cofold` is found (as
/// `crates/nodes/tests/common` does it). `cargo test --workspace` builds it; on its
/// own, run `cargo build -p mold-mock-cofold` first.
pub fn workers() -> Arc<Workers> {
    let exe = std::env::current_exe().expect("the test binary's path");
    Arc::new(
        Workers::load_dir(&repo().join("workers"))
            .expect("the shipped manifests")
            .with_search_path(exe.ancestors().map(Path::to_path_buf).collect::<Vec<_>>()),
    )
}

/// What one run of the binary produced.
#[derive(Debug)]
pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    #[track_caller]
    pub fn expect(&self, code: i32) -> &Self {
        assert_eq!(
            self.code, code,
            "exit code\n--- stdout ---\n{}\n--- stderr ---\n{}",
            self.stdout, self.stderr
        );
        self
    }

    #[track_caller]
    pub fn says(&self, needle: &str) -> &Self {
        assert!(
            self.stdout.contains(needle) || self.stderr.contains(needle),
            "no {needle:?} in\n--- stdout ---\n{}\n--- stderr ---\n{}",
            self.stdout,
            self.stderr
        );
        self
    }
}

/// Run `mold` with `args`, a private home directory and the repository's workers.
pub fn mold<I, S>(home: &Path, args: I) -> Run
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    mold_env(home, args, &[])
}

/// [`mold`], plus extra environment variables (an empty value removes one).
pub fn mold_env<I, S>(home: &Path, args: I, env: &[(&str, &OsStr)]) -> Run
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mold"));
    cmd.args(args)
        // No user or site profiles: the built-in `local` is all these tests assume.
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove(mold_jobs::SITE_FILE_VAR)
        .env(mold_cli::WORKERS_VAR, repo().join("workers"));
    for (k, v) in env {
        if v.is_empty() {
            cmd.env_remove(k);
        } else {
            cmd.env(k, v);
        }
    }
    let out = cmd.output().expect("the `mold` binary runs");
    Run {
        code: out.status.code().expect("an exit code, not a signal"),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// How many worker runs happened under `run_root`: one `job.json` per attempt.
pub fn worker_runs(run_root: &Path) -> usize {
    fn walk(dir: &Path, found: &mut usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, found);
            } else if p.file_name().is_some_and(|n| n == mold_jobs::SPEC_FILE) {
                *found += 1;
            }
        }
    }
    let mut found = 0;
    walk(run_root, &mut found);
    found
}

/// The files in `dir`, by name, sorted.
pub fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// A unique directory under the system temp dir, removed on drop.
#[derive(Debug)]
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock")
            .as_nanos();
        let p =
            std::env::temp_dir().join(format!("mold-cli-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&p).expect("a temp directory");
        Self(p)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// A fresh subdirectory, created.
    pub fn sub(&self, name: &str) -> PathBuf {
        let p = self.0.join(name);
        std::fs::create_dir_all(&p).expect("a temp subdirectory");
        p
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // On Windows a just-emptied run directory can stay "in use" for a moment after
        // its processes are gone (antivirus, indexer); retry briefly.
        for _ in 0..40 {
            if std::fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

//! `uv` worker environments (ADR-0015): where they live on this machine, finding
//! `uv`, and installing one. Shared by `mold workers sync` and the app, so both
//! install the same way.
//!
//! An install is `uv sync --frozen --no-dev --managed-python --project <worker dir>`
//! with `UV_PROJECT_ENVIRONMENT=<env root>/<16 hex of the lock hash>`, built **in place**, then
//! [`ENV_MARKER_FILE`] written last (docs/worker-protocol.md, "`uv` environments").
//! It downloads a Python and the locked packages from wherever uv is configured to
//! (pypi.org and GitHub by default, a mirror through uv's own `UV_INDEX_URL`); it
//! sends no structure or sequence data. Asking first is the caller's job: running
//! `mold workers sync` is that consent on the command line, and the app asks.

use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use mold_jobs::uv_lock::{self, Download, WheelPlatform};
use mold_jobs::{ENV_MARKER_FILE, Environment, Manifest, UV_LOCK_FILE, Workers};

use crate::{Error, ErrorKind};

/// Environment variable overriding where `uv` worker environments live.
pub const ENVS_VAR: &str = "MOLD_ENVS";

/// Environment variable naming the `uv` program to install with.
pub const UV_VAR: &str = "MOLD_UV";

/// What an install downloads and what it does not send, in one line for the person
/// asked to allow it.
pub const WHAT_IT_DOWNLOADS: &str = "downloads a Python and the worker's locked packages \
     (from pypi.org and github.com, or the index uv is configured with); \
     no structure or sequence data is sent";

/// Where `uv` worker environments live: `$MOLD_ENVS`, else
/// [`mold_jobs::default_env_root`].
pub fn env_root() -> Option<PathBuf> {
    std::env::var_os(ENVS_VAR)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(mold_jobs::default_env_root)
}

/// The `uv` to install with: `$MOLD_UV`, else `uv` beside this executable (where a
/// Mold release ships it), else `uv` on `PATH`.
pub fn find_uv() -> Result<PathBuf, Error> {
    let name = if cfg!(windows) { "uv.exe" } else { "uv" };
    if let Some(p) = std::env::var_os(UV_VAR).filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        return if p.is_file() {
            Ok(p)
        } else {
            Err(Error::new(
                ErrorKind::Config,
                format!("${UV_VAR} names {}, which is not a file", p.display()),
            ))
        };
    }
    let beside = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join(name)));
    let on_path = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join(name))
        .collect::<Vec<_>>();
    beside
        .into_iter()
        .chain(on_path)
        .find(|p| p.is_file())
        .ok_or_else(|| {
            Error::new(
                ErrorKind::Config,
                format!(
                    "`uv` was not found (looked at ${UV_VAR}, beside this executable and on PATH); \
                     install it from https://docs.astral.sh/uv/ or set ${UV_VAR}"
                ),
            )
        })
}

/// A checked install of one worker's environment, not yet run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    pub worker: String,
    /// The worker's directory: its `pyproject.toml` and `uv.lock`.
    pub project: PathBuf,
    /// Where the environment goes.
    pub dir: PathBuf,
    /// The lock hash naming it.
    pub lock: String,
}

/// What [`plan`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Already installed: nothing to do.
    Installed(PathBuf),
    /// Needs installing.
    Install(Install),
}

/// Check that `name` is a `uv` worker this machine can install, and whether it is
/// already installed. Nothing is written.
pub fn plan(workers: &Workers, name: &str) -> Result<Plan, Error> {
    let m = workers.get(name).ok_or_else(|| {
        let known: Vec<&str> = workers.names().collect();
        Error::new(
            ErrorKind::Config,
            format!(
                "worker `{name}` is not defined on this machine ({})",
                if known.is_empty() {
                    "no manifests found; see --workers".to_string()
                } else {
                    known.join(", ")
                }
            ),
        )
    })?;
    let Environment::Uv { lock } = &m.environment else {
        return Err(Error::new(
            ErrorKind::Usage,
            format!(
                "worker `{name}` does not use a uv environment ({}); Mold does not install it",
                describe(m)
            ),
        ));
    };
    let dir = workers.env_dir(m).ok_or_else(|| {
        Error::new(
            ErrorKind::Config,
            format!("no directory for worker environments on this machine; set ${ENVS_VAR}"),
        )
    })?;
    Ok(if dir.join(ENV_MARKER_FILE).is_file() {
        Plan::Installed(dir)
    } else {
        Plan::Install(Install {
            worker: name.to_string(),
            project: m.dir.clone(),
            dir,
            lock: lock.clone(),
        })
    })
}

/// A worker's environment kind, as a person reads it.
pub fn describe(m: &Manifest) -> String {
    match &m.environment {
        Environment::None => "environment \"none\"".into(),
        Environment::Conda(env) => format!("conda environment `{env}`, declared"),
        Environment::Uv { .. } => "uv environment, installed by Mold".into(),
    }
}

impl Install {
    /// What this install would download here, from the worker's `uv.lock`: an
    /// estimate for the question asked before it ([`uv_lock::download`]). uv's cache
    /// can make it smaller; the Python interpreter is not counted.
    pub fn download(&self) -> Result<Download, String> {
        let path = self.project.join(UV_LOCK_FILE);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        uv_lock::download(&text, WheelPlatform::current())
    }

    /// The `uv` command line this install runs.
    pub fn command(&self, uv: &Path, offline: bool) -> Command {
        let mut c = Command::new(uv);
        c.args([
            "sync",
            "--frozen",
            "--no-dev",
            "--managed-python",
            "--no-progress",
        ]);
        if offline {
            c.arg("--offline");
        }
        c.arg("--project")
            .arg(&self.project)
            .env("UV_PROJECT_ENVIRONMENT", &self.dir)
            // uv reads these to find a project's environment; a caller's own must not
            // redirect this one.
            .env_remove("VIRTUAL_ENV");
        c
    }

    /// Install with `uv` (see [`Install::run_with`]); `log` gets uv's output line by
    /// line. Blocks until uv exits.
    pub fn run(&self, uv: &Path, offline: bool, log: &mut dyn FnMut(&str)) -> Result<(), String> {
        self.run_cancellable(uv, offline, log, &AtomicBool::new(false))
    }

    /// [`Install::run`], stopped when `cancel` is set: uv is killed, and the
    /// half-built environment removed as after any failure ([`CANCELLED`]). Checked
    /// every few tens of milliseconds, so an app can offer a Cancel button.
    pub fn run_cancellable(
        &self,
        uv: &Path,
        offline: bool,
        log: &mut dyn FnMut(&str),
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let cmd = self.command(uv, offline);
        self.run_with(log, |log| run_command(cmd, log, cancel))
    }

    /// The install around `sync`, which builds the environment in [`Install::dir`]:
    /// one install of a directory at a time (a `<dir>.installing` file, created
    /// exclusively and removed afterwards), whatever an interrupted install left wiped
    /// first, the marker written only after `sync` succeeds, and a failed attempt
    /// removed, so a directory either is a whole environment or does not exist.
    pub fn run_with(
        &self,
        log: &mut dyn FnMut(&str),
        sync: impl FnOnce(&mut dyn FnMut(&str)) -> Result<(), String>,
    ) -> Result<(), String> {
        let parent = self.dir.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        let guard = Guard::take(&self.dir)?;
        if self.dir.exists() {
            std::fs::remove_dir_all(&self.dir).map_err(|e| {
                format!(
                    "cannot remove the interrupted install at {}: {e}",
                    self.dir.display()
                )
            })?;
        }
        let r = sync(log).and_then(|()| {
            std::fs::write(
                self.dir.join(ENV_MARKER_FILE),
                format!(
                    "# Written by Mold after `uv sync` succeeded (ADR-0015).\nworker = \"{}\"\nlock = \"{}\"\n",
                    self.worker, self.lock
                ),
            )
            .map_err(|e| format!("cannot write {ENV_MARKER_FILE}: {e}"))
        });
        if r.is_err() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
        drop(guard);
        r
    }
}

/// The error of an install stopped through its cancel flag.
pub const CANCELLED: &str = "the install was cancelled";

/// Run `cmd`, passing its stderr to `log` line by line, until it exits or `cancel` is
/// set (then it is killed). Its last lines are in the error when it fails.
fn run_command(
    mut cmd: Command,
    log: &mut dyn FnMut(&str),
    cancel: &AtomicBool,
) -> Result<(), String> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {program}: {e}"))?;
    // Lines arrive on their own thread so this one can watch `cancel` between them.
    let (tx, rx) = mpsc::channel::<String>();
    let reader = child.stderr.take().map(|stderr| {
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        })
    });
    let mut tail: Vec<String> = Vec::new();
    let status = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                log(&line);
                tail.push(line);
                if tail.len() > 20 {
                    tail.remove(0);
                }
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {}
            // stderr closed: the process is exiting, or closed it early. Nothing more
            // to read, so wait here instead of spinning on the closed channel.
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(Duration::from_millis(50)),
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            // The reader is not joined: a process uv started can still hold the pipe,
            // and the thread ends by itself when that closes.
            drop(reader);
            return Err(CANCELLED.into());
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
    };
    // What uv wrote just before exiting, without waiting on a pipe that a process it
    // started may still hold open.
    drop(reader);
    while let Ok(line) = rx.recv_timeout(Duration::from_millis(200)) {
        log(&line);
        tail.push(line);
    }
    if tail.len() > 20 {
        tail.drain(..tail.len() - 20);
    }
    if status.success() {
        Ok(())
    } else {
        Err(format!("`uv sync` {status}:\n{}", tail.join("\n")))
    }
}

/// `<dir>.installing`, held for one install.
struct Guard(PathBuf);

impl Guard {
    fn take(dir: &Path) -> Result<Self, String> {
        let mut name = OsString::from(dir.as_os_str());
        name.push(".installing");
        let path = PathBuf::from(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => Ok(Self(path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(format!(
                "another install of this environment is in progress ({}); if none is, remove that file",
                path.display()
            )),
            Err(e) => Err(format!("cannot create {}: {e}", path.display())),
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A workers directory with one `uv` worker (`chem`) and one plain one, and an
    /// environment root, under a temp dir removed on drop.
    struct Fixture {
        root: PathBuf,
        workers: Workers,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("mold-session-envs-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let w = root.join("workers");
            for (name, env) in [("chem", "uv"), ("plain", "none")] {
                let d = w.join(name);
                std::fs::create_dir_all(&d).unwrap();
                std::fs::write(
                    d.join(mold_jobs::MANIFEST_FILE),
                    format!(
                        "name = \"{name}\"\nexecutable = \"python -m x\"\nenvironment = \"{env}\"\n\
                         needs_gpu = false\nmodel = \"m\"\n"
                    ),
                )
                .unwrap();
                std::fs::write(d.join(mold_jobs::UV_PROJECT_FILE), "[project]\n").unwrap();
                std::fs::write(d.join(mold_jobs::UV_LOCK_FILE), "version = 1\n").unwrap();
            }
            let workers = Workers::load_dir(&w)
                .unwrap()
                .with_env_root(root.join("envs"));
            Self { root, workers }
        }

        fn install(&self) -> Install {
            match plan(&self.workers, "chem").unwrap() {
                Plan::Install(i) => i,
                Plan::Installed(d) => panic!("already installed at {}", d.display()),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn plan_names_what_cannot_be_installed() {
        let f = Fixture::new("plan");
        let e = plan(&f.workers, "nope").unwrap_err();
        assert_eq!(e.kind, ErrorKind::Config);
        assert!(e.message.contains("chem, plain"), "{e}");
        let e = plan(&f.workers, "plain").unwrap_err();
        assert_eq!(e.kind, ErrorKind::Usage);
        assert!(e.message.contains("does not use a uv environment"), "{e}");
        let i = f.install();
        assert_eq!(
            Some(i.dir.clone()),
            f.workers.env_dir(f.workers.get("chem").unwrap())
        );
        // No environment root: nowhere to install.
        let bare = Workers::load_dir(&f.root.join("workers")).unwrap();
        let e = plan(&bare, "chem").unwrap_err();
        assert!(e.message.contains(ENVS_VAR), "{e}");
    }

    #[test]
    fn the_command_is_a_frozen_managed_sync_into_the_named_directory() {
        let f = Fixture::new("cmd");
        let i = f.install();
        let c = i.command(Path::new("uv"), true);
        let args: Vec<_> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        for want in [
            "sync",
            "--frozen",
            "--no-dev",
            "--managed-python",
            "--offline",
            "--project",
        ] {
            assert!(args.iter().any(|a| a == want), "{args:?} lacks {want}");
        }
        let env: Vec<_> = c.get_envs().collect();
        assert!(env.contains(&(
            std::ffi::OsStr::new("UV_PROJECT_ENVIRONMENT"),
            Some(i.dir.as_os_str())
        )));
        assert!(env.contains(&(std::ffi::OsStr::new("VIRTUAL_ENV"), None)));
    }

    #[test]
    fn a_success_writes_the_marker_last_and_a_failure_leaves_nothing() {
        let f = Fixture::new("run");
        let i = f.install();
        let marker = i.dir.join(ENV_MARKER_FILE);

        // An interrupted install left a directory with no marker: wiped, then a
        // failure removes what it built.
        std::fs::create_dir_all(i.dir.join("stale")).unwrap();
        let r = i.run_with(&mut |_| {}, |log| {
            assert!(
                !i.dir.join("stale").exists(),
                "the leftover was wiped first"
            );
            std::fs::create_dir_all(&i.dir).unwrap();
            log("resolving");
            Err("no network".into())
        });
        assert_eq!(r, Err("no network".into()));
        assert!(!i.dir.exists(), "a failed install leaves no directory");
        assert!(!f.workers.missing_environments().is_empty());

        let mut lines = Vec::new();
        i.run_with(&mut |l| lines.push(l.trim().to_string()), |log| {
            std::fs::create_dir_all(&i.dir).unwrap();
            assert!(!marker.exists(), "the marker comes after sync");
            log("installed 1 package");
            Ok(())
        })
        .unwrap();
        assert_eq!(lines, ["installed 1 package"]);
        let text = std::fs::read_to_string(&marker).unwrap();
        assert!(text.contains(&i.lock), "{text}");
        assert!(f.workers.missing_environments().is_empty());
        assert_eq!(
            plan(&f.workers, "chem").unwrap(),
            Plan::Installed(i.dir.clone())
        );
    }

    /// A shell command line, for standing in for uv.
    fn shell(line: &str) -> Command {
        if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", line]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", line]);
            c
        }
    }

    /// The app's Cancel button: uv is killed within moments, and the half-built
    /// environment and the install guard are gone, as after any failure.
    #[test]
    fn a_cancelled_install_stops_uv_and_leaves_nothing() {
        let fx = Fixture::new("cancel");
        let i = fx.install();
        let cancel = AtomicBool::new(false);
        let started = std::time::Instant::now();
        let sleeper = if cfg!(windows) {
            "echo started 1>&2 & ping -n 30 127.0.0.1 >NUL"
        } else {
            "echo started >&2; sleep 30"
        };
        let mut lines = Vec::new();
        let r = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                cancel.store(true, Ordering::Relaxed);
            });
            i.run_with(&mut |l| lines.push(l.trim().to_string()), |log| {
                std::fs::create_dir_all(&i.dir).unwrap();
                run_command(shell(sleeper), log, &cancel)
            })
        });
        assert_eq!(r, Err(CANCELLED.to_string()));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(lines, ["started"]);
        assert!(!i.dir.exists());
        let mut guard = OsString::from(i.dir.as_os_str());
        guard.push(".installing");
        assert!(!PathBuf::from(guard).exists());
    }

    #[test]
    fn a_failing_uv_is_reported_with_its_last_lines() {
        let fx = Fixture::new("fails");
        let i = fx.install();
        let line = if cfg!(windows) {
            "echo resolving 1>&2 & echo no wheel for this platform 1>&2 & exit 3"
        } else {
            "echo resolving >&2; echo no wheel for this platform >&2; exit 3"
        };
        let mut lines = Vec::new();
        let e = i
            .run_with(&mut |l| lines.push(l.trim().to_string()), |log| {
                run_command(shell(line), log, &AtomicBool::new(false))
            })
            .unwrap_err();
        assert!(e.contains("no wheel for this platform"), "{e}");
        assert_eq!(lines, ["resolving", "no wheel for this platform"]);
        assert!(!i.dir.exists());
    }

    /// The shipped RDKit worker's estimate, as the app's question shows it.
    #[test]
    fn an_install_estimates_its_download_from_the_lock() {
        let workers =
            Workers::load_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../workers"))
                .unwrap()
                .with_env_root(std::env::temp_dir().join("mold-envs-estimate-never-created"));
        let Plan::Install(i) = plan(&workers, "rdkit").unwrap() else {
            panic!("not installed under a root that does not exist");
        };
        let d = i.download().unwrap();
        assert_eq!(d.packages, 3, "{d:?}");
        assert!(d.bytes > 20_000_000, "{d:?}");
    }

    #[test]
    fn two_installs_of_one_environment_do_not_overlap() {
        let f = Fixture::new("guard");
        let i = f.install();
        let r = i.run_with(&mut |_| {}, |_| {
            let again = i.run_with(&mut |_| {}, |_| Ok(()));
            assert!(
                again.as_ref().is_err_and(|e| e.contains("in progress")),
                "{again:?}"
            );
            Err("stop".into())
        });
        assert_eq!(r, Err("stop".into()));
        // The guard is gone with the first install.
        i.run_with(&mut |_| {}, |_| {
            std::fs::create_dir_all(&i.dir).map_err(|e| e.to_string())
        })
        .unwrap();
    }

    /// The real thing, where `uv` and a cached Python are available (this dev box;
    /// skipped elsewhere, so CI needs neither). A project with no dependencies, so
    /// `--offline` works from uv's cache.
    #[test]
    fn uv_installs_a_dependency_free_worker_offline_where_it_can() {
        let Ok(uv) = find_uv() else {
            eprintln!("skipped: no uv on this machine");
            return;
        };
        let f = Fixture::new("real");
        let project = f.root.join("workers").join("chem");
        std::fs::write(
            project.join(mold_jobs::UV_PROJECT_FILE),
            "[project]\nname = \"chem\"\nversion = \"0.1.0\"\nrequires-python = \">=3.10\"\ndependencies = []\n",
        )
        .unwrap();
        // The fixture's placeholder lock is not one uv can read; make a real one.
        std::fs::remove_file(project.join(mold_jobs::UV_LOCK_FILE)).unwrap();
        let lock = Command::new(&uv)
            .args(["lock", "--offline", "--project"])
            .arg(&project)
            .output()
            .unwrap();
        if !lock.status.success() {
            eprintln!("skipped: uv cannot lock offline here");
            return;
        }
        let workers = Workers::load_dir(&f.root.join("workers"))
            .unwrap()
            .with_env_root(f.root.join("envs"));
        let Plan::Install(i) = plan(&workers, "chem").unwrap() else {
            panic!("fresh root")
        };
        if let Err(e) = i.run(&uv, true, &mut |_| {}) {
            eprintln!("skipped: no cached Python for an offline install: {e}");
            return;
        }
        assert!(workers.missing_environments().is_empty());
        let python = mold_jobs::env_scripts_dir(&i.dir).join(if cfg!(windows) {
            "python.exe"
        } else {
            "python"
        });
        let out = Command::new(python)
            .args(["-c", "import sys; print(sys.prefix)"])
            .output()
            .unwrap();
        let prefix = String::from_utf8_lossy(&out.stdout);
        assert!(
            Path::new(prefix.trim()).ends_with(mold_jobs::env_dir_name(&i.lock)),
            "the environment runs from its own directory: {prefix}"
        );
    }
}

//! Running the graph from the app, GPUI-free: what to ask before anything leaves this
//! machine, installing the worker environments a graph needs, the cook on a background thread, and what to say when it ends.
//!
//! Everything about *how* a graph runs is `mold-session`'s, shared with `mold run`; this
//! module only adds what an interactive host needs on top: a question instead of a
//! command-line flag, a thread instead of a blocking call, and a cancel button.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;

use mold_graph::{CancelToken, CookOptions, ItemGraph, ItemState, NodeId, WorkItem};
use mold_jobs::Workers;
use mold_jobs::uv_lock::{self, Download};
use mold_nodes::MsaDestination;
use mold_session::envs::{self, Install, Plan};
use mold_session::{Error, Run, RunOptions};

/// Where a graph that was never saved runs: a directory of its own under the system's
/// temporary directory, so it never mixes with a saved recipe's cache.
pub fn untitled_run_dir() -> PathBuf {
    std::env::temp_dir()
        .join("mold-app")
        .join(format!("untitled-{}", std::process::id()))
}

/// How the app runs the document at `recipe` (`None`: never saved). The run directory
/// and MSA cache sit beside a saved recipe, exactly where `mold run` puts them, so a
/// graph cooked in the app is a cache hit for `mold run` and the other way round.
pub fn run_options(recipe: Option<&Path>, allow_network: bool) -> RunOptions {
    RunOptions {
        recipe: recipe.map(Path::to_path_buf),
        run_dir: recipe.is_none().then(untitled_run_dir),
        allow_network,
        ..RunOptions::default()
    }
}

/// The question to ask before a graph sends a sequence off this machine (product
/// principle #4, ADR-0014): a headline and the details. The app asks instead of
/// refusing; the answer is `RunOptions::allow_network` for this run only.
pub fn consent_question(destinations: &[MsaDestination]) -> (String, String) {
    let headline = if destinations.len() == 1 {
        "Send the receptor sequence off this machine?".to_string()
    } else {
        format!(
            "Send receptor sequences to {} MSA servers?",
            destinations.len()
        )
    };
    let mut detail = String::new();
    for d in destinations {
        detail.push_str(&format!(
            "Node `{}` would send its sequence to the `{}` MSA provider at {}.\n",
            d.node, d.provider, d.endpoint
        ));
    }
    detail.push_str(
        "Nothing has been sent yet. To keep the sequence here, import an alignment \
         instead (provider = \"a3m\").",
    );
    (headline, detail)
}

/// A worker environment the graph needs and this machine lacks, ready to install.
#[derive(Debug, Clone)]
pub struct PendingInstall {
    pub install: Install,
    /// What it would download here, or why that is not known.
    pub download: Result<Download, String>,
    /// The graph's nodes that need it.
    pub nodes: Vec<NodeId>,
}

/// The installs behind `missing` (`Host::missing_environments`), one per worker. A
/// worker installed meanwhile is left out; one that cannot be installed here is the
/// error.
pub fn pending_installs(
    workers: &Workers,
    missing: &[(NodeId, String)],
) -> Result<Vec<PendingInstall>, Error> {
    let mut by_worker: BTreeMap<&str, Vec<NodeId>> = BTreeMap::new();
    for (node, worker) in missing {
        by_worker.entry(worker).or_default().push(node.clone());
    }
    let mut out = Vec::new();
    for (worker, nodes) in by_worker {
        if let Plan::Install(install) = envs::plan(workers, worker)? {
            let download = install.download();
            out.push(PendingInstall {
                install,
                download,
                nodes,
            });
        }
    }
    Ok(out)
}

/// The question before installing worker environments (ADR-0015 §4): a headline and
/// the details, naming the sources and the size. Like the MSA question, it asks
/// instead of refusing; unlike it, the answer is kept (per lock hash, in the settings).
pub fn install_question(pending: &[PendingInstall]) -> (String, String) {
    let names: Vec<String> = pending
        .iter()
        .map(|p| format!("`{}`", p.install.worker))
        .collect();
    let headline = if pending.len() == 1 {
        format!("Install the Python environment for {}?", names.join(", "))
    } else {
        format!("Install Python environments for {}?", names.join(", "))
    };
    let mut detail = String::new();
    for p in pending {
        let nodes: Vec<String> = p.nodes.iter().map(|n| format!("`{n}`")).collect();
        let size = match &p.download {
            Ok(d) if d.unknown.is_empty() => format!(
                "about {} in {} package{}",
                uv_lock::human_size(d.bytes),
                d.packages,
                if d.packages == 1 { "" } else { "s" }
            ),
            Ok(d) => format!(
                "at least {} in {} packages (no size for {})",
                uv_lock::human_size(d.bytes),
                d.packages,
                d.unknown.join(", ")
            ),
            Err(e) => format!("size unknown ({e})"),
        };
        detail.push_str(&format!(
            "Worker `{}` (used by {}) is not installed: {size}, into {}.\n",
            p.install.worker,
            nodes.join(", "),
            p.install.dir.display()
        ));
    }
    let workers: Vec<&str> = pending.iter().map(|p| p.install.worker.as_str()).collect();
    detail.push_str(&format!(
        "Installing {}, plus a Python if uv has none; less if uv has them cached already. \
         Nothing has been downloaded yet. On the command line: `mold workers sync {}`.",
        envs::WHAT_IT_DOWNLOADS,
        workers.join(" ")
    ));
    (headline, detail)
}

/// What the install thread tells the UI.
#[derive(Debug)]
pub enum InstallEvent {
    /// A line of uv's output, for the status bar.
    Line { worker: String, line: String },
    /// Every install ended well, or the first that did not, and why
    /// ([`envs::CANCELLED`] after [`EnvInstall::cancel`]).
    Done(Result<(), String>),
}

/// Worker environments installing, one after another, on their own thread.
#[derive(Debug)]
pub struct EnvInstall {
    cancel: Arc<AtomicBool>,
    events: Option<Receiver<InstallEvent>>,
    thread: Option<JoinHandle<()>>,
}

impl EnvInstall {
    /// Install each of `installs` with `uv`, in order, stopping at the first failure.
    pub fn start(installs: Vec<Install>, uv: PathBuf) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let flag = cancel.clone();
        let thread = std::thread::Builder::new()
            .name("mold-install".into())
            .spawn(move || {
                let mut result = Ok(());
                for i in &installs {
                    let lines = tx.clone();
                    let mut log = |line: &str| {
                        let _ = lines.send(InstallEvent::Line {
                            worker: i.worker.clone(),
                            line: line.to_string(),
                        });
                    };
                    if let Err(e) = i.run_cancellable(&uv, false, &mut log, &flag) {
                        result = Err(if e == envs::CANCELLED {
                            e
                        } else {
                            format!("installing `{}`: {e}", i.worker)
                        });
                        break;
                    }
                }
                let _ = tx.send(InstallEvent::Done(result));
            })
            .expect("spawning the install thread");
        Self {
            cancel,
            events: Some(rx),
            thread: Some(thread),
        }
    }

    /// The events, once: the UI takes them to pump them.
    pub fn take_events(&mut self) -> Option<Receiver<InstallEvent>> {
        self.events.take()
    }

    /// Stop: uv is killed and the half-built environment removed. Returns at once.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

impl Drop for EnvInstall {
    /// Closing the app mid-install must not leave uv running or a half-built
    /// environment behind: cancel, then wait for the thread, which cleans up.
    fn drop(&mut self) {
        self.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the cook thread tells the UI.
#[derive(Debug)]
pub enum CookEvent {
    /// An item changed state (the graph's `Observer`): feeds the canvas badges.
    Item(Box<WorkItem>),
    /// The cook ended: every item, or why it could not run, and the run-directory
    /// cache's warnings (an entry it could not read or write).
    Done {
        result: Result<ItemGraph, Error>,
        warnings: Vec<String>,
    },
}

/// A cook running on its own thread.
#[derive(Debug)]
pub struct Cook {
    cancel: CancelToken,
    events: Option<Receiver<CookEvent>>,
    thread: Option<JoinHandle<()>>,
}

impl Cook {
    /// Start cooking `run` on a new thread. Events arrive in order; the last is
    /// [`CookEvent::Done`].
    pub fn start(run: Run) -> Self {
        let cancel = CancelToken::new();
        let (tx, rx) = mpsc::channel();
        let token = cancel.clone();
        let thread = std::thread::Builder::new()
            .name("mold-cook".into())
            .spawn(move || {
                let items = tx.clone();
                let opts = CookOptions {
                    cancel: token,
                    observer: Some(Box::new(move |item: &WorkItem| {
                        let _ = items.send(CookEvent::Item(Box::new(item.clone())));
                    })),
                };
                let result = run.cook(opts);
                let warnings = run.cache_warnings();
                let _ = tx.send(CookEvent::Done { result, warnings });
            })
            .expect("spawning the cook thread");
        Self {
            cancel,
            events: Some(rx),
            thread: Some(thread),
        }
    }

    /// The events, once: the UI takes them to pump them.
    pub fn take_events(&mut self) -> Option<Receiver<CookEvent>> {
        self.events.take()
    }

    /// Ask the cook to stop. Running workers are killed (their whole process tree);
    /// items that did not finish end `Cancelled`. Returns at once.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

impl Drop for Cook {
    /// Closing the app mid-cook must not leave workers behind: cancel, then wait for
    /// the thread, which returns once every job has been stopped.
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// How a finished cook went, counted over its items.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub total: usize,
    pub cooked: usize,
    pub cached: usize,
    pub failed: usize,
    pub cancelled: usize,
    /// Nodes that could not generate their items.
    pub generation_errors: usize,
    /// The first error, for the status bar: `<item>: <message>`.
    pub first_error: Option<String>,
}

impl Summary {
    pub fn of(items: &ItemGraph) -> Self {
        let mut s = Self::default();
        for (node, e) in &items.generation_errors {
            s.generation_errors += 1;
            s.first_error
                .get_or_insert_with(|| format!("node `{node}` generated no items: {e}"));
        }
        for it in items.all() {
            s.total += 1;
            match it.state {
                ItemState::Cooked => s.cooked += 1,
                ItemState::Cached => s.cached += 1,
                ItemState::Failed => {
                    s.failed += 1;
                    if let Some(e) = &it.error {
                        s.first_error
                            .get_or_insert_with(|| format!("{}: {e}", it.id));
                    }
                }
                ItemState::Cancelled => s.cancelled += 1,
                _ => {}
            }
        }
        s
    }

    pub fn is_ok(&self) -> bool {
        self.failed == 0 && self.cancelled == 0 && self.generation_errors == 0
    }
}

impl std::fmt::Display for Summary {
    /// `4 items: 3 cooked, 1 cached` / `failed: 1 of 4 items …: <first error>`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let items = if self.total == 1 { "item" } else { "items" };
        if self.is_ok() {
            return write!(
                f,
                "{} {items}: {} cooked, {} cached",
                self.total, self.cooked, self.cached
            );
        }
        let mut parts = vec![
            format!("{} cooked", self.cooked),
            format!("{} cached", self.cached),
        ];
        for (n, what) in [(self.failed, "failed"), (self.cancelled, "cancelled")] {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        write!(f, "{} {items}: {}", self.total, parts.join(", "))?;
        if let Some(e) = &self.first_error {
            write!(f, " — {e}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

//! Running the graph from the app, GPUI-free: what to ask before anything leaves this
//! machine, the cook on a background thread, and what to say when it ends.
//!
//! Everything about *how* a graph runs is `mold-session`'s, shared with `mold run`; this
//! module only adds what an interactive host needs on top: a question instead of a
//! command-line flag, a thread instead of a blocking call, and a cancel button.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;

use mold_graph::{CancelToken, CookOptions, ItemGraph, ItemState, WorkItem};
use mold_nodes::MsaDestination;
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

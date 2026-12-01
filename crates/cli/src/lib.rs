//! `mold`: the headless half of product principle #2 — every graph serializes to a
//! readable TOML recipe that diffs in Git **and replays headless**.
//!
//! ```text
//! mold run recipe.toml
//! ```
//!
//! loads the recipe ([`mold_recipe`]), builds the registry and the codecs of this
//! build's nodes ([`mold_nodes`]), resolves the executor keys the recipe names
//! ([`mold_jobs`]), cooks the graph to its terminal nodes ([`mold_graph::Engine`] over
//! a [`RunDirCache`](mold_graph::RunDirCache), so a second run is a cache hit) and writes the artefacts
//! ([`out`]). No window, no GPU compositor, no async runtime.
//!
//! Everything between "here is a recipe" and "the engine is cooking it" is
//! [`mold_session`], shared with the app, so the two run a graph the same way. What
//! this crate adds is the command line, the exit codes and the text on stdout/stderr.
//!
//! The binary is a thin wrapper: everything here takes `&mut dyn Write` for stdout and
//! stderr and returns an [`Exit`], so a test can drive a whole run in-process and
//! compare its bytes with what the binary wrote.

mod args;
pub mod out;

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use mold_graph::{CookOptions, Graph, ItemGraph, ItemState, NodeId, Registry, WorkItem};
use mold_jobs::{Executors, ProfileSources, Profiles, Target};
use mold_recipe::Recipe;
use mold_session::{ErrorKind, Host, Notice, RunOptions, display, envs};

pub use args::{CheckArgs, Command, RunArgs, WorkersAction, WorkersArgs, cli, parse};
pub use mold_session::{CACHE_DIR, MSA_CACHE_DIR, WORKERS_VAR};
pub use out::{Written, terminal_nodes, write_outputs};

/// What the process exits with. Distinguishing these is the point: a script can tell
/// "this recipe is wrong" from "this machine is wrong" from "an item failed".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// Every item cooked or came from the cache.
    Ok,
    /// An item failed or was cancelled, or a node could not generate its items.
    Failed,
    /// The command line is wrong (clap's own code).
    Usage,
    /// The recipe is invalid: syntax, an unknown key, a bad value, or a graph this
    /// build's nodes refuse. The message carries the line and column.
    Recipe,
    /// This machine is misconfigured: an unknown executor key, an invalid profile
    /// file or an invalid worker manifest. Nothing was cooked.
    Config,
    /// A file could not be read or written.
    Io,
    /// The recipe would send data off this machine and nothing allowed it
    /// (ADR-0014 §3). **Nothing was sent.**
    Consent,
}

impl Exit {
    pub fn code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Failed => 1,
            Self::Usage => 2,
            Self::Recipe => 3,
            Self::Config => 4,
            Self::Io => 5,
            Self::Consent => 6,
        }
    }
}

/// An error that ends the run, with the exit code it maps to.
#[derive(Debug)]
struct Fail {
    exit: Exit,
    message: String,
}

type R<T> = Result<T, Fail>;

impl Fail {
    fn io(message: impl Into<String>) -> Self {
        Self {
            exit: Exit::Io,
            message: message.into(),
        }
    }

    fn config(e: impl std::fmt::Display) -> Self {
        Self {
            exit: Exit::Config,
            message: e.to_string(),
        }
    }

    fn usage(message: impl Into<String>) -> Self {
        Self {
            exit: Exit::Usage,
            message: message.into(),
        }
    }
}

impl From<mold_session::Error> for Fail {
    fn from(e: mold_session::Error) -> Self {
        let exit = match e.kind {
            ErrorKind::Usage => Exit::Usage,
            ErrorKind::Recipe => Exit::Recipe,
            ErrorKind::Config => Exit::Config,
            ErrorKind::Io => Exit::Io,
            ErrorKind::Consent => Exit::Consent,
        };
        Self {
            exit,
            message: e.message,
        }
    }
}

/// Run one command, writing results to `out` and progress, warnings and errors to
/// `err`. Never panics on bad input; never exits the process.
pub fn run(cmd: &Command, out: &mut dyn Write, err: &mut dyn Write) -> Exit {
    let r = match cmd {
        Command::Run(a) => cook(a, out, err),
        Command::Check(a) => check(a, out, err),
        Command::Workers(a) => workers(a, out, err),
    };
    match r {
        Ok(exit) => exit,
        Err(Fail { exit, message }) => {
            let _ = writeln!(err, "mold: {message}");
            exit
        }
    }
}

// ---- run ----------------------------------------------------------------------------

fn cook(a: &RunArgs, out: &mut dyn Write, err: &mut dyn Write) -> R<Exit> {
    let (recipe, host, _) = load(&a.recipe, a.workers.as_deref())?;
    let targets = targets(&recipe.graph, &a.targets)?;
    let opts = RunOptions {
        recipe: Some(a.recipe.clone()),
        run_dir: a.run_dir.clone(),
        executor: a.executor.clone(),
        jobs: a.jobs,
        allow_network: a.allow_network,
        targets: targets.clone(),
    };
    // Warnings, and what leaves this machine, arrive here before anything is sent.
    let run = mold_session::prepare(&host, &recipe.graph, &opts, &mut |n| notice(&mut *err, &n))?;

    let cooked = {
        let mut progress = Progress::new(a.verbosity, &mut *err);
        let opts = CookOptions {
            observer: Some(Box::new(move |it: &WorkItem| progress.item(it))),
            ..CookOptions::default()
        };
        run.cook(opts)
    };
    let items = cooked?;

    let failures = report_failures(&items, err);
    for w in run.cache_warnings() {
        let _ = writeln!(err, "mold: warning: {w}");
    }
    if a.verbosity >= 2 {
        for notice in run.executors.take_notices() {
            let _ = writeln!(err, "mold: {notice}");
        }
    }

    let written = if a.write_outputs {
        let nodes = if targets.is_empty() {
            out::terminal_nodes(&run.graph)
        } else {
            targets.clone()
        };
        let dir = a.out_dir.clone().unwrap_or_else(|| run.run_dir.join("out"));
        out::write_outputs(&dir, &run.graph, &run.registry, &items, &nodes)
            .map_err(|e| Fail::io(format!("cannot write into {}: {e}", display(&dir))))?
    } else {
        Vec::new()
    };

    if let Some(path) = &a.save_provenance {
        let provenance =
            mold_session::provenance(&recipe, &run.graph, &run.registry, &items, &host.workers);
        let text = mold_recipe::to_toml(&recipe.graph, &recipe.layout, &provenance);
        std::fs::write(path, text)
            .map_err(|e| Fail::io(format!("cannot write {}: {e}", display(path))))?;
        let _ = writeln!(out, "wrote {} (recipe with provenance)", display(path));
    }

    let _ = summary(out, &run.graph, &items, &written, &run.run_dir);
    Ok(if failures == 0 {
        Exit::Ok
    } else {
        Exit::Failed
    })
}

/// A session notice on stderr: printed whatever the verbosity, because none of them
/// is progress.
fn notice(err: &mut dyn Write, n: &Notice) {
    let _ = match n {
        Notice::Warning(text) => writeln!(err, "mold: warning: {text}"),
        Notice::Leaves(text) | Notice::Note(text) => writeln!(err, "mold: {text}"),
    };
}

// ---- check --------------------------------------------------------------------------

fn check(a: &CheckArgs, out: &mut dyn Write, err: &mut dyn Write) -> R<Exit> {
    // No network access and no MSA cache: `check` cooks nothing, so it needs neither.
    let (recipe, host, registry) = load(&a.recipe, a.workers.as_deref())?;
    // The keys `run` would resolve, including the local default.
    let graph = &mold_session::effective(&recipe.graph, None);
    for w in host.worker_warnings(graph, &registry) {
        let _ = writeln!(err, "mold: warning: {w}");
    }
    let profiles = Profiles::load(&ProfileSources::from_env()).map_err(Fail::config)?;
    let keys = Executors::keys(graph);
    for (key, used_by) in &keys {
        let profile = profiles
            .resolve(key, used_by.clone())
            .map_err(Fail::config)?;
        let _ = writeln!(
            out,
            "executor `{key}`: {} ({}), {} slots, {} gpus",
            match &profile.target {
                Target::Local { wsl: None } => "this machine".to_string(),
                Target::Local { wsl: Some(_) } => "this machine, through WSL2".to_string(),
                Target::Ssh(t) => format!("remote, {}", t.destination()),
            },
            profile.origin,
            profile.slots,
            profile.gpus,
        );
    }
    // What `run` would send, and what it would need to be allowed to. Nothing is
    // sent to find out.
    for d in host.network_destinations(graph, &registry, None) {
        let _ = writeln!(
            out,
            "node `{}`: MSA provider `{}` at {} — `mold run` needs --allow-network              (nothing was sent to check this)",
            d.node, d.provider, d.endpoint
        );
    }
    // What `run` would refuse on this machine until it is installed (ADR-0015).
    let missing = host.missing_environments(graph, &registry, None);
    if let Some(e) = mold_session::missing_environments_error(&missing) {
        let _ = writeln!(err, "mold: {e}");
    }
    let unbound = graph.unbound_inputs(&registry);
    for (node, input) in &unbound {
        let _ = writeln!(err, "mold: input `{node}.{input}` is not connected");
    }
    let _ = writeln!(
        out,
        "{}: {} {}, {} terminal",
        display(&a.recipe),
        graph.nodes.len(),
        plural(graph.nodes.len(), "node"),
        out::terminal_nodes(graph).len(),
    );
    Ok(if !unbound.is_empty() {
        // Saving a half-wired graph is legal; cooking it is not.
        Exit::Recipe
    } else if !missing.is_empty() {
        Exit::Config
    } else {
        Exit::Ok
    })
}

// ---- workers ------------------------------------------------------------------------

fn workers(a: &WorkersArgs, out: &mut dyn Write, err: &mut dyn Write) -> R<Exit> {
    let workers = mold_session::load_workers(a.workers.as_deref())?;
    match &a.action {
        WorkersAction::List => {
            for name in workers.names() {
                let m = workers.get(name).expect("listed");
                let state = match (&m.environment, workers.env_dir(m)) {
                    (mold_jobs::Environment::Uv { .. }, Some(dir)) => {
                        if dir.join(mold_jobs::ENV_MARKER_FILE).is_file() {
                            format!(": installed at {}", display(&dir))
                        } else {
                            format!(": not installed (`mold workers sync {name}`)")
                        }
                    }
                    (mold_jobs::Environment::Uv { .. }, None) => format!(
                        ": not installed, and no environment directory (set ${})",
                        mold_session::envs::ENVS_VAR
                    ),
                    _ => String::new(),
                };
                let _ = writeln!(out, "{name}: {}{state}", envs::describe(m));
            }
            Ok(Exit::Ok)
        }
        WorkersAction::Sync { names, offline } => {
            // Every name is checked before anything is downloaded.
            let names: Vec<String> = if names.is_empty() {
                workers
                    .missing_environments()
                    .into_iter()
                    .map(|m| m.worker)
                    .collect()
            } else {
                names.clone()
            };
            let mut plans = Vec::new();
            for name in &names {
                plans.push(envs::plan(&workers, name)?);
            }
            let todo: Vec<envs::Install> = plans
                .into_iter()
                .filter_map(|p| match p {
                    envs::Plan::Install(i) => Some(i),
                    envs::Plan::Installed(dir) => {
                        let _ = writeln!(err, "mold: already installed: {}", display(&dir));
                        None
                    }
                })
                .collect();
            if todo.is_empty() {
                let _ = writeln!(err, "mold: nothing to install");
                return Ok(Exit::Ok);
            }
            let uv = envs::find_uv()?;
            let mut failed = false;
            for i in &todo {
                let _ = writeln!(
                    err,
                    "mold: installing worker `{}` into {} (this {})",
                    i.worker,
                    display(&i.dir),
                    envs::WHAT_IT_DOWNLOADS,
                );
                match i.run(&uv, *offline, &mut |line| {
                    let _ = writeln!(err, "  {line}");
                }) {
                    Ok(()) => {
                        let _ = writeln!(out, "{}: installed at {}", i.worker, display(&i.dir));
                    }
                    Err(e) => {
                        failed = true;
                        let _ = writeln!(err, "mold: worker `{}`: install failed: {e}", i.worker);
                    }
                }
            }
            Ok(if failed { Exit::Failed } else { Exit::Ok })
        }
    }
}

// ---- loading ------------------------------------------------------------------------

/// The recipe, this machine's workers and providers, and the registry the recipe was
/// checked against. The file is read before the manifests, so a missing recipe is
/// reported as such even on a misconfigured machine.
fn load(path: &Path, workers_dir: Option<&Path>) -> R<(Recipe, Host, Arc<Registry>)> {
    let text = mold_session::read_text(path)?;
    let host = Host::discover(workers_dir)?;
    let registry = host.registry();
    let recipe = Host::parse_recipe(&text, path, &registry)?;
    Ok((recipe, host, registry))
}

/// The `--targets` node ids, checked against the graph.
fn targets(graph: &Graph, asked: &[NodeId]) -> R<Vec<NodeId>> {
    for id in asked {
        if !graph.contains(id) {
            return Err(Fail::usage(format!(
                "--targets `{id}`: no such node in the recipe (it has {})",
                graph
                    .nodes
                    .keys()
                    .map(|k| format!("`{k}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }
    Ok(asked.to_vec())
}

// ---- progress and reporting ---------------------------------------------------------

/// The cook's [`Observer`](mold_graph::Observer): one line per item state change on
/// stderr. At the default verbosity only the interesting ones (an item that actually
/// cooked, failed or was cancelled), so a fully cached run is silent.
struct Progress<'a> {
    err: &'a mut dyn Write,
    verbosity: i8,
    seen: HashMap<mold_graph::ItemId, ItemState>,
}

impl<'a> Progress<'a> {
    fn new(verbosity: i8, err: &'a mut dyn Write) -> Self {
        Self {
            err,
            verbosity,
            seen: HashMap::new(),
        }
    }

    fn item(&mut self, it: &WorkItem) {
        if self.verbosity < 0 {
            return;
        }
        if self.seen.insert(it.id.clone(), it.state) == Some(it.state) {
            return;
        }
        let loud = matches!(
            it.state,
            ItemState::Cooked | ItemState::Failed | ItemState::Cancelled
        );
        if !loud && self.verbosity < 1 {
            return;
        }
        let word = state_word(it.state);
        let _ = match &it.error {
            Some(e) => writeln!(self.err, "{word} {}: {e}", it.id),
            None => writeln!(self.err, "{word} {}", it.id),
        };
    }
}

fn state_word(state: ItemState) -> &'static str {
    match state {
        ItemState::Uncooked => "uncooked",
        ItemState::Waiting => "waiting",
        ItemState::Scheduled => "scheduled",
        ItemState::Cooking => "cooking",
        ItemState::Cooked => "cooked",
        ItemState::Cached => "cached",
        ItemState::Failed => "FAILED",
        ItemState::Cancelled => "cancelled",
    }
}

/// Everything that went wrong, on stderr. Returns how many items did not finish.
fn report_failures(items: &ItemGraph, err: &mut dyn Write) -> usize {
    let mut bad = 0;
    for (node, e) in &items.generation_errors {
        bad += 1;
        let _ = writeln!(err, "mold: node `{node}` generated no items: {e}");
    }
    for it in items.all() {
        match (&it.state, &it.error) {
            (ItemState::Failed, Some(e)) => {
                bad += 1;
                let _ = writeln!(err, "mold: {} failed: {e}", it.id);
            }
            (ItemState::Failed, None) => {
                bad += 1;
                let _ = writeln!(err, "mold: {} failed", it.id);
            }
            (ItemState::Cancelled, _) => {
                bad += 1;
                let _ = writeln!(err, "mold: {} was cancelled", it.id);
            }
            _ => {}
        }
    }
    bad
}

/// The results, on stdout: what each node did, what was written, one summary line.
fn summary(
    out: &mut dyn Write,
    graph: &Graph,
    items: &ItemGraph,
    written: &[Written],
    run_dir: &Path,
) -> std::io::Result<()> {
    let id_width = graph
        .nodes
        .keys()
        .map(|k| k.as_str().len())
        .max()
        .unwrap_or(0);
    let kind_width = graph
        .nodes
        .values()
        .map(|n| n.kind.len())
        .max()
        .unwrap_or(0);
    let (mut cooked, mut cached, mut total) = (0, 0, 0);
    for (id, node) in &graph.nodes {
        let node_items = items.items(id);
        if node_items.is_empty() {
            continue;
        }
        let count = |state: ItemState| node_items.iter().filter(|i| i.state == state).count();
        let (c, h) = (count(ItemState::Cooked), count(ItemState::Cached));
        cooked += c;
        cached += h;
        total += node_items.len();
        let mut parts = Vec::new();
        for (n, what) in [
            (c, "cooked"),
            (h, "cached"),
            (count(ItemState::Failed), "failed"),
            (count(ItemState::Cancelled), "cancelled"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        writeln!(
            out,
            "{:<id_width$}  {:<kind_width$}  {:>4} {}: {}",
            id.as_str(),
            node.kind,
            node_items.len(),
            plural(node_items.len(), "item"),
            parts.join(", "),
        )?;
    }
    for w in written {
        writeln!(out, "wrote {} ({})", display(&w.path), w.what)?;
    }
    let bad = total - cooked - cached;
    if bad == 0 {
        writeln!(
            out,
            "ok: {total} {} ({cooked} cooked, {cached} cached), {} {} written, run dir {}",
            plural(total, "item"),
            written.len(),
            plural(written.len(), "file"),
            display(run_dir),
        )
    } else {
        writeln!(
            out,
            "failed: {bad} of {total} {} did not finish ({cooked} cooked, {cached} cached)",
            plural(total, "item"),
        )
    }
}

fn plural(n: usize, what: &str) -> String {
    if n == 1 {
        what.to_string()
    } else {
        format!("{what}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_are_distinct_and_stable() {
        let codes: Vec<u8> = [
            Exit::Ok,
            Exit::Failed,
            Exit::Usage,
            Exit::Recipe,
            Exit::Config,
            Exit::Io,
            Exit::Consent,
        ]
        .map(Exit::code)
        .to_vec();
        assert_eq!(codes, [0, 1, 2, 3, 4, 5, 6]);
    }

    /// Every way a session can stop maps to its own exit code; consent is 6.
    #[test]
    fn a_session_error_keeps_its_exit_code() {
        for (kind, exit) in [
            (ErrorKind::Usage, Exit::Usage),
            (ErrorKind::Recipe, Exit::Recipe),
            (ErrorKind::Config, Exit::Config),
            (ErrorKind::Io, Exit::Io),
            (ErrorKind::Consent, Exit::Consent),
        ] {
            let fail = Fail::from(mold_session::Error::new(kind, "why"));
            assert_eq!((fail.exit, fail.message.as_str()), (exit, "why"));
        }
    }

    #[test]
    fn a_notice_is_one_stderr_line_and_a_warning_says_so() {
        let mut err = Vec::new();
        notice(&mut err, &Notice::Warning("w".into()));
        notice(&mut err, &Notice::Leaves("l".into()));
        notice(&mut err, &Notice::Note("n".into()));
        assert_eq!(err, b"mold: warning: w\nmold: l\nmold: n\n");
    }
}

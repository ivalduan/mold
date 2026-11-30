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
//! a [`RunDirCache`], so a second run is a cache hit) and writes the artefacts
//! ([`out`]). No window, no GPU compositor, no async runtime.
//!
//! The binary is a thin wrapper: everything here takes `&mut dyn Write` for stdout and
//! stderr and returns an [`Exit`], so a test can drive a whole run in-process and
//! compare its bytes with what the binary wrote.

mod args;
pub mod out;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mold_graph::{
    CacheEvent, CookOptions, Engine, EngineError, Graph, ItemGraph, ItemState, NodeData, NodeId,
    ParamValue, Registry, RunDirCache, Unpersisted, WorkItem,
};
use mold_jobs::{Executors, Manifest, ProfileSources, Profiles, Target, Workers};
use mold_nodes::{MsaDestination, MsaProviders, NodeEnv};
use mold_recipe::{Provenance, Recipe, RecipeError};

pub use args::{CheckArgs, Command, RunArgs, cli, parse};
pub use out::{Written, terminal_nodes, write_outputs};

/// Environment variable naming the `workers/` directory, for a machine where it is
/// not beside the executable.
pub const WORKERS_VAR: &str = "MOLD_WORKERS";

/// Directory, under the recipe's own directory, holding the default run directory.
/// Already git-ignored by this repository.
pub const CACHE_DIR: &str = ".mold-cache";

/// Directory, under the recipe's own directory, holding alignments the MSA Query node
/// fetched, keyed by the sequence hash. Beside the recipe and never user-level
/// (ADR-0014 §4), so clearing the run directory does not buy a public server's compute
/// again, and one project's target never lands in another's cache. Git-ignored.
pub const MSA_CACHE_DIR: &str = ".mold-msa";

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

/// Run one command, writing results to `out` and progress, warnings and errors to
/// `err`. Never panics on bad input; never exits the process.
pub fn run(cmd: &Command, out: &mut dyn Write, err: &mut dyn Write) -> Exit {
    let r = match cmd {
        Command::Run(a) => cook(a, out, err),
        Command::Check(a) => check(a, out, err),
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
    let env = NodeEnv::new()
        .allow_network(a.allow_network)
        .with_msa_cache(msa_cache_dir(&a.recipe));
    let Loaded {
        recipe,
        registry,
        workers,
        providers,
    } = load(&a.recipe, a.workers.as_deref(), env)?;

    // The graph that runs. The one that is *saved* stays as it was read, so an
    // override never leaks into `--save-provenance`.
    let graph = effective(&recipe.graph, a.executor.as_deref());

    let targets = targets(&graph, &a.targets)?;
    for w in worker_warnings(&graph, &registry, &workers) {
        let _ = writeln!(err, "mold: warning: {w}");
    }

    // Product principle #4, before anything is scheduled: refuse, or say where the
    // sequence is going. `--targets` narrows it, because a node that will not cook
    // sends nothing.
    let reaching = reachable(&graph, &targets);
    let destinations: Vec<MsaDestination> =
        mold_nodes::msa_destinations(&graph, &registry, &providers)
            .into_iter()
            .filter(|d| reaching.as_ref().is_none_or(|r| r.contains(&d.node)))
            .collect();
    consent(&destinations, a.allow_network, err)?;

    let mut profiles = Profiles::load(&ProfileSources::from_env()).map_err(Fail::config)?;
    if let Some(slots) = a.jobs {
        set_slots(&mut profiles, &graph, slots, err)?;
    }

    let run_dir = a
        .run_dir
        .clone()
        .unwrap_or_else(|| default_run_dir(&a.recipe));
    let executors = Executors::new(profiles, workers.clone(), run_dir.join("runs"));
    // An unknown key, a profile this build cannot run, a missing manifest: fail here,
    // before a single item is sent anywhere.
    executors.check(&graph).map_err(Fail::config)?;
    announce_remote(&executors, &graph, err);

    let codecs = Arc::new(mold_nodes::codecs());
    let cache = Arc::new(RunDirCache::open(&run_dir, codecs).map_err(|e| {
        Fail::io(format!(
            "cannot open run directory {}: {e}",
            display(&run_dir)
        ))
    })?);
    let engine = executors
        .attach(Engine::new(registry.clone(), cache.clone()), &graph)
        .map_err(Fail::config)?;

    let cooked = {
        let mut progress = Progress::new(a.verbosity, &mut *err);
        let opts = CookOptions {
            observer: Some(Box::new(move |it: &WorkItem| progress.item(it))),
            ..CookOptions::default()
        };
        engine.cook_with(&graph, &targets, opts)
    };
    let items = cooked.map_err(engine_failure)?;

    let failures = report_failures(&items, err);
    for event in cache.take_events() {
        let _ = writeln!(err, "mold: warning: {}", cache_event(&event));
    }
    if a.verbosity >= 2 {
        for notice in executors.take_notices() {
            let _ = writeln!(err, "mold: {notice}");
        }
    }

    let written = if a.write_outputs {
        let nodes = if targets.is_empty() {
            out::terminal_nodes(&graph)
        } else {
            targets.clone()
        };
        let dir = a.out_dir.clone().unwrap_or_else(|| run_dir.join("out"));
        out::write_outputs(&dir, &graph, &registry, &items, &nodes)
            .map_err(|e| Fail::io(format!("cannot write into {}: {e}", display(&dir))))?
    } else {
        Vec::new()
    };

    if let Some(path) = &a.save_provenance {
        let provenance = provenance(&recipe, &graph, &registry, &items, &workers);
        let text = mold_recipe::to_toml(&recipe.graph, &recipe.layout, &provenance);
        std::fs::write(path, text)
            .map_err(|e| Fail::io(format!("cannot write {}: {e}", display(path))))?;
        let _ = writeln!(out, "wrote {} (recipe with provenance)", display(path));
    }

    let _ = summary(out, &graph, &items, &written, &run_dir);
    Ok(if failures == 0 {
        Exit::Ok
    } else {
        Exit::Failed
    })
}

// ---- check --------------------------------------------------------------------------

fn check(a: &CheckArgs, out: &mut dyn Write, err: &mut dyn Write) -> R<Exit> {
    // No network access and no MSA cache: `check` cooks nothing, so it needs neither.
    let Loaded {
        recipe,
        registry,
        workers,
        providers,
    } = load(&a.recipe, a.workers.as_deref(), NodeEnv::new())?;
    // The keys `run` would resolve, including the local default.
    let graph = &effective(&recipe.graph, None);
    for w in worker_warnings(graph, &registry, &workers) {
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
    for d in mold_nodes::msa_destinations(graph, &registry, &providers) {
        let _ = writeln!(
            out,
            "node `{}`: MSA provider `{}` at {} — `mold run` needs --allow-network              (nothing was sent to check this)",
            d.node, d.provider, d.endpoint
        );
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
    Ok(if unbound.is_empty() {
        Exit::Ok
    } else {
        // Saving a half-wired graph is legal; cooking it is not.
        Exit::Recipe
    })
}

/// The graph as it will run. `--executor` replaces the recipe's default **and** every
/// per-node override (the "just run it here" escape hatch), and a recipe that names no
/// executor replays on the local one: in process there is no run directory, so a
/// worker node would have nowhere to run (ADR-0009 §2).
fn effective(graph: &Graph, executor: Option<&str>) -> Graph {
    let mut graph = graph.clone();
    match executor {
        Some(key) => {
            graph.executor = Some(key.to_string());
            for node in graph.nodes.values_mut() {
                node.executor = None;
            }
        }
        None if graph.executor.is_none() => graph.executor = Some(mold_jobs::LOCAL.to_string()),
        None => {}
    }
    graph
}

// ---- loading ------------------------------------------------------------------------

struct Loaded {
    recipe: Recipe,
    registry: Arc<Registry>,
    workers: Arc<Workers>,
    providers: Arc<MsaProviders>,
}

fn load(path: &Path, workers_dir: Option<&Path>, env: NodeEnv) -> R<Loaded> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Fail::io(format!("cannot read {}: {e}", display(path))))?;
    let workers = load_workers(workers_dir)?;
    let env = env.with_workers(workers.clone());
    let providers = env.msa_providers();
    let registry = Arc::new(env.registry());
    let recipe = mold_recipe::from_toml_with(&text, &registry).map_err(|e| Fail {
        exit: Exit::Recipe,
        message: recipe_error(path, &e),
    })?;
    Ok(Loaded {
        recipe,
        registry,
        workers,
        providers,
    })
}

/// `<path>:<line>:<column>: <message>`, the shape an editor can jump to.
fn recipe_error(path: &Path, e: &RecipeError) -> String {
    format!(
        "{}:{}:{}: {}",
        display(path),
        e.line,
        e.column,
        e.message.trim_end_matches('.')
    )
}

/// The worker manifests, with every ancestor of this executable on the search path so
/// a development build finds the freshly built workers in `target/<profile>/`.
fn load_workers(explicit: Option<&Path>) -> R<Arc<Workers>> {
    let dir = match explicit {
        Some(d) => Some(d.to_path_buf()),
        None => workers_dir(),
    };
    let workers = match &dir {
        Some(d) => Workers::load_dir(d).map_err(Fail::config)?,
        // No manifests: a recipe still loads, validates and replays, as long as no
        // node needs a worker.
        None => Workers::new(),
    };
    Ok(Arc::new(workers.with_search_path(search_path())))
}

/// `$MOLD_WORKERS`, else the nearest `workers/` directory at or above the executable.
fn workers_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os(WORKERS_VAR).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(d));
    }
    let exe = std::env::current_exe().ok()?;
    exe.ancestors().map(|a| a.join("workers")).find(|d| {
        d.join("mock-cofold")
            .join(mold_jobs::MANIFEST_FILE)
            .is_file()
            || manifests(d)
    })
}

fn manifests(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| e.path().join(mold_jobs::MANIFEST_FILE).is_file())
    })
}

fn search_path() -> Vec<PathBuf> {
    std::env::current_exe()
        .map(|exe| exe.ancestors().map(Path::to_path_buf).collect())
        .unwrap_or_default()
}

/// `<recipe dir>/.mold-cache/<recipe stem>`: beside the recipe, so a second run over
/// the same recipe is a cache hit, and git-ignored.
fn default_run_dir(recipe: &Path) -> PathBuf {
    let stem = recipe
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "recipe".to_string());
    recipe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .join(CACHE_DIR)
        .join(stem)
}

/// `<recipe dir>/.mold-msa`: alignments the MSA Query node fetched, keyed by the
/// sequence hash, beside the recipe (ADR-0014 §4).
fn msa_cache_dir(recipe: &Path) -> PathBuf {
    recipe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .join(MSA_CACHE_DIR)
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

// ---- executors ----------------------------------------------------------------------

/// Override `slots` for every **local** executor key this graph names. A profile is
/// re-emitted with the new value rather than mutated, because what a key means is
/// `jobs`' to decide; a remote key keeps its own slot count (changing it would change
/// what another machine is asked to do).
fn set_slots(profiles: &mut Profiles, graph: &Graph, slots: u32, err: &mut dyn Write) -> R<()> {
    let source = Path::new("the --jobs override");
    for key in Executors::keys(graph).into_keys() {
        let Some(p) = profiles.get(&key) else {
            continue;
        };
        let wsl = match &p.target {
            Target::Local { wsl } => wsl.clone(),
            Target::Ssh(t) => {
                let _ = writeln!(
                    err,
                    "mold: --jobs does not apply to the remote executor `{key}` ({}); \
                     it keeps its {} slots",
                    t.destination(),
                    p.slots
                );
                continue;
            }
        };
        let mut text = format!("[executor.{key}]\nslots = {slots}\ngpus = {}\n", p.gpus);
        if let Some(mem) = p.mem_gb {
            text.push_str(&format!("mem_gb = {mem}\n"));
        }
        if p.remote {
            text.push_str("remote = true\n");
        }
        if let Some(w) = wsl {
            text.push_str(&match &w.distro {
                Some(d) => format!("wsl = {{ distro = {} }}\n", basic_string(d)),
                None => "wsl = {}\n".to_string(),
            });
        }
        profiles.add_toml(&text, source).map_err(Fail::config)?;
    }
    Ok(())
}

/// A TOML basic string: the only place this crate emits TOML.
fn basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Product principle #4: before the first item is sent, say what leaves the machine.
/// Printed whatever the verbosity — it is not progress.
fn announce_remote(executors: &Executors, graph: &Graph, err: &mut dyn Write) {
    let users = Executors::keys(graph);
    for key in executors.remote_keys(graph) {
        let host = match executors.profiles().get(&key).map(|p| &p.target) {
            Some(Target::Ssh(t)) => t.destination(),
            _ => "another machine".to_string(),
        };
        let _ = writeln!(
            err,
            "mold: executor `{key}` runs on {host}: the inputs of {} leave this machine",
            users
                .get(&key)
                .map(|u| u.join(", "))
                .unwrap_or_else(|| "this recipe".into())
        );
    }
}

/// Product principle #4 for the MSA node, the mirror of [`announce_remote`]: say
/// where a sequence is going **before** it goes, and refuse the run when nothing
/// allowed it (ADR-0014 section 3, product owner 2026-11-30).
///
/// Refusing on what the *recipe names*, rather than on whether this particular run
/// would have hit a cache, is deliberate: it fails closed, it gives the same answer on
/// a cold machine as on a warm one, and a recipe that is meant to query costs one flag.
fn consent(destinations: &[MsaDestination], allowed: bool, err: &mut dyn Write) -> R<()> {
    if destinations.is_empty() {
        return Ok(());
    }
    if !allowed {
        let mut message = String::new();
        for d in destinations {
            message.push_str(&format!(
                "node `{}` would send its sequence to the `{}` MSA provider at {}\n",
                d.node, d.provider, d.endpoint
            ));
        }
        message.push_str(
            "Nothing was sent. To allow it, re-run with --allow-network.\n\
             To keep the sequence on this machine, import an alignment instead:\n",
        );
        message.push_str(&format!(
            "    [node.{}.params]\n    provider = \"a3m\"\n    path = \"<target>.a3m\"",
            destinations[0].node
        ));
        return Err(Fail {
            exit: Exit::Consent,
            message,
        });
    }
    // Printed whatever the verbosity -- it is not progress -- and before the cook
    // starts, so before the first request.
    for d in destinations {
        let _ = writeln!(
            err,
            "mold: node `{}` queries the `{}` MSA provider at {}: the receptor sequence \
             leaves this machine",
            d.node, d.provider, d.endpoint
        );
    }
    Ok(())
}

/// The nodes `--targets` will actually cook: the targets and everything they depend
/// on. `None` = no targets given, so every node cooks.
fn reachable(graph: &Graph, targets: &[NodeId]) -> Option<BTreeSet<NodeId>> {
    if targets.is_empty() {
        return None;
    }
    let mut seen = BTreeSet::new();
    let mut stack: Vec<NodeId> = targets.to_vec();
    while let Some(id) = stack.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(node) = graph.nodes.get(&id) {
            stack.extend(node.inputs.values().map(|src| src.node.clone()));
        }
    }
    Some(seen)
}

/// A node's resolved `worker` parameter: what the recipe set, else the kind's
/// default. `None` for a kind that has no such parameter.
fn worker_param(registry: &Registry, node: &NodeData) -> Option<String> {
    let spec = registry.spec(&node.kind)?;
    let value = match node.params.get("worker") {
        Some(v) => v,
        None => &spec.param_spec("worker")?.default,
    };
    match value {
        ParamValue::Str(s) => Some(s.clone()),
        _ => None,
    }
}

/// Nodes whose `worker` parameter names a worker this machine does not define. The
/// cook would fail on it; saying so up front costs nothing.
fn worker_warnings(graph: &Graph, registry: &Registry, workers: &Workers) -> Vec<String> {
    let mut out = Vec::new();
    for (id, node) in &graph.nodes {
        let Some(name) = worker_param(registry, node) else {
            continue;
        };
        if workers.get(&name).is_none() {
            let known: Vec<&str> = workers.names().collect();
            out.push(format!(
                "node `{id}` asks for worker `{name}`, which this machine does not define ({})",
                if known.is_empty() {
                    "no manifests found; see --workers".to_string()
                } else {
                    known.join(", ")
                }
            ));
        }
    }
    out
}

fn engine_failure(e: EngineError) -> Fail {
    match e {
        EngineError::UnknownExecutor { .. } => Fail::config(e),
        // An unbound input or an invalid graph: saving a half-wired graph is legal,
        // cooking one is not, so the recipe is what is wrong.
        other => Fail {
            exit: Exit::Recipe,
            message: other.to_string(),
        },
    }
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

fn cache_event(e: &CacheEvent) -> String {
    match e {
        CacheEvent::NotPersisted { key, reason } => {
            let what = match reason {
                Unpersisted::NoCodec { port, ty } => {
                    format!("`{port}` ({ty:?}) has no codec")
                }
                other => other.to_string(),
            };
            format!("item {key} stayed in memory only: {what}; it will cook again next run")
        }
        CacheEvent::Unreadable { key, path, error } => format!(
            "cache entry {key} in {} could not be read ({error}); it was re-cooked",
            display(path)
        ),
    }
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

/// A path with forward slashes, so a message reads the same on every platform.
fn display(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

// ---- provenance ---------------------------------------------------------------------

/// What answered, per node: the worker a node ran and the model its manifest pins
/// (`crates/nodes/CLAUDE.md`: the model version is a manifest field, never a param).
/// Records of nodes that did not run are left as the recipe had them.
fn provenance(
    recipe: &Recipe,
    graph: &Graph,
    registry: &Registry,
    items: &ItemGraph,
    workers: &Workers,
) -> Provenance {
    let mut out = recipe.provenance.clone();
    for (id, node) in &graph.nodes {
        if !items.items(id).iter().any(|i| i.state.is_done()) {
            continue;
        }
        // "The recipe records which provider answered" (docs/architecture.md#msa). The
        // node reports it as attributes, so this needs to know nothing about providers.
        if node.kind == mold_nodes::kinds::MSA_QUERY {
            let record = msa_record(&items.items(id));
            if !record.is_empty() {
                out.nodes.insert(id.clone(), record);
            }
            continue;
        }
        let Some(name) = worker_param(registry, node) else {
            continue;
        };
        let mut record = BTreeMap::new();
        record.insert("worker".to_string(), ParamValue::Str(name.clone()));
        if let Some(m) = workers.get(&name) {
            record.extend(manifest_record(m));
        }
        out.nodes.insert(id.clone(), record);
    }
    out
}

/// What answered an MSA node, from the first item that finished: which provider, the
/// endpoint it used (absent for a local import) and how deep the alignment is.
fn msa_record(items: &[&WorkItem]) -> BTreeMap<String, ParamValue> {
    let mut record = BTreeMap::new();
    let Some(result) = items
        .iter()
        .find(|i| i.state.is_done())
        .and_then(|i| i.result.as_ref())
    else {
        return record;
    };
    for name in ["provider", "endpoint", "depth"] {
        if let Some(value) = result.attrs.get(name) {
            record.insert(name.to_string(), value.clone());
        }
    }
    record
}

fn manifest_record(m: &Manifest) -> Vec<(String, ParamValue)> {
    let mut v = vec![("model".to_string(), ParamValue::Str(m.model.clone()))];
    if let Some(version) = &m.model_version {
        v.push((
            "model_version".to_string(),
            ParamValue::Str(version.clone()),
        ));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use mold_graph::OutputRef;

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

    fn destination(node: &str) -> MsaDestination {
        MsaDestination {
            node: NodeId::new(node),
            provider: "colabfold".into(),
            endpoint: "https://api.colabfold.com".into(),
        }
    }

    /// Product owner, 2026-11-30: refuse before anything is sent, and name both ways
    /// forward.
    #[test]
    fn without_allow_network_the_run_is_refused_with_both_ways_forward() {
        let mut err = Vec::new();
        let fail = consent(&[destination("msa")], false, &mut err).expect_err("refused");
        assert_eq!(fail.exit, Exit::Consent);
        assert_eq!(fail.exit.code(), 6);
        for want in [
            "node `msa`",
            "https://api.colabfold.com",
            "Nothing was sent",
            "--allow-network",
            "provider = \"a3m\"",
            "[node.msa.params]",
        ] {
            assert!(
                fail.message.contains(want),
                "{:?} should mention {want:?}",
                fail.message
            );
        }
        assert_eq!(err, b"", "the refusal is the error; `run` prints it once");
    }

    #[test]
    fn with_allow_network_the_provider_and_endpoint_are_announced() {
        let mut err = Vec::new();
        consent(&[destination("msa")], true, &mut err).expect("allowed");
        let text = String::from_utf8(err).expect("utf-8");
        for want in [
            "node `msa`",
            "`colabfold`",
            "https://api.colabfold.com",
            "leaves this machine",
        ] {
            assert!(text.contains(want), "{text:?} should mention {want:?}");
        }

        // Nothing to say when nothing would leave, allowed or not.
        for allowed in [true, false] {
            let mut quiet = Vec::new();
            consent(&[], allowed, &mut quiet).expect("nothing to announce or refuse");
            assert_eq!(quiet, b"");
        }
    }

    #[test]
    fn targets_narrow_what_counts_as_leaving_this_machine() {
        let mut graph = Graph::new();
        for (id, kind) in [
            ("receptor", "load_structure"),
            ("msa", mold_nodes::kinds::MSA_QUERY),
            ("gate", "pose_gate"),
        ] {
            graph.nodes.insert(NodeId::new(id), NodeData::new(kind));
        }
        graph
            .nodes
            .get_mut(&NodeId::new("msa"))
            .expect("msa")
            .inputs
            .insert("sequence".into(), OutputRef::new("receptor", "sequence"));

        assert_eq!(reachable(&graph, &[]), None, "no targets: everything cooks");
        let only_msa = reachable(&graph, &[NodeId::new("msa")]).expect("targets");
        assert!(
            only_msa.contains(&NodeId::new("receptor")),
            "and its inputs"
        );
        assert!(!only_msa.contains(&NodeId::new("gate")));
        let only_gate = reachable(&graph, &[NodeId::new("gate")]).expect("targets");
        assert!(
            !only_gate.contains(&NodeId::new("msa")),
            "a node that will not cook sends nothing"
        );
    }

    #[test]
    fn the_msa_cache_sits_beside_the_recipe() {
        assert_eq!(
            display(&msa_cache_dir(Path::new("recipes/egfr.toml"))),
            "recipes/.mold-msa"
        );
        assert_eq!(
            display(&msa_cache_dir(Path::new("egfr.toml"))),
            "./.mold-msa"
        );
    }

    #[test]
    fn the_default_run_dir_sits_beside_the_recipe() {
        assert_eq!(
            display(&default_run_dir(Path::new("recipes/egfr.toml"))),
            "recipes/.mold-cache/egfr"
        );
        assert_eq!(
            display(&default_run_dir(Path::new("egfr.toml"))),
            "./.mold-cache/egfr"
        );
    }

    #[test]
    fn a_basic_string_escapes_what_toml_requires() {
        assert_eq!(basic_string("Ubuntu-24.04"), "\"Ubuntu-24.04\"");
        assert_eq!(basic_string("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(basic_string("a\u{1}"), "\"a\\u0001\"");
    }

    #[test]
    fn a_recipe_error_reads_like_a_compiler_error() {
        let e = mold_recipe::from_toml("[recipe]\nformat = 1\n[node.a]\n").unwrap_err();
        let text = recipe_error(Path::new("sub/r.toml"), &e);
        assert!(text.starts_with("sub/r.toml:3:7: "), "{text}");
        assert!(text.contains("kind"), "{text}");
    }

    /// The executor keys of a graph, built from `(node id, key)` pairs plus a graph
    /// default.
    fn graph_of(default: &str, nodes: &[(&str, &str)]) -> Graph {
        let mut graph = Graph::new();
        graph.executor = Some(default.to_string());
        for (id, key) in nodes {
            let mut node = NodeData::new("cofold");
            node.executor = Some((*key).to_string());
            graph.nodes.insert(NodeId::new(*id), node);
        }
        graph
    }

    fn profiles() -> Profiles {
        let mut p = Profiles::builtin();
        p.add_toml(
            "[executor.gpu-box]\ntype = \"ssh\"\nhost = \"gpu.lab\"\nuser = \"alice\"\n\
             slots = 8\n\n[executor.wsl]\nslots = 2\nwsl = { distro = \"Ubuntu-24.04\" }\n",
            Path::new("test-executors.toml"),
        )
        .expect("valid profiles");
        p
    }

    fn executors(profiles: Profiles) -> Executors {
        Executors::new(profiles, Arc::new(Workers::new()), "runs")
    }

    /// Product principle #4: say what leaves the machine, before it does.
    #[test]
    fn a_remote_executor_is_announced_and_a_local_one_is_not() {
        let e = executors(profiles());
        let mut err = Vec::new();
        announce_remote(&e, &graph_of("local", &[("cofold-1", "gpu-box")]), &mut err);
        let text = String::from_utf8(err).expect("utf-8");
        for want in [
            "`gpu-box`",
            "alice@gpu.lab",
            "node `cofold-1`",
            "leave this machine",
        ] {
            assert!(text.contains(want), "{text:?} should mention {want:?}");
        }

        let mut quiet = Vec::new();
        announce_remote(&e, &graph_of("local", &[("cofold-1", "wsl")]), &mut quiet);
        assert_eq!(quiet, b"", "nothing leaves the machine, so nothing is said");
    }

    #[test]
    fn jobs_overrides_local_slots_and_leaves_a_remote_profile_alone() {
        let mut p = profiles();
        let graph = graph_of("local", &[("a", "gpu-box"), ("b", "wsl")]);
        let mut err = Vec::new();
        set_slots(&mut p, &graph, 3, &mut err).expect("a re-emittable profile");
        assert_eq!(p.get("local").expect("local").slots, 3);
        assert_eq!(p.get("wsl").expect("wsl").slots, 3);
        assert_eq!(
            p.get("wsl").expect("wsl").target,
            Target::Local {
                wsl: Some(mold_jobs::Wsl {
                    distro: Some("Ubuntu-24.04".into())
                })
            },
            "the rest of the profile survives the override"
        );
        let remote = p.get("gpu-box").expect("gpu-box");
        assert_eq!(remote.slots, 8, "a remote profile keeps its own slots");
        let said = String::from_utf8(err).expect("utf-8");
        assert!(said.contains("--jobs does not apply"), "{said:?}");
        assert!(said.contains("alice@gpu.lab"), "{said:?}");
    }

    #[test]
    fn the_effective_graph_defaults_to_local_and_an_override_wins_everywhere() {
        let graph = graph_of("local", &[("a", "gpu-box")]);
        let forced = effective(&graph, Some("wsl"));
        assert_eq!(forced.executor.as_deref(), Some("wsl"));
        assert_eq!(forced.nodes[&NodeId::new("a")].executor, None);

        let mut none = Graph::new();
        none.nodes.insert(NodeId::new("a"), NodeData::new("cofold"));
        assert_eq!(
            effective(&none, None).executor.as_deref(),
            Some(mold_jobs::LOCAL)
        );
        assert_eq!(
            effective(&graph, None),
            graph,
            "a recipe that names its executors is left alone"
        );
    }

    #[test]
    fn an_unbound_input_blames_the_recipe_and_an_unknown_key_the_machine() {
        assert_eq!(
            engine_failure(EngineError::UnboundInput {
                node: NodeId::new("a"),
                input: "poses".into(),
            })
            .exit,
            Exit::Recipe
        );
        assert_eq!(
            engine_failure(EngineError::UnknownExecutor {
                node: NodeId::new("a"),
                executor: "gpu".into(),
            })
            .exit,
            Exit::Config
        );
    }
}

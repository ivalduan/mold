//! Everything between "here is a graph" and "the engine is cooking it", shared by the
//! two hosts that run recipes: the `mold` CLI and the app. Sharing it is what makes
//! "the app and `mold run` produce identical outputs" structural rather than tested-for.
//!
//! - [`Host`]: what this machine offers: worker manifests and MSA providers, and the
//!   node registry built against them.
//! - [`prepare`]: from a graph to a ready [`Run`]: the effective executor keys, the
//!   ADR-0014 consent gate, executor profiles, the run directory and its cache, and
//!   the engine with the executors attached. What it has to tell the user (warnings,
//!   what leaves this machine) goes to a [`Notice`] callback, **in order and before
//!   anything is sent**, so a CLI can print it as it comes and an app can show it.
//! - [`provenance`]: what answered, per node, for writing the recipe back.
//!
//! It never prints, never exits and has no opinion on exit codes: errors carry an
//! [`ErrorKind`] the CLI maps to one. No GPUI, no async runtime.

pub mod envs;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mold_graph::{
    CacheEvent, CookOptions, Engine, EngineError, Graph, ItemGraph, NodeData, NodeId, ParamValue,
    Registry, RunDirCache, Unpersisted, WorkItem,
};
use mold_jobs::{Executors, Manifest, ProfileSources, Profiles, Target, Workers};
use mold_nodes::{MsaDestination, MsaProviders, NodeEnv};
use mold_recipe::{Provenance, Recipe, RecipeError};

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

// ---- errors and notices -------------------------------------------------------------

/// Which party is at fault. A CLI maps each to its own exit code; an app to how it
/// reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// What the caller asked for cannot work (e.g. an unsaved graph and no run
    /// directory).
    Usage,
    /// The recipe or graph is invalid: syntax, an unknown key, a bad value, an unbound
    /// input.
    Recipe,
    /// This machine is misconfigured: an unknown executor key, an invalid profile file
    /// or an invalid worker manifest. Nothing was cooked.
    Config,
    /// A file could not be read or written.
    Io,
    /// The graph would send data off this machine and nothing allowed it (ADR-0014 §3).
    /// **Nothing was sent.**
    Consent,
}

/// An error that stops a run before or while it cooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn io(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Io, message)
    }

    fn config(e: impl fmt::Display) -> Self {
        Self::new(ErrorKind::Config, e.to_string())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// Something [`prepare`] has to tell the user, in the order it happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// The run goes ahead, but something is probably wrong (an unknown worker).
    Warning(String),
    /// Data leaves this machine, and where it goes. Product principle #4: shown
    /// whatever the verbosity, before the first item is sent.
    Leaves(String),
    /// Anything else worth a line (an override that did not apply).
    Note(String),
}

impl Notice {
    pub fn text(&self) -> &str {
        match self {
            Self::Warning(t) | Self::Leaves(t) | Self::Note(t) => t,
        }
    }
}

// ---- the host -----------------------------------------------------------------------

/// What this machine offers a run: worker manifests and MSA providers.
#[derive(Debug, Clone)]
pub struct Host {
    pub workers: Arc<Workers>,
    pub providers: Arc<MsaProviders>,
}

impl Host {
    pub fn new(workers: Arc<Workers>, providers: Arc<MsaProviders>) -> Self {
        Self { workers, providers }
    }

    /// The worker manifests in `explicit`, else `$MOLD_WORKERS`, else the nearest
    /// `workers/` directory at or above this executable; and this build's MSA
    /// providers. See [`load_workers`].
    pub fn discover(explicit: Option<&Path>) -> Result<Self, Error> {
        let workers = load_workers(explicit)?;
        let providers = NodeEnv::new().with_workers(workers.clone()).msa_providers();
        Ok(Self::new(workers, providers))
    }

    /// The node environment for this host, with **no network access** and no MSA
    /// cache: right for loading, validating and editing a graph, never for sending.
    pub fn env(&self) -> NodeEnv {
        NodeEnv::new()
            .with_workers(self.workers.clone())
            .with_msa_providers(self.providers.clone())
    }

    /// Every node kind of this build, for loading and editing. A run gets its own
    /// registry from [`prepare`], with the network access and MSA cache it was given;
    /// the specs are the same.
    pub fn registry(&self) -> Arc<Registry> {
        Arc::new(self.env().registry())
    }

    /// Parse a recipe read from `path` (only used in messages) against `registry`.
    pub fn parse_recipe(text: &str, path: &Path, registry: &Registry) -> Result<Recipe, Error> {
        mold_recipe::from_toml_with(text, registry)
            .map_err(|e| Error::new(ErrorKind::Recipe, recipe_error(path, &e)))
    }

    /// Read and parse the recipe at `path`.
    pub fn read_recipe(&self, path: &Path, registry: &Registry) -> Result<Recipe, Error> {
        let text = read_text(path)?;
        Self::parse_recipe(&text, path, registry)
    }

    /// Nodes whose `worker` parameter names a worker this machine does not define. The
    /// cook would fail on it; saying so up front costs nothing.
    pub fn worker_warnings(&self, graph: &Graph, registry: &Registry) -> Vec<String> {
        let mut out = Vec::new();
        for (id, node) in &graph.nodes {
            let Some(name) = worker_param(registry, node) else {
                continue;
            };
            if self.workers.get(&name).is_none() {
                let known: Vec<&str> = self.workers.names().collect();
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

    /// Where the MSA nodes among `nodes` (all of them for `None`) would send a
    /// sequence. Sends nothing to find out.
    pub fn network_destinations(
        &self,
        graph: &Graph,
        registry: &Registry,
        nodes: Option<&BTreeSet<NodeId>>,
    ) -> Vec<MsaDestination> {
        mold_nodes::msa_destinations(graph, registry, &self.providers)
            .into_iter()
            .filter(|d| nodes.is_none_or(|r| r.contains(&d.node)))
            .collect()
    }

    /// The nodes among `nodes` (all of them for `None`) whose worker has a `uv`
    /// environment that is not installed here, as (node, worker). Such a run is
    /// refused before cooking ([`prepare`]); nothing installs it but the user
    /// (ADR-0015 §4).
    pub fn missing_environments(
        &self,
        graph: &Graph,
        registry: &Registry,
        nodes: Option<&BTreeSet<NodeId>>,
    ) -> Vec<(NodeId, String)> {
        let missing: BTreeSet<String> = self
            .workers
            .missing_environments()
            .into_iter()
            .map(|m| m.worker)
            .collect();
        graph
            .nodes
            .iter()
            .filter(|(id, _)| nodes.is_none_or(|r| r.contains(*id)))
            .filter_map(|(id, node)| {
                // A declared kind's worker is its manifest; a built-in worker node
                // names its own in the `worker` parameter.
                let w = mold_nodes::declared_worker(&self.workers, &node.kind)
                    .map(str::to_string)
                    .or_else(|| worker_param(registry, node))?;
                missing.contains(&w).then(|| (id.clone(), w))
            })
            .collect()
    }
}

/// The refusal for a run whose workers' environments are not installed: which nodes,
/// which workers, and the command that installs them. `None` when nothing is missing.
pub fn missing_environments_error(missing: &[(NodeId, String)]) -> Option<Error> {
    if missing.is_empty() {
        return None;
    }
    let nodes: Vec<String> = missing
        .iter()
        .map(|(n, w)| format!("node `{n}` (worker `{w}`)"))
        .collect();
    let workers: BTreeSet<&str> = missing.iter().map(|(_, w)| w.as_str()).collect();
    let workers: Vec<&str> = workers.into_iter().collect();
    Some(Error::new(
        ErrorKind::Config,
        format!(
            "{} {} a Python environment that is not installed on this machine. \
             Install it with `mold workers sync {}` (it {}). Nothing was run.",
            nodes.join(", "),
            if missing.len() == 1 { "needs" } else { "need" },
            workers.join(" "),
            envs::WHAT_IT_DOWNLOADS,
        ),
    ))
}

/// The text of the file at `path`, with a message that names it.
pub fn read_text(path: &Path) -> Result<String, Error> {
    std::fs::read_to_string(path)
        .map_err(|e| Error::io(format!("cannot read {}: {e}", display(path))))
}

/// `<path>:<line>:<column>: <message>`, the shape an editor can jump to.
pub fn recipe_error(path: &Path, e: &RecipeError) -> String {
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
pub fn load_workers(explicit: Option<&Path>) -> Result<Arc<Workers>, Error> {
    let dir = match explicit {
        Some(d) => Some(d.to_path_buf()),
        None => workers_dir(),
    };
    let workers = match &dir {
        Some(d) => Workers::load_dir(d).map_err(Error::config)?,
        // No manifests: a recipe still loads, validates and replays, as long as no
        // node needs a worker.
        None => Workers::new(),
    };
    // A node kind a worker declares that this build cannot register (it clashes
    // with a built-in kind) is a bad manifest, reported like any other.
    let problems = mold_nodes::check_workers(&workers);
    if !problems.is_empty() {
        return Err(Error::config(problems.join("; ")));
    }
    let workers = workers.with_search_path(search_path());
    Ok(Arc::new(match envs::env_root() {
        Some(root) => workers.with_env_root(root),
        None => workers,
    }))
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

// ---- where things go ----------------------------------------------------------------

/// `<recipe dir>/.mold-cache/<recipe stem>`: beside the recipe, so a second run over
/// the same recipe is a cache hit, and git-ignored.
pub fn default_run_dir(recipe: &Path) -> PathBuf {
    let stem = recipe
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "recipe".to_string());
    recipe_dir(recipe).join(CACHE_DIR).join(stem)
}

/// `<recipe dir>/.mold-msa`: alignments the MSA Query node fetched, keyed by the
/// sequence hash, beside the recipe (ADR-0014 §4).
pub fn msa_cache_dir(recipe: &Path) -> PathBuf {
    recipe_dir(recipe).join(MSA_CACHE_DIR)
}

fn recipe_dir(recipe: &Path) -> &Path {
    recipe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// A path with forward slashes, so a message reads the same on every platform.
pub fn display(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

// ---- the graph that runs ------------------------------------------------------------

/// The graph as it will run. `executor` replaces the recipe's default **and** every
/// per-node override (the "just run it here" escape hatch), and a recipe that names no
/// executor runs on the local one: in process there is no run directory, so a worker
/// node would have nowhere to run (ADR-0009 §2).
pub fn effective(graph: &Graph, executor: Option<&str>) -> Graph {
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

/// The nodes a cook of `targets` actually touches: the targets and everything they
/// depend on. `None` = no targets, so every node cooks.
pub fn reachable(graph: &Graph, targets: &[NodeId]) -> Option<BTreeSet<NodeId>> {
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
pub fn worker_param(registry: &Registry, node: &NodeData) -> Option<String> {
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

// ---- consent and announcements ------------------------------------------------------

/// Product principle #4 for the MSA node: refuse when nothing allowed it, else say
/// where each sequence is going **before** it goes (ADR-0014 §3, product owner
/// 2026-11-30).
///
/// Refusing on what the *graph names*, rather than on whether this particular run
/// would have hit a cache, is deliberate: it fails closed, it gives the same answer on
/// a cold machine as on a warm one, and a recipe that is meant to query costs one flag.
pub fn consent(destinations: &[MsaDestination], allowed: bool) -> Result<Vec<Notice>, Error> {
    if destinations.is_empty() {
        return Ok(Vec::new());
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
        return Err(Error::new(ErrorKind::Consent, message));
    }
    Ok(destinations
        .iter()
        .map(|d| {
            Notice::Leaves(format!(
                "node `{}` queries the `{}` MSA provider at {}: the receptor sequence \
                 leaves this machine",
                d.node, d.provider, d.endpoint
            ))
        })
        .collect())
}

/// Product principle #4 for executors: one notice per remote key the graph uses.
pub fn remote_announcements(executors: &Executors, graph: &Graph) -> Vec<Notice> {
    let users = Executors::keys(graph);
    executors
        .remote_keys(graph)
        .into_iter()
        .map(|key| {
            let host = match executors.profiles().get(&key).map(|p| &p.target) {
                Some(Target::Ssh(t)) => t.destination(),
                _ => "another machine".to_string(),
            };
            Notice::Leaves(format!(
                "executor `{key}` runs on {host}: the inputs of {} leave this machine",
                users
                    .get(&key)
                    .map(|u| u.join(", "))
                    .unwrap_or_else(|| "this recipe".into())
            ))
        })
        .collect()
}

// ---- executors ----------------------------------------------------------------------

/// Override `slots` for every **local** executor key this graph names. A profile is
/// re-emitted with the new value rather than mutated, because what a key means is
/// `jobs`' to decide; a remote key keeps its own slot count (changing it would change
/// what another machine is asked to do), which is reported as a [`Notice::Note`].
pub fn set_slots(
    profiles: &mut Profiles,
    graph: &Graph,
    slots: u32,
    notices: &mut dyn FnMut(Notice),
) -> Result<(), Error> {
    let source = Path::new("the --jobs override");
    for key in Executors::keys(graph).into_keys() {
        let Some(p) = profiles.get(&key) else {
            continue;
        };
        let wsl = match &p.target {
            Target::Local { wsl } => wsl.clone(),
            Target::Ssh(t) => {
                notices(Notice::Note(format!(
                    "--jobs does not apply to the remote executor `{key}` ({}); \
                     it keeps its {} slots",
                    t.destination(),
                    p.slots
                )));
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
        profiles.add_toml(&text, source).map_err(Error::config)?;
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

// ---- preparing a run ----------------------------------------------------------------

/// How to run a graph. The defaults are a local, offline run beside the recipe.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Where the recipe lives. The default run directory and the MSA cache sit beside
    /// it. `None` for a graph never saved, which then needs `run_dir`.
    pub recipe: Option<PathBuf>,
    /// Item cache and worker run directories. Default: [`default_run_dir`].
    pub run_dir: Option<PathBuf>,
    /// Run **every** node on this executor key (see [`effective`]).
    pub executor: Option<String>,
    /// Concurrent slots for the local executor keys the graph names (see [`set_slots`]).
    pub jobs: Option<u32>,
    /// Let an MSA provider send the receptor sequence where the graph says. Only the
    /// person running the graph can grant this: a recipe never does (ADR-0014).
    pub allow_network: bool,
    /// Cook only these nodes and what they need; empty = every node. The caller checks
    /// that they exist.
    pub targets: Vec<NodeId>,
}

/// A graph ready to cook: everything checked, nothing sent yet.
#[derive(Debug)]
pub struct Run {
    /// The graph as it runs ([`effective`]): what the caller passed, with the executor
    /// keys resolved. Save the caller's graph, never this one.
    pub graph: Graph,
    pub targets: Vec<NodeId>,
    /// The registry this run cooks with: the host's kinds, with this run's network
    /// access and MSA cache.
    pub registry: Arc<Registry>,
    pub engine: Engine,
    pub cache: Arc<RunDirCache>,
    pub executors: Executors,
    pub run_dir: PathBuf,
}

/// From a graph to a [`Run`], in the order the user should hear about it: the run
/// directory (an unsaved graph without one is refused first), worker warnings, then
/// what leaves this machine (or the refusal), then executor profiles, the remote
/// announcements and the engine. Every notice is delivered before anything is
/// scheduled; nothing leaves this machine during `prepare`.
pub fn prepare(
    host: &Host,
    graph: &Graph,
    opts: &RunOptions,
    notices: &mut dyn FnMut(Notice),
) -> Result<Run, Error> {
    let run_dir = match (&opts.run_dir, &opts.recipe) {
        (Some(dir), _) => dir.clone(),
        (None, Some(recipe)) => default_run_dir(recipe),
        (None, None) => {
            return Err(Error::new(
                ErrorKind::Usage,
                "a graph that was never saved needs a run directory",
            ));
        }
    };

    let mut env = host.env().allow_network(opts.allow_network);
    if let Some(recipe) = &opts.recipe {
        env = env.with_msa_cache(msa_cache_dir(recipe));
    }
    let registry = Arc::new(env.registry());

    // The graph that runs. The one that is *saved* stays as the caller has it, so an
    // override never leaks into a saved recipe.
    let graph = effective(graph, opts.executor.as_deref());
    for w in host.worker_warnings(&graph, &registry) {
        notices(Notice::Warning(w));
    }

    // Product principle #4, before anything is scheduled: refuse, or say where the
    // sequence is going. Targets narrow it, because a node that will not cook sends
    // nothing.
    let reaching = reachable(&graph, &opts.targets);
    // A worker whose environment is not installed would fail every item it gets;
    // refuse now and name the install, which is the user's to start (ADR-0015 §4).
    if let Some(e) =
        missing_environments_error(&host.missing_environments(&graph, &registry, reaching.as_ref()))
    {
        return Err(e);
    }
    let destinations = host.network_destinations(&graph, &registry, reaching.as_ref());
    for n in consent(&destinations, opts.allow_network)? {
        notices(n);
    }

    let mut profiles = Profiles::load(&ProfileSources::from_env()).map_err(Error::config)?;
    if let Some(slots) = opts.jobs {
        set_slots(&mut profiles, &graph, slots, notices)?;
    }

    let executors = Executors::new(profiles, host.workers.clone(), run_dir.join("runs"));
    // An unknown key, a profile this build cannot run, a missing manifest: fail here,
    // before a single item is sent anywhere.
    executors.check(&graph).map_err(Error::config)?;
    for n in remote_announcements(&executors, &graph) {
        notices(n);
    }

    let codecs = Arc::new(mold_nodes::codecs());
    let cache = Arc::new(RunDirCache::open(&run_dir, codecs).map_err(|e| {
        Error::io(format!(
            "cannot open run directory {}: {e}",
            display(&run_dir)
        ))
    })?);
    let engine = executors
        .attach(Engine::new(registry.clone(), cache.clone()), &graph)
        .map_err(Error::config)?;
    Ok(Run {
        graph,
        targets: opts.targets.clone(),
        registry,
        engine,
        cache,
        executors,
        run_dir,
    })
}

impl Run {
    /// Cook the targets (every node when there are none). Blocks; cancel through
    /// `opts.cancel` from another thread.
    pub fn cook(&self, opts: CookOptions<'_>) -> Result<ItemGraph, Error> {
        self.engine
            .cook_with(&self.graph, &self.targets, opts)
            .map_err(engine_failure)
    }

    /// The cache's warnings since the last call, as sentences.
    pub fn cache_warnings(&self) -> Vec<String> {
        self.cache.take_events().iter().map(cache_event).collect()
    }
}

/// Whose fault a failed cook is.
pub fn engine_failure(e: EngineError) -> Error {
    match e {
        EngineError::UnknownExecutor { .. } => Error::config(e),
        // An unbound input or an invalid graph: saving a half-wired graph is legal,
        // cooking one is not, so the recipe is what is wrong.
        other => Error::new(ErrorKind::Recipe, other.to_string()),
    }
}

/// A cache event as a sentence for the user.
pub fn cache_event(e: &CacheEvent) -> String {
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

// ---- provenance ---------------------------------------------------------------------

/// What answered, per node: the worker a node ran and the model its manifest pins
/// (`crates/nodes/CLAUDE.md`: the model version is a manifest field, never a param),
/// and for an MSA node the provider, endpoint and depth. Records of nodes that did not
/// run are left as `recipe` had them.
pub fn provenance(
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
mod tests;

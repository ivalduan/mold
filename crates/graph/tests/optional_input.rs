//! Optional input ports: a declared input that need not be connected.
//!
//! ```text
//! ligands -> cofold -> gate          `cofold.msa` is an optional broadcast input
//! msa ------^ (optional)
//! ```
//!
//! What is claimed here: an unconnected optional input validates, is silent in
//! `unbound_inputs` and still cooks; a connected one behaves as any broadcast input;
//! the two key differently and each keys the same way on every run, so connecting the
//! port later re-cooks that node and its dependants and nothing else; and a required
//! input left unconnected still fails exactly as before.

use std::sync::{Arc, Mutex};

use mold_graph::*;

type Log = Arc<Mutex<Vec<String>>>;
type CookFn = dyn Fn(&CookContext<'_>) -> Result<Outputs, NodeError> + Send + Sync;

/// A processor assembled from closures. Logs every cook by node id.
struct TestNode {
    spec: NodeSpec,
    items: Option<i64>,
    cook: Box<CookFn>,
    log: Log,
}

impl Processor for TestNode {
    fn spec(&self) -> NodeSpec {
        self.spec.clone()
    }
    fn generate(&self, _ctx: &GenerateContext<'_>) -> Result<Vec<NewItem>, NodeError> {
        match self.items {
            None => Ok(vec![NewItem::work()]),
            Some(n) => Ok((0..n).map(|i| NewItem::work().attr("ligand", i)).collect()),
        }
    }
    fn cook(&self, ctx: &CookContext<'_>) -> Result<Outputs, NodeError> {
        self.log.lock().unwrap().push(ctx.item.node.to_string());
        (self.cook)(ctx)
    }
}

fn node(
    spec: NodeSpec,
    log: &Log,
    cook: impl Fn(&CookContext<'_>) -> Result<Outputs, NodeError> + Send + Sync + 'static,
) -> TestNode {
    TestNode {
        spec,
        items: None,
        cook: Box::new(cook),
        log: log.clone(),
    }
}

/// A partitioner over `Msa` that makes exactly one, **empty** partition: one upstream
/// item, no members, so downstream the port is connected and carries no value.
struct EmptyPartition;

impl Partitioner for EmptyPartition {
    fn spec(&self) -> NodeSpec {
        NodeSpec::new("drop_all")
            .input("in", PortType::Msa)
            .output("out", PortType::Msa)
    }
    fn partition(
        &self,
        _params: &Params,
        _items: &[ItemView<'_>],
    ) -> Result<Vec<Partition>, NodeError> {
        Ok(vec![Partition::default()])
    }
}

/// `ligands` (2 items) -> `cofold` (optional `msa`) -> `gate`, plus an `msa` source,
/// a `table` source (for the type check) and `drop_all`.
fn registry(log: &Log) -> Registry {
    let mut r = Registry::new();
    let (ls, ms, ps) = (PortType::LigandSet, PortType::Msa, PortType::PoseSet);

    let mut ligands = node(
        NodeSpec::new("ligands").output("ligands", ls),
        log,
        move |ctx| {
            let i = ctx.attrs.get("ligand").cloned();
            let ParamValue::Int(i) = i.expect("generated attribute") else {
                unreachable!()
            };
            Ok(Outputs::new().with("ligands", Value::new(ls, i)))
        },
    );
    ligands.items = Some(2);
    r.processor(ligands).unwrap();

    r.processor(node(
        NodeSpec::new("msa")
            .output("msa", ms)
            .param(ParamSpec::new("depth", 10i64)),
        log,
        move |ctx| Ok(Outputs::new().with("msa", Value::new(ms, ctx.params.int("depth")?))),
    ))
    .unwrap();

    r.processor(node(
        NodeSpec::new("table").output("out", PortType::Table),
        log,
        |_| Ok(Outputs::new().with("out", Value::new(PortType::Table, 0i64))),
    ))
    .unwrap();

    // The consumer: it reports in an attribute what it saw on the optional port.
    r.processor(node(
        NodeSpec::new("cofold")
            .input("ligands", ls)
            .optional_broadcast_input("msa", ms)
            .output("poses", ps),
        log,
        move |ctx| {
            let seen = match (ctx.inputs.is_connected("msa"), ctx.inputs.opt_all("msa")) {
                (false, None) => "absent".to_owned(),
                (true, Some([])) => {
                    assert!(ctx.inputs.opt_one("msa").is_err(), "0 values is not 1");
                    "empty".to_owned()
                }
                (true, Some(_)) => match ctx.opt_input::<i64>("msa")? {
                    Some(d) => format!("depth {d}"),
                    None => unreachable!("connected"),
                },
                (c, v) => panic!("is_connected {c} but opt_all {v:?}"),
            };
            let ligand: &i64 = ctx.input("ligands")?;
            Ok(Outputs::new()
                .with("poses", Value::new(ps, *ligand))
                .attr("msa", seen))
        },
    ))
    .unwrap();

    r.processor(node(
        NodeSpec::new("gate").input("poses", ps).output("poses", ps),
        log,
        move |ctx| {
            let p: &i64 = ctx.input("poses")?;
            Ok(Outputs::new().with("poses", Value::new(ps, *p)))
        },
    ))
    .unwrap();

    r.partitioner(EmptyPartition).unwrap();
    r
}

fn add(g: &mut Graph, reg: &Registry, id: &str, kind: &str) {
    g.apply(
        reg,
        Edit::AddNode {
            id: NodeId::new(id),
            node: NodeData::new(kind),
        },
    )
    .expect("node added");
}

fn connect_result(
    g: &mut Graph,
    reg: &Registry,
    from: &str,
    to: &str,
    input: &str,
) -> Result<Edit, GraphError> {
    g.apply(
        reg,
        Edit::Connect {
            from: from.into(),
            to: NodeId::new(to),
            input: input.to_owned(),
        },
    )
}

fn connect(g: &mut Graph, reg: &Registry, from: &str, to: &str, input: &str) {
    connect_result(g, reg, from, to, input).expect("connected");
}

/// `ligands -> cofold -> gate`, with `cofold.msa` left unconnected. Tests that want
/// it connected add an `msa` node themselves.
fn graph(reg: &Registry) -> Graph {
    let mut g = Graph::new();
    add(&mut g, reg, "ligands", "ligands");
    add(&mut g, reg, "cofold", "cofold");
    add(&mut g, reg, "gate", "gate");
    connect(&mut g, reg, "ligands.ligands", "cofold", "ligands");
    connect(&mut g, reg, "cofold.poses", "gate", "poses");
    g
}

/// An engine over the same registry the graph was validated against, with a fixed
/// pool of two threads (the tests never rely on how many run at once).
fn engine(reg: &Registry, cache: &Arc<dyn Cache>) -> Engine {
    Engine::new(Arc::new(reg.clone()), cache.clone())
        .with_executor(Arc::new(ThreadExecutor::new(2)))
}

fn attr_of(items: &ItemGraph, node: &str, index: &[u32]) -> String {
    let id = ItemId {
        node: NodeId::new(node),
        index: index.to_vec(),
    };
    match items.attrs(&id).expect("item exists").get("msa") {
        Some(ParamValue::Str(s)) => s.clone(),
        other => panic!("no `msa` attribute: {other:?}"),
    }
}

fn states(items: &ItemGraph, node: &str) -> Vec<ItemState> {
    items
        .items(&NodeId::new(node))
        .iter()
        .map(|i| i.state)
        .collect()
}

fn keys(items: &ItemGraph, node: &str) -> Vec<ContentHash> {
    items
        .items(&NodeId::new(node))
        .iter()
        .map(|i| i.key)
        .collect()
}

fn cooks(log: &Log, node: &str) -> usize {
    log.lock().unwrap().iter().filter(|n| *n == node).count()
}

/// `item id key` per line, sorted: the whole item graph's keying, as text.
fn key_lines(items: &ItemGraph) -> String {
    let mut lines: Vec<String> = items.all().map(|i| format!("{} {}", i.id, i.key)).collect();
    lines.sort();
    lines.join("\n")
}

#[test]
fn an_unconnected_optional_input_validates_and_is_silent_in_unbound_inputs() {
    let log = Log::default();
    let reg = registry(&log);
    let g = graph(&reg);

    assert_eq!(g.validate(&reg), Ok(()));
    assert_eq!(g.unbound_inputs(&reg), vec![]);
    assert!(
        !g.node(&NodeId::new("cofold"))
            .expect("node")
            .inputs
            .contains_key("msa"),
        "the recipe shape of an unconnected input is simply absent"
    );
}

#[test]
fn an_unconnected_optional_input_still_cooks_and_the_node_sees_no_value() {
    let log = Log::default();
    let reg = registry(&log);
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());
    let g = graph(&reg);

    let items = engine(&reg, &cache).cook(&g, &[]).expect("cooked");

    assert_eq!(items.generation_errors, vec![]);
    assert_eq!(states(&items, "cofold"), [ItemState::Cooked; 2]);
    assert_eq!(states(&items, "gate"), [ItemState::Cooked; 2]);
    assert_eq!(attr_of(&items, "cofold", &[0, 0]), "absent");
    assert_eq!(attr_of(&items, "cofold", &[1, 0]), "absent");
}

#[test]
fn a_connected_optional_input_is_seen_by_the_cook() {
    let log = Log::default();
    let reg = registry(&log);
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());
    let mut g = graph(&reg);
    add(&mut g, &reg, "msa", "msa");
    connect(&mut g, &reg, "msa.msa", "cofold", "msa");

    let items = engine(&reg, &cache).cook(&g, &[]).expect("cooked");

    assert_eq!(items.generation_errors, vec![]);
    assert_eq!(states(&items, "cofold"), [ItemState::Cooked; 2]);
    assert_eq!(attr_of(&items, "cofold", &[0, 0]), "depth 10");
    assert_eq!(attr_of(&items, "cofold", &[1, 0]), "depth 10");
}

/// Connected-but-empty is not absent: `is_connected` is true, `opt_all` is `Some([])`
/// and `opt_one` is an error.
#[test]
fn a_connected_optional_input_with_no_value_is_not_an_absent_one() {
    let log = Log::default();
    let reg = registry(&log);
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());
    let mut g = graph(&reg);
    add(&mut g, &reg, "msa", "msa");
    add(&mut g, &reg, "drop", "drop_all");
    connect(&mut g, &reg, "msa.msa", "drop", "in");
    connect(&mut g, &reg, "drop.out", "cofold", "msa");

    let items = engine(&reg, &cache).cook(&g, &[]).expect("cooked");

    assert_eq!(items.generation_errors, vec![]);
    assert_eq!(states(&items, "cofold"), [ItemState::Cooked; 2]);
    assert_eq!(attr_of(&items, "cofold", &[0, 0]), "empty");
}

#[test]
fn an_absent_optional_input_keys_differently_from_a_connected_one() {
    let log = Log::default();
    let reg = registry(&log);
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());

    let without = graph(&reg);
    let mut with = without.clone();
    add(&mut with, &reg, "msa", "msa");
    connect(&mut with, &reg, "msa.msa", "cofold", "msa");

    let e = engine(&reg, &cache);
    let a = e.generate(&without, &[]).expect("generated");
    let b = e.generate(&with, &[]).expect("generated");

    // The optional input is the only difference, so only cofold and its dependants move.
    assert_eq!(keys(&a, "ligands"), keys(&b, "ligands"));
    assert_ne!(keys(&a, "cofold"), keys(&b, "cofold"));
    assert_ne!(keys(&a, "gate"), keys(&b, "gate"));
    // Within one graph the items still key apart from each other (per-ligand).
    assert_ne!(keys(&a, "cofold")[0], keys(&a, "cofold")[1]);
}

/// Run to run: a fresh registry, a fresh engine and a fresh graph value find every
/// item of the first run in the cache. Nothing in the key depends on this process.
#[test]
fn the_key_of_an_absent_optional_input_is_stable_across_runs() {
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());

    let first = {
        let log = Log::default();
        let reg = registry(&log);
        let items = engine(&reg, &cache)
            .cook(&graph(&reg), &[])
            .expect("cooked");
        assert_eq!(cooks(&log, "cofold"), 2);
        keys(&items, "cofold")
    };

    let log = Log::default();
    let reg = registry(&log);
    let items = engine(&reg, &cache)
        .generate(&graph(&reg), &[])
        .expect("generated");

    assert_eq!(keys(&items, "cofold"), first);
    assert_eq!(states(&items, "cofold"), [ItemState::Cached; 2]);
    assert_eq!(states(&items, "gate"), [ItemState::Cached; 2]);
    assert_eq!(cooks(&log, "cofold"), 0, "generate cooks nothing");
}

/// The subtle one: connecting the optional input later must re-cook that node's items
/// and its dependants' — and only those. Disconnecting it again returns to the first
/// run's keys, so the absence is a stable key, not a one-off.
#[test]
fn connecting_an_optional_input_later_re_cooks_that_item_and_its_dependants_only() {
    let log = Log::default();
    let reg = registry(&log);
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());
    let mut g = graph(&reg);

    let before = engine(&reg, &cache).cook(&g, &[]).expect("cooked");
    assert_eq!(states(&before, "ligands"), [ItemState::Cooked; 2]);
    assert_eq!(cooks(&log, "ligands"), 2);
    assert_eq!(cooks(&log, "cofold"), 2);
    assert_eq!(cooks(&log, "gate"), 2);

    log.lock().unwrap().clear();
    add(&mut g, &reg, "msa", "msa");
    connect(&mut g, &reg, "msa.msa", "cofold", "msa");
    let after = engine(&reg, &cache).cook(&g, &[]).expect("cooked");

    assert_eq!(
        states(&after, "ligands"),
        [ItemState::Cached; 2],
        "nothing upstream of the connected port is dirtied"
    );
    assert_eq!(cooks(&log, "ligands"), 0);
    assert_eq!(states(&after, "cofold"), [ItemState::Cooked; 2]);
    assert_eq!(states(&after, "gate"), [ItemState::Cooked; 2]);
    assert_eq!(
        cooks(&log, "cofold"),
        2,
        "the optional input changed its key"
    );
    assert_eq!(
        cooks(&log, "gate"),
        2,
        "and its dependant's, through the chain"
    );
    assert_eq!(cooks(&log, "msa"), 1);
    assert_eq!(attr_of(&after, "cofold", &[0, 0]), "depth 10");

    // Disconnect: back to the keys (and results) of the first run, cooking nothing.
    log.lock().unwrap().clear();
    g.apply(
        &reg,
        Edit::Disconnect {
            node: NodeId::new("cofold"),
            input: "msa".to_owned(),
        },
    )
    .expect("disconnected");
    let again = engine(&reg, &cache).cook(&g, &[]).expect("cooked");

    assert_eq!(keys(&again, "cofold"), keys(&before, "cofold"));
    assert_eq!(keys(&again, "gate"), keys(&before, "gate"));
    assert_eq!(states(&again, "cofold"), [ItemState::Cached; 2]);
    assert_eq!(states(&again, "gate"), [ItemState::Cached; 2]);
    assert_eq!(log.lock().unwrap().len(), 0, "every item was a cache hit");
}

#[test]
fn a_required_input_left_unconnected_still_fails_exactly_as_before() {
    let log = Log::default();
    let reg = registry(&log);
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());
    let mut g = Graph::new();
    add(&mut g, &reg, "cofold", "cofold");
    add(&mut g, &reg, "msa", "msa");
    connect(&mut g, &reg, "msa.msa", "cofold", "msa");

    assert_eq!(g.validate(&reg), Ok(()), "unbound inputs are an edit state");
    assert_eq!(
        g.unbound_inputs(&reg),
        vec![(NodeId::new("cofold"), "ligands".to_owned())],
        "the required input is reported, the optional one is not"
    );
    assert_eq!(
        engine(&reg, &cache).cook(&g, &[]).err(),
        Some(EngineError::UnboundInput {
            node: NodeId::new("cofold"),
            input: "ligands".to_owned(),
        })
    );
    assert_eq!(
        engine(&reg, &cache)
            .cook(&g, &[])
            .expect_err("refused")
            .to_string(),
        "input `cofold.ligands` is not connected"
    );
}

#[test]
fn a_type_mismatched_connection_to_an_optional_input_is_still_refused() {
    let log = Log::default();
    let reg = registry(&log);
    let mut g = graph(&reg);
    add(&mut g, &reg, "table", "table");

    assert_eq!(
        connect_result(&mut g, &reg, "table.out", "cofold", "msa"),
        Err(GraphError::TypeMismatch {
            from: OutputRef::new("table", "out"),
            from_ty: PortType::Table,
            to: NodeId::new("cofold"),
            input: "msa".to_owned(),
            to_ty: PortType::Msa,
        })
    );
    assert!(
        !g.node(&NodeId::new("cofold"))
            .expect("node")
            .inputs
            .contains_key("msa"),
        "a refused edit leaves the graph untouched"
    );
}

/// Decided: only a broadcast input may be optional. A per-item input is what the node
/// fans out over, so an optional one would mean "generate no items".
#[test]
fn an_optional_per_item_input_is_refused_at_registration() {
    let log = Log::default();
    let mut r = Registry::new();

    let per_item = NodeSpec {
        kind: "bad".to_owned(),
        inputs: vec![PortSpec {
            name: "ligands".to_owned(),
            ty: PortType::LigandSet,
            mode: InputMode::PerItem,
            optional: true,
        }],
        outputs: vec![],
        params: vec![],
    };
    let err = r
        .processor(node(per_item, &log, |_| Ok(Outputs::new())))
        .expect_err("refused");
    assert!(
        err.0
            .contains("per-item input `ligands` cannot be optional"),
        "{err}"
    );

    let optional_output = NodeSpec {
        kind: "bad".to_owned(),
        inputs: vec![],
        outputs: vec![PortSpec {
            name: "poses".to_owned(),
            ty: PortType::PoseSet,
            mode: InputMode::PerItem,
            optional: true,
        }],
        params: vec![],
    };
    let err = r
        .processor(node(optional_output, &log, |_| Ok(Outputs::new())))
        .expect_err("refused");
    assert!(err.0.contains("output `poses` cannot be optional"), "{err}");

    assert!(r.get("bad").is_none(), "a refused spec registers nothing");
}

/// A partitioner's one input is per-item, so it can never be optional either.
#[test]
fn an_optional_partitioner_input_is_refused_at_registration() {
    struct OptionalIn;
    impl Partitioner for OptionalIn {
        fn spec(&self) -> NodeSpec {
            NodeSpec {
                kind: "bad_part".to_owned(),
                inputs: vec![PortSpec {
                    name: "in".to_owned(),
                    ty: PortType::Msa,
                    mode: InputMode::PerItem,
                    optional: true,
                }],
                outputs: vec![PortSpec {
                    name: "out".to_owned(),
                    ty: PortType::Msa,
                    mode: InputMode::PerItem,
                    optional: false,
                }],
                params: vec![],
            }
        }
        fn partition(
            &self,
            _params: &Params,
            _items: &[ItemView<'_>],
        ) -> Result<Vec<Partition>, NodeError> {
            Ok(vec![])
        }
    }

    let mut r = Registry::new();
    let err = r.partitioner(OptionalIn).expect_err("refused");
    assert!(err.0.contains("cannot be optional"), "{err}");
}

#[test]
fn the_spec_lists_its_optional_inputs() {
    let log = Log::default();
    let reg = registry(&log);
    let spec = reg.spec("cofold").expect("registered");

    let optional: Vec<&str> = spec.optional_inputs().map(|p| p.name.as_str()).collect();
    assert_eq!(optional, ["msa"]);
    assert!(!spec.input_port("ligands").expect("declared").optional);
    assert_eq!(spec.per_item_input().expect("declared").name, "ligands");
}

// ---- The same keys in another process -----------------------------------------------

/// Set (to a file path) when this test binary re-invokes itself as a second process.
const KEYS_CHILD: &str = "MOLD_GRAPH_OPTIONAL_KEYS_CHILD";

/// Stability the cache actually depends on: a *different process* must compute the
/// same keys for a graph whose optional input is unconnected, or a run directory
/// written by one process would be a wall of misses in the next.
#[test]
fn the_keys_of_an_absent_optional_input_are_the_same_in_another_process() {
    let log = Log::default();
    let reg = registry(&log);
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());
    let mine = key_lines(
        &engine(&reg, &cache)
            .generate(&graph(&reg), &[])
            .expect("generated"),
    );
    assert!(mine.contains("cofold[0.0]"), "{mine}");

    // Child mode: hand the parent this process's keys.
    if let Some(path) = std::env::var_os(KEYS_CHILD) {
        std::fs::write(path, &mine).expect("wrote the child's keys");
        return;
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after the epoch")
        .as_nanos();
    let file = std::env::temp_dir().join(format!(
        "mold-graph-optional-keys-{}-{nanos}.txt",
        std::process::id()
    ));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = Cleanup(file.clone());

    let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "the_keys_of_an_absent_optional_input_are_the_same_in_another_process",
            "--exact",
            "--test-threads=1",
        ])
        .env(KEYS_CHILD, &file)
        .status()
        .expect("ran the second process");
    assert!(status.success(), "second process failed: {status}");

    let theirs = std::fs::read_to_string(&file).expect("the child's keys");
    assert_eq!(theirs, mine);
}

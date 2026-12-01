use super::*;
use mold_graph::OutputRef;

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
fn without_permission_the_run_is_refused_with_both_ways_forward() {
    let fail = consent(&[destination("msa")], false).expect_err("refused");
    assert_eq!(fail.kind, ErrorKind::Consent);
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
}

#[test]
fn with_permission_the_provider_and_endpoint_are_announced() {
    let notices = consent(&[destination("msa")], true).expect("allowed");
    assert_eq!(notices.len(), 1);
    assert!(matches!(notices[0], Notice::Leaves(_)));
    for want in [
        "node `msa`",
        "`colabfold`",
        "https://api.colabfold.com",
        "leaves this machine",
    ] {
        assert!(
            notices[0].text().contains(want),
            "{:?} should mention {want:?}",
            notices[0]
        );
    }

    // Nothing to say when nothing would leave, allowed or not.
    for allowed in [true, false] {
        assert_eq!(consent(&[], allowed).expect("nothing to refuse"), []);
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

/// A host with no worker manifests and this build's providers.
fn host() -> Host {
    Host::new(Arc::new(Workers::new()), NodeEnv::new().msa_providers())
}

/// `load_structure → msa_query(colabfold)`: a graph that would send a sequence.
fn querying_graph() -> Graph {
    let mut graph = Graph::new();
    graph.nodes.insert(
        NodeId::new("receptor"),
        NodeData::new(mold_nodes::kinds::LOAD_STRUCTURE),
    );
    let mut msa = NodeData::new(mold_nodes::kinds::MSA_QUERY);
    msa.params
        .0
        .insert("provider".into(), ParamValue::Str("colabfold".into()));
    msa.inputs
        .insert("sequence".into(), OutputRef::new("receptor", "sequence"));
    graph.nodes.insert(NodeId::new("msa"), msa);
    graph
}

/// The refusal comes from `prepare` itself, so no host can forget it, and it comes
/// before the run directory or any profile is touched.
#[test]
fn prepare_refuses_a_querying_graph_without_permission_and_touches_nothing() {
    let dir = std::env::temp_dir().join(format!("mold-session-refuse-{}", std::process::id()));
    let run_dir = dir.join("run");
    let mut notices = Vec::new();
    let opts = RunOptions {
        run_dir: Some(run_dir.clone()),
        ..RunOptions::default()
    };
    let fail =
        prepare(&host(), &querying_graph(), &opts, &mut |n| notices.push(n)).expect_err("refused");
    assert_eq!(fail.kind, ErrorKind::Consent);
    assert!(fail.message.contains("node `msa`"), "{}", fail.message);
    assert_eq!(notices, [], "nothing announced: nothing is going anywhere");
    assert!(!run_dir.exists(), "the run directory was not created");

    // Narrowed away from the MSA node, the same graph needs no permission; it gets as
    // far as the machine's profiles, which this test does not depend on.
    let targets = RunOptions {
        run_dir: Some(run_dir.clone()),
        targets: vec![NodeId::new("receptor")],
        ..RunOptions::default()
    };
    if let Err(e) = prepare(&host(), &querying_graph(), &targets, &mut |_| {}) {
        assert_ne!(e.kind, ErrorKind::Consent, "{e}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unsaved_graph_needs_a_run_directory() {
    let mut notices = Vec::new();
    let fail = prepare(
        &host(),
        &querying_graph(),
        &RunOptions::default(),
        &mut |n| notices.push(n),
    )
    .expect_err("no run directory");
    assert_eq!(fail.kind, ErrorKind::Usage);
    assert_eq!(notices, []);
}

#[test]
fn an_unknown_worker_is_a_warning_not_an_error() {
    let mut graph = Graph::new();
    let mut node = NodeData::new(mold_nodes::kinds::COFOLD);
    node.params
        .0
        .insert("worker".into(), ParamValue::Str("boltz9".into()));
    graph.nodes.insert(NodeId::new("cofold"), node);
    let h = host();
    let warnings = h.worker_warnings(&graph, &h.registry());
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("`boltz9`"), "{warnings:?}");
    assert!(warnings[0].contains("no manifests found"), "{warnings:?}");
}

/// ADR-0015 §4: a run whose worker has no installed environment is refused before
/// anything is created, naming the node, the worker and the install command; and
/// targets that leave that node out are not refused for it.
#[test]
fn a_missing_uv_environment_refuses_the_run_and_names_the_install() {
    let root = std::env::temp_dir().join(format!("mold-session-uv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("workers").join("pychem");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(mold_jobs::MANIFEST_FILE),
        "name = \"pychem\"\nexecutable = \"python -m x\"\nenvironment = \"uv\"\n\
         needs_gpu = false\nmodel = \"rdkit\"\n",
    )
    .unwrap();
    std::fs::write(dir.join(mold_jobs::UV_PROJECT_FILE), "[project]\n").unwrap();
    std::fs::write(dir.join(mold_jobs::UV_LOCK_FILE), "version = 1\n").unwrap();
    let workers = Arc::new(
        Workers::load_dir(&root.join("workers"))
            .unwrap()
            .with_env_root(root.join("envs")),
    );
    let h = Host::new(workers.clone(), NodeEnv::new().msa_providers());

    let mut graph = Graph::new();
    graph.nodes.insert(
        NodeId::new("receptor"),
        NodeData::new(mold_nodes::kinds::LOAD_STRUCTURE),
    );
    let mut node = NodeData::new(mold_nodes::kinds::COFOLD);
    node.params
        .0
        .insert("worker".into(), ParamValue::Str("pychem".into()));
    graph.nodes.insert(NodeId::new("prep"), node);

    let run_dir = root.join("run");
    let opts = RunOptions {
        run_dir: Some(run_dir.clone()),
        ..RunOptions::default()
    };
    let mut notices = Vec::new();
    let fail = prepare(&h, &graph, &opts, &mut |n| notices.push(n)).expect_err("refused");
    assert_eq!(fail.kind, ErrorKind::Config);
    for want in [
        "node `prep` (worker `pychem`)",
        "not installed",
        "mold workers sync pychem",
        "no structure or sequence data is sent",
        "Nothing was run",
    ] {
        assert!(
            fail.message.contains(want),
            "{:?} should mention {want:?}",
            fail.message
        );
    }
    assert!(!run_dir.exists(), "the run directory was not created");

    // Narrowed away from that node, the run is not refused for it.
    assert_eq!(
        h.missing_environments(
            &graph,
            &h.registry(),
            reachable(&graph, &[NodeId::new("receptor")]).as_ref()
        ),
        []
    );

    // Installed (as the installer leaves it), nothing is missing.
    let env = workers.env_dir(workers.get("pychem").unwrap()).unwrap();
    std::fs::create_dir_all(&env).unwrap();
    std::fs::write(env.join(mold_jobs::ENV_MARKER_FILE), "").unwrap();
    assert_eq!(h.missing_environments(&graph, &h.registry(), None), []);
    let _ = std::fs::remove_dir_all(&root);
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
    let notices = remote_announcements(&e, &graph_of("local", &[("cofold-1", "gpu-box")]));
    assert_eq!(notices.len(), 1);
    assert!(matches!(notices[0], Notice::Leaves(_)));
    for want in [
        "`gpu-box`",
        "alice@gpu.lab",
        "node `cofold-1`",
        "leave this machine",
    ] {
        assert!(
            notices[0].text().contains(want),
            "{:?} should mention {want:?}",
            notices[0]
        );
    }

    assert_eq!(
        remote_announcements(&e, &graph_of("local", &[("cofold-1", "wsl")])),
        [],
        "nothing leaves the machine, so nothing is said"
    );
}

#[test]
fn jobs_overrides_local_slots_and_leaves_a_remote_profile_alone() {
    let mut p = profiles();
    let graph = graph_of("local", &[("a", "gpu-box"), ("b", "wsl")]);
    let mut notices = Vec::new();
    set_slots(&mut p, &graph, 3, &mut |n| notices.push(n)).expect("a re-emittable profile");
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
    assert_eq!(notices.len(), 1);
    assert!(matches!(notices[0], Notice::Note(_)));
    assert!(
        notices[0].text().contains("--jobs does not apply"),
        "{notices:?}"
    );
    assert!(notices[0].text().contains("alice@gpu.lab"), "{notices:?}");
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
        .kind,
        ErrorKind::Recipe
    );
    assert_eq!(
        engine_failure(EngineError::UnknownExecutor {
            node: NodeId::new("a"),
            executor: "gpu".into(),
        })
        .kind,
        ErrorKind::Config
    );
}

/// ADR-0015 §6: a node kind a `uv` worker declares is known to need that worker
/// before the run, so its missing environment refuses the run like any worker node;
/// and a declared kind that clashes with a built-in fails the workers' load.
#[test]
fn a_declared_kind_needs_its_worker_and_may_not_shadow_a_built_in() {
    let root = std::env::temp_dir().join(format!("mold-session-decl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let write = |kind: &str| {
        let dir = root.join("workers").join("pychem");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(mold_jobs::MANIFEST_FILE),
            format!(
                "name = \"pychem\"\nexecutable = \"python -m x\"\nenvironment = \"uv\"\n\
                 needs_gpu = false\nmodel = \"rdkit\"\n\n[[node]]\nkind = \"{kind}\"\n\
                 inputs = [{{ name = \"ligands\", type = \"LigandSet\" }}]\n\
                 outputs = [{{ name = \"ligands\", type = \"LigandSet\" }}]\n"
            ),
        )
        .unwrap();
        std::fs::write(dir.join(mold_jobs::UV_PROJECT_FILE), "[project]\n").unwrap();
        std::fs::write(dir.join(mold_jobs::UV_LOCK_FILE), "version = 1\n").unwrap();
    };

    write("prepare_ligands");
    let workers = load_workers(Some(&root.join("workers"))).expect("a valid manifest");
    let h = Host::new(workers, NodeEnv::new().msa_providers());
    let mut graph = Graph::new();
    graph
        .nodes
        .insert(NodeId::new("prep"), NodeData::new("prepare_ligands"));
    assert_eq!(
        h.missing_environments(&graph, &h.registry(), None),
        [(NodeId::new("prep"), "pychem".to_string())]
    );

    write(mold_nodes::kinds::POSE_GATE);
    let e = load_workers(Some(&root.join("workers"))).expect_err("a clash");
    assert_eq!(e.kind, ErrorKind::Config);
    assert!(e.message.contains("built into Mold"), "{e}");
    let _ = std::fs::remove_dir_all(&root);
}

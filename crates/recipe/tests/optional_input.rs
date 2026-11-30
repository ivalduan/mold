//! An unconnected **optional** input needs no format change: FORMAT.md already says
//! "Unconnected inputs are simply absent", and an optional one is exactly that.
//!
//! This test belongs to the `mold-graph` change that added optional input ports
//! (`PortSpec::optional`, `NodeSpec::optional_broadcast_input`): it pins that a graph
//! with such a port left unconnected round-trips through `to_toml`/`from_toml_with`
//! unchanged, and that the port's absence is not written anywhere.

use mold_graph::{
    CookContext, Graph, NodeData, NodeError, NodeId, NodeSpec, OutputRef, Outputs, PortType,
    Processor, Registry,
};
use mold_recipe::{Recipe, from_toml, from_toml_with};

struct Stub(NodeSpec);

impl Processor for Stub {
    fn spec(&self) -> NodeSpec {
        self.0.clone()
    }
    fn cook(&self, _: &CookContext<'_>) -> Result<Outputs, NodeError> {
        Err(NodeError::msg("test stub: specs only"))
    }
}

/// `load_ligands -> cofold`, where `cofold.msa` is an optional broadcast input and
/// `msa_query` is a kind nothing has to use.
fn registry() -> Registry {
    let mut reg = Registry::new();
    for spec in [
        NodeSpec::new("load_ligands").output("ligands", PortType::LigandSet),
        NodeSpec::new("msa_query").output("msa", PortType::Msa),
        NodeSpec::new("cofold")
            .input("ligands", PortType::LigandSet)
            .optional_broadcast_input("msa", PortType::Msa)
            .output("poses", PortType::PoseSet),
    ] {
        reg.processor(Stub(spec)).expect("valid stub spec");
    }
    reg
}

fn graph() -> Graph {
    let mut g = Graph::new();
    g.nodes
        .insert(NodeId::new("load_ligands-1"), NodeData::new("load_ligands"));
    let mut cofold = NodeData::new("cofold");
    cofold.inputs.insert(
        "ligands".to_owned(),
        OutputRef::new("load_ligands-1", "ligands"),
    );
    g.nodes.insert(NodeId::new("cofold-1"), cofold);
    g
}

#[test]
fn an_unconnected_optional_input_round_trips_and_is_simply_absent() {
    let reg = registry();
    let g = graph();
    assert_eq!(g.validate(&reg), Ok(()));
    assert_eq!(g.unbound_inputs(&reg), vec![]);

    let text = Recipe::new(g.clone()).to_toml();
    assert!(
        !text.contains("msa"),
        "an unconnected optional input writes nothing:\n{text}"
    );

    let back = from_toml_with(&text, &reg).expect("reads against the registry");
    assert_eq!(back.graph, g);
    assert_eq!(back.to_toml(), text, "the text is a fixed point");
    assert_eq!(from_toml(&text).expect("reads without a registry").graph, g);
}

#[test]
fn connecting_the_optional_input_round_trips_too() {
    let reg = registry();
    let mut g = graph();
    g.nodes
        .insert(NodeId::new("msa_query-1"), NodeData::new("msa_query"));
    g.nodes
        .get_mut(&NodeId::new("cofold-1"))
        .expect("node")
        .inputs
        .insert("msa".to_owned(), OutputRef::new("msa_query-1", "msa"));
    assert_eq!(g.validate(&reg), Ok(()));

    let text = Recipe::new(g.clone()).to_toml();
    assert!(text.contains("msa = \"msa_query-1.msa\""), "{text}");
    assert_eq!(from_toml_with(&text, &reg).expect("reads").graph, g);
}

//! `load_table` and `split_ligands`, the two built-ins around a worker node that makes
//! a whole ligand set in one run (ADR-0015 §7):
//!
//! ```text
//! load_table (ligands.smi) ─► smiles_to_ligands ─► … ─► split_ligands ─► cofold
//! ```

mod common;

use std::sync::Arc;

use mold_graph::{
    AttrValue, CookContext, Editor, Engine, ItemState, MemoryCache, NodeError, NodeId, NodeSpec,
    OutputRef, Outputs, ParamValue, PortType, Processor, Value,
};
use mold_nodes::{LigandSet, kinds};
use polars::prelude::{DataFrame, DataType};

fn id(s: &str) -> NodeId {
    NodeId::new(s)
}

#[test]
fn load_table_reads_the_smiles_fixture_with_named_columns() {
    let reg = Arc::new(mold_nodes::registry());
    let mut ed = Editor::new(reg.clone());
    ed.add_node_with_id("smiles", kinds::LOAD_TABLE).unwrap();
    let path = common::fixture("egfr/ligands.smi");
    ed.set_param(&id("smiles"), "path", path.to_str().unwrap())
        .unwrap();
    ed.set_param(&id("smiles"), "header", false).unwrap();
    ed.set_param(
        &id("smiles"),
        "columns",
        ParamValue::List(
            ["smiles", "id", "pic50", "source"]
                .map(|s| ParamValue::Str(s.into()))
                .to_vec(),
        ),
    )
    .unwrap();
    let g = ed.into_graph();
    let items = Engine::new(reg, Arc::new(MemoryCache::new()))
        .cook(&g, &[])
        .unwrap();
    let it = &items.items(&id("smiles"))[0];
    let out = it
        .result
        .as_ref()
        .unwrap_or_else(|| panic!("{:?}", it.error));
    let df: &DataFrame = out.get("table").unwrap().downcast_ref().unwrap();
    assert_eq!(df.height(), 401, "395 ligands and 6 deliberate failures");
    assert_eq!(
        df.get_column_names()
            .iter()
            .map(|n| n.as_str())
            .collect::<Vec<_>>(),
        ["smiles", "id", "pic50", "source"]
    );
    // `NA` for the bad rows keeps pIC50 a string column; the reader never guesses.
    assert_eq!(df.column("pic50").unwrap().dtype(), &DataType::String);
    assert_eq!(
        df.column("id").unwrap().str().unwrap().get(0),
        Some("EGFR-0001")
    );
    // Without names, the columns are numbered.
    let numbered = mold_nodes::files::delimited_read("C\tmethane\n", '\t', Some(&[])).unwrap();
    assert_eq!(
        numbered
            .get_column_names()
            .iter()
            .map(|n| n.as_str())
            .collect::<Vec<_>>(),
        ["column_1", "column_2"]
    );
}

/// Stands in for `smiles_to_ligands`: one item holding a two-ligand set (read the
/// way a worker's output is read) beside an `errors` table.
struct TwoLigands(std::path::PathBuf);

impl Processor for TwoLigands {
    fn spec(&self) -> NodeSpec {
        NodeSpec::new("two_ligands")
            .output("ligands", PortType::LigandSet)
            .output("errors", PortType::Table)
    }
    fn cook(&self, _: &CookContext<'_>) -> Result<Outputs, NodeError> {
        let set = mold_nodes::files::read(PortType::LigandSet, &self.0, "test")
            .map_err(NodeError::msg)?;
        let errors = mold_nodes::files::csv_read("id,reason\n").map_err(NodeError::msg)?;
        Ok(Outputs::new()
            .with("ligands", set)
            .with("errors", Value::new(PortType::Table, errors)))
    }
}

#[test]
fn split_ligands_fans_a_whole_set_out_one_item_per_ligand() {
    let tmp = common::TempDir::new("split");
    let mut r = mold_nodes::registry();
    r.processor(TwoLigands(common::ligands_file(tmp.path())))
        .unwrap();
    let reg = Arc::new(r);
    let mut ed = Editor::new(reg.clone());
    ed.add_node_with_id("set", "two_ligands").unwrap();
    ed.add_node_with_id("each", kinds::SPLIT_LIGANDS).unwrap();
    ed.connect(OutputRef::new("set", "ligands"), &id("each"), "ligands")
        .unwrap();
    let g = ed.into_graph();
    let items = Engine::new(reg, Arc::new(MemoryCache::new()))
        .cook(&g, &[])
        .unwrap();
    let each = items.items(&id("each"));
    assert_eq!(each.len(), 2);
    assert_eq!(items.count(&id("each"), ItemState::Cooked), 2);
    let ids: Vec<String> = each
        .iter()
        .map(|it| {
            let set: &LigandSet = it
                .result
                .as_ref()
                .unwrap()
                .get("ligands")
                .unwrap()
                .downcast_ref()
                .unwrap();
            assert_eq!(set.len(), 1, "one ligand per item");
            assert!(
                set.arena
                    .pose_bonds(set.ligands[0].pose)
                    .is_some_and(|b| !b.is_empty())
            );
            match it.attrs.get("ligand_id") {
                Some(AttrValue::Str(s)) => assert_eq!(s, &set.ligands[0].id),
                other => panic!("ligand_id is {other:?}"),
            }
            set.ligands[0].id.clone()
        })
        .collect();
    assert_eq!(ids, ["4WKQ_IRE", "IRE-COPY"]);
}

/// A partition item carries no outputs of its own, so there is nothing to split:
/// the node says where it belongs instead of generating nothing silently.
#[test]
fn split_ligands_after_a_partition_says_where_it_belongs() {
    let tmp = common::TempDir::new("split-partition");
    let reg = Arc::new(mold_nodes::registry());
    let mut ed = Editor::new(reg.clone());
    ed.add_node_with_id("ligands", kinds::LOAD_LIGANDS).unwrap();
    ed.add_node_with_id("all", kinds::GATHER_LIGANDS).unwrap();
    ed.add_node_with_id("each", kinds::SPLIT_LIGANDS).unwrap();
    ed.set_param(
        &id("ligands"),
        "path",
        common::ligands_file(tmp.path()).to_str().unwrap(),
    )
    .unwrap();
    ed.connect(OutputRef::new("ligands", "ligands"), &id("all"), "in")
        .unwrap();
    ed.connect(OutputRef::new("all", "out"), &id("each"), "ligands")
        .unwrap();
    let g = ed.into_graph();
    let items = Engine::new(reg, Arc::new(MemoryCache::new()))
        .cook(&g, &[])
        .unwrap();
    assert!(items.items(&id("each")).is_empty());
    let errors: Vec<String> = items
        .generation_errors
        .iter()
        .filter(|(n, _)| n == &id("each"))
        .map(|(_, e)| e.to_string())
        .collect();
    assert_eq!(errors.len(), 1, "{:?}", items.generation_errors);
    assert!(errors[0].contains("split_ligands"), "{errors:?}");
}

//! **Split Ligands**: one item per ligand of each upstream `LigandSet`, the opposite
//! of `gather_ligands`. A worker node makes a whole set in one run
//! (`smiles_to_ligands`); co-fold runs one ligand per item. This node sits between.
//!
//! It generates once its parent has cooked (`EachUpstreamCooked`), one item per
//! ligand, each already done (it does no work: its one-ligand set is cut from the
//! parent's at generation). Each carries the `ligand_id` and `ligand_index`
//! attributes, as Load Ligands' items do.
//!
//! A dynamic node does not learn which upstream port fed it, so the parent must have
//! exactly one `LigandSet` output (a worker node's `errors` table beside it is fine).

use mold_graph::{
    GenerateContext, GenerateWhen, NewItem, NodeError, NodeSpec, Outputs, PortType, Processor,
    Value,
};
use mold_mol::PoseId;

use crate::data::{Ligand, LigandSet, single_pose_arena};
use crate::load_ligands::{ID_ATTR, INDEX_ATTR};

pub const KIND: &str = "split_ligands";

#[derive(Debug, Clone, Copy, Default)]
pub struct SplitLigands;

impl Processor for SplitLigands {
    fn spec(&self) -> NodeSpec {
        NodeSpec::new(KIND)
            .input("ligands", PortType::LigandSet)
            .output("ligands", PortType::LigandSet)
    }

    fn generate_when(&self) -> GenerateWhen {
        GenerateWhen::EachUpstreamCooked
    }

    fn generate(&self, ctx: &GenerateContext<'_>) -> Result<Vec<NewItem>, NodeError> {
        let outputs = ctx
            .parent
            .as_ref()
            .and_then(|p| p.outputs)
            .ok_or_else(|| NodeError::msg("split_ligands runs after its input has cooked"))?;
        let sets: Vec<&Value> = outputs
            .values
            .values()
            .filter(|v| v.ty() == PortType::LigandSet)
            .collect();
        let [value] = sets[..] else {
            return Err(NodeError::msg(format!(
                "the upstream item has {} LigandSet outputs; split_ligands needs exactly one",
                sets.len()
            )));
        };
        let set = value
            .downcast_ref::<LigandSet>()
            .ok_or_else(|| NodeError::msg("the upstream LigandSet is not this build's"))?;
        set.ligands
            .iter()
            .enumerate()
            .map(|(i, lig)| {
                let one = single_pose_arena(&set.arena, lig.pose, Some(&lig.id))
                    .ok_or_else(|| NodeError::msg(format!("ligand `{}` has no pose", lig.id)))?;
                let ligand = Ligand {
                    id: lig.id.clone(),
                    pose: PoseId(0),
                    properties: lig.properties.clone(),
                };
                let out = Outputs::new().with(
                    "ligands",
                    Value::new(PortType::LigandSet, LigandSet::new(one, vec![ligand])),
                );
                Ok(NewItem::done(out)
                    .attr(INDEX_ATTR, i as i64)
                    .attr(ID_ATTR, lig.id.clone()))
            })
            .collect()
    }
}

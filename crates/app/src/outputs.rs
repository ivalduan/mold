//! What a node's output looks like in the panels, GPUI-free.
//!
//! A node cooks one item per ligand (or per sample); each `PoseSet` item carries the
//! shared receptor, its poses and its rows. The panels show a node's items **merged
//! the way `mold run` writes them**: items in order, `pose_id` renumbered across the
//! merged set (`crates/cli/src/out.rs`, `crates/nodes/CLAUDE.md`), so row *i* on
//! screen is row *i* of the CSV and record *i* of the SDF `mold run` writes.
//!
//! The 3D scene puts the shared receptor first (pose 0) and the ligand poses after
//! it, so the render's shared-receptor layers draw the protein once. [`PoseView`]
//! maps between the table's pose ids and the scene's.

use std::sync::Arc;

use mold_graph::{Graph, ItemGraph, NodeId, PortType, Registry, Value};
use mold_mol::{Arena, PoseId};
use mold_nodes::table::{self, PoseRow};
use mold_nodes::{PoseSet, append_pose};
use polars::prelude::DataFrame;

/// A node's pose sets, merged for the 3D view and the table.
#[derive(Debug, Clone)]
pub struct PoseView {
    /// The shared receptor (if any) as pose 0, then every pose in item order.
    pub scene: Arc<Arena>,
    /// One row per pose, `pose_id` 0.. in the same order: what `mold run` writes.
    pub table: DataFrame,
    /// The receptor's pose in `scene`.
    pub receptor: Option<PoseId>,
}

impl PoseView {
    /// Merge `sets` (a node's items, in item order).
    pub fn merge(sets: &[&PoseSet]) -> Self {
        let mut scene = Arena::new();
        // Every item of a node shares one receptor; the first that has one is it.
        let receptor = sets
            .iter()
            .find(|s| s.receptor.pose_count() > 0)
            .and_then(|s| append_pose(&mut scene, &s.receptor, PoseId(0), None, None));
        let mut rows: Vec<PoseRow> = Vec::new();
        for set in sets {
            for pose in set.poses.pose_ids() {
                append_pose(&mut scene, &set.poses, pose, None, None);
            }
            rows.extend(table::from_frame(&set.table).unwrap_or_default());
        }
        for (i, row) in rows.iter_mut().enumerate() {
            row.pose_id = i as u32;
        }
        Self {
            scene: Arc::new(scene),
            table: table::to_frame(&rows),
            receptor,
        }
    }

    /// How many poses (table rows) there are.
    pub fn len(&self) -> usize {
        self.table.height()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn offset(&self) -> u32 {
        u32::from(self.receptor.is_some())
    }

    /// The scene pose a table row's `pose_id` is drawn as.
    pub fn scene_pose(&self, table_pose: PoseId) -> PoseId {
        PoseId(table_pose.0 + self.offset())
    }

    /// The table `pose_id` of a scene pose; `None` for the receptor or a pose that
    /// is not one of the rows.
    pub fn table_pose(&self, scene_pose: PoseId) -> Option<PoseId> {
        let id = scene_pose.0.checked_sub(self.offset())?;
        ((id as usize) < self.len()).then_some(PoseId(id))
    }
}

/// What the panels show for one node's output.
#[derive(Debug, Clone)]
pub enum Shown {
    /// Poses over a shared receptor: the 3D view and the table.
    Poses(PoseView),
    /// A structure (e.g. a loaded receptor): the 3D view only.
    Structure(Arc<Arena>),
    /// A pose table: the table only.
    Table(DataFrame),
}

/// Why a node's output cannot be shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotShown {
    /// The node has no finished items in this run (or there was no run).
    NotCooked,
    /// None of its ports is a type the panels draw (sequence, alignment, scalar…).
    NothingToDraw(Vec<PortType>),
}

impl std::fmt::Display for NotShown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotCooked => f.write_str("it has no result yet: run the graph"),
            Self::NothingToDraw(types) => write!(
                f,
                "its outputs ({}) are not drawn in a panel yet; `mold run` writes them to files",
                types
                    .iter()
                    .map(|t| format!("{t:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// What to show for `node` from `items`: its first `PoseSet` output, else its first
/// `Structure`, else its first `Table` (ports in the spec's order).
pub fn output_of(
    graph: &Graph,
    registry: &Registry,
    items: &ItemGraph,
    node: &NodeId,
) -> Result<Shown, NotShown> {
    let spec = graph
        .nodes
        .get(node)
        .and_then(|n| registry.spec(&n.kind))
        .ok_or(NotShown::NotCooked)?;
    let done: Vec<_> = items
        .items(node)
        .into_iter()
        .filter(|i| i.state.is_done())
        .filter_map(|i| i.result.as_ref())
        .collect();
    if done.is_empty() {
        return Err(NotShown::NotCooked);
    }
    let values = |port: &str| -> Vec<&Value> { done.iter().filter_map(|r| r.get(port)).collect() };
    let port_of = |ty: PortType| spec.outputs.iter().find(|p| p.ty == ty);
    if let Some(port) = port_of(PortType::PoseSet) {
        let sets: Vec<&PoseSet> = values(&port.name)
            .into_iter()
            .filter_map(|v| v.downcast_ref())
            .collect();
        return Ok(Shown::Poses(PoseView::merge(&sets)));
    }
    if let Some(port) = port_of(PortType::Structure)
        && let Some(arena) = values(&port.name)
            .into_iter()
            .find_map(|v| v.downcast_ref::<Arena>())
    {
        return Ok(Shown::Structure(Arc::new(arena.clone())));
    }
    if let Some(port) = port_of(PortType::Table) {
        let mut rows: Vec<PoseRow> = Vec::new();
        for v in values(&port.name) {
            if let Some(df) = v.downcast_ref::<DataFrame>() {
                rows.extend(table::from_frame(df).unwrap_or_default());
            }
        }
        for (i, row) in rows.iter_mut().enumerate() {
            row.pose_id = i as u32;
        }
        return Ok(Shown::Table(table::to_frame(&rows)));
    }
    Err(NotShown::NothingToDraw(
        spec.outputs.iter().map(|p| p.ty).collect(),
    ))
}

/// The node to show after a run: the last (in topological order) node with a
/// `PoseSet` output that has a result: the end of the pose pipeline.
pub fn default_node(graph: &Graph, registry: &Registry, items: &ItemGraph) -> Option<NodeId> {
    let order = graph.topo_order().ok()?;
    order.into_iter().rev().find(|id| {
        let has_poses = graph
            .nodes
            .get(id)
            .and_then(|n| registry.spec(&n.kind))
            .is_some_and(|s| s.outputs.iter().any(|p| p.ty == PortType::PoseSet));
        has_poses && items.items(id).iter().any(|i| i.state.is_done())
    })
}

#[cfg(test)]
mod tests;

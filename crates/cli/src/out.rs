//! What a headless run leaves on disk: the same artefacts a user would look at in
//! the app, in a predictable place with predictable names.
//!
//! One file per **output port** of each written node, named `<node id>.<port>.<ext>`:
//!
//! | `PortType` | File(s) | Contents |
//! |---|---|---|
//! | `Table` | `.csv` | the pose table: the 14 contract columns of [`mold_mol::pose_table::SCHEMA`], one row per pose |
//! | `PoseSet` | `.sdf` + `.receptor.cif` | one SDF record per pose (the ligand, with bonds), its table row as data items; the shared receptor beside it |
//! | `Structure` | `.cif` | one mmCIF per item |
//! | `LigandSet` | `.sdf` | one record per ligand, with its SDF data items |
//! | `Sequence` | `.txt` | one line per item |
//! | `Scalar` | `.txt` | one line per item |
//! | `Msa` | `.a3m` | the alignment as the provider returned it, one file per item |
//!
//! A node's items are concatenated **in item order** (`cofold[0]` before `cofold[1]`),
//! and `pose_id` is renumbered across the merged set so that row *i* of the CSV is
//! record *i* of the SDF — a sink that merges several pose sets renumbers
//! (`crates/nodes/CLAUDE.md`). Everything is written with LF line endings and
//! shortest round-trip float text, so two runs of the same recipe produce
//! byte-identical files.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

use mold_graph::{Graph, ItemGraph, NodeId, PortType, Registry, Value};
use mold_mol::pose_table::SCHEMA;
use mold_mol::{Arena, PoseId};
use mold_nodes::table::{self, PoseRow};
use mold_nodes::{LigandSet, Msa, PoseSet};
use polars::prelude::DataFrame;

/// One file a run wrote, and what is in it (for the report on stdout).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub path: PathBuf,
    /// A short count, e.g. `3 rows`, `3 poses`, `2317 atoms`.
    pub what: String,
}

/// Nodes whose outputs no other node consumes: what a replay is *for*.
pub fn terminal_nodes(graph: &Graph) -> Vec<NodeId> {
    graph
        .nodes
        .keys()
        .filter(|id| graph.consumers(id).is_empty())
        .cloned()
        .collect()
}

/// Write every output port of every node in `nodes` into `dir`, which is created if
/// it does not exist. Nodes and ports are visited in a fixed order (node id, then the
/// port order of the node's spec), so the returned list is deterministic.
pub fn write_outputs(
    dir: &Path,
    graph: &Graph,
    registry: &Registry,
    items: &ItemGraph,
    nodes: &[NodeId],
) -> io::Result<Vec<Written>> {
    let mut written = Vec::new();
    let mut sorted: Vec<&NodeId> = nodes.iter().collect();
    sorted.sort_unstable();
    sorted.dedup();
    for id in sorted {
        let Some(node) = graph.node(id) else { continue };
        let Some(spec) = registry.spec(&node.kind) else {
            continue;
        };
        for port in &spec.outputs {
            let values: Vec<&Value> = items
                .items(id)
                .into_iter()
                .filter_map(|it| it.result.as_ref())
                .filter_map(|out| out.get(&port.name))
                .collect();
            if values.is_empty() {
                continue;
            }
            if written.is_empty() {
                std::fs::create_dir_all(dir)?;
            }
            let stem = format!("{}.{}", id.as_str(), port.name);
            write_port(dir, &stem, port.ty, &values, &mut written)?;
        }
    }
    Ok(written)
}

fn write_port(
    dir: &Path,
    stem: &str,
    ty: PortType,
    values: &[&Value],
    written: &mut Vec<Written>,
) -> io::Result<()> {
    match ty {
        PortType::Table => {
            let rows = merged_rows(values.iter().filter_map(|v| v.downcast_ref::<DataFrame>()));
            let path = dir.join(format!("{stem}.csv"));
            std::fs::write(&path, pose_table_csv(&rows))?;
            written.push(Written {
                path,
                what: count(rows.len(), "row"),
            });
        }
        PortType::PoseSet => {
            let sets: Vec<&PoseSet> = values.iter().filter_map(|v| v.downcast_ref()).collect();
            let rows = merged_rows(sets.iter().map(|s| &*s.table));
            let mut sdf = Vec::new();
            let mut i = 0usize;
            for set in &sets {
                for pose in set.poses.pose_ids() {
                    let props = rows.get(i).map(data_items).unwrap_or_default();
                    write_sdf(&mut sdf, &set.poses, pose, &props)?;
                    i += 1;
                }
            }
            let path = dir.join(format!("{stem}.sdf"));
            std::fs::write(&path, &sdf)?;
            written.push(Written {
                path,
                what: count(i, "pose"),
            });
            // The receptor is shared by every pose of the set; write the first one
            // that has one, once.
            if let Some(receptor) = sets
                .iter()
                .map(|s| &s.receptor)
                .find(|r| r.pose_count() > 0)
            {
                let path = dir.join(format!("{stem}.receptor.cif"));
                write_cif(&path, receptor)?;
                written.push(Written {
                    path,
                    what: count(receptor.atom_count(), "atom"),
                });
            }
        }
        PortType::Structure => {
            let arenas: Vec<&Arena> = values.iter().filter_map(|v| v.downcast_ref()).collect();
            for (i, arena) in arenas.iter().enumerate() {
                if arena.pose_count() == 0 {
                    continue;
                }
                let path = dir.join(numbered(stem, i, arenas.len(), "cif"));
                write_cif(&path, arena)?;
                written.push(Written {
                    path,
                    what: count(arena.atom_count(), "atom"),
                });
            }
        }
        PortType::LigandSet => {
            let mut sdf = Vec::new();
            let mut n = 0usize;
            for set in values.iter().filter_map(|v| v.downcast_ref::<LigandSet>()) {
                for lig in &set.ligands {
                    let mut props = vec![("ligand_id".to_string(), lig.id.clone())];
                    props.extend(lig.properties.iter().cloned());
                    write_sdf(&mut sdf, &set.arena, lig.pose, &props)?;
                    n += 1;
                }
            }
            let path = dir.join(format!("{stem}.sdf"));
            std::fs::write(&path, &sdf)?;
            written.push(Written {
                path,
                what: count(n, "ligand"),
            });
        }
        PortType::Sequence | PortType::Scalar => {
            let mut text = String::new();
            for v in values {
                if let Some(s) = v.downcast_ref::<String>() {
                    let _ = writeln!(text, "{s}");
                } else if let Some(i) = v.downcast_ref::<i64>() {
                    let _ = writeln!(text, "{i}");
                } else if let Some(f) = v.downcast_ref::<f64>() {
                    let _ = writeln!(text, "{f}");
                }
            }
            if text.is_empty() {
                return Ok(());
            }
            let path = dir.join(format!("{stem}.txt"));
            std::fs::write(&path, &text)?;
            written.push(Written {
                path,
                what: count(text.lines().count(), "line"),
            });
        }
        PortType::Msa => {
            // The alignment as it came back, so "every intermediate is visible"
            // (principle #3) holds for the one node whose result is somebody else's
            // compute. One file per item; a node generates one item per sequence.
            let alignments: Vec<&Msa> = values.iter().filter_map(|v| v.downcast_ref()).collect();
            for (i, msa) in alignments.iter().enumerate() {
                let path = dir.join(numbered(stem, i, alignments.len(), "a3m"));
                std::fs::write(&path, msa.a3m.as_bytes())?;
                written.push(Written {
                    path,
                    what: count(msa.depth, "sequence"),
                });
            }
        }
    }
    Ok(())
}

/// `<stem>.<ext>` for a single value, `<stem>.<i>.<ext>` when a node has several items.
fn numbered(stem: &str, i: usize, total: usize, ext: &str) -> String {
    if total == 1 {
        format!("{stem}.{ext}")
    } else {
        format!("{stem}.{i}.{ext}")
    }
}

fn count(n: usize, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

/// Every frame's rows, concatenated in order, with `pose_id` renumbered across the
/// merged table. A frame that is not a pose table is skipped (its own node reported
/// the mismatch).
fn merged_rows<'a>(frames: impl Iterator<Item = &'a DataFrame>) -> Vec<PoseRow> {
    let mut rows = Vec::new();
    for frame in frames {
        rows.extend(table::from_frame(frame).unwrap_or_default());
    }
    for (i, row) in rows.iter_mut().enumerate() {
        row.pose_id = i as u32;
    }
    rows
}

/// The pose table as CSV: the contract columns in [`SCHEMA`] order, a header row, LF
/// line endings, an empty field for a null, and shortest round-trip float text.
pub fn pose_table_csv(rows: &[PoseRow]) -> String {
    let mut out = String::with_capacity(64 + 96 * rows.len());
    for (i, (name, _)) in SCHEMA.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(name);
    }
    out.push('\n');
    for row in rows {
        for (i, cell) in cells(row).into_iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&quote(&cell));
        }
        out.push('\n');
    }
    out
}

/// One row's cells in [`SCHEMA`] order; an empty string for a null.
fn cells(row: &PoseRow) -> Vec<String> {
    let f = |x: Option<f64>| x.map(|v| v.to_string()).unwrap_or_default();
    let u = |x: Option<u32>| x.map(|v| v.to_string()).unwrap_or_default();
    vec![
        row.pose_id.to_string(),
        row.ligand_id.clone(),
        row.model_rank.to_string(),
        f(row.plddt),
        f(row.iptm),
        f(row.affinity_pred),
        f(row.affinity_kcal),
        f(row.binder_prob),
        u(row.clash_count),
        f(row.strain_kcal),
        u(row.n_hbonds),
        u(row.n_saltbridge),
        f(row.pocket_rmsd),
        f(row.ligand_rmsd),
        row.gate_pass.map(|v| v.to_string()).unwrap_or_default(),
    ]
}

/// The row's non-empty cells as SDF data items, in [`SCHEMA`] order.
fn data_items(row: &PoseRow) -> Vec<(String, String)> {
    SCHEMA
        .iter()
        .map(|(name, _)| (*name).to_string())
        .zip(cells(row))
        .filter(|(_, v)| !v.is_empty())
        .collect()
}

/// RFC 4180 quoting, only where it is needed (so a plain table stays plain).
fn quote(cell: &str) -> String {
    if cell.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", cell.replace('"', "\"\""))
    } else {
        cell.to_string()
    }
}

fn write_sdf(
    out: &mut Vec<u8>,
    arena: &Arena,
    pose: PoseId,
    properties: &[(String, String)],
) -> io::Result<()> {
    mold_mol::sdf::write_sdf(arena, pose, properties, out)
        .map_err(|e| io::Error::other(e.to_string()))
}

fn write_cif(path: &Path, arena: &Arena) -> io::Result<()> {
    let mut buf = Vec::new();
    mold_mol::io::write_to(arena, PoseId(0), mold_mol::io::Format::Mmcif, &mut buf)
        .map_err(|e| io::Error::other(e.to_string()))?;
    std::fs::write(path, &buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(i: u32) -> PoseRow {
        PoseRow {
            pose_id: 100 + i,
            ligand_id: format!("L{i}"),
            model_rank: i,
            plddt: Some(0.5),
            clash_count: Some(0),
            gate_pass: Some(i == 0),
            ..PoseRow::default()
        }
    }

    #[test]
    fn the_csv_has_the_contract_columns_nulls_as_empty_fields_and_lf_endings() {
        let csv = pose_table_csv(&[row(0), row(1)]);
        let lines: Vec<&str> = csv.split('\n').collect();
        assert_eq!(
            lines[0],
            concat!(
                "pose_id,ligand_id,model_rank,plddt,iptm,affinity_pred,affinity_kcal,",
                "binder_prob,clash_count,strain_kcal,n_hbonds,n_saltbridge,pocket_rmsd,",
                "ligand_rmsd,",
                "gate_pass"
            )
        );
        assert_eq!(lines[1], "100,L0,0,0.5,,,,,0,,,,,,true");
        assert_eq!(lines[2], "101,L1,1,0.5,,,,,0,,,,,,false");
        assert_eq!(lines[3], "", "a trailing newline, and no CR anywhere");
        assert!(!csv.contains('\r'));
        assert_eq!(pose_table_csv(&[]).lines().count(), 1, "header only");
    }

    #[test]
    fn merging_renumbers_pose_id_so_row_i_is_record_i() {
        let a = table::to_frame(&[row(0), row(1)]);
        let b = table::to_frame(&[row(0)]);
        let rows = merged_rows([&a, &b].into_iter());
        assert_eq!(
            rows.iter().map(|r| r.pose_id).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(
            rows.iter()
                .map(|r| r.ligand_id.as_str())
                .collect::<Vec<_>>(),
            ["L0", "L1", "L0"]
        );
    }

    #[test]
    fn a_frame_that_is_not_a_pose_table_is_skipped_not_panicked_on() {
        let odd = DataFrame::empty();
        assert_eq!(merged_rows([&odd].into_iter()), []);
    }

    #[test]
    fn data_items_leave_out_the_nulls() {
        let items = data_items(&row(0));
        assert_eq!(
            items,
            [
                ("pose_id".to_string(), "100".to_string()),
                ("ligand_id".into(), "L0".into()),
                ("model_rank".into(), "0".into()),
                ("plddt".into(), "0.5".into()),
                ("clash_count".into(), "0".into()),
                ("gate_pass".into(), "true".into()),
            ]
        );
    }

    #[test]
    fn a_cell_is_quoted_only_when_it_has_to_be() {
        assert_eq!(quote("plain"), "plain");
        assert_eq!(quote("a,b"), "\"a,b\"");
        assert_eq!(quote("say \"hi\""), "\"say \"\"hi\"\"\"");
        let csv = pose_table_csv(&[PoseRow {
            ligand_id: "a,b".into(),
            ..PoseRow::default()
        }]);
        assert!(csv.lines().nth(1).unwrap().starts_with("0,\"a,b\",0,"));
    }

    #[test]
    fn a_file_name_is_numbered_only_when_a_node_has_several_items() {
        assert_eq!(numbered("n.p", 0, 1, "cif"), "n.p.cif");
        assert_eq!(numbered("n.p", 1, 2, "cif"), "n.p.1.cif");
    }
}

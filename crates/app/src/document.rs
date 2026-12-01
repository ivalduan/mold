//! The open recipe as a document: where it lives, what is on disk, and whether the
//! graph on the canvas differs from it. GPUI-free, so it is tested headless.
//!
//! The graph itself lives in `ui-graph`'s `GraphDoc` (one `mold_graph::Editor`) and
//! the node positions in the canvas's `CanvasState`; this module never holds a second
//! copy that could drift. It turns those two into a [`Recipe`] to save, and compares
//! that with what was last read or written.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mold_graph::{Graph, NodeId, Registry};
use mold_recipe::{Layout, Position, Recipe};
use mold_session::{Error, ErrorKind, Host, display};
use mold_ui_graph::canvas::Vec2;

/// What the window title calls a document that was never saved.
pub const UNTITLED: &str = "Untitled";

/// The extension a recipe is saved with.
pub const EXTENSION: &str = "toml";

/// One recipe, open in the app.
#[derive(Debug, Clone, Default)]
pub struct Document {
    /// Where it is saved; `None` until the first "Save as".
    path: Option<PathBuf>,
    /// The recipe as last read or written (for a new document: an empty one), plus
    /// the canvas's first placement of nodes the file did not place. "Modified" means
    /// the canvas no longer matches this.
    saved: Recipe,
}

impl Document {
    /// A new, empty, never-saved document.
    pub fn untitled() -> Self {
        Self::default()
    }

    /// Read and check the recipe at `path` against `registry`. Errors name the file,
    /// and a syntax error its line and column.
    pub fn open(path: &Path, registry: &Registry) -> Result<(Self, Recipe), Error> {
        let text = mold_session::read_text(path)?;
        let recipe = Host::parse_recipe(&text, path, registry)?;
        let doc = Self {
            path: Some(path.to_path_buf()),
            saved: recipe.clone(),
        };
        Ok((doc, recipe))
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The file name, or [`UNTITLED`].
    pub fn name(&self) -> String {
        self.path
            .as_deref()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| UNTITLED.to_string())
    }

    /// `egfr.toml — Mold`, with a `•` after the name while it is modified.
    pub fn title(&self, modified: bool) -> String {
        format!("{}{} — Mold", self.name(), if modified { " •" } else { "" })
    }

    /// The recipe that saving now would write: the canvas's graph and positions, with
    /// the provenance last read or written (a run updates it in a later step).
    pub fn snapshot(&self, graph: &Graph, positions: &BTreeMap<NodeId, Vec2>) -> Recipe {
        Recipe {
            graph: graph.clone(),
            layout: layout_of(graph, positions),
            provenance: self.saved.provenance.clone(),
        }
    }

    /// Whether the canvas differs from what is on disk: a graph edit, or a node moved.
    ///
    /// A node the file names but does not place is placed by the canvas on its first
    /// frame. That placement is the canvas's, not an edit, so it is adopted as the
    /// baseline here rather than reported as a change.
    pub fn is_modified(&mut self, graph: &Graph, positions: &BTreeMap<NodeId, Vec2>) -> bool {
        for id in self.saved.graph.nodes.keys() {
            if self.saved.layout.positions.contains_key(id) {
                continue;
            }
            if let Some(p) = positions.get(id) {
                self.saved.layout.positions.insert(id.clone(), position(*p));
            }
        }
        self.snapshot(graph, positions) != self.saved
    }

    /// Write the canvas to this document's path. A never-saved document has none:
    /// use [`save_as`](Self::save_as).
    pub fn save(
        &mut self,
        graph: &Graph,
        positions: &BTreeMap<NodeId, Vec2>,
    ) -> Result<PathBuf, Error> {
        let Some(path) = self.path.clone() else {
            return Err(Error::new(
                ErrorKind::Usage,
                "this graph was never saved: choose where with Save As",
            ));
        };
        self.save_as(&path, graph, positions)?;
        Ok(path)
    }

    /// Write the canvas to `path` (canonical recipe text, so re-saving an unchanged
    /// graph is byte-identical and one change is one line), and make `path` this
    /// document's. Written to a sibling file first and renamed over the target, so a
    /// failed write never leaves half a recipe behind.
    pub fn save_as(
        &mut self,
        path: &Path,
        graph: &Graph,
        positions: &BTreeMap<NodeId, Vec2>,
    ) -> Result<(), Error> {
        let recipe = self.snapshot(graph, positions);
        write_atomically(path, &recipe.to_toml())?;
        self.path = Some(path.to_path_buf());
        self.saved = recipe;
        Ok(())
    }
}

/// The recipe's `[layout.positions]` for the nodes of `graph`. The canvas keeps the
/// positions of removed nodes (so undoing a removal puts the node back); those are
/// not saved.
pub fn layout_of(graph: &Graph, positions: &BTreeMap<NodeId, Vec2>) -> Layout {
    Layout {
        positions: positions
            .iter()
            .filter(|(id, _)| graph.contains(id))
            .map(|(id, p)| (id.clone(), position(*p)))
            .collect(),
    }
}

/// The canvas positions a recipe's layout gives.
pub fn positions_of(layout: &Layout) -> BTreeMap<NodeId, Vec2> {
    layout
        .positions
        .iter()
        .map(|(id, p)| (id.clone(), Vec2::new(p.x, p.y)))
        .collect()
}

fn position(p: Vec2) -> Position {
    Position { x: p.x, y: p.y }
}

/// `path` with `.toml` added when it has no extension, as a save dialog may return.
pub fn with_extension(path: PathBuf) -> PathBuf {
    if path.extension().is_some() {
        path
    } else {
        path.with_extension(EXTENSION)
    }
}

pub(crate) fn write_atomically(path: &Path, text: &str) -> Result<(), Error> {
    let fail = |e: std::io::Error| {
        Error::new(
            ErrorKind::Io,
            format!("cannot write {}: {e}", display(path)),
        )
    };
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".saving");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text).map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        fail(e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mold_graph::{NodeData, OutputRef};

    fn registry() -> Registry {
        mold_nodes::registry()
    }

    /// `receptor → msa`, the smallest wired graph of real kinds.
    fn graph() -> Graph {
        let mut g = Graph::new();
        g.nodes.insert(
            NodeId::new("receptor"),
            NodeData::new(mold_nodes::kinds::LOAD_STRUCTURE),
        );
        let mut msa = NodeData::new(mold_nodes::kinds::MSA_QUERY);
        msa.inputs
            .insert("sequence".into(), OutputRef::new("receptor", "sequence"));
        g.nodes.insert(NodeId::new("msa"), msa);
        g
    }

    fn at(pairs: &[(&str, f32, f32)]) -> BTreeMap<NodeId, Vec2> {
        pairs
            .iter()
            .map(|(id, x, y)| (NodeId::new(*id), Vec2::new(*x, *y)))
            .collect()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mold-app-doc-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn a_new_document_is_untitled_and_unmodified_until_something_is_added() {
        let mut doc = Document::untitled();
        assert_eq!(doc.title(false), "Untitled — Mold");
        assert!(!doc.is_modified(&Graph::new(), &BTreeMap::new()));
        assert!(doc.is_modified(&graph(), &BTreeMap::new()));
        let e = doc
            .save(&graph(), &BTreeMap::new())
            .expect_err("no path yet");
        assert_eq!(e.kind, ErrorKind::Usage);
    }

    /// Save → open gives back the graph and the positions, and re-saving the opened
    /// document unchanged is byte-identical (graph ⇄ text, product principle #2).
    #[test]
    fn save_then_open_round_trips_graph_and_positions_byte_for_byte() {
        let dir = scratch("round-trip");
        let path = dir.join("egfr.toml");
        let positions = at(&[("receptor", 40.0, 60.0), ("msa", 320.5, 60.0)]);
        let mut doc = Document::untitled();
        doc.save_as(&path, &graph(), &positions).expect("saved");
        assert_eq!(doc.title(false), "egfr.toml — Mold");
        assert!(!doc.is_modified(&graph(), &positions));
        let first = std::fs::read(&path).expect("written");
        assert!(
            !dir.join("egfr.toml.saving").exists(),
            "no temporary file is left behind"
        );

        let (mut opened, recipe) = Document::open(&path, &registry()).expect("opened");
        assert_eq!(recipe.graph, graph());
        assert_eq!(positions_of(&recipe.layout), positions);
        assert!(!opened.is_modified(&recipe.graph, &positions));
        opened.save(&recipe.graph, &positions).expect("re-saved");
        assert_eq!(std::fs::read(&path).expect("re-written"), first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_moved_node_or_an_edit_marks_the_document_modified() {
        let dir = scratch("modified");
        let path = dir.join("r.toml");
        let positions = at(&[("receptor", 0.0, 0.0), ("msa", 300.0, 0.0)]);
        let mut doc = Document::untitled();
        doc.save_as(&path, &graph(), &positions).expect("saved");

        let moved = at(&[("receptor", 0.0, 0.0), ("msa", 310.0, 0.0)]);
        assert!(doc.is_modified(&graph(), &moved), "a moved node");

        let mut edited = graph();
        edited
            .nodes
            .get_mut(&NodeId::new("msa"))
            .expect("msa")
            .label = Some("MSA".into());
        assert!(doc.is_modified(&edited, &positions), "an edit");

        assert!(
            doc.title(true).contains('•'),
            "the title says it is modified"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A recipe written by hand (or by `mold`) has no layout; the canvas places its
    /// nodes on the first frame. That is not an edit — but moving one afterwards is.
    #[test]
    fn the_canvas_placing_an_unplaced_node_is_not_a_modification() {
        let dir = scratch("unplaced");
        let path = dir.join("r.toml");
        std::fs::write(&path, mold_recipe::Recipe::new(graph()).to_toml()).expect("written");
        let (mut doc, recipe) = Document::open(&path, &registry()).expect("opened");
        assert!(recipe.layout.positions.is_empty());

        let placed = at(&[("receptor", 24.0, 24.0), ("msa", 304.0, 24.0)]);
        assert!(!doc.is_modified(&recipe.graph, &placed));
        let moved = at(&[("receptor", 24.0, 24.0), ("msa", 304.0, 200.0)]);
        assert!(doc.is_modified(&recipe.graph, &moved));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn positions_of_removed_nodes_are_not_saved() {
        let positions = at(&[
            ("receptor", 0.0, 0.0),
            ("msa", 1.0, 1.0),
            ("gone", 2.0, 2.0),
        ]);
        let layout = layout_of(&graph(), &positions);
        assert_eq!(layout.positions.len(), 2);
        assert!(!layout.positions.contains_key(&NodeId::new("gone")));
    }

    #[test]
    fn an_invalid_recipe_is_reported_with_its_file_line_and_column() {
        let dir = scratch("invalid");
        let path = dir.join("bad.toml");
        std::fs::write(&path, "[recipe]\nformat = 1\n[node.a]\n").expect("written");
        let e = Document::open(&path, &registry()).expect_err("invalid");
        assert_eq!(e.kind, ErrorKind::Recipe);
        assert!(e.message.contains("bad.toml:3:"), "{}", e.message);

        let missing = Document::open(&dir.join("nope.toml"), &registry()).expect_err("missing");
        assert_eq!(missing.kind, ErrorKind::Io);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_from_a_save_dialog_gets_the_recipe_extension() {
        assert_eq!(
            with_extension(PathBuf::from("a/egfr")),
            PathBuf::from("a/egfr.toml")
        );
        assert_eq!(
            with_extension(PathBuf::from("a/egfr.recipe.toml")),
            PathBuf::from("a/egfr.recipe.toml")
        );
    }
}

//! Node kinds a worker declares in its manifest (`[[node]]`; ADR-0015 §6): ports,
//! parameters and a doc line, as data, so a worker becomes a set of graph nodes with
//! no Rust written for it. One generic processor in `mold-nodes` serves every declared
//! kind; this module is the contract it reads.
//!
//! ```toml
//! [[node]]
//! kind = "prepare_ligands"
//! label = "Prepare Ligands"
//! doc = "Standardize, assign stereo, choose a tautomer"
//! inputs = [{ name = "ligands", type = "LigandSet" }]        # mode: per_item (default) | broadcast | optional
//! outputs = [{ name = "ligands", type = "LigandSet" }, { name = "errors", type = "Table" }]
//!
//! [node.params]
//! standardize = true                                         # name = default
//! tautomer = { default = "canonical", doc = "canonical | keep" }
//! ```
//!
//! Each port travels as one file in the port type's format ([`file_extension`]); the
//! worker reports each output with an `output` event (docs/worker-protocol.md).

use std::collections::BTreeSet;

use mold_graph::{NodeSpec, ParamSpec, ParamValue, PortType};
use serde::Deserialize;

/// How a declared input is fed, as `NodeSpec` knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclaredMode {
    /// One item per upstream item (`per_item`, the default). At most one per node.
    PerItem,
    /// The upstream node's single item feeds every item (`broadcast`).
    Broadcast,
    /// A broadcast input that may be left unconnected (`optional`): the worker then
    /// gets no entry for it in `inputs`.
    Optional,
}

/// A declared port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortDecl {
    pub name: String,
    pub ty: PortType,
    /// Inputs only; outputs are always [`DeclaredMode::PerItem`].
    pub mode: DeclaredMode,
}

/// A node kind declared by a worker's manifest.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeDecl {
    /// The registry kind, as recipes name it: lowercase letters, digits and `_`,
    /// unique across this build's kinds and every worker's.
    pub kind: String,
    /// What the editor shows; the kind when absent.
    pub label: Option<String>,
    pub doc: Option<String>,
    pub inputs: Vec<PortDecl>,
    pub outputs: Vec<PortDecl>,
    /// In name order (as a TOML table reads).
    pub params: Vec<ParamSpec>,
}

impl NodeDecl {
    /// The graph spec for this kind.
    pub fn spec(&self) -> NodeSpec {
        let mut spec = NodeSpec::new(&self.kind);
        for p in &self.inputs {
            spec = match p.mode {
                DeclaredMode::PerItem => spec.input(&p.name, p.ty),
                DeclaredMode::Broadcast => spec.broadcast_input(&p.name, p.ty),
                DeclaredMode::Optional => spec.optional_broadcast_input(&p.name, p.ty),
            };
        }
        for p in &self.outputs {
            spec = spec.output(&p.name, p.ty);
        }
        for p in &self.params {
            spec = spec.param(p.clone());
        }
        spec
    }
}

/// The file extension a port of type `ty` travels as between Mold and a worker, or
/// `None` for a type that has no file form in this protocol version. The formats are
/// in docs/worker-protocol.md, "Files per port type".
pub fn file_extension(ty: PortType) -> Option<&'static str> {
    match ty {
        PortType::Structure => Some("cif"),
        PortType::Sequence => Some("fasta"),
        PortType::LigandSet => Some("sdf"),
        PortType::Msa => Some("a3m"),
        PortType::Table => Some("csv"),
        PortType::Scalar => Some("json"),
        // Poses stream through `pose` events, one file each; a whole PoseSet has no
        // single-file form yet.
        PortType::PoseSet => None,
    }
}

/// A declared kind or port or parameter name: lowercase letters, digits and `_`,
/// starting with a letter. Bare in a recipe key and in a file name.
pub fn valid_kind(s: &str) -> bool {
    s.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawNode {
    kind: String,
    label: Option<String>,
    doc: Option<String>,
    #[serde(default)]
    inputs: Vec<RawPort>,
    #[serde(default)]
    outputs: Vec<RawPort>,
    #[serde(default)]
    params: toml::Table,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPort {
    name: String,
    #[serde(rename = "type")]
    ty: String,
    mode: Option<String>,
}

/// Validate one `[[node]]` table.
pub(crate) fn parse(raw: RawNode) -> Result<NodeDecl, String> {
    let kind = raw.kind;
    let at = |m: String| format!("node `{kind}`: {m}");
    if !valid_kind(&kind) {
        return Err(format!(
            "node kind {kind:?} must be lowercase letters, digits and `_`, starting with a letter"
        ));
    }
    for (field, v) in [("label", &raw.label), ("doc", &raw.doc)] {
        if v.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(at(format!("`{field}` is empty")));
        }
    }
    let inputs = ports(raw.inputs, true).map_err(&at)?;
    let outputs = ports(raw.outputs, false).map_err(&at)?;
    if outputs.is_empty() {
        return Err(at("declares no outputs".into()));
    }
    if inputs
        .iter()
        .filter(|p| p.mode == DeclaredMode::PerItem)
        .count()
        > 1
    {
        return Err(at(
            "more than one `per_item` input (a node fans out over one input; make the others `broadcast`)".into(),
        ));
    }
    let mut params = Vec::new();
    for (name, value) in raw.params {
        if !valid_kind(&name) {
            return Err(at(format!(
                "parameter {name:?} must be lowercase letters, digits and `_`"
            )));
        }
        // A declared node's worker is its manifest, never a parameter: a `worker`
        // parameter would read as a way to send the node elsewhere.
        if name == "worker" {
            return Err(at(
                "`worker` is not a parameter name a node may declare".into()
            ));
        }
        let (default, doc) = match value {
            toml::Value::Table(mut t) => {
                let default = t
                    .remove("default")
                    .ok_or_else(|| at(format!("parameter `{name}` has no `default`")))?;
                let doc = match t.remove("doc") {
                    None => String::new(),
                    Some(toml::Value::String(s)) => s,
                    Some(_) => {
                        return Err(at(format!("parameter `{name}`: `doc` is not a string")));
                    }
                };
                if let Some(k) = t.keys().next() {
                    return Err(at(format!("parameter `{name}`: unknown key `{k}`")));
                }
                (default, doc)
            }
            v => (v, String::new()),
        };
        let default =
            param_value(&default).map_err(|why| at(format!("parameter `{name}`: {why}")))?;
        params.push(ParamSpec::new(name, default).doc(doc));
    }
    Ok(NodeDecl {
        kind,
        label: raw.label,
        doc: raw.doc,
        inputs,
        outputs,
        params,
    })
}

fn ports(raw: Vec<RawPort>, inputs: bool) -> Result<Vec<PortDecl>, String> {
    let side = if inputs { "input" } else { "output" };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for p in raw {
        if !valid_kind(&p.name) {
            return Err(format!(
                "{side} {:?} must be lowercase letters, digits and `_`",
                p.name
            ));
        }
        if !seen.insert(p.name.clone()) {
            return Err(format!("{side} `{}` is declared twice", p.name));
        }
        let ty = port_type(&p.ty).ok_or_else(|| {
            format!(
                "{side} `{}`: unknown type {:?} (one of Structure, Sequence, LigandSet, Msa, Table, Scalar)",
                p.name, p.ty
            )
        })?;
        if file_extension(ty).is_none() {
            return Err(format!(
                "{side} `{}`: a worker node cannot take or make a {:?} yet (poses stream through `pose` events)",
                p.name, ty
            ));
        }
        let mode = match (inputs, p.mode.as_deref()) {
            (true, None | Some("per_item")) => DeclaredMode::PerItem,
            (true, Some("broadcast")) => DeclaredMode::Broadcast,
            (true, Some("optional")) => DeclaredMode::Optional,
            (true, Some(m)) => {
                return Err(format!(
                    "input `{}`: mode {m:?} is not one of per_item, broadcast, optional",
                    p.name
                ));
            }
            (false, None) => DeclaredMode::PerItem,
            (false, Some(_)) => return Err(format!("output `{}`: outputs take no mode", p.name)),
        };
        out.push(PortDecl {
            name: p.name,
            ty,
            mode,
        });
    }
    Ok(out)
}

fn port_type(s: &str) -> Option<PortType> {
    Some(match s {
        "Structure" => PortType::Structure,
        "Sequence" => PortType::Sequence,
        "LigandSet" => PortType::LigandSet,
        "Msa" => PortType::Msa,
        "PoseSet" => PortType::PoseSet,
        "Table" => PortType::Table,
        "Scalar" => PortType::Scalar,
        _ => return None,
    })
}

fn param_value(v: &toml::Value) -> Result<ParamValue, String> {
    Ok(match v {
        toml::Value::Boolean(b) => ParamValue::Bool(*b),
        toml::Value::Integer(i) => ParamValue::Int(*i),
        toml::Value::Float(f) if f.is_finite() => ParamValue::Float(*f),
        toml::Value::Float(_) => return Err("a default must be a finite number".into()),
        toml::Value::String(s) => ParamValue::Str(s.clone()),
        toml::Value::Array(items) => {
            ParamValue::List(items.iter().map(param_value).collect::<Result<_, _>>()?)
        }
        toml::Value::Datetime(_) | toml::Value::Table(_) => {
            return Err("a default is a bool, integer, float, string or list of them".into());
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mold_graph::{InputMode, ParamKind};

    const PREPARE: &str = r#"
kind = "prepare_ligands"
label = "Prepare Ligands"
doc = "Standardize, assign stereo, choose a tautomer"
inputs = [
  { name = "ligands", type = "LigandSet" },
  { name = "receptor", type = "Structure", mode = "broadcast" },
  { name = "reference", type = "LigandSet", mode = "optional" },
]
outputs = [{ name = "ligands", type = "LigandSet" }, { name = "errors", type = "Table" }]

[params]
standardize = true
max_tautomers = 8
ph = 7.4
tautomer = { default = "canonical", doc = "canonical | keep" }
elements = ["C", "N", "O"]
"#;

    fn decl(text: &str) -> Result<NodeDecl, String> {
        parse(toml::from_str(text).map_err(|e| e.to_string())?)
    }

    #[test]
    fn a_declaration_becomes_a_node_spec() {
        let d = decl(PREPARE).unwrap();
        assert_eq!(d.label.as_deref(), Some("Prepare Ligands"));
        let spec = d.spec();
        assert_eq!(spec.kind, "prepare_ligands");
        let modes: Vec<_> = spec
            .inputs
            .iter()
            .map(|p| (p.name.as_str(), p.ty, p.mode, p.optional))
            .collect();
        assert_eq!(
            modes,
            [
                ("ligands", PortType::LigandSet, InputMode::PerItem, false),
                ("receptor", PortType::Structure, InputMode::Broadcast, false),
                ("reference", PortType::LigandSet, InputMode::Broadcast, true),
            ]
        );
        assert_eq!(
            spec.outputs
                .iter()
                .map(|p| (p.name.as_str(), p.ty))
                .collect::<Vec<_>>(),
            [
                ("ligands", PortType::LigandSet),
                ("errors", PortType::Table)
            ]
        );
        let kinds: Vec<_> = spec
            .params
            .iter()
            .map(|p| (p.name.as_str(), p.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                ("elements", ParamKind::List),
                ("max_tautomers", ParamKind::Int),
                ("ph", ParamKind::Float),
                ("standardize", ParamKind::Bool),
                ("tautomer", ParamKind::Str),
            ]
        );
        let tautomer = spec.param_spec("tautomer").unwrap();
        assert_eq!(tautomer.default, ParamValue::Str("canonical".into()));
        assert_eq!(tautomer.doc, "canonical | keep");
    }

    #[test]
    fn bad_declarations_say_what_is_wrong() {
        let cases = [
            (PREPARE.replace("\"prepare_ligands\"", "\"rdkit.prepare\""), "node kind"),
            (PREPARE.replace("mode = \"broadcast\"", "mode = \"gather\""), "gather"),
            (PREPARE.replace("mode = \"broadcast\" ", ""), "more than one `per_item`"),
            (PREPARE.replace("type = \"Structure\"", "type = \"Protein\""), "Protein"),
            (PREPARE.replace("type = \"Table\"", "type = \"PoseSet\""), "PoseSet"),
            (
                PREPARE.replace("{ name = \"errors\", type = \"Table\" }", "{ name = \"ligands\", type = \"Table\" }"),
                "declared twice",
            ),
            (
                PREPARE.replace("{ name = \"errors\", type = \"Table\" }", "{ name = \"errors\", type = \"Table\", mode = \"broadcast\" }"),
                "outputs take no mode",
            ),
            (
                PREPARE.replace(
                    "outputs = [{ name = \"ligands\", type = \"LigandSet\" }, { name = \"errors\", type = \"Table\" }]",
                    "outputs = []",
                ),
                "no outputs",
            ),
            (PREPARE.replace("ph = 7.4", "worker = \"x\""), "`worker`"),
            (PREPARE.replace("ph = 7.4", "Ph = 7.4"), "\"Ph\""),
            (PREPARE.replace("ph = 7.4", "ph = { doc = \"x\" }"), "no `default`"),
            (PREPARE.replace("ph = 7.4", "ph = { default = 7.4, unit = \"\" }"), "unknown key `unit`"),
            (PREPARE.replace("ph = 7.4", "ph = nan"), "finite"),
            (PREPARE.replace("ph = 7.4", "ph = { default = { a = 1 } }"), "a default is"),
            (PREPARE.replace("[params]\n", "colour = 1\n[params]\n"), "colour"),
            (PREPARE.replace("label = \"Prepare Ligands\"", "label = \" \""), "`label` is empty"),
        ];
        for (text, want) in cases {
            let e = decl(&text).unwrap_err();
            assert!(e.contains(want), "{e:?} should mention {want:?}");
        }
    }

    #[test]
    fn every_port_type_but_poses_has_a_file_form() {
        for ty in [
            PortType::Structure,
            PortType::Sequence,
            PortType::LigandSet,
            PortType::Msa,
            PortType::Table,
            PortType::Scalar,
        ] {
            assert!(file_extension(ty).is_some(), "{ty:?}");
            assert_eq!(port_type(&format!("{ty:?}")), Some(ty));
        }
        assert_eq!(file_extension(PortType::PoseSet), None);
    }
}

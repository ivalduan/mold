//! **Load Table**: a delimited text file → one `Table`. CSV with a header by default;
//! `.tsv`, `.tab` and `.smi` are tab-separated. A SMILES file has no header, so it
//! names its columns:
//!
//! ```toml
//! [node.smiles.params]
//! path = "fixtures/egfr/ligands.smi"
//! header = false
//! columns = ["smiles", "id", "pic50", "source"]
//! ```
//!
//! Columns are typed as [`files::csv_read`](crate::files::csv_read) types them, so the
//! table caches like any other. A node declared by a worker (`smiles_to_ligands`)
//! takes it from here: declared nodes take ports, not paths (ADR-0015 §6).

use std::path::Path;

use mold_graph::{
    CookContext, NodeError, NodeSpec, Outputs, ParamSpec, ParamValue, Params, PortType, Processor,
    Value,
};

use crate::files;

pub const KIND: &str = "load_table";

/// Reads a delimited text file into a table.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoadTable;

fn delimiter(params: &Params, path: &Path) -> Result<char, NodeError> {
    Ok(match params.str("delimiter")? {
        "auto" => match path.extension().and_then(|e| e.to_str()) {
            Some("tsv" | "tab" | "smi") => '\t',
            _ => ',',
        },
        "comma" => ',',
        "tab" => '\t',
        "semicolon" => ';',
        other => {
            return Err(NodeError::msg(format!(
                "`delimiter` is {other:?}, not one of auto, comma, tab, semicolon"
            )));
        }
    })
}

impl Processor for LoadTable {
    fn spec(&self) -> NodeSpec {
        NodeSpec::new(KIND)
            .output("table", PortType::Table)
            .param(ParamSpec::new("path", "").doc("the .csv/.tsv/.smi file to read"))
            .param(
                ParamSpec::new("delimiter", "auto")
                    .doc("auto (tab for .tsv/.tab/.smi, else comma) | comma | tab | semicolon"),
            )
            .param(ParamSpec::new("header", true).doc("the first row names the columns"))
            .param(
                ParamSpec::new("columns", ParamValue::List(Vec::new()))
                    .doc("column names when there is no header (empty: column_1, column_2, …)"),
            )
    }

    fn fingerprint(&self, params: &Params) -> Vec<u8> {
        crate::file_fingerprint(params.str("path").unwrap_or_default())
    }

    fn cook(&self, ctx: &CookContext<'_>) -> Result<Outputs, NodeError> {
        let path = Path::new(ctx.params.str("path")?);
        if path.as_os_str().is_empty() {
            return Err(NodeError::msg("`path` is empty: name a table file"));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|e| NodeError::msg(format!("cannot read {}: {e}", path.display())))?;
        let names: Option<Vec<String>> = if ctx.params.bool("header")? {
            None
        } else {
            Some(
                ctx.params
                    .list("columns")?
                    .iter()
                    .map(|v| match v {
                        ParamValue::Str(s) => Ok(s.clone()),
                        other => Err(NodeError::msg(format!(
                            "`columns` holds {other:?}; column names are strings"
                        ))),
                    })
                    .collect::<Result<_, _>>()?,
            )
        };
        let df = files::delimited_read(&text, delimiter(ctx.params, path)?, names.as_deref())
            .map_err(|e| NodeError::msg(format!("{}: {e}", path.display())))?;
        let rows = df.height() as i64;
        Ok(Outputs::new()
            .with("table", Value::new(PortType::Table, df))
            .attr("rows", rows))
    }
}

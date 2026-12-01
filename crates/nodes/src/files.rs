//! A port's value as the file a worker reads or writes, and back: the formats of
//! docs/worker-protocol.md, "Files per port type", for node kinds declared in a
//! worker's manifest (ADR-0015 §6).
//!
//! | `PortType` | File | Here |
//! |---|---|---|
//! | `Structure` | `.cif` | `mol`'s mmCIF writer and reader, one pose |
//! | `Sequence` | `.fasta` | one record per chain (`/` in the value), joined back with `/` |
//! | `LigandSet` | `.sdf` | `mol`'s V2000 writer, title = ligand id; read back with ids from titles |
//! | `Msa` | `.a3m` | the alignment text |
//! | `Table` | `.csv` | RFC 4180, header row; read back as UInt32, Float64, Boolean or String columns |
//! | `Scalar` | `.json` | one number |
//!
//! Several values (a per-item input behind a partition) concatenate for `LigandSet`,
//! `Table` and `Sequence`; any other type refuses them.

use std::path::Path;

use mold_graph::{PortType, Value};
use mold_mol::{Arena, PoseId};
use polars::prelude::{AnyValue, Column, DataFrame, DataType, NamedFrom, Series};

use crate::data::{Ligand, LigandSet, single_pose_arena};
use crate::msa::Msa;

/// Write `values` (one port's, in order) to `path` in `ty`'s format.
pub fn write(ty: PortType, values: &[Value], path: &Path) -> Result<(), String> {
    let bytes = match ty {
        PortType::LigandSet => {
            let mut out = Vec::new();
            for v in values {
                let set: &LigandSet = downcast(v, "a ligand set")?;
                for lig in &set.ligands {
                    // The title is the ligand's id, whatever its pose is called.
                    let one = single_pose_arena(&set.arena, lig.pose, Some(&lig.id))
                        .ok_or_else(|| format!("ligand `{}` has no pose", lig.id))?;
                    mold_mol::sdf::write_sdf(&one, PoseId(0), &lig.properties, &mut out)
                        .map_err(|e| format!("ligand `{}`: {e}", lig.id))?;
                }
            }
            out
        }
        PortType::Table => {
            let frames = values
                .iter()
                .map(|v| downcast::<DataFrame>(v, "a table"))
                .collect::<Result<Vec<_>, _>>()?;
            csv_write(&frames)?.into_bytes()
        }
        PortType::Sequence => {
            let mut out = String::new();
            let mut n = 0;
            for v in values {
                let s: &String = downcast(v, "a sequence")?;
                for chain in s.split('/').filter(|c| !c.is_empty()) {
                    n += 1;
                    out.push_str(&format!(">{n}\n{chain}\n"));
                }
            }
            out.into_bytes()
        }
        PortType::Structure => {
            let [v] = one(values, ty)?;
            let arena: &Arena = downcast(v, "a structure")?;
            if arena.pose_count() == 0 {
                return Err("the structure holds no pose".into());
            }
            return mold_mol::io::write_file(arena, PoseId(0), path).map_err(|e| e.to_string());
        }
        PortType::Msa => {
            let [v] = one(values, ty)?;
            downcast::<Msa>(v, "an alignment")?.a3m.clone().into_bytes()
        }
        PortType::Scalar => {
            let [v] = one(values, ty)?;
            if let Some(i) = v.downcast_ref::<i64>() {
                i.to_string().into_bytes()
            } else if let Some(f) = v.downcast_ref::<f64>() {
                serde_json::to_string(f)
                    .map_err(|e| e.to_string())?
                    .into_bytes()
            } else {
                return Err("a scalar is neither an integer nor a float".into());
            }
        }
        PortType::PoseSet => return Err("a PoseSet has no file form in protocol 1".into()),
    };
    std::fs::write(path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Read the file a worker wrote for an output of type `ty`. `worker` names the
/// provider of an alignment.
pub fn read(ty: PortType, path: &Path, worker: &str) -> Result<Value, String> {
    let text = || {
        std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
    };
    Ok(match ty {
        PortType::LigandSet => {
            let mut arena = Arena::new();
            let read = mold_mol::sdf::read_sdf_file(&mut arena, path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            if let Some(bad) = read.errors.first() {
                return Err(format!("{}: {bad}", path.display()));
            }
            let ligands = read
                .records
                .iter()
                .map(|r| Ligand {
                    id: match r.title.trim() {
                        "" => format!("ligand-{}", r.index),
                        t => t.to_string(),
                    },
                    pose: r.pose,
                    properties: r.properties.clone(),
                })
                .collect();
            Value::new(ty, LigandSet::new(arena, ligands))
        }
        PortType::Table => Value::new(ty, csv_read(&text()?)?),
        PortType::Sequence => {
            let chains: Vec<String> = fasta(&text()?);
            if chains.is_empty() {
                return Err(format!("{} holds no sequence", path.display()));
            }
            Value::new(ty, chains.join("/"))
        }
        PortType::Structure => {
            let mut arena = Arena::new();
            let ids = mold_mol::io::read_file(&mut arena, path, &mold_mol::LoadOptions::default())
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            if ids.is_empty() {
                return Err(format!("{} holds no model", path.display()));
            }
            Value::new(ty, arena)
        }
        PortType::Msa => {
            let a3m = text()?;
            let query = crate::msa::parse_a3m(&a3m)
                .map_err(|e| e.to_string())?
                .first()
                .map(|r| crate::msa::ungapped(&r.sequence))
                .ok_or_else(|| format!("{} holds no sequence", path.display()))?;
            let msa = Msa::parse(a3m, worker, path.display().to_string(), &query)
                .map_err(|e| e.to_string())?;
            Value::new(ty, msa)
        }
        PortType::Scalar => {
            let v: serde_json::Value = serde_json::from_str(text()?.trim())
                .map_err(|e| format!("{} is not JSON: {e}", path.display()))?;
            match (v.as_i64(), v.as_f64()) {
                (Some(i), _) => Value::new(ty, i),
                (None, Some(f)) => Value::new(ty, f),
                _ => return Err(format!("{} holds {v}, not a number", path.display())),
            }
        }
        PortType::PoseSet => return Err("a PoseSet has no file form in protocol 1".into()),
    })
}

fn one(values: &[Value], ty: PortType) -> Result<&[Value; 1], String> {
    values.try_into().map_err(|_| {
        format!(
            "{} values for a {ty:?} port: only LigandSet, Table and Sequence concatenate into one file",
            values.len()
        )
    })
}

fn downcast<'a, T: 'static>(v: &'a Value, what: &str) -> Result<&'a T, String> {
    v.downcast_ref::<T>()
        .ok_or_else(|| format!("the value is not {what} of this build"))
}

/// The sequences of a FASTA text, one per record.
fn fasta(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('>') {
            out.push(String::new());
        } else if !line.is_empty() {
            match out.last_mut() {
                Some(s) => s.push_str(line),
                None => out.push(line.to_string()),
            }
        }
    }
    out.retain(|s| !s.is_empty());
    out
}

// ---- CSV ----------------------------------------------------------------------------

/// `frames` as one CSV: a header, then every frame's rows in order. The frames must
/// have the same columns.
pub fn csv_write(frames: &[&DataFrame]) -> Result<String, String> {
    let Some(first) = frames.first() else {
        return Ok(String::new());
    };
    let names: Vec<String> = first
        .get_column_names()
        .iter()
        .map(|n| n.to_string())
        .collect();
    let mut out = names.iter().map(|n| quote(n)).collect::<Vec<_>>().join(",");
    out.push('\n');
    for df in frames {
        let these: Vec<String> = df
            .get_column_names()
            .iter()
            .map(|n| n.to_string())
            .collect();
        if these != names {
            return Err(format!(
                "tables with different columns cannot travel as one file ({} vs {})",
                names.join(","),
                these.join(",")
            ));
        }
        for row in 0..df.height() {
            let cells = df
                .columns()
                .iter()
                .map(|c| {
                    c.get(row)
                        .map(|v| quote(&cell(&v)))
                        .map_err(|e| e.to_string())
                })
                .collect::<Result<Vec<_>, _>>()?;
            out.push_str(&cells.join(","));
            out.push('\n');
        }
    }
    Ok(out)
}

fn cell(v: &AnyValue<'_>) -> String {
    match v {
        AnyValue::Null => String::new(),
        AnyValue::String(s) => s.to_string(),
        AnyValue::StringOwned(s) => s.to_string(),
        AnyValue::Boolean(b) => b.to_string(),
        AnyValue::Float64(f) => f.to_string(),
        AnyValue::Float32(f) => f.to_string(),
        other => other.to_string(),
    }
}

fn quote(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// A CSV (RFC 4180, header row) as a frame. Each column is UInt32 if every value is
/// a non-negative integer that fits, else Float64 if every value is a number, else
/// Boolean if every value is `true`/`false`, else String; an empty field is a null.
/// These are the column types the run-directory cache stores.
pub fn csv_read(text: &str) -> Result<DataFrame, String> {
    delimited_read(text, ',', None)
}

/// [`csv_read`] with another `delimiter` (a tab for `.tsv` and `.smi`), and with the
/// column names given instead of read from a header row when `names` is `Some`
/// (an empty list names them `column_1`, `column_2`, …). Blank lines are skipped.
pub fn delimited_read(
    text: &str,
    delimiter: char,
    names: Option<&[String]>,
) -> Result<DataFrame, String> {
    let mut rows = csv_rows(text, delimiter)?
        .into_iter()
        .filter(|r| !(r.len() == 1 && r[0].trim().is_empty()));
    let (header, first_row) = match names {
        None => (rows.next().ok_or("the table has no header row")?, 2),
        Some(names) => {
            let rows_vec: Vec<Vec<String>> = rows.collect();
            let width = rows_vec.first().map_or(names.len(), Vec::len);
            let header = if names.is_empty() {
                (1..=width).map(|i| format!("column_{i}")).collect()
            } else {
                names.to_vec()
            };
            return finish(header, rows_vec, 1);
        }
    };
    finish(header, rows.collect(), first_row)
}

/// The frame of `rows` under `header`, typed per column (see [`csv_read`]).
/// `first_row` is the 1-based line of `rows[0]`, for messages.
fn finish(
    header: Vec<String>,
    rows: Vec<Vec<String>>,
    first_row: usize,
) -> Result<DataFrame, String> {
    for (i, r) in rows.iter().enumerate() {
        if r.len() != header.len() {
            return Err(format!(
                "row {} has {} fields; the header has {}",
                i + first_row,
                r.len(),
                header.len()
            ));
        }
    }
    let mut columns = Vec::with_capacity(header.len());
    for (c, name) in header.iter().enumerate() {
        let cells: Vec<Option<&str>> = rows
            .iter()
            .map(|r| Some(r[c].as_str()).filter(|s| !s.is_empty()))
            .collect();
        let present = || cells.iter().flatten();
        let s = if present().count() > 0 && present().all(|v| v.parse::<u32>().is_ok()) {
            Series::new(
                name.into(),
                cells
                    .iter()
                    .map(|v| v.map(|v| v.parse::<u32>().expect("checked")))
                    .collect::<Vec<_>>(),
            )
        } else if present().count() > 0 && present().all(|v| v.parse::<f64>().is_ok()) {
            Series::new(
                name.into(),
                cells
                    .iter()
                    .map(|v| v.map(|v| v.parse::<f64>().expect("checked")))
                    .collect::<Vec<_>>(),
            )
        } else if present().count() > 0 && present().all(|v| matches!(*v, "true" | "false")) {
            Series::new(
                name.into(),
                cells
                    .iter()
                    .map(|v| v.map(|v| v == "true"))
                    .collect::<Vec<_>>(),
            )
        } else {
            Series::new(name.into(), cells)
        };
        columns.push(Column::from(s));
    }
    let df = DataFrame::new(rows.len(), columns).map_err(|e| e.to_string())?;
    debug_assert!(df.columns().iter().all(|c| matches!(
        c.dtype(),
        DataType::UInt32 | DataType::Float64 | DataType::Boolean | DataType::String
    )));
    Ok(df)
}

/// RFC 4180 records (with `delimiter` for the comma): quoted fields may hold delimiters, quotes (doubled) and line breaks;
/// CRLF or LF ends a record; a final line break is optional.
fn csv_rows(text: &str, delimiter: char) -> Result<Vec<Vec<String>>, String> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut quoted = false;
    let mut any = false;
    while let Some(c) = chars.next() {
        any = true;
        if quoted {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => quoted = false,
                c => field.push(c),
            }
            continue;
        }
        match c {
            '"' if field.is_empty() => quoted = true,
            c if c == delimiter => row.push(std::mem::take(&mut field)),
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                any = false;
            }
            c => field.push(c),
        }
    }
    if quoted {
        return Err("the table ends inside a quoted field".into());
    }
    if any {
        row.push(field);
        rows.push(row);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("mold-nodes-files-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    #[test]
    fn a_table_round_trips_with_its_column_types_and_nulls() {
        let df = DataFrame::new(
            3,
            vec![
                Series::new("id".into(), ["a,1", "b \"q\"", "c\nd"]).into(),
                Series::new("n".into(), [Some(1u32), None, Some(3)]).into(),
                Series::new("x".into(), [Some(0.5f64), Some(-2.0), None]).into(),
                Series::new("ok".into(), [Some(true), Some(false), None]).into(),
            ],
        )
        .unwrap();
        let text = csv_write(&[&df, &df]).unwrap();
        let back = csv_read(&text).unwrap();
        assert_eq!(back.height(), 6, "two frames concatenate");
        assert_eq!(back.slice(0, 3), df);
        // CRLF and no final newline read the same.
        let crlf = text.replace('\n', "\r\n");
        assert_eq!(
            csv_read(crlf.trim_end())
                .unwrap()
                .slice(0, 3)
                .column("n")
                .unwrap(),
            df.column("n").unwrap()
        );
        let other = DataFrame::new(1, vec![Series::new("z".into(), [1u32]).into()]).unwrap();
        assert!(
            csv_write(&[&df, &other])
                .unwrap_err()
                .contains("different columns")
        );
        assert!(csv_read("a,b\n1\n").unwrap_err().contains("row 2"));
        assert!(csv_read("a\n\"open\n").unwrap_err().contains("quoted"));
        // A negative integer is a number, not a UInt32.
        let neg = csv_read("v\n-1\n2\n").unwrap();
        assert_eq!(neg.column("v").unwrap().dtype(), &DataType::Float64);
    }

    #[test]
    fn sequences_scalars_and_ligands_round_trip() {
        let p = tmp("seq.fasta");
        let a = Value::new(PortType::Sequence, "MKV/GGS".to_string());
        let b = Value::new(PortType::Sequence, "AAA".to_string());
        write(PortType::Sequence, &[a, b], &p).unwrap();
        let back = read(PortType::Sequence, &p, "w").unwrap();
        assert_eq!(back.downcast_ref::<String>().unwrap(), "MKV/GGS/AAA");

        let p = tmp("s.json");
        write(PortType::Scalar, &[Value::new(PortType::Scalar, 7i64)], &p).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "7");
        assert_eq!(
            read(PortType::Scalar, &p, "w")
                .unwrap()
                .downcast_ref::<i64>(),
            Some(&7)
        );
        write(
            PortType::Scalar,
            &[Value::new(PortType::Scalar, 0.25f64)],
            &p,
        )
        .unwrap();
        assert_eq!(
            read(PortType::Scalar, &p, "w")
                .unwrap()
                .downcast_ref::<f64>(),
            Some(&0.25)
        );
        let two = [
            Value::new(PortType::Scalar, 1i64),
            Value::new(PortType::Scalar, 2i64),
        ];
        assert!(
            write(PortType::Scalar, &two, &tmp("x.json"))
                .unwrap_err()
                .contains("concatenate")
        );

        // Two one-ligand sets, as a partition gives them, become one two-record SDF
        // whose titles are the ids.
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/egfr/reference_ligand.sdf");
        let set = read(PortType::LigandSet, &fixture, "w").unwrap();
        let mut renamed = set.downcast_ref::<LigandSet>().unwrap().clone();
        renamed.ligands[0].id = "second".into();
        let p = tmp("ligands.sdf");
        write(
            PortType::LigandSet,
            &[set.clone(), Value::new(PortType::LigandSet, renamed)],
            &p,
        )
        .unwrap();
        let back = read(PortType::LigandSet, &p, "w").unwrap();
        let back = back.downcast_ref::<LigandSet>().unwrap();
        let first = set.downcast_ref::<LigandSet>().unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back.ligands[1].id, "second");
        assert_eq!(back.ligands[0].id, first.ligands[0].id);
        assert_eq!(back.ligands[0].properties, first.ligands[0].properties);
        assert_eq!(
            back.arena.pose_bonds(back.ligands[1].pose).unwrap().len(),
            first.arena.pose_bonds(first.ligands[0].pose).unwrap().len(),
            "bonds survive"
        );
        assert!(write(PortType::PoseSet, &[], &p).is_err());
    }
}

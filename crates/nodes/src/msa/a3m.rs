//! A3M: the alignment format, and the provider that imports one from disk.
//!
//! A3M is FASTA with a convention: the **first record is the query**, uppercase and
//! `-` are columns of the query, and **lowercase** letters are insertions the query
//! has no column for (so rows have different lengths, which is the whole point of the
//! format — it is FASTA's gapped form minus the query's gap columns).
//!
//! The reader is deliberately forgiving about layout and strict about structure: `#`
//! comment lines and blank lines anywhere, records wrapped over any number of lines,
//! CRLF or LF. A sequence line before the first `>`, an empty record or an empty file
//! is an error, because each of those means the file is not what the caller thinks.

use std::path::{Path, PathBuf};

use mold_graph::{ParamSpec, Params};

use super::{Msa, MsaError, MsaProvider, MsaRequest};

/// The provider id a recipe names. Stable forever.
pub const ID: &str = "a3m";

/// One record of an alignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A3mRecord {
    /// The header line without its `>`.
    pub name: String,
    /// The sequence, every line joined, as written (case and gaps kept).
    pub sequence: String,
}

/// Parse A3M (or plain FASTA) text into its records, query first.
pub fn parse_a3m(text: &str) -> Result<Vec<A3mRecord>, MsaError> {
    let mut out: Vec<A3mRecord> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim_end_matches(['\r', ' ', '\t']);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('>') {
            out.push(A3mRecord {
                name: name.trim().to_string(),
                sequence: String::new(),
            });
            continue;
        }
        let Some(record) = out.last_mut() else {
            return Err(MsaError::Malformed(format!(
                "line {}: a sequence before any `>` header",
                n + 1
            )));
        };
        if let Some(bad) = line.chars().find(|c| !is_a3m_char(*c)) {
            return Err(MsaError::Malformed(format!(
                "line {}: {bad:?} is not a residue, a gap or an insertion",
                n + 1
            )));
        }
        record.sequence.push_str(line);
    }
    if out.is_empty() {
        return Err(MsaError::Malformed(
            "no `>` record: this is not an alignment".into(),
        ));
    }
    if let Some(empty) = out.iter().find(|r| r.sequence.is_empty()) {
        return Err(MsaError::Malformed(format!(
            "record `{}` has no sequence",
            empty.name
        )));
    }
    Ok(out)
}

/// A residue, a gap (`-`, `.`), an insertion (lowercase) or a stop (`*`).
fn is_a3m_char(c: char) -> bool {
    c.is_ascii_alphabetic() || matches!(c, '-' | '.' | '*')
}

/// Records back to A3M text, wrapped at `wrap` columns (0 = one line per record).
pub fn format_a3m(records: &[A3mRecord], wrap: usize) -> String {
    let mut out = String::new();
    for r in records {
        out.push('>');
        out.push_str(&r.name);
        out.push('\n');
        if wrap == 0 || r.sequence.len() <= wrap {
            out.push_str(&r.sequence);
            out.push('\n');
            continue;
        }
        let bytes = r.sequence.as_bytes();
        for chunk in bytes.chunks(wrap) {
            // `is_a3m_char` keeps every sequence byte ASCII, so this never splits a
            // character.
            out.push_str(std::str::from_utf8(chunk).expect("ASCII"));
            out.push('\n');
        }
    }
    out
}

/// **Import an alignment from a local file.** Always available, and makes no network
/// call: this is the path CI and an offline machine take (ADR-0014).
#[derive(Debug, Clone, Copy, Default)]
pub struct A3mImport;

impl MsaProvider for A3mImport {
    fn id(&self) -> &str {
        ID
    }

    /// Nothing leaves this machine, so this provider needs no consent.
    fn endpoint(&self, _: &Params) -> Option<String> {
        None
    }

    /// The file's contents, so editing the alignment on disk re-cooks this node and
    /// everything downstream — exactly as Load Structure treats its structure file.
    fn fingerprint(&self, params: &Params) -> Vec<u8> {
        let mut h = blake3::Hasher::new();
        h.update(ID.as_bytes());
        h.update(b"\0");
        h.update(&crate::file_fingerprint(params.str("path").unwrap_or("")));
        h.finalize().as_bytes().to_vec()
    }

    fn params(&self) -> Vec<ParamSpec> {
        vec![
            ParamSpec::new("path", "")
                .doc("the .a3m (or FASTA) alignment to import; read as written, never rewritten"),
        ]
    }

    fn fetch(&self, request: &MsaRequest<'_>) -> Result<Msa, MsaError> {
        let path = PathBuf::from(request.params.str("path").map_err(to_config)?);
        if path.as_os_str().is_empty() {
            return Err(MsaError::Config(
                "`path` is empty: name an .a3m file to import (or set `provider` to a \
                 provider that fetches one)"
                    .into(),
            ));
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| MsaError::Io(format!("cannot read {}: {e}", display(&path))))?;
        Msa::parse(text, ID, display(&path), request.sequence)
            .map_err(|e| prefix(e, &display(&path)))
    }
}

fn to_config(e: mold_graph::NodeError) -> MsaError {
    MsaError::Config(e.to_string())
}

/// A path with forward slashes, so a message reads the same on every platform.
fn display(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn prefix(e: MsaError, what: &str) -> MsaError {
    match e {
        MsaError::Malformed(m) => MsaError::Malformed(format!("{what}: {m}")),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
# a comment, as hhsuite writes
>query one
MKVL
AA

>homolog A
MK-L
aaAA
>homolog B
MKVLAA
";

    #[test]
    fn comments_blank_lines_and_wrapped_records_all_read() {
        let records = parse_a3m(SAMPLE).expect("a valid a3m");
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].name, "query one");
        assert_eq!(records[0].sequence, "MKVLAA", "lines joined");
        assert_eq!(records[1].sequence, "MK-LaaAA", "case and gaps kept");
        assert_eq!(super::super::ungapped(&records[1].sequence), "MKLAA");
    }

    #[test]
    fn crlf_reads_the_same_as_lf() {
        assert_eq!(
            parse_a3m(&SAMPLE.replace('\n', "\r\n")).expect("crlf"),
            parse_a3m(SAMPLE).expect("lf")
        );
    }

    #[test]
    fn a_file_that_is_not_an_alignment_is_refused_with_a_reason() {
        for (text, want) in [
            ("", "not an alignment"),
            ("   \n#only a comment\n", "not an alignment"),
            ("MKVL\n>q\nMKVL\n", "before any `>` header"),
            (">q\nMKVL\n>empty\n", "has no sequence"),
            (">q\nMK VL\n", "is not a residue"),
            (">q\nMK3L\n", "is not a residue"),
        ] {
            let e = parse_a3m(text).expect_err(&format!("{text:?} must be refused"));
            let m = e.to_string();
            assert!(m.contains(want), "{m:?} should mention {want:?}");
        }
    }

    #[test]
    fn records_round_trip_through_the_formatter() {
        let records = parse_a3m(SAMPLE).expect("a valid a3m");
        let text = format_a3m(&records, 4);
        assert_eq!(parse_a3m(&text).expect("re-read"), records);
        assert!(text.starts_with(">query one\nMKVL\nAA\n"), "{text:?}");
        assert_eq!(format_a3m(&records, 0).lines().count(), 6, "one line each");
    }

    #[test]
    fn importing_reads_the_file_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!(
            "mold-a3m-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("a temp dir");
        let path = dir.join("x.a3m");
        std::fs::write(&path, SAMPLE).expect("write");

        let mut params = Params::new();
        params
            .0
            .insert("path".into(), path.to_string_lossy().to_string().into());
        let cancel = mold_graph::CancelToken::new();
        let msa = A3mImport
            .fetch(&MsaRequest {
                sequence: "MKVLAA",
                hash: &super::super::sequence_hash("MKVLAA"),
                params: &params,
                cancel: &cancel,
            })
            .expect("the file imports");
        assert_eq!((msa.provider.as_str(), msa.depth), (ID, 3));
        assert_eq!(msa.query, "MKVLAA");
        assert!(msa.source.ends_with("x.a3m"), "{}", msa.source);
        // The fingerprint follows the file's contents, like Load Structure's.
        let before = A3mImport.fingerprint(&params);
        std::fs::write(&path, SAMPLE.replace("MKVLAA\n", "MKVLAC\n")).expect("rewrite");
        assert_ne!(A3mImport.fingerprint(&params), before);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_or_missing_path_says_what_to_do() {
        let cancel = mold_graph::CancelToken::new();
        let request = |params: &Params| {
            A3mImport
                .fetch(&MsaRequest {
                    sequence: "MKVL",
                    hash: "0",
                    params,
                    cancel: &cancel,
                })
                .expect_err("no file")
                .to_string()
        };
        let mut empty = Params::new();
        empty.0.insert("path".into(), "".into());
        assert!(request(&empty).contains("name an .a3m file"));

        let mut missing = Params::new();
        missing
            .0
            .insert("path".into(), "no/such/alignment.a3m".into());
        let m = request(&missing);
        assert!(m.contains("cannot read no/such/alignment.a3m"), "{m}");
    }
}

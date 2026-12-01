//! Worker manifests (`workers/<name>/manifest.toml`): validated. A manifest says what
//! a worker is and how to launch it.
//!
//! ```toml
//! name = "boltz2"
//! executable = "python -m mold_worker_boltz2"  # argv; "double quotes" group words
//! environment = "conda:mold-boltz2"            # "none" | "conda:<env name>" | "uv"
//! needs_gpu = true
//! model = "boltz-2"
//! model_version = "2.0.3"                      # optional, pinned deliberately
//! license = "MIT"                              # optional
//! ```
//!
//! `"none"` and `"conda:<env>"` environments are declared only: Mold never creates or
//! repairs them. A `"uv"` environment (ADR-0015) is a locked uv project in the
//! worker's directory (`pyproject.toml` + `uv.lock`) that **Mold** installs, into
//! `<environment root>/<16 hex of the lock hash>`; this module names and checks that directory and
//! launches from it, and installing it is the session's job.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use mold_graph::Needs;
use serde::Deserialize;

use crate::error::ConfigError;
use crate::node_decl::{self, NodeDecl, RawNode};

/// The file name inside a worker's directory.
pub const MANIFEST_FILE: &str = "manifest.toml";

/// A `uv` worker's project file, beside its manifest.
pub const UV_PROJECT_FILE: &str = "pyproject.toml";

/// A `uv` worker's lock file, beside its manifest. Its hash names the environment.
pub const UV_LOCK_FILE: &str = "uv.lock";

/// The file that marks an installed environment. Mold's installer writes it **last**,
/// after `uv sync` succeeded, in the environment it built in place; a directory
/// without it is an interrupted install, never run and wiped by the next install.
/// (Not `pyvenv.cfg`: uv writes that first. Not build-elsewhere-and-rename: a virtual
/// environment's scripts and console launchers hold absolute paths, so a moved
/// environment breaks them.)
pub const ENV_MARKER_FILE: &str = "mold-env.toml";

/// Where a worker's executable runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Environment {
    /// The executable runs as is.
    None,
    /// Inside a conda environment: launched as `conda run --no-capture-output -n <env> …`.
    /// Declared only: Mold never creates or repairs it.
    Conda(String),
    /// A locked uv project in the worker's directory, installed by Mold into
    /// `<environment root>/<lock>` and launched from that environment (ADR-0015).
    Uv {
        /// 64 hex digits: BLAKE3 of `uv.lock` with CRLF read as LF, so a checkout's
        /// line endings never name a different environment. Same lock, same
        /// environment, on every machine.
        lock: String,
    },
}

impl Environment {
    /// The environment's identity for a worker node's fingerprint (ADR-0015 §5): a
    /// `uv` worker's results change when its lock does. Empty for other kinds, whose
    /// contents Mold cannot see.
    pub fn identity(&self) -> &str {
        match self {
            Self::Uv { lock } => lock,
            Self::None | Self::Conda(_) => "",
        }
    }
}

/// BLAKE3 of a lock file's text with every CRLF read as LF, as 64 hex digits.
pub fn lock_hash(bytes: &[u8]) -> String {
    let mut h = blake3::Hasher::new();
    let mut rest = bytes;
    while let Some(i) = rest.windows(2).position(|w| w == b"\r\n") {
        h.update(&rest[..i]);
        rest = &rest[i + 1..];
    }
    h.update(rest);
    h.finalize().to_hex().to_string()
}

/// How many hex digits of the lock hash name an environment's directory: 64 bits, so two
/// locks never meet in practice, and 48 characters shorter than the whole hash. On
/// Windows the difference matters: RDKit's deepest file is 109 characters below the
/// environment, and a DLL path past 260 characters does not load.
pub const ENV_DIR_HEX: usize = 16;

/// The directory name of the environment a lock hash names (see [`ENV_DIR_HEX`]).
pub fn env_dir_name(lock: &str) -> &str {
    &lock[..ENV_DIR_HEX.min(lock.len())]
}

/// The directory a virtual environment keeps its executables in.
pub fn env_scripts_dir(env: &Path) -> PathBuf {
    env.join(if cfg!(windows) { "Scripts" } else { "bin" })
}

/// A validated worker manifest.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    /// The worker's name: what `CommandJob::worker` refers to.
    pub name: String,
    /// The command line, split into words.
    pub executable: Vec<String>,
    pub environment: Environment,
    pub needs_gpu: bool,
    pub model: String,
    pub model_version: Option<String>,
    pub license: Option<String>,
    /// The directory the manifest was read from (relative executables resolve here).
    pub dir: PathBuf,
    /// Node kinds this worker cooks (`[[node]]`; ADR-0015 §6). Empty for a worker
    /// run by its own Rust node (co-fold).
    pub nodes: Vec<NodeDecl>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    name: String,
    executable: String,
    environment: String,
    needs_gpu: bool,
    model: String,
    model_version: Option<String>,
    license: Option<String>,
    #[serde(default)]
    node: Vec<RawNode>,
}

impl Manifest {
    /// Parse and validate a manifest's text. `dir` is the worker's directory; a `uv`
    /// manifest reads its `pyproject.toml` and `uv.lock` from there.
    pub fn parse(text: &str, dir: &Path) -> Result<Self, String> {
        let raw: Raw = toml::from_str(text).map_err(|e| e.to_string().trim().to_string())?;
        if !valid_name(&raw.name) {
            return Err(format!(
                "`name` {:?} must be lowercase letters, digits, `-` or `_`",
                raw.name
            ));
        }
        let executable = split_words(&raw.executable)?;
        if executable.is_empty() {
            return Err("`executable` is empty".into());
        }
        let environment = match raw.environment.as_str() {
            "none" => Environment::None,
            "uv" => uv_environment(dir)?,
            e => match e.strip_prefix("conda:") {
                Some(env) if !env.trim().is_empty() && !env.contains(char::is_whitespace) => {
                    Environment::Conda(env.to_string())
                }
                _ => {
                    return Err(format!(
                        "`environment` {e:?} is not one of \"none\", \"conda:<env name>\" or \"uv\""
                    ));
                }
            },
        };
        for (field, value) in [
            ("model", Some(&raw.model)),
            ("model_version", raw.model_version.as_ref()),
            ("license", raw.license.as_ref()),
        ] {
            if value.is_some_and(|v| v.trim().is_empty()) {
                return Err(format!("`{field}` is empty"));
            }
        }
        let mut nodes: Vec<NodeDecl> = Vec::new();
        for raw in raw.node {
            let d = node_decl::parse(raw)?;
            if nodes.iter().any(|n| n.kind == d.kind) {
                return Err(format!("node kind `{}` is declared twice", d.kind));
            }
            nodes.push(d);
        }
        Ok(Self {
            name: raw.name,
            executable,
            environment,
            needs_gpu: raw.needs_gpu,
            model: raw.model,
            model_version: raw.model_version,
            license: raw.license,
            dir: dir.to_path_buf(),
            nodes,
        })
    }

    /// Read and validate `path` (a `manifest.toml`).
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let err = |message: String| ConfigError::Manifest {
            path: path.to_path_buf(),
            message,
        };
        let text = std::fs::read_to_string(path).map_err(|e| err(e.to_string()))?;
        let dir = path.parent().unwrap_or(Path::new("."));
        Self::parse(&text, dir).map_err(err)
    }

    /// What one item of this worker occupies: one slot, and a GPU if `needs_gpu`.
    /// For a worker node's [`Processor::needs`](mold_graph::Processor::needs).
    pub fn needs(&self) -> Needs {
        Needs {
            gpus: u32::from(self.needs_gpu),
            ..Needs::default()
        }
    }

    /// The full argv: the environment's prefix, then `executable`. A `uv` worker has
    /// no prefix: its program is looked up in its environment (see
    /// [`Workers::env_dir`]), so it needs neither `uv` nor activation to run.
    pub fn argv(&self) -> Vec<String> {
        let mut argv = match &self.environment {
            Environment::None | Environment::Uv { .. } => Vec::new(),
            Environment::Conda(env) => ["conda", "run", "--no-capture-output", "-n", env]
                .map(String::from)
                .to_vec(),
        };
        argv.extend(self.executable.iter().cloned());
        argv
    }
}

/// A `uv` worker's environment: both project files must be beside the manifest.
fn uv_environment(dir: &Path) -> Result<Environment, String> {
    for file in [UV_PROJECT_FILE, UV_LOCK_FILE] {
        if !dir.join(file).is_file() {
            return Err(format!(
                "`environment` \"uv\" needs `{file}` beside the manifest, in {}",
                dir.display()
            ));
        }
    }
    let lock = std::fs::read(dir.join(UV_LOCK_FILE))
        .map_err(|e| format!("cannot read `{UV_LOCK_FILE}`: {e}"))?;
    Ok(Environment::Uv {
        lock: lock_hash(&lock),
    })
}

/// A `uv` worker whose environment is not installed on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingEnvironment {
    /// The worker's name.
    pub worker: String,
    /// Where the environment belongs; `None` when no environment root is set.
    pub dir: Option<PathBuf>,
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Split a command line on whitespace; `"double quotes"` group words (no escapes).
/// Used for a manifest's `executable` and for a profile's `ssh_program`/`scp_program`.
pub(crate) fn split_words(s: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut any) = (false, false);
    for c in s.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    words.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if quoted {
        return Err("`executable` has an unclosed quote".into());
    }
    if any {
        words.push(cur);
    }
    Ok(words)
}

/// The workers this machine knows, by name, and where to find their executables.
#[derive(Debug, Clone, Default)]
pub struct Workers {
    manifests: BTreeMap<String, Manifest>,
    search_path: Vec<PathBuf>,
    env_root: Option<PathBuf>,
}

/// Where Mold keeps `uv` worker environments on this machine, one directory per lock
/// hash: `%LOCALAPPDATA%\Mold\envs` on Windows, `$XDG_DATA_HOME/mold/envs` (else
/// `~/.local/share/mold/envs`) elsewhere. `None` if the variables it needs are unset.
pub fn default_env_root() -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        var("LOCALAPPDATA").map(|d| d.join("Mold").join("envs"))
    } else {
        var("XDG_DATA_HOME")
            .or_else(|| var("HOME").map(|h| h.join(".local").join("share")))
            .map(|d| d.join("mold").join("envs"))
    }
}

impl Workers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Where `uv` worker environments live ([`default_env_root`] in the app and CLI).
    /// Without one, every `uv` worker counts as not installed.
    pub fn with_env_root(mut self, dir: impl Into<PathBuf>) -> Self {
        self.env_root = Some(dir.into());
        self
    }

    /// Where `m`'s environment belongs: `<environment root>/<first 16 hex of the lock hash>`. `None` for a
    /// worker that is not `uv`, or when no environment root is set.
    pub fn env_dir(&self, m: &Manifest) -> Option<PathBuf> {
        match &m.environment {
            Environment::Uv { lock } => self.env_root.as_ref().map(|r| r.join(env_dir_name(lock))),
            Environment::None | Environment::Conda(_) => None,
        }
    }

    /// The `uv` workers whose environment is not installed here, by name. For a run to
    /// refuse before cooking and name what to install (ADR-0015 §4).
    pub fn missing_environments(&self) -> Vec<MissingEnvironment> {
        self.manifests
            .values()
            .filter(|m| matches!(m.environment, Environment::Uv { .. }))
            .filter_map(|m| {
                let dir = self.env_dir(m);
                let installed = dir
                    .as_ref()
                    .is_some_and(|d| d.join(ENV_MARKER_FILE).is_file());
                (!installed).then(|| MissingEnvironment {
                    worker: m.name.clone(),
                    dir,
                })
            })
            .collect()
    }

    /// The installed environment of a `uv` worker and its program, found **only** in
    /// that environment's scripts directory (a bare name), or relative to the manifest
    /// (a path): never on `PATH`, where another Python would answer silently.
    pub(crate) fn resolve_uv_program(
        &self,
        program: &str,
        m: &Manifest,
    ) -> Result<(PathBuf, PathBuf), String> {
        let missing = |why: String| {
            format!(
                "its uv environment is not installed ({why}); install it with `mold workers sync {}` (ADR-0015)",
                m.name
            )
        };
        let env = self
            .env_dir(m)
            .ok_or_else(|| missing("no environment directory is set on this machine".into()))?;
        if !env.join(ENV_MARKER_FILE).is_file() {
            return Err(missing(format!("expected at {}", env.display())));
        }
        let p = Path::new(program);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else if p.components().count() > 1 {
            m.dir.join(p)
        } else {
            env_scripts_dir(&env).join(p)
        };
        let found = executable_in(&full).ok_or_else(|| {
            format!(
                "executable `{program}` is not in its uv environment ({})",
                full.display()
            )
        })?;
        Ok((found, env))
    }

    /// Load every `<dir>/<name>/manifest.toml`. Any invalid manifest (or one whose
    /// `name` is not its directory's name) fails the whole load, naming every bad file.
    pub fn load_dir(dir: &Path) -> Result<Self, ConfigError> {
        let entries = std::fs::read_dir(dir).map_err(|e| ConfigError::Manifest {
            path: dir.to_path_buf(),
            message: format!("cannot read the workers directory: {e}"),
        })?;
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path().join(MANIFEST_FILE))
            .filter(|p| p.is_file())
            .collect();
        paths.sort();
        let mut workers = Self::new();
        let mut errors = Vec::new();
        for path in paths {
            let r = Manifest::load(&path).and_then(|m| {
                let dir_name = path
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                if m.name != dir_name {
                    return Err(ConfigError::Manifest {
                        path: path.clone(),
                        message: format!(
                            "`name` is {:?} but the directory is {dir_name:?}",
                            m.name
                        ),
                    });
                }
                workers.insert(m)
            });
            if let Err(e) = r {
                errors.push(e);
            }
        }
        match errors.len() {
            0 => Ok(workers),
            1 => Err(errors.remove(0)),
            _ => Err(ConfigError::Manifest {
                path: dir.to_path_buf(),
                message: errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; "),
            }),
        }
    }

    /// Add one manifest. A second worker with the same name is refused, and so is a
    /// node kind another worker already declares.
    pub fn insert(&mut self, m: Manifest) -> Result<(), ConfigError> {
        let refuse = |message: String| ConfigError::Manifest {
            path: m.dir.join(MANIFEST_FILE),
            message,
        };
        if let Some(old) = self.manifests.get(&m.name) {
            return Err(refuse(format!(
                "worker `{}` is already defined in {}",
                m.name,
                old.dir.display()
            )));
        }
        for d in &m.nodes {
            if let Some((other, _)) = self.node(&d.kind) {
                return Err(refuse(format!(
                    "node kind `{}` is already declared by worker `{}`",
                    d.kind, other.name
                )));
            }
        }
        self.manifests.insert(m.name.clone(), m);
        Ok(())
    }

    /// Every node kind the workers declare, with the worker that cooks it, by worker
    /// name then declaration order.
    pub fn declared_nodes(&self) -> impl Iterator<Item = (&Manifest, &NodeDecl)> {
        self.manifests
            .values()
            .flat_map(|m| m.nodes.iter().map(move |d| (m, d)))
    }

    /// The worker that declares node kind `kind`, and its declaration.
    pub fn node(&self, kind: &str) -> Option<(&Manifest, &NodeDecl)> {
        self.declared_nodes().find(|(_, d)| d.kind == kind)
    }

    /// Directories searched first for a bare executable name (e.g. `target/debug`),
    /// before the manifest's own directory and `PATH`.
    pub fn with_search_path(mut self, dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        self.search_path.extend(dirs);
        self
    }

    pub fn get(&self, name: &str) -> Option<&Manifest> {
        self.manifests.get(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.manifests.keys().map(String::as_str)
    }

    /// Resolve a program name on this machine: a path with a directory part is taken
    /// relative to the manifest; a bare name is looked up in the search path, the
    /// manifest's directory, then `PATH`.
    pub(crate) fn resolve_program(&self, program: &str, m: &Manifest) -> Result<PathBuf, String> {
        let p = Path::new(program);
        if p.is_absolute() || p.components().count() > 1 {
            let full = if p.is_absolute() {
                p.to_path_buf()
            } else {
                m.dir.join(p)
            };
            return executable_in(&full)
                .ok_or_else(|| format!("executable {} does not exist", full.display()));
        }
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        let dirs = self
            .search_path
            .iter()
            .cloned()
            .chain([m.dir.clone()])
            .chain(std::env::split_paths(&path_var));
        for dir in dirs {
            if let Some(found) = executable_in(&dir.join(program)) {
                return Ok(found);
            }
        }
        Err(format!(
            "executable `{program}` not found in the worker search path, {} or PATH",
            m.dir.display()
        ))
    }
}

/// `path` itself, or with a Windows executable extension, if it is a file.
fn executable_in(path: &Path) -> Option<PathBuf> {
    let mut candidates = vec![path.to_path_buf()];
    if cfg!(windows) && path.extension().is_none() {
        for ext in ["exe", "com", "bat", "cmd"] {
            let mut s = OsString::from(path.as_os_str());
            s.push(".");
            s.push(ext);
            candidates.insert(candidates.len() - 1, PathBuf::from(s));
        }
    }
    candidates.into_iter().find(|c| c.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOCK: &str = r#"
name = "mock-cofold"
executable = "mock-cofold"
environment = "none"
needs_gpu = false
model = "fixture-replay"
"#;

    #[test]
    fn the_shipped_manifests_are_valid() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../workers");
        let w = Workers::load_dir(&dir).unwrap();
        assert_eq!(
            w.names().collect::<Vec<_>>(),
            ["boltz2", "mock-cofold", "rdkit", "vina"]
        );
        // The first worker whose nodes are declared, not written in Rust (ADR-0015).
        let rdkit = w.get("rdkit").unwrap();
        assert!(matches!(rdkit.environment, Environment::Uv { .. }));
        assert_eq!(
            w.declared_nodes()
                .map(|(m, d)| (m.name.as_str(), d.kind.as_str()))
                .collect::<Vec<_>>(),
            [("rdkit", "smiles_to_ligands"), ("rdkit", "prepare_ligands")]
        );
        let boltz = w.get("boltz2").unwrap();
        assert_eq!(boltz.environment, Environment::Conda("mold-boltz2".into()));
        assert_eq!(boltz.needs().gpus, 1);
        assert_eq!(
            boltz.argv(),
            [
                "conda",
                "run",
                "--no-capture-output",
                "-n",
                "mold-boltz2",
                "python",
                "-m",
                "mold_worker_boltz2"
            ]
        );
        assert_eq!(w.get("mock-cofold").unwrap().needs(), Needs::default());
    }

    #[test]
    fn invalid_manifests_say_what_is_wrong() {
        let dir = Path::new("w");
        let cases = [
            (MOCK.replace("needs_gpu = false\n", ""), "needs_gpu"),
            (MOCK.replace("\"none\"", "\"docker:x\""), "environment"),
            (MOCK.replace("\"none\"", "\"conda:\""), "environment"),
            (
                MOCK.replace("\"mock-cofold\"\nexec", "\"Mock Cofold\"\nexec"),
                "name",
            ),
            (
                MOCK.replace("executable = \"mock-cofold\"", "executable = \"  \""),
                "empty",
            ),
            (
                MOCK.replace("executable = \"mock-cofold\"", "executable = \"\\\"a b\""),
                "quote",
            ),
            (format!("{MOCK}gpu = true\n"), "gpu"),
            (
                MOCK.replace("needs_gpu = false", "needs_gpu = \"no\""),
                "needs_gpu",
            ),
            (MOCK.replace("\"fixture-replay\"", "\"\""), "model"),
        ];
        for (text, want) in cases {
            let e = Manifest::parse(&text, dir).unwrap_err();
            assert!(e.contains(want), "{e:?} should mention {want:?}");
        }
        Manifest::parse(MOCK, dir).unwrap();
    }

    /// A worker directory under the temp dir holding `files`, removed on drop.
    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str, files: &[(&str, &[u8])]) -> Self {
            let d = std::env::temp_dir().join(format!(
                "mold-jobs-uv-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            for (name, bytes) in files {
                std::fs::write(d.join(name), bytes).unwrap();
            }
            Self(d)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const UV: &str = r#"
name = "chem"
executable = "python -m mold_worker_chem"
environment = "uv"
needs_gpu = false
model = "rdkit"
"#;
    const LOCK: &[u8] = b"version = 1\n[[package]]\nname = \"rdkit\"\n";

    #[test]
    fn a_uv_manifest_is_named_by_its_lock_whatever_the_line_endings() {
        let lf = Dir::new("lf", &[(UV_PROJECT_FILE, b""), (UV_LOCK_FILE, LOCK)]);
        let crlf_lock = String::from_utf8(LOCK.to_vec())
            .unwrap()
            .replace('\n', "\r\n");
        let crlf = Dir::new(
            "crlf",
            &[(UV_PROJECT_FILE, b""), (UV_LOCK_FILE, crlf_lock.as_bytes())],
        );
        let a = Manifest::parse(UV, &lf.0).unwrap();
        let b = Manifest::parse(UV, &crlf.0).unwrap();
        let want = blake3::hash(LOCK).to_hex().to_string();
        assert_eq!(a.environment, Environment::Uv { lock: want.clone() });
        assert_eq!(
            b.environment, a.environment,
            "CRLF names the same environment"
        );
        assert_eq!(a.environment.identity(), want);
        assert_eq!(Environment::None.identity(), "");
        // No prefix: the program is found in the installed environment.
        assert_eq!(a.argv(), ["python", "-m", "mold_worker_chem"]);
        // A lone CR is content, not a line ending.
        assert_ne!(lock_hash(b"a\rb"), lock_hash(b"a\nb"));
        assert_eq!(lock_hash(b"a\r\n\r\nb"), lock_hash(b"a\n\nb"));
    }

    #[test]
    fn a_uv_manifest_needs_both_project_files() {
        for (missing, files) in [
            (UV_LOCK_FILE, [(UV_PROJECT_FILE, b"" as &[u8])]),
            (UV_PROJECT_FILE, [(UV_LOCK_FILE, LOCK)]),
        ] {
            let d = Dir::new(missing, &files);
            let e = Manifest::parse(UV, &d.0).unwrap_err();
            assert!(e.contains(missing) && e.contains("uv"), "{e}");
        }
        for bad in ["\"uv:x\"", "\"UV\""] {
            let e = Manifest::parse(&UV.replace("\"uv\"", bad), Path::new("w")).unwrap_err();
            assert!(e.contains("\"uv\""), "{bad}: {e}");
        }
    }

    #[test]
    fn a_uv_environment_counts_as_installed_only_with_its_marker() {
        let d = Dir::new("installed", &[(UV_PROJECT_FILE, b""), (UV_LOCK_FILE, LOCK)]);
        let mut w = Workers::new();
        w.insert(Manifest::parse(UV, &d.0).unwrap()).unwrap();
        w.insert(Manifest::parse(MOCK, &d.0).unwrap()).unwrap();
        // No root: missing, and nowhere to put it.
        assert_eq!(
            w.missing_environments(),
            [MissingEnvironment {
                worker: "chem".into(),
                dir: None
            }]
        );
        let root = d.0.join("envs");
        let w = w.with_env_root(&root);
        let m = w.get("chem").unwrap();
        let env = root.join(&m.environment.identity()[..ENV_DIR_HEX]);
        assert_eq!(w.env_dir(m), Some(env.clone()));
        assert_eq!(w.env_dir(w.get("mock-cofold").unwrap()), None);
        // A directory alone is an interrupted install, not an environment.
        std::fs::create_dir_all(env_scripts_dir(&env)).unwrap();
        assert_eq!(w.missing_environments()[0].dir, Some(env.clone()));
        let e = w.resolve_uv_program("python", m).unwrap_err();
        assert!(
            e.contains("not installed") && e.contains("mold workers sync chem"),
            "{e}"
        );
        std::fs::write(env.join(ENV_MARKER_FILE), "").unwrap();
        assert!(w.missing_environments().is_empty());
        // Installed, but the program is not in it: never fall back to PATH.
        let e = w.resolve_uv_program("python", m).unwrap_err();
        assert!(e.contains("not in its uv environment"), "{e}");
    }

    #[test]
    fn executable_words_and_quotes() {
        assert_eq!(
            split_words(r#""C:\Program Files\w\w.exe" --flag  x"#).unwrap(),
            [r"C:\Program Files\w\w.exe", "--flag", "x"]
        );
        assert_eq!(split_words(r#"a "" b"#).unwrap(), ["a", "", "b"]);
    }

    const NODES: &str = r#"
[[node]]
kind = "smiles_to_ligands"
inputs = [{ name = "smiles", type = "Table" }]
outputs = [{ name = "ligands", type = "LigandSet" }]

[[node]]
kind = "prepare_ligands"
inputs = [{ name = "ligands", type = "LigandSet" }]
outputs = [{ name = "ligands", type = "LigandSet" }]
[node.params]
standardize = true
"#;

    #[test]
    fn a_manifest_declares_node_kinds_and_workers_find_them() {
        let m = Manifest::parse(&format!("{MOCK}{NODES}"), Path::new("w")).unwrap();
        let kinds: Vec<&str> = m.nodes.iter().map(|d| d.kind.as_str()).collect();
        assert_eq!(kinds, ["smiles_to_ligands", "prepare_ligands"]);
        assert_eq!(
            m.nodes[1].spec().param_spec("standardize").unwrap().default,
            mold_graph::ParamValue::Bool(true)
        );
        assert!(
            Manifest::parse(MOCK, Path::new("w"))
                .unwrap()
                .nodes
                .is_empty()
        );

        let mut w = Workers::new();
        w.insert(m).unwrap();
        let (worker, decl) = w.node("prepare_ligands").unwrap();
        assert_eq!(
            (worker.name.as_str(), decl.kind.as_str()),
            ("mock-cofold", "prepare_ligands")
        );
        assert_eq!(w.declared_nodes().count(), 2);
        assert!(w.node("cofold").is_none());

        // Another worker may not declare a kind that is already taken.
        let other = format!("{MOCK}{NODES}").replace("\"mock-cofold\"\nexec", "\"other\"\nexec");
        let e = w
            .insert(Manifest::parse(&other, Path::new("o")).unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("`smiles_to_ligands` is already declared by worker `mock-cofold`"),
            "{e}"
        );

        // Nor one manifest twice.
        let twice =
            format!("{MOCK}{NODES}").replace("\"smiles_to_ligands\"", "\"prepare_ligands\"");
        let e = Manifest::parse(&twice, Path::new("w")).unwrap_err();
        assert!(e.contains("declared twice"), "{e}");
        // A bad declaration fails the manifest, naming the node.
        let bad = format!("{MOCK}{NODES}").replace("type = \"Table\"", "type = \"Spreadsheet\"");
        let e = Manifest::parse(&bad, Path::new("w")).unwrap_err();
        assert!(
            e.contains("node `smiles_to_ligands`") && e.contains("Spreadsheet"),
            "{e}"
        );
    }

    #[test]
    fn a_bad_manifest_in_a_workers_dir_fails_the_load_and_names_the_file() {
        let root = std::env::temp_dir().join(format!("mold-jobs-manifests-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (name, text) in [
            ("mock-cofold", MOCK.to_string()),
            ("broken", MOCK.replace("model = \"fixture-replay\"\n", "")),
        ] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join(MANIFEST_FILE), text).unwrap();
        }
        let e = Workers::load_dir(&root).unwrap_err().to_string();
        let _ = std::fs::remove_dir_all(&root);
        assert!(e.contains("broken"), "{e}");
        assert!(e.contains("model"), "{e}");
    }
}

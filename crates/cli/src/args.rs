//! The command line: `mold run`, `mold check` and `mold workers`.
//!
//! clap's builder API (the derive would pull two more crates for one 30-line struct).
//! Parsing is separated from running so tests can build [`Command`] values directly
//! and `run` never touches `std::env`.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Arg, ArgAction, ArgMatches, value_parser};
use mold_graph::NodeId;

/// What the user asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Run(Box<RunArgs>),
    Check(CheckArgs),
    Workers(WorkersArgs),
}

/// `mold workers list|sync`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkersArgs {
    pub action: WorkersAction,
    pub workers: Option<PathBuf>,
}

/// What `mold workers` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkersAction {
    /// Every worker, its environment kind and, for `uv`, whether it is installed.
    List,
    /// Install these `uv` workers' environments; every missing one when empty.
    Sync { names: Vec<String>, offline: bool },
}

/// `mold run <recipe>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    pub recipe: PathBuf,
    /// Cache and worker run directories. Default: `<recipe dir>/.mold-cache/<stem>`.
    pub run_dir: Option<PathBuf>,
    /// Where the artefacts go. Default: `<run dir>/out`.
    pub out_dir: Option<PathBuf>,
    /// Run every node on this executor key, ignoring the recipe's keys.
    pub executor: Option<String>,
    /// Concurrent slots for the local executor keys this recipe names.
    pub jobs: Option<u32>,
    /// Cook (and write) only these nodes and what they need.
    pub targets: Vec<NodeId>,
    /// The `workers/` directory holding worker manifests.
    pub workers: Option<PathBuf>,
    /// Write the recipe back here with the provenance of this run.
    pub save_provenance: Option<PathBuf>,
    /// `--no-outputs`: cook and report, write nothing.
    pub write_outputs: bool,
    /// `--allow-network`: let an MSA provider send the receptor sequence off this
    /// machine. Off by default, and the only way to turn it on (ADR-0014): a recipe
    /// cannot grant it, because a recipe travels and consent does not.
    pub allow_network: bool,
    /// `-1` quiet, `0` default, `1+` verbose.
    pub verbosity: i8,
}

/// `mold check <recipe>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckArgs {
    pub recipe: PathBuf,
    pub workers: Option<PathBuf>,
}

const AFTER_RUN: &str = "\
EXIT CODES:
  0  every item cooked or came from the cache
  1  an item failed, was cancelled, or a node could not generate its items
  2  the command line is wrong
  3  the recipe is invalid (the message carries its line and column)
  4  this machine is misconfigured: unknown executor key, bad profile or manifest
  5  a file could not be read or written
  6  the recipe would send data off this machine and --allow-network was not given
     (nothing was sent)

OUTPUT:
  Progress goes to stderr, results to stdout, so `mold run r.toml > results` keeps
  working. -q silences the progress; -v adds every item state change.

  One file per output port of every terminal node (or of --targets), written into
  the output directory as `<node id>.<port>.<ext>`:
    Table      .csv                    the pose table's contract columns
    PoseSet    .sdf + .receptor.cif    one record per pose, the receptor beside it
    Structure  .cif                    mmCIF
    LigandSet  .sdf
    Sequence   .txt, Scalar  .txt

  Paths inside a recipe are resolved as written, so run it from the directory its
  paths assume. The run directory holds the item cache and the workers' run
  directories: a second run over the same one cooks nothing.

LEAVING THIS MACHINE:
  A recipe whose MSA Query node names a network provider (`provider = \"colabfold\"`)
  would send the receptor sequence to that server. Without --allow-network the run
  fails with exit 6 before anything is sent, and the message says both how to allow
  it and how to import a local .a3m instead. With it, the provider and its endpoint
  are named on stderr before the first request. `mold check` reports the same thing
  and sends nothing. An alignment fetched this way is cached in
  <recipe dir>/.mold-msa, keyed by the sequence hash, so it is fetched once.

  A remote executor is announced the same way (ADR-0009): see --executor.";

const AFTER_CHECK: &str = "\
Loads the recipe, validates it against this build's node kinds and resolves every
executor key it names, without cooking anything. Exit codes are `run`'s: 0 ok,
3 invalid recipe, 4 misconfigured machine (including a worker whose Python
environment is not installed: `mold workers sync` installs it).";

const AFTER_SYNC: &str = "\
Installs the Python environment of each named `uv` worker (ADR-0015), or of every
one not installed yet. Running this command is the consent: it downloads a Python
and the worker's locked packages (from pypi.org and github.com, or the index uv is
configured with, e.g. UV_INDEX_URL) and sends no structure or sequence data.
`mold run` never installs anything.

Environments live in $MOLD_ENVS, else %LOCALAPPDATA%\\Mold\\envs on Windows and
~/.local/share/mold/envs elsewhere, one per lock file. `uv` is $MOLD_UV, else the
one beside this executable, else the one on PATH.

EXIT CODES:
  0  every environment is installed
  1  an install failed (uv's own messages are on stderr)
  2  a named worker does not use a uv environment
  4  a named worker is not defined, or uv or the environment directory is missing";

fn workers_arg() -> Arg {
    Arg::new("workers")
        .long("workers")
        .value_name("DIR")
        .value_parser(value_parser!(PathBuf))
        .help("Worker manifests (default: $MOLD_WORKERS, else the `workers/` directory above the executable)")
}

fn recipe_arg() -> Arg {
    Arg::new("recipe")
        .required(true)
        .value_name("RECIPE")
        .value_parser(value_parser!(PathBuf))
        .help("The recipe to replay (TOML; see crates/recipe/FORMAT.md)")
}

/// The whole command line, for parsing and for `--help`.
pub fn cli() -> clap::Command {
    clap::Command::new("mold")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Mold: replay a node-graph recipe headless")
        .long_about(
            "Mold: replay a node-graph recipe headless.\n\n\
             A recipe is the text form of a Mold graph (crates/recipe/FORMAT.md). \
             `mold run` loads it, cooks it to its terminal nodes and writes the same \
             artefacts the app would show, with no window and no GPU compositor.",
        )
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            clap::Command::new("run")
                .about("Cook a recipe and write its outputs")
                .after_help(AFTER_RUN)
                .arg(recipe_arg())
                .arg(
                    Arg::new("run-dir")
                        .long("run-dir")
                        .value_name("DIR")
                        .value_parser(value_parser!(PathBuf))
                        .help("Item cache and worker run directories (default: <recipe dir>/.mold-cache/<recipe stem>)"),
                )
                .arg(
                    Arg::new("out-dir")
                        .long("out-dir")
                        .short('o')
                        .value_name("DIR")
                        .value_parser(value_parser!(PathBuf))
                        .help("Where the artefacts go (default: <run dir>/out)"),
                )
                .arg(
                    Arg::new("executor")
                        .long("executor")
                        .short('e')
                        .value_name("KEY")
                        .help("Run every node on this executor key, ignoring the recipe's default and its per-node overrides"),
                )
                .arg(
                    Arg::new("jobs")
                        .long("jobs")
                        .short('j')
                        .value_name("N")
                        .value_parser(value_parser!(u32).range(1..))
                        .help("Concurrent slots for the local executors this recipe names (a remote profile keeps its own)"),
                )
                .arg(
                    Arg::new("targets")
                        .long("targets")
                        .short('t')
                        .value_name("NODE")
                        .value_delimiter(',')
                        .action(ArgAction::Append)
                        .help("Cook and write only these node ids (and whatever they need)"),
                )
                .arg(workers_arg())
                .arg(
                    Arg::new("save-provenance")
                        .long("save-provenance")
                        .value_name("FILE")
                        .value_parser(value_parser!(PathBuf))
                        .help("Write the recipe back here with what answered (worker, model, model version). Canonical form: comments are not preserved"),
                )
                .arg(
                    Arg::new("allow-network")
                        .long("allow-network")
                        .action(ArgAction::SetTrue)
                        .help("Let an MSA provider send the receptor sequence to the server the recipe names (off by default; the provider and endpoint are announced before the first request)"),
                )
                .arg(
                    Arg::new("no-outputs")
                        .long("no-outputs")
                        .action(ArgAction::SetTrue)
                        .help("Cook and report, but write no artefacts"),
                )
                .arg(
                    Arg::new("quiet")
                        .long("quiet")
                        .short('q')
                        .action(ArgAction::SetTrue)
                        .conflicts_with("verbose")
                        .help("No progress on stderr"),
                )
                .arg(
                    Arg::new("verbose")
                        .long("verbose")
                        .short('v')
                        .action(ArgAction::Count)
                        .help("Every item state change on stderr (twice: executor notices too)"),
                ),
        )
        .subcommand(
            clap::Command::new("check")
                .about("Load and validate a recipe without cooking it")
                .after_help(AFTER_CHECK)
                .arg(recipe_arg())
                .arg(workers_arg()),
        )
        .subcommand(
            clap::Command::new("workers")
                .about("List workers, and install the Python environments Mold manages")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(
                    clap::Command::new("list")
                        .about("Every worker, its environment, and whether it is installed")
                        .arg(workers_arg()),
                )
                .subcommand(
                    clap::Command::new("sync")
                        .about("Install uv worker environments (downloads; sends no structure data)")
                        .after_help(AFTER_SYNC)
                        .arg(
                            Arg::new("names")
                                .value_name("WORKER")
                                .action(ArgAction::Append)
                                .help("Workers to install (default: every uv worker not installed yet)"),
                        )
                        .arg(
                            Arg::new("offline")
                                .long("offline")
                                .action(ArgAction::SetTrue)
                                .help("Install from uv's cache only, with no network"),
                        )
                        .arg(workers_arg()),
                ),
        )
}

/// Parse `argv` (including the program name). A `--help`, `--version` or usage error
/// comes back as a [`clap::Error`], which knows how to print and exit itself.
pub fn parse<I, T>(argv: I) -> Result<Command, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let m = cli().try_get_matches_from(argv)?;
    let (name, sub) = m.subcommand().expect("a subcommand is required");
    Ok(match name {
        "run" => Command::Run(Box::new(run_args(sub))),
        "check" => Command::Check(CheckArgs {
            recipe: path(sub, "recipe"),
            workers: sub.get_one::<PathBuf>("workers").cloned(),
        }),
        "workers" => {
            let (action, m) = sub.subcommand().expect("a workers subcommand is required");
            Command::Workers(WorkersArgs {
                action: match action {
                    "list" => WorkersAction::List,
                    "sync" => WorkersAction::Sync {
                        names: m
                            .get_many::<String>("names")
                            .into_iter()
                            .flatten()
                            .cloned()
                            .collect(),
                        offline: m.get_flag("offline"),
                    },
                    other => unreachable!("unknown workers subcommand `{other}`"),
                },
                workers: m.get_one::<PathBuf>("workers").cloned(),
            })
        }
        other => unreachable!("unknown subcommand `{other}`"),
    })
}

fn run_args(m: &ArgMatches) -> RunArgs {
    RunArgs {
        recipe: path(m, "recipe"),
        run_dir: m.get_one::<PathBuf>("run-dir").cloned(),
        out_dir: m.get_one::<PathBuf>("out-dir").cloned(),
        executor: m.get_one::<String>("executor").cloned(),
        jobs: m.get_one::<u32>("jobs").copied(),
        targets: m
            .get_many::<String>("targets")
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .map(NodeId::new)
            .collect(),
        workers: m.get_one::<PathBuf>("workers").cloned(),
        save_provenance: m.get_one::<PathBuf>("save-provenance").cloned(),
        write_outputs: !m.get_flag("no-outputs"),
        allow_network: m.get_flag("allow-network"),
        verbosity: if m.get_flag("quiet") {
            -1
        } else {
            m.get_count("verbose").min(2) as i8
        },
    }
}

fn path(m: &ArgMatches, name: &str) -> PathBuf {
    m.get_one::<PathBuf>(name)
        .cloned()
        .unwrap_or_else(|| panic!("`{name}` is required"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_of(argv: &[&str]) -> RunArgs {
        match parse(argv).expect("a valid command line") {
            Command::Run(r) => *r,
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn the_command_line_is_internally_consistent() {
        cli().debug_assert();
    }

    #[test]
    fn run_takes_a_recipe_and_defaults_everything_else() {
        let r = run_of(&["mold", "run", "r.toml"]);
        assert_eq!(r.recipe, PathBuf::from("r.toml"));
        assert_eq!(
            (r.run_dir, r.out_dir, r.executor, r.jobs, r.save_provenance),
            (None, None, None, None, None)
        );
        assert_eq!(r.targets, []);
        assert!(r.write_outputs);
        assert!(
            !r.allow_network,
            "nothing leaves this machine unless the command line says so"
        );
        assert_eq!(r.verbosity, 0);
    }

    #[test]
    fn every_flag_reaches_the_options() {
        let r = run_of(&[
            "mold",
            "run",
            "r.toml",
            "--run-dir",
            "d",
            "-o",
            "out",
            "-e",
            "local",
            "-j",
            "2",
            "-t",
            "gate,cofold",
            "--targets",
            "third",
            "--workers",
            "w",
            "--save-provenance",
            "p.toml",
            "--no-outputs",
            "--allow-network",
            "-vv",
        ]);
        assert_eq!(r.run_dir, Some(PathBuf::from("d")));
        assert_eq!(r.out_dir, Some(PathBuf::from("out")));
        assert_eq!(r.executor.as_deref(), Some("local"));
        assert_eq!(r.jobs, Some(2));
        assert_eq!(
            r.targets,
            ["gate", "cofold", "third"].map(NodeId::new).to_vec()
        );
        assert_eq!(r.workers, Some(PathBuf::from("w")));
        assert_eq!(r.save_provenance, Some(PathBuf::from("p.toml")));
        assert!(!r.write_outputs);
        assert!(r.allow_network);
        assert_eq!(r.verbosity, 2);
    }

    #[test]
    fn workers_list_and_sync_parse() {
        assert_eq!(
            parse(["mold", "workers", "list"]).unwrap(),
            Command::Workers(WorkersArgs {
                action: WorkersAction::List,
                workers: None
            })
        );
        assert_eq!(
            parse([
                "mold",
                "workers",
                "sync",
                "rdkit",
                "other",
                "--offline",
                "--workers",
                "w"
            ])
            .unwrap(),
            Command::Workers(WorkersArgs {
                action: WorkersAction::Sync {
                    names: vec!["rdkit".into(), "other".into()],
                    offline: true
                },
                workers: Some(PathBuf::from("w"))
            })
        );
        assert!(parse(["mold", "workers"]).is_err(), "an action is required");
        let help = parse(["mold", "workers", "sync", "--help"])
            .unwrap_err()
            .to_string();
        for want in [
            "consent",
            "sends no structure",
            "MOLD_ENVS",
            "MOLD_UV",
            "never installs",
        ] {
            assert!(
                help.contains(want),
                "`mold workers sync --help` should mention {want:?}"
            );
        }
    }

    #[test]
    fn quiet_and_verbose_are_one_axis() {
        assert_eq!(run_of(&["mold", "run", "r.toml", "-q"]).verbosity, -1);
        assert_eq!(run_of(&["mold", "run", "r.toml", "-v"]).verbosity, 1);
        let both = parse(["mold", "run", "r.toml", "-q", "-v"]);
        assert!(both.is_err(), "-q and -v conflict");
    }

    #[test]
    fn check_takes_a_recipe() {
        assert_eq!(
            parse(["mold", "check", "r.toml"]).unwrap(),
            Command::Check(CheckArgs {
                recipe: PathBuf::from("r.toml"),
                workers: None,
            })
        );
    }

    #[test]
    fn a_missing_recipe_an_unknown_flag_and_no_subcommand_are_usage_errors() {
        for argv in [
            vec!["mold"],
            vec!["mold", "run"],
            vec!["mold", "run", "r.toml", "--nope"],
            vec!["mold", "run", "r.toml", "-j", "0"],
            vec!["mold", "sprint", "r.toml"],
        ] {
            let e = parse(argv.clone()).expect_err(&format!("{argv:?} must be refused"));
            assert_ne!(e.kind(), clap::error::ErrorKind::DisplayHelp);
            assert!(e.use_stderr(), "{argv:?}: a usage error goes to stderr");
        }
    }

    #[test]
    fn help_and_version_are_not_errors_on_stderr() {
        for flag in ["--help", "-h", "--version", "-V"] {
            let e = parse(["mold", flag]).expect_err("help exits through an Error");
            assert!(!e.use_stderr(), "{flag} prints on stdout");
        }
        // Every subcommand has its own help.
        for sub in ["run", "check"] {
            let e = parse(["mold", sub, "--help"]).unwrap_err();
            assert!(!e.use_stderr());
            assert!(e.to_string().contains("RECIPE"), "{sub}: {e}");
        }
    }

    #[test]
    fn run_help_documents_the_exit_codes_and_what_is_written() {
        let help = parse(["mold", "run", "--help"]).unwrap_err().to_string();
        for want in [
            "EXIT CODES",
            "the recipe is invalid",
            "--run-dir",
            "--targets",
            ".receptor.cif",
            "stderr",
            "--allow-network",
            "LEAVING THIS MACHINE",
        ] {
            assert!(
                help.contains(want),
                "`mold run --help` should mention {want:?}"
            );
        }
    }
}

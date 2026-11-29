//! `mold`: replay a recipe headless. Owned by workstream WS-06; see
//! `crates/recipe/CLAUDE.md`.
//!
//! Everything is in the library ([`mold_cli`]), which writes to a given stdout and
//! stderr and returns an exit code instead of ending the process; this binary only
//! connects it to the real ones.

use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    // `--help`, `--version` and usage errors print themselves and exit (2 for a usage
    // error, which is `Exit::Usage` too).
    let cmd = match mold_cli::parse(std::env::args_os()) {
        Ok(cmd) => cmd,
        Err(e) => e.exit(),
    };
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr().lock();
    let exit = mold_cli::run(&cmd, &mut out, &mut err);
    // A closed pipe (`mold run r.toml | head`) is not a failure of the run.
    let _ = out.flush();
    let _ = err.flush();
    ExitCode::from(exit.code())
}

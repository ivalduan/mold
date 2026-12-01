//! `mold-app [recipe.toml] [--workers DIR]`: the Mold desktop app.
//! See `crates/app/CLAUDE.md`.

#[cfg(windows)]
fn main() {
    mold_app::shell::run(mold_app::shell::Args::parse(std::env::args().skip(1)));
}

#[cfg(not(windows))]
fn main() {
    eprintln!(
        "mold-app: the window is built on Windows only for now (ADR-0003); \
         `mold run` replays a recipe headless on every platform"
    );
    std::process::exit(2);
}

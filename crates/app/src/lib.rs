//! The Mold desktop app: the window that hosts the node canvas (`ui-graph`), the 3D
//! viewport (`ui-viewport`) and the data panels (`ui-panels`), and owns the runtime
//! they share. See `CLAUDE.md` in this crate.
//!
//! - [`document`]: the open recipe (path, what is on disk, modified or not),
//!   GPUI-free and tested headless.
//! - [`outputs`]: what a node's output looks like in the panels (pose sets merged as
//!   `mold run` merges them), GPUI-free and tested headless.
//! - [`runtime`]: running the graph from the app (consent question, background
//!   cook, cancel, summary), GPUI-free and tested headless.
//! - [`settings`]: the user's settings file (the theme), GPUI-free and tested
//!   headless.
//! - `shell` (Windows only for now, like every UI crate's view): the window, menus,
//!   the resizable layout and the panels in it.
//!
//! No domain logic lives here: chemistry, geometry and scheduling belong further
//! down, and how a graph is run belongs to `mold-session`.

pub mod document;
pub mod outputs;
pub mod runtime;
pub mod settings;

#[cfg(test)]
mod test_support;

#[cfg(windows)]
pub mod shell;

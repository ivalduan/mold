//! Domain core: the three structures that carry the whole application.
//!
//! 1. **Coordinate arena**: atoms in struct-of-arrays form. Positions are one
//!    contiguous `Vec<[f32; 3]>` that uploads to the GPU without a transform pass.
//! 2. **Pose table**: one Polars `DataFrame`, one row per pose, joined to the
//!    arena by `pose_id`. It never holds coordinates; the arena never holds metrics.
//! 3. **Selection**: one value broadcast to every panel; no panel owns it.
//!
//! No GPUI, no async. See `CLAUDE.md` in this crate for scope and acceptance tests.

pub mod arena;
pub mod cache;
mod element;
pub mod io;
pub mod pose_table;
pub mod sdf;
mod selection;

pub use arena::{Arena, AtomName, AtomRecord, Bond, BondOrder, Chain, Pose, PoseBuilder, Residue};
pub use element::Element;
pub use io::{AltLocPolicy, Format, IoError, LoadOptions};
pub use selection::Selection;

/// Index of a pose in the coordinate arena, and the join key of the pose table.
///
/// **Contract type.** Every panel, node and the viewport agree on this. Changes
/// land on `main` in their own PR before any worktree depends on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PoseId(pub u32);

/// Column names of the pose table. The columns are the product.
///
/// **Contract.** Nodes write these columns, panels read them.
///
/// Every column states its units and which direction is better, because a panel
/// that orients an axis, sorts a table or thresholds a gate has no other way to
/// know. A node that cannot measure a column leaves it null; nothing writes a
/// sentinel.
pub mod pose_columns {
    /// Index of the pose in the coordinate arena, and the table's join key.
    pub const POSE_ID: &str = "pose_id";
    /// The ligand's id, as its input record gave it.
    pub const LIGAND_ID: &str = "ligand_id";
    /// Which sample of that ligand this is (the worker's pose index).
    pub const MODEL_RANK: &str = "model_rank";
    /// Predicted local distance difference test, 0–1. **Higher is better.**
    pub const PLDDT: &str = "plddt";
    /// Interface predicted TM-score, 0–1. **Higher is better.**
    pub const IPTM: &str = "iptm";
    /// Predicted binding affinity as **pIC50** — `−log10(IC50 in molar)`.
    /// **Higher binds tighter**; 4–9 is the usual range (pIC50 9 is 1 nM).
    ///
    /// Boltz-2 reports affinity natively as `log10(IC50 in µM)`, where *lower*
    /// binds tighter, so its worker converts with `pIC50 = 6 − value`. Chosen
    /// (product owner, 2026-12-02) so that every predicted-quality column here
    /// reads the same way.
    ///
    /// **Not a docking score.** A scoring function's ΔG in kcal/mol goes to
    /// [`AFFINITY_KCAL`], not here: AutoDock Vina's score is not calibrated to
    /// real affinity, and writing it here would present a docking score as an
    /// affinity prediction.
    pub const AFFINITY_PRED: &str = "affinity_pred";
    /// A docking program's score: **kcal/mol, negative, and the one column here
    /// where *lower* binds tighter.** Typical hits are −6 to −11.
    ///
    /// An **uncalibrated empirical** score, not a predicted affinity. It ranks
    /// poses of one ligand well and compares two ligands only roughly, which is
    /// why it is not [`AFFINITY_PRED`]: two numbers in one column would have to
    /// mean the same thing, and a kcal/mol score and a pIC50 differ in sense,
    /// scale, and in whether they are calibrated against measured data at all.
    ///
    /// Because it runs against the grain of every other column, a panel that
    /// sorts, thresholds or orients an axis on it has to reverse it, and says so.
    /// AutoDock Vina writes this column (`workers/vina`).
    pub const AFFINITY_KCAL: &str = "affinity_kcal";
    /// Probability that the ligand binds at all, 0–1. **Higher is better.**
    pub const BINDER_PROB: &str = "binder_prob";
    /// Steric clashes the gate counted. **Lower is better**; 0 is expected.
    pub const CLASH_COUNT: &str = "clash_count";
    /// The ligand's internal strain, kcal/mol. **Lower is better.**
    pub const STRAIN_KCAL: &str = "strain_kcal";
    /// Hydrogen bonds the profiler found. Context, not a verdict.
    pub const N_HBONDS: &str = "n_hbonds";
    /// Salt bridges the profiler found. Context, not a verdict.
    pub const N_SALTBRIDGE: &str = "n_saltbridge";
    /// Å from the reference pocket, once aligned. **Lower is better.**
    ///
    /// The receptor's measure, not the ligand's: Cα of the pocket residues after
    /// superposition on the reference ([ADR-0007](../../../adr/0007-benchmark-target.md)).
    /// It says how far a *co-folded* pocket moved from the crystal's, so it is
    /// meaningful only for a worker that predicts the receptor too. A rigid-receptor
    /// worker (AutoDock Vina, `mock-cofold`) shares one receptor across its poses and
    /// leaves this null. For how far the ligand landed from a reference pose, which is
    /// a different question, see [`LIGAND_RMSD`].
    pub const POCKET_RMSD: &str = "pocket_rmsd";
    /// Å between this pose's ligand and a reference ligand, atom for atom and
    /// **without superposing them**. **Lower is better**; 0 is the reference pose
    /// itself.
    ///
    /// The redock number: it answers "did the program put the ligand back where the
    /// crystal has it", so it is reported *in the receptor's frame* — superposing the
    /// two first would absorb exactly the placement error being measured. Null unless
    /// the pose's ligand is the same molecule as the reference, so across a congeneric
    /// series only the reference ligand's own poses carry a value. Distinct from
    /// [`POCKET_RMSD`], which measures the receptor.
    pub const LIGAND_RMSD: &str = "ligand_rmsd";
    /// The gate's verdict. `None` means the gate has not run.
    pub const GATE_PASS: &str = "gate_pass";
}

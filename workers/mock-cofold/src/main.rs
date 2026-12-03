//! Mock co-fold worker: a deterministic stand-in for Boltz-2 with no GPU and no
//! Python. Owned by workstream WS-05.
//!
//! Reads a `JobSpec` on stdin (run directory = the working directory) and, for each
//! ligand record in `inputs.ligands` (an SDF), emits `samples` `pose` events with
//! seeded, plausible scores, writing each pose to `poses/lig<i>_s<k>.cif`. Then
//! `finished`.
//!
//! **A pose is the ligand moved as a rigid body** ([`mold_mock_cofold::place`]):
//! bond lengths, angles and ring flatness come through untouched, so the Pose Gate
//! judges the placement rather than the chemistry. Where it is placed:
//!
//! 1. the `pocket` param, if given;
//! 2. else the ligand's own position, if it already touches `inputs.receptor` (a
//!    crystal pose, perturbed);
//! 3. else, with a receptor present but the ligand nowhere near it, the job
//!    **fails**, naming `pocket`. A ligand embedded from SMILES sits at the origin,
//!    and a pose 180 Å from the protein is not a prediction.
//!
//! With no `receptor` input at all (the protocol tests) the ligand keeps its place
//! and no fit is computed.
//!
//! Params (all optional):
//!
//! | param | default | |
//! |---|---|---|
//! | `samples` | 5 | poses per ligand |
//! | `seed` | 0 | mixed into every score and coordinate |
//! | `delay_ms` | 0 | sleep before each pose |
//! | `write_files` | true | write pose files (else `cif_path` names a file that does not exist) |
//! | `pocket` | none | `[x, y, z]`: where the pose's centroid goes, in the receptor's frame |
//! | `pocket_jitter` | 1.5 | Å, the largest centroid offset from `pocket` |
//! | `placement_tries` | 24 | rigid placements tried before the least bad one is kept |
//! | `fail` | none | failure injection, see below |
//! | `fail_after` | 1 | poses emitted before the failure (0 = before any event) |
//! | `gate` | none | a file (relative to the run directory) to wait for before pose `gate_after` |
//! | `gate_after` | 1 | poses emitted before waiting for `gate` |
//!
//! `fail`: `"crash"` (abort), `"exit"` (exit code 3, no `finished`), `"error"`
//! (`finished` with status `failed`), `"hang"` (sleep forever), `"malformed"` (a
//! non-JSON line), `"orphan"` (spawn a child that sleeps forever, write `pids.json`,
//! then hang), `"linger"` (spawn a child that keeps stdout open, then finish normally).
//!
//! **Declared node kinds** (a `JobSpec` with `kind`; ADR-0015 §6): the mock serves any
//! kind a test manifest declares, by copying input files to outputs. String params,
//! all optional:
//!
//! | param | |
//! |---|---|
//! | `route` | `"out=in,out2=in2"`: copy input `in` to `out/<out>.<ext>` and report it as output `out` |
//! | `skip` | comma-separated outputs to leave unreported |
//! | `extra` | an output name to report although the node does not declare it |
//! | `twice` | an output to report a second time |
//!
//! The replay of recorded fixture runs is WS-13's (not here).

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use mold_jobs::protocol::{JobSpec, JobStatus, LogLevel, WorkerEvent};
use mold_mock_cofold::place::{self, Placement};
use mold_mock_cofold::{Rng, pose_path, scores};
use mold_mol::{Arena, Element, LoadOptions, PoseId};

/// Run as the grandchild in the `orphan` and `linger` modes.
const SLEEP_FOREVER: &str = "--sleep-forever";

fn main() {
    if std::env::args().nth(1).as_deref() == Some(SLEEP_FOREVER) {
        sleep_forever();
    }
    let mut input = String::new();
    if let Err(e) = io::stdin().read_to_string(&mut input) {
        eprintln!("mock-cofold: cannot read stdin: {e}");
        std::process::exit(2);
    }
    let spec: JobSpec = match serde_json::from_str(&input) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mock-cofold: stdin is not a JobSpec: {e}");
            std::process::exit(2);
        }
    };
    let mut out = Out {
        w: io::stdout().lock(),
        job_id: spec.job_id.clone(),
    };
    let code = match run(&spec, &mut out) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("mock-cofold: {e}");
            out.emit(WorkerEvent::Finished {
                job_id: spec.job_id.clone(),
                status: JobStatus::Failed,
                error: Some(e),
            });
            1
        }
    };
    std::process::exit(code);
}

struct Params {
    samples: u32,
    seed: u64,
    delay: Duration,
    write_files: bool,
    /// Where a pose's centroid goes. `None`: decided from the receptor (module docs).
    pocket: Option<[f64; 3]>,
    placement: Placement,
    fail: Option<String>,
    fail_after: u32,
    gate: Option<String>,
    gate_after: u32,
}

impl Params {
    fn read(v: &serde_json::Value) -> Result<Self, String> {
        let int = |k: &str, d: u64| match v.get(k) {
            None => Ok(d),
            Some(x) => x
                .as_u64()
                .ok_or(format!("param `{k}` must be a non-negative integer")),
        };
        let float = |k: &str, d: f64| match v.get(k) {
            None => Ok(d),
            Some(x) => x.as_f64().ok_or(format!("param `{k}` must be a number")),
        };
        Ok(Self {
            samples: int("samples", 5)? as u32,
            seed: int("seed", 0)?,
            delay: Duration::from_millis(int("delay_ms", 0)?),
            write_files: match v.get("write_files") {
                None => true,
                Some(x) => x.as_bool().ok_or("param `write_files` must be a boolean")?,
            },
            pocket: match v.get("pocket") {
                None | Some(serde_json::Value::Null) => None,
                Some(x) => {
                    let a = x
                        .as_array()
                        .ok_or("param `pocket` must be [x, y, z]")?
                        .iter()
                        .map(|n| n.as_f64().ok_or("param `pocket` must hold three numbers"))
                        .collect::<Result<Vec<f64>, _>>()?;
                    let [x, y, z]: [f64; 3] = a
                        .try_into()
                        .map_err(|_| "param `pocket` must hold exactly three numbers")?;
                    Some([x, y, z])
                }
            },
            placement: Placement {
                jitter: float("pocket_jitter", Placement::default().jitter)?,
                tries: int("placement_tries", u64::from(Placement::default().tries))? as u32,
                ..Placement::default()
            },
            fail: match v.get("fail") {
                None | Some(serde_json::Value::Null) => None,
                Some(x) => Some(
                    x.as_str()
                        .ok_or("param `fail` must be a string")?
                        .to_string(),
                ),
            },
            fail_after: int("fail_after", 1)? as u32,
            gate: match v.get("gate") {
                None | Some(serde_json::Value::Null) => None,
                Some(x) => Some(
                    x.as_str()
                        .ok_or("param `gate` must be a string")?
                        .to_string(),
                ),
            },
            gate_after: int("gate_after", 1)? as u32,
        })
    }
}

struct Out<W: Write> {
    w: W,
    job_id: String,
}

impl<W: Write> Out<W> {
    fn emit(&mut self, ev: WorkerEvent) {
        let line = serde_json::to_string(&ev).expect("events serialize");
        self.raw(&line);
    }

    fn raw(&mut self, line: &str) {
        // A closed stdout means the supervisor is gone: stop quietly.
        if writeln!(self.w, "{line}")
            .and_then(|()| self.w.flush())
            .is_err()
        {
            std::process::exit(0);
        }
    }

    fn log(&mut self, message: String) {
        let job_id = self.job_id.clone();
        self.emit(WorkerEvent::Log {
            job_id,
            level: LogLevel::Info,
            message,
        });
    }
}

fn run<W: Write>(spec: &JobSpec, out: &mut Out<W>) -> Result<(), String> {
    if let Some(kind) = &spec.kind {
        return run_declared(kind, spec, out);
    }
    let p = Params::read(&spec.params)?;
    let dir = &spec.run_dir;
    let lig_path = spec
        .inputs
        .get("ligands")
        .ok_or("no `ligands` input in the JobSpec")?;
    let mut arena = Arena::new();
    let read = mold_mol::sdf::read_sdf_file(&mut arena, dir.join(lig_path))
        .map_err(|e| format!("cannot read ligands {}: {e}", lig_path.display()))?;
    let ligands = read.poses();
    if ligands.is_empty() {
        return Err(format!("no ligand records in {}", lig_path.display()));
    }
    // The receptor, if the caller staged one: heavy atoms only, in a grid for the
    // placement search. A worker test that passes no receptor gets `None` and the
    // ligand keeps its place.
    let receptor = match spec.inputs.get("receptor") {
        None => None,
        Some(rel) => Some(read_receptor(&dir.join(rel), &p.placement)?),
    };
    let anchors = ligands
        .iter()
        .map(|&lig| anchor_for(&arena, lig, p.pocket, receptor.as_ref(), &p.placement))
        .collect::<Result<Vec<_>, String>>()?;
    // What seeds a ligand's scores and its placement: its identity, not its position
    // in this SDF. The co-fold node runs one ligand per item, so the index is almost
    // always 0 and a whole series would share one ligand's numbers (`ligand_key`).
    let keys: Vec<u64> = read
        .records
        .iter()
        .map(|r| mold_mock_cofold::ligand_key(&r.title, r.index))
        .collect();
    let total = ligands.len() as u32 * p.samples;
    let job_id = spec.job_id.clone();
    // `fail_after = 0`: before the first event. For `orphan`, the runner then sees no
    // event before the child exists and `pids.json` is written.
    if p.fail.is_some() && p.fail_after == 0 {
        inject(p.fail.as_deref().unwrap_or_default(), dir, out)?;
    }
    out.emit(WorkerEvent::Started {
        job_id: job_id.clone(),
        total,
    });
    out.log(format!(
        "mock-cofold: {} ligand(s) x {} sample(s), seed {}",
        ligands.len(),
        p.samples,
        p.seed
    ));
    if p.write_files {
        std::fs::create_dir_all(dir.join("poses")).map_err(|e| e.to_string())?;
    }

    let mut done = 0u32;
    for (i, &lig) in ligands.iter().enumerate() {
        for k in 0..p.samples {
            if p.fail.is_some() && p.fail_after > 0 && done == p.fail_after {
                inject(p.fail.as_deref().unwrap_or_default(), dir, out)?;
            }
            if let Some(gate) = p.gate.as_ref().filter(|_| done == p.gate_after) {
                wait_for(&dir.join(gate))?;
            }
            std::thread::sleep(p.delay);
            let rel = PathBuf::from(pose_path(i, k));
            if p.write_files {
                let mut rng = Rng::new(p.seed ^ 0x5EED, keys[i], u64::from(k));
                write_pose(
                    &arena,
                    lig,
                    anchors[i],
                    receptor.as_ref(),
                    &mut rng,
                    &dir.join(&rel),
                )?;
            }
            out.emit(WorkerEvent::Pose {
                job_id: job_id.clone(),
                pose_index: done,
                cif_path: rel,
                scores: scores(p.seed, keys[i], u64::from(k)),
            });
            done += 1;
            out.emit(WorkerEvent::Progress {
                job_id: job_id.clone(),
                completed: done,
                total,
            });
        }
    }
    if p.fail.is_some() && p.fail_after > 0 && done == p.fail_after {
        inject(p.fail.as_deref().unwrap_or_default(), dir, out)?;
    }
    out.emit(WorkerEvent::Finished {
        job_id,
        status: JobStatus::Ok,
        error: None,
    });
    Ok(())
}

/// Failure injection, at the point `fail_after` poses have been sent.
fn inject<W: Write>(mode: &str, dir: &Path, out: &mut Out<W>) -> Result<(), String> {
    match mode {
        "crash" => {
            eprintln!("mock-cofold: injected crash");
            std::process::abort()
        }
        "exit" => {
            eprintln!("mock-cofold: injected exit 3");
            std::process::exit(3)
        }
        "error" => Err("injected failure".into()),
        "hang" => sleep_forever(),
        "malformed" => {
            out.raw("this line is not JSON");
            sleep_forever()
        }
        "orphan" => {
            let child = spawn_sleeper(Stdio::null())?;
            let pids = serde_json::json!({ "worker": std::process::id(), "child": child });
            std::fs::write(dir.join("pids.json"), pids.to_string()).map_err(|e| e.to_string())?;
            out.log(format!("mock-cofold: spawned child {child}"));
            sleep_forever()
        }
        "linger" => {
            // The child inherits stdout and outlives us: the supervisor must not wait
            // for EOF forever, and must not leave the child behind.
            let child = spawn_sleeper(Stdio::inherit())?;
            let pids = serde_json::json!({ "worker": std::process::id(), "child": child });
            std::fs::write(dir.join("pids.json"), pids.to_string()).map_err(|e| e.to_string())?;
            Ok(())
        }
        other => Err(format!("unknown `fail` mode {other:?}")),
    }
}

/// Wait (up to 240 s) until `path` exists: lets a test hold the worker mid-stream
/// without timing assumptions.
fn wait_for(path: &Path) -> Result<(), String> {
    let t = std::time::Instant::now();
    while !path.exists() {
        if t.elapsed() > Duration::from_secs(240) {
            return Err(format!("gate {} never opened", path.display()));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

fn spawn_sleeper(stdout: Stdio) -> Result<u32, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let child = Command::new(exe)
        .arg(SLEEP_FOREVER)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot spawn child: {e}"))?;
    Ok(child.id())
}

fn sleep_forever() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// The receptor's heavy atoms, indexed for the placement search.
fn read_receptor(path: &Path, cfg: &Placement) -> Result<place::Receptor, String> {
    let mut arena = Arena::new();
    let poses = mold_mol::io::read_file(&mut arena, path, &LoadOptions::default())
        .map_err(|e| format!("cannot read the receptor {}: {e}", path.display()))?;
    let first = *poses.first().ok_or("the receptor file holds no pose")?;
    let range = arena
        .pose(first)
        .ok_or("the receptor file holds no pose")?
        .atoms
        .clone();
    let points: Vec<[f64; 3]> = range
        .filter(|&i| arena.elements()[i] != Element::H)
        .map(|i| arena.positions()[i].map(f64::from))
        .collect();
    Ok(place::Receptor::new(&points, cfg.contact_distance))
}

/// A ligand pose's heavy atoms, in `f64`.
fn heavy(arena: &Arena, lig: PoseId) -> Vec<[f64; 3]> {
    let Some(p) = arena.pose(lig) else {
        return Vec::new();
    };
    p.atoms
        .clone()
        .filter(|&i| arena.elements()[i] != Element::H)
        .map(|i| arena.positions()[i].map(f64::from))
        .collect()
}

/// Where this ligand's poses go, and how freely they may move.
#[derive(Debug, Clone, Copy)]
struct Site {
    anchor: [f64; 3],
    placement: Placement,
}

/// Where this ligand's poses go (see the module docs): the `pocket` param, else the
/// ligand's own place when it already touches the receptor, else an error.
///
/// The two cases move differently. A ligand **put into a pocket** has no orientation
/// worth keeping, so it is dropped in at a uniformly random one and the search looks
/// for a fit. A ligand **already bound** is perturbed — a small shift and a small
/// turn — because re-orienting it inside a closed cleft only produces clashes, and
/// because a perturbed crystal pose is what the fixtures mean by a mock pose.
fn anchor_for(
    arena: &Arena,
    lig: PoseId,
    pocket: Option<[f64; 3]>,
    receptor: Option<&place::Receptor>,
    cfg: &Placement,
) -> Result<Site, String> {
    if let Some(anchor) = pocket {
        return Ok(Site {
            anchor,
            placement: *cfg,
        });
    }
    let atoms = all_positions(arena, lig);
    let own = place::centroid(&atoms);
    let perturb = Site {
        anchor: own,
        placement: Placement {
            // The caller's thresholds, the perturbation's motion.
            jitter: Placement::perturbation().jitter,
            rotation_limit: Placement::perturbation().rotation_limit,
            ..*cfg
        },
    };
    let Some(receptor) = receptor.filter(|r| !r.is_empty()) else {
        return Ok(perturb);
    };
    if receptor.fit(&heavy(arena, lig), cfg).contacts > 0 {
        return Ok(perturb);
    }
    Err(format!(
        "the ligand is nowhere near the receptor (no heavy atom within {:.1} Å), so          there is no pose to make: set the `pocket` param to the binding site, as          [x, y, z] in the receptor's frame. A ligand embedded from SMILES sits at the          origin, which is why this is an error and not a guess.",
        cfg.contact_distance
    ))
}

/// Every atom of a pose (hydrogens included: they are written out).
fn all_positions(arena: &Arena, lig: PoseId) -> Vec<[f64; 3]> {
    let Some(p) = arena.pose(lig) else {
        return Vec::new();
    };
    p.atoms
        .clone()
        .map(|i| arena.positions()[i].map(f64::from))
        .collect()
}

/// The ligand placed rigidly at `anchor`, as mmCIF. Internal geometry is untouched:
/// only the pose's position and orientation change.
fn write_pose(
    arena: &Arena,
    lig: PoseId,
    site: Site,
    receptor: Option<&place::Receptor>,
    rng: &mut Rng,
    path: &Path,
) -> Result<(), String> {
    let mut a = Arena::new();
    let p = arena.pose(lig).ok_or("ligand pose missing")?;
    // The placement search scores heavy atoms, but every atom moves with them, so
    // the rigid transform is drawn once over the whole pose.
    let moved = place::place(
        &all_positions(arena, lig),
        site.anchor,
        rng,
        &site.placement,
        receptor,
    )
    .0;
    // Copy the pose into a fresh arena so each sample is written on its own.
    let mut b = a.begin_pose(p.name.clone());
    b.add_chain("L");
    b.add_residue("LIG", 1, None, true);
    for (slot, i) in p.atoms.clone().enumerate() {
        b.add_atom(mold_mol::AtomRecord {
            name: arena.atom_names()[i],
            element: arena.elements()[i],
            position: moved[slot].map(|v| v as f32),
            b_factor: 0.0,
            occupancy: 1.0,
            formal_charge: arena.formal_charges()[i],
        });
    }
    let id = b.finish();
    mold_mol::io::write_file(&a, id, path)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// A declared node kind: copy inputs to outputs as `route` says (see the module docs).
fn run_declared<W: Write>(kind: &str, spec: &JobSpec, out: &mut Out<W>) -> Result<(), String> {
    let param = |k: &str| {
        spec.params
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let list = |s: String| -> Vec<String> {
        s.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    };
    let skip = list(param("skip"));
    let job_id = spec.job_id.clone();
    out.emit(WorkerEvent::Started {
        job_id: job_id.clone(),
        total: 1,
    });
    out.log(format!("serving declared kind `{kind}`"));
    let dir = &spec.run_dir;
    std::fs::create_dir_all(dir.join("out")).map_err(|e| e.to_string())?;
    let mut reported: Vec<(String, PathBuf)> = Vec::new();
    for pair in list(param("route")) {
        let (to, from) = pair
            .split_once('=')
            .ok_or(format!("route entry `{pair}` is not `out=in`"))?;
        let src = spec.inputs.get(from).ok_or(format!(
            "route names input `{from}`, which the JobSpec has no file for"
        ))?;
        let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("dat");
        let rel = PathBuf::from(format!("out/{to}.{ext}"));
        std::fs::copy(dir.join(src), dir.join(&rel)).map_err(|e| e.to_string())?;
        if !skip.iter().any(|s| s == to) {
            out.emit(WorkerEvent::Output {
                job_id: job_id.clone(),
                port: to.to_string(),
                path: rel.clone(),
            });
        }
        reported.push((to.to_string(), rel));
    }
    let first = reported.first().map(|(_, p)| p.clone());
    for (name, which) in [(param("extra"), first.clone()), (param("twice"), None)] {
        if name.is_empty() {
            continue;
        }
        let path = which
            .or_else(|| {
                reported
                    .iter()
                    .find(|(p, _)| *p == name)
                    .map(|(_, p)| p.clone())
            })
            .ok_or(format!("nothing to report as `{name}`"))?;
        out.emit(WorkerEvent::Output {
            job_id: job_id.clone(),
            port: name,
            path,
        });
    }
    out.emit(WorkerEvent::Finished {
        job_id,
        status: JobStatus::Ok,
        error: None,
    });
    Ok(())
}

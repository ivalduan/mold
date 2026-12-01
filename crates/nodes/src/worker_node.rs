//! **Worker nodes**: one generic processor for every node kind a worker declares in
//! its manifest (`[[node]]`; ADR-0015 §6, docs/worker-protocol.md). A worker becomes a
//! set of graph nodes with no Rust written for it.
//!
//! Per item:
//! 1. [`prepare`](Processor::prepare) writes each connected input as `<port>.<ext>`
//!    in its port type's format ([`crate::files`]) and sends a `JobSpec` naming the
//!    kind, the input files and every declared parameter (defaults filled in);
//! 2. the worker runs wherever the executor says;
//! 3. [`collect_event`](Processor::collect_event) reads each `output` event's file
//!    back into a value as it arrives, so observers see outputs while the worker is
//!    still running; [`collect_finish`](Processor::collect_finish) checks that every
//!    declared output came, exactly once.
//!
//! **The cache key knows the worker.** [`fingerprint`](Processor::fingerprint) holds
//! the worker's name, model, model version and environment identity (a `uv` worker's
//! lock hash), so a new RDKit re-cooks instead of serving old results (ADR-0015 §5).

use std::collections::BTreeMap;

use mold_graph::{
    Attributes, CommandContext, CommandJob, Needs, NodeError, NodeSpec, Outputs, ParamValue,
    Params, Processor,
};
use mold_jobs::protocol::JobSpec;
use mold_jobs::{DeclaredMode, Manifest, NodeDecl, file_extension};

use crate::files;

/// A node kind declared by a worker, cooked through that worker.
#[derive(Debug, Clone)]
pub struct WorkerNode {
    decl: NodeDecl,
    worker: String,
    needs: Needs,
    fingerprint: Vec<u8>,
}

impl WorkerNode {
    /// The node `decl` declares, cooked by the worker of `manifest`.
    pub fn new(manifest: &Manifest, decl: &NodeDecl) -> Self {
        let mut h = blake3::Hasher::new();
        for part in [
            "mold-nodes/worker-node/v1",
            &manifest.name,
            &manifest.model,
            manifest.model_version.as_deref().unwrap_or(""),
            manifest.environment.identity(),
        ] {
            h.update(&(part.len() as u64).to_le_bytes());
            h.update(part.as_bytes());
        }
        Self {
            decl: decl.clone(),
            worker: manifest.name.clone(),
            needs: manifest.needs(),
            fingerprint: h.finalize().as_bytes().to_vec(),
        }
    }

    /// The worker that cooks this kind.
    pub fn worker(&self) -> &str {
        &self.worker
    }

    pub fn decl(&self) -> &NodeDecl {
        &self.decl
    }
}

/// `<port>.<ext>`: where an input travels, relative to the run directory.
fn input_file(port: &str, ty: mold_graph::PortType) -> String {
    format!(
        "{port}.{}",
        file_extension(ty).expect("declared ports have a file form")
    )
}

fn json(v: &ParamValue) -> serde_json::Value {
    match v {
        ParamValue::Bool(b) => (*b).into(),
        ParamValue::Int(i) => (*i).into(),
        ParamValue::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        ParamValue::Str(s) => s.clone().into(),
        ParamValue::List(items) => items.iter().map(json).collect(),
    }
}

impl Processor for WorkerNode {
    fn spec(&self) -> NodeSpec {
        self.decl.spec()
    }

    fn fingerprint(&self, _params: &Params) -> Vec<u8> {
        self.fingerprint.clone()
    }

    fn needs(&self, _params: &Params, _attrs: &Attributes) -> Needs {
        self.needs
    }

    fn prepare(&self, ctx: &CommandContext<'_>) -> Result<Option<CommandJob>, NodeError> {
        let mut spec = JobSpec::new(ctx.item.to_string()).kind(&self.decl.kind);
        let mut staged = Vec::new();
        for port in &self.decl.inputs {
            let values = match port.mode {
                DeclaredMode::Optional => match ctx.inputs.opt_all(&port.name) {
                    None => continue,
                    Some(v) => v,
                },
                DeclaredMode::PerItem | DeclaredMode::Broadcast => ctx.inputs.all(&port.name)?,
            };
            let file = input_file(&port.name, port.ty);
            files::write(port.ty, values, &ctx.run_dir.join(&file))
                .map_err(|e| NodeError::msg(format!("input `{}`: {e}", port.name)))?;
            spec = spec.input(&port.name, &file);
            staged.push(file);
        }
        // Every declared parameter, defaults filled in: the worker never guesses one.
        let params: BTreeMap<String, serde_json::Value> = self
            .decl
            .params
            .iter()
            .map(|p| {
                let v = ctx.params.get(&p.name).unwrap_or(&p.default);
                (p.name.clone(), json(v))
            })
            .collect();
        let spec = spec.params(serde_json::to_value(params).expect("a map serializes"));
        spec.validate().map_err(|e| NodeError::msg(e.to_string()))?;
        let mut job = CommandJob::new(&self.worker, ctx.run_dir, spec.to_value());
        for f in staged {
            job = job.stage(f);
        }
        Ok(Some(job))
    }

    /// An `output` event's file, read into its port's value at once. Every other
    /// event is ignored.
    fn collect_event(
        &self,
        ctx: &CommandContext<'_>,
        event: &serde_json::Value,
        partial: &mut Outputs,
    ) -> Result<bool, NodeError> {
        if event["event"] != "output" {
            return Ok(false);
        }
        let port = event["port"].as_str().unwrap_or_default();
        let path = event["path"].as_str().unwrap_or_default();
        let decl = self
            .decl
            .outputs
            .iter()
            .find(|p| p.name == port)
            .ok_or_else(|| {
                NodeError::msg(format!(
                    "the worker reported output `{port}`, which `{}` does not declare ({})",
                    self.decl.kind,
                    self.decl
                        .outputs
                        .iter()
                        .map(|p| p.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?;
        if partial.values.contains_key(port) {
            return Err(NodeError::msg(format!(
                "the worker reported output `{port}` twice"
            )));
        }
        let file = ctx.run_dir.join(path);
        let value = files::read(decl.ty, &file, &self.worker)
            .map_err(|e| NodeError::msg(format!("output `{port}`: {e}")))?;
        partial.values.insert(port.to_string(), value);
        partial.files.push(file);
        Ok(true)
    }

    fn collect_finish(
        &self,
        _ctx: &CommandContext<'_>,
        _finished: &serde_json::Value,
        partial: Outputs,
    ) -> Result<Outputs, NodeError> {
        let missing: Vec<&str> = self
            .decl
            .outputs
            .iter()
            .map(|p| p.name.as_str())
            .filter(|p| !partial.values.contains_key(*p))
            .collect();
        if !missing.is_empty() {
            return Err(NodeError::msg(format!(
                "the worker finished without an `output` event for {}",
                missing
                    .iter()
                    .map(|p| format!("`{p}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        let mut out = Outputs::new();
        out.values = partial.values;
        out.files = partial.files;
        Ok(out)
    }
}

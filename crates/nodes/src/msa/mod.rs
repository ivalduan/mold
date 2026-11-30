//! MSA retrieval: the [`MsaProvider`] trait, the providers of this build, the
//! consent that guards the ones that reach the network, and the [`MsaQuery`] node.
//!
//! Decided in [ADR-0014](../../../../adr/0014-msa-provider-and-consent.md) and
//! `docs/architecture.md#msa`:
//!
//! - **MSA is its own node**, cached on the receptor **sequence hash**, never hidden
//!   inside co-fold: one target × 500 ligands is one MSA.
//! - **A provider trait from the first commit.** Two ship: [`A3mImport`] (reads a
//!   local alignment; always available, never touches the network) and
//!   [`ColabFoldServer`] (the public MSA server, serial and rate-limited, never fans
//!   out). A private endpoint, a self-hosted MMseqs2 or a no-retention service is a
//!   new `MsaProvider`; the node does not change.
//! - **Nothing leaves by default.** A provider that would send the sequence off this
//!   machine ([`MsaProvider::endpoint`] is `Some`) only runs when the host passes
//!   [`NetworkAccess::Allowed`] — `mold run --allow-network`. Product principle #4.
//! - **A fetched `.a3m` is cached beside the recipe**, keyed by the sequence hash, so
//!   clearing the item cache does not re-query a server.
//!
//! **This node runs on the controller, and cannot do otherwise.** It implements
//! [`Processor::cook`] and no command path, so `Processor::prepare` returns `None`
//! and `mold-jobs` cooks it in the controller process whatever executor the recipe
//! names (`crates/jobs/src/sched.rs`: `None => job.cook_here(handle)`, with a
//! `NativeItemsCookInApp` notice). Sending the sequence to a worker host as well
//! would mean it leaves twice; there is no code path that does.

mod a3m;
mod colabfold;
mod node;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use mold_graph::{
    CancelToken, Codec, CodecError, Graph, NodeError, NodeId, ParamSpec, Params, Registry,
};

pub use a3m::{A3mImport, A3mRecord, format_a3m, parse_a3m};
pub use colabfold::{ColabFoldServer, DEFAULT_ENDPOINT as COLABFOLD_ENDPOINT, Poll};
pub use node::{KIND, MsaQuery};

/// Hex characters of the sequence hash: 128 bits, which is a file name a human can
/// still compare by eye.
const HASH_CHARS: usize = 32;

// ---- The payload --------------------------------------------------------------------

/// What the `Msa` port carries: an alignment, and where it came from.
///
/// The provenance fields are part of the payload rather than a side channel because
/// the recipe has to record **which provider answered** (`[provenance.<id>]`), and a
/// downstream co-fold worker has to be told the same thing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msa {
    /// The alignment as A3M text, query first, LF line endings.
    pub a3m: String,
    /// The alignment's own query row, ungapped and uppercased: what the node checks
    /// against its `Sequence` input.
    pub query: String,
    /// [`sequence_hash`] of the sequence this alignment was asked for.
    pub hash: String,
    /// The [`MsaProvider::id`] that answered.
    pub provider: String,
    /// Where it came from: a file path, or the endpoint that was queried.
    pub source: String,
    /// Aligned sequences, the query included.
    pub depth: usize,
}

impl Msa {
    /// Parse `a3m` as the answer `provider` gave for `sequence`.
    pub fn parse(
        a3m: impl Into<String>,
        provider: &str,
        source: impl Into<String>,
        sequence: &str,
    ) -> Result<Self, MsaError> {
        let a3m = a3m.into();
        let records = parse_a3m(&a3m)?;
        let query = records
            .first()
            .ok_or_else(|| MsaError::Malformed("the alignment has no sequence".into()))?;
        Ok(Self {
            query: ungapped(&query.sequence),
            depth: records.len(),
            hash: sequence_hash(sequence),
            provider: provider.to_string(),
            source: source.into(),
            a3m,
        })
    }
}

/// `Msa` in a run-directory cache entry: the A3M text and its provenance.
#[derive(Debug, Clone, Copy, Default)]
pub struct MsaCodec;

impl Codec for MsaCodec {
    type Payload = Msa;

    fn id(&self) -> &str {
        "mold-nodes/msa"
    }

    fn version(&self) -> u32 {
        1
    }

    /// Five length-prefixed strings and the depth. The A3M text is already the
    /// compact form of an alignment, so nothing is re-encoded.
    fn encode(&self, p: &Msa, out: &mut Vec<u8>) -> Result<(), CodecError> {
        for s in [&p.a3m, &p.query, &p.hash, &p.provider, &p.source] {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        out.extend_from_slice(&(p.depth as u64).to_le_bytes());
        Ok(())
    }

    /// Never panics and never trusts a length (`graph`'s cache policy).
    fn decode(&self, bytes: &[u8]) -> Result<Msa, CodecError> {
        let mut at = 0usize;
        fn take<'b>(bytes: &'b [u8], at: &mut usize, n: usize) -> Result<&'b [u8], CodecError> {
            let end = at
                .checked_add(n)
                .filter(|e| *e <= bytes.len())
                .ok_or_else(|| {
                    CodecError::invalid(format!(
                        "msa entry is truncated: {n} bytes wanted, {} left",
                        bytes.len() - *at
                    ))
                })?;
            let head = &bytes[*at..end];
            *at = end;
            Ok(head)
        }
        let mut strings = Vec::with_capacity(5);
        for _ in 0..5 {
            let len = take(bytes, &mut at, 4)?;
            let n = u32::from_le_bytes(len.try_into().expect("4 bytes")) as usize;
            strings.push(
                std::str::from_utf8(take(bytes, &mut at, n)?)
                    .map_err(|e| CodecError::invalid(format!("msa entry: {e}")))?
                    .to_string(),
            );
        }
        let depth =
            u64::from_le_bytes(take(bytes, &mut at, 8)?.try_into().expect("8 bytes")) as usize;
        let mut it = strings.into_iter();
        Ok(Msa {
            a3m: it.next().expect("5 strings"),
            query: it.next().expect("5 strings"),
            hash: it.next().expect("5 strings"),
            provider: it.next().expect("5 strings"),
            source: it.next().expect("5 strings"),
            depth,
        })
    }
}

// ---- Sequences ----------------------------------------------------------------------

/// The hash an MSA is cached on: 128 bits of BLAKE3 over the
/// [canonical](canonical_sequence) sequence, as 32 hex characters.
///
/// One target × 500 ligands is one MSA because the node generates one item per
/// sequence; this hash is what makes a *second* graph, or a second receptor file with
/// the same sequence, reuse the alignment instead of querying again.
pub fn sequence_hash(sequence: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"mold-nodes/msa/sequence/v1\0");
    h.update(canonical_sequence(sequence).as_bytes());
    h.finalize().to_hex()[..HASH_CHARS].to_string()
}

/// A `Sequence` port value in comparable form: uppercase, no whitespace, chains
/// separated by `/`.
///
/// `nodes` joins chains with `/` (`crates/nodes/CLAUDE.md`) and the MSA world uses
/// `:`, so both read as the same sequence.
pub fn canonical_sequence(sequence: &str) -> String {
    sequence
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| {
            if c == ':' {
                '/'
            } else {
                c.to_ascii_uppercase()
            }
        })
        .collect()
}

/// An A3M row as the plain sequence it aligns: gaps (`-`, `.`) and lowercase
/// insertion columns dropped, the rest uppercased.
pub fn ungapped(row: &str) -> String {
    row.chars()
        .filter(|c| !matches!(c, '-' | '.') && !c.is_ascii_lowercase() && !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

// ---- The provider trait -------------------------------------------------------------

/// What a provider is asked for. One query: a provider never fans out.
#[derive(Debug)]
pub struct MsaRequest<'a> {
    /// The query sequence, as the `Sequence` port carries it (chains joined by `/`).
    pub sequence: &'a str,
    /// [`sequence_hash`] of it: a stable name for a file, and the key the node and
    /// the `.a3m` cache use.
    pub hash: &'a str,
    /// The node's resolved parameters, including the ones this provider
    /// [declared](MsaProvider::params).
    pub params: &'a Params,
    /// A provider that waits (polling a server) must poll this and return
    /// [`MsaError::Cancelled`].
    pub cancel: &'a CancelToken,
}

/// Where an alignment comes from.
///
/// Implement this to add a private endpoint, a self-hosted MMseqs2 or a no-retention
/// service: declare the parameters you read ([`params`](Self::params)), say whether
/// the sequence leaves the machine ([`endpoint`](Self::endpoint)), and fetch. The
/// [`MsaQuery`] node does not change, and neither does the recipe format — a
/// provider is named by a string.
///
/// **Two rules a provider must keep.** It is called once per sequence, serially, and
/// must not fan out; and [`endpoint`](Self::endpoint) must return `Some` whenever
/// [`fetch`](Self::fetch) could send any part of the sequence off this machine. The
/// node's consent gate reads exactly that method, so a provider that lies about it
/// defeats product principle #4.
pub trait MsaProvider: fmt::Debug + Send + Sync {
    /// Stable id: what a recipe's `provider` parameter names and what the recipe's
    /// `[provenance.<id>]` records. Never change one.
    fn id(&self) -> &str;

    /// Where the query would go, for the announcement and the consent gate. `None`
    /// means nothing leaves this machine, so no consent is needed.
    fn endpoint(&self, _params: &Params) -> Option<String> {
        None
    }

    /// Anything outside the node's parameters that changes the answer: the file an
    /// import reads, a database version a server reports.
    ///
    /// It is hashed into the MSA node's cache key, which is why **changing the
    /// provider re-cooks the node and everything downstream**: a different database
    /// gives a different alignment. The default covers the id and the endpoint; the
    /// `provider` parameter itself is already in the key.
    fn fingerprint(&self, params: &Params) -> Vec<u8> {
        let mut h = blake3::Hasher::new();
        h.update(self.id().as_bytes());
        h.update(b"\0");
        h.update(self.endpoint(params).unwrap_or_default().as_bytes());
        h.finalize().as_bytes().to_vec()
    }

    /// Parameters this provider reads. The node declares the union of them, so a new
    /// provider brings its own knobs without touching the node — and they land in
    /// the cache key like every other parameter.
    fn params(&self) -> Vec<ParamSpec> {
        Vec::new()
    }

    /// Whether a fetched alignment is worth caching as a file beside the recipe.
    /// True for anything that cost a network round trip; false for a provider that
    /// just read a local file (ADR-0014).
    fn cacheable(&self, params: &Params) -> bool {
        self.endpoint(params).is_some()
    }

    /// Retrieve the alignment. Called once, on the controller, never concurrently
    /// for the same node.
    fn fetch(&self, request: &MsaRequest<'_>) -> Result<Msa, MsaError>;
}

/// The providers a host offers, by id.
///
/// [`Default`] is this build's set: `a3m` and `colabfold`. Both are always
/// registered, even when the network is not allowed, so that `mold check` can say a
/// recipe *would* need permission without sending anything, and so that the node
/// spec — and therefore every recipe — is the same either way.
#[derive(Debug, Clone)]
pub struct MsaProviders(BTreeMap<String, Arc<dyn MsaProvider>>);

impl Default for MsaProviders {
    fn default() -> Self {
        let mut p = Self::empty();
        p.register(Arc::new(A3mImport));
        p.register(Arc::new(ColabFoldServer::default()));
        p
    }
}

impl MsaProviders {
    /// No providers at all: a host that wants only its own.
    pub fn empty() -> Self {
        Self(BTreeMap::new())
    }

    /// Add one, replacing any provider with the same id.
    pub fn register(&mut self, provider: Arc<dyn MsaProvider>) -> &mut Self {
        self.0.insert(provider.id().to_string(), provider);
        self
    }

    pub fn get(&self, id: &str) -> Option<&Arc<dyn MsaProvider>> {
        self.0.get(id)
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The union of every provider's declared parameters, in provider order, first
    /// declaration of a name winning.
    pub fn params(&self) -> Vec<ParamSpec> {
        let mut out: Vec<ParamSpec> = Vec::new();
        for p in self.0.values() {
            for spec in p.params() {
                if !out.iter().any(|s| s.name == spec.name) {
                    out.push(spec);
                }
            }
        }
        out
    }
}

// ---- What a graph would reach -------------------------------------------------------

/// One MSA node that would send its sequence off this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsaDestination {
    pub node: NodeId,
    /// The [`MsaProvider::id`] the node's `provider` parameter names.
    pub provider: String,
    /// The endpoint it resolved to, for the announcement and the refusal.
    pub endpoint: String,
}

/// Every node of `graph` whose MSA provider would reach the network, with the endpoint
/// it would reach. **Reads parameters only; sends nothing.**
///
/// This is how a host keeps the promise of product principle #4 *before* it cooks: the
/// CLI announces these on stderr before the first item is scheduled, refuses the run
/// when nothing allowed it, and `mold check` reports them without cooking at all. A
/// node whose `provider` is not registered is left out — the cook reports that
/// properly, and guessing here would be worse than silence.
pub fn msa_destinations(
    graph: &Graph,
    registry: &Registry,
    providers: &MsaProviders,
) -> Vec<MsaDestination> {
    let mut out = Vec::new();
    for (id, node) in &graph.nodes {
        if node.kind != node::KIND {
            continue;
        }
        let Some(mut params) = registry.default_params(&node.kind) else {
            continue;
        };
        for (name, value) in node.params.iter() {
            params.0.insert(name.clone(), value.clone());
        }
        let Ok(name) = params.str("provider") else {
            continue;
        };
        let Some(provider) = providers.get(name) else {
            continue;
        };
        if let Some(endpoint) = provider.endpoint(&params) {
            out.push(MsaDestination {
                node: id.clone(),
                provider: provider.id().to_string(),
                endpoint,
            });
        }
    }
    out
}

// ---- Consent ------------------------------------------------------------------------

/// Whether this process may send a sequence off this machine.
///
/// [`Denied`](Self::Denied) is the default, and that is the whole point (product
/// owner, 2026-11-30; ADR-0014): a headless `mold run`, a CI job or a recipe someone
/// else wrote must not leak a proprietary sequence, and there is no UI to ask in. The
/// grant is a deliberate act at the command line — `mold run --allow-network` — not a
/// field of the recipe, because a recipe travels and consent does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetworkAccess {
    /// A provider with an endpoint fails before a single byte is sent.
    #[default]
    Denied,
    /// Allowed, and announced before the first request.
    Allowed,
}

impl NetworkAccess {
    pub fn allowed(self) -> bool {
        self == Self::Allowed
    }

    /// `Allowed` when `yes`.
    pub fn from_flag(yes: bool) -> Self {
        if yes { Self::Allowed } else { Self::Denied }
    }
}

// ---- Errors -------------------------------------------------------------------------

/// What can go wrong retrieving an alignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MsaError {
    /// The provider would send the sequence off this machine and nothing allowed it.
    /// Raised **before** any request; the message names both ways forward.
    ConsentRequired { provider: String, endpoint: String },
    /// A parameter is missing or wrong, or no such provider is registered.
    Config(String),
    /// A local file could not be read or written.
    Io(String),
    /// The alignment could not be parsed, or is not about the query sequence.
    Malformed(String),
    /// The service refused, failed, or could not be reached.
    Service(String),
    /// The service is rate-limiting and did not answer within the provider's budget.
    /// Separate from [`Service`](Self::Service) because retrying later is the fix.
    RateLimited(String),
    /// The cook was cancelled.
    Cancelled,
}

impl fmt::Display for MsaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConsentRequired { provider, endpoint } => write!(
                f,
                "the `{provider}` MSA provider would send this sequence to {endpoint}, \
                 and nothing has allowed that: **nothing was sent**.\n\
                 To allow it, re-run with `--allow-network`.\n\
                 To keep the sequence on this machine, import an alignment instead:\n\
                 \x20   provider = \"{a3m}\"\n\
                 \x20   path = \"<target>.a3m\"",
                a3m = a3m::ID,
            ),
            Self::Config(m) => write!(f, "{m}"),
            Self::Io(m) => write!(f, "{m}"),
            Self::Malformed(m) => write!(f, "the alignment is not usable: {m}"),
            Self::Service(m) => write!(f, "the MSA service failed: {m}"),
            Self::RateLimited(m) => write!(f, "the MSA service is rate-limiting: {m}"),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl std::error::Error for MsaError {}

impl From<MsaError> for NodeError {
    fn from(e: MsaError) -> Self {
        match e {
            MsaError::Cancelled => NodeError::Cancelled,
            other => NodeError::msg(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sequence_hash_ignores_only_what_cannot_change_the_alignment() {
        let a = sequence_hash("MKV/GGA");
        assert_eq!(a.len(), HASH_CHARS);
        assert_eq!(a, sequence_hash(" mkv / gga \n"), "case and whitespace");
        assert_eq!(a, sequence_hash("MKV:GGA"), "either chain separator");
        assert_ne!(a, sequence_hash("MKVGGA"), "the chain layout is part of it");
        assert_ne!(a, sequence_hash("MKV/GGG"));
    }

    #[test]
    fn an_a3m_row_reads_back_as_its_plain_sequence() {
        assert_eq!(ungapped("MK-Vgg-AiC"), "MKVAC");
        assert_eq!(ungapped(""), "");
    }

    #[test]
    fn the_shipped_providers_are_the_two_the_adr_names() {
        let p = MsaProviders::default();
        assert_eq!(p.ids().collect::<Vec<_>>(), [a3m::ID, colabfold::ID]);
        // Both registered whatever the consent, so `mold check` can report the need.
        let net = p.get(colabfold::ID).expect("colabfold");
        assert!(net.endpoint(&Params::new()).is_some());
        assert!(
            p.get(a3m::ID)
                .expect("a3m")
                .endpoint(&Params::new())
                .is_none()
        );
        assert!(p.get("mmseqs2-in-house").is_none());
    }

    #[test]
    fn every_declared_provider_parameter_reaches_the_union_once() {
        let names: Vec<String> = MsaProviders::default()
            .params()
            .into_iter()
            .map(|p| p.name)
            .collect();
        for want in ["path", "endpoint", "mode"] {
            assert_eq!(
                names.iter().filter(|n| *n == want).count(),
                1,
                "{want} in {names:?}"
            );
        }
    }

    #[test]
    fn a_graph_reports_what_it_would_reach_without_reaching_it() {
        let providers = MsaProviders::default();
        let registry = crate::registry();
        let mut graph = Graph::new();
        let mut add = |id: &str, provider: &str, endpoint: Option<&str>| {
            let mut node = mold_graph::NodeData::new(node::KIND);
            node.params.0.insert("provider".into(), provider.into());
            if let Some(e) = endpoint {
                node.params.0.insert("endpoint".into(), e.into());
            }
            graph.nodes.insert(NodeId::new(id), node);
        };
        add("local", a3m::ID, None);
        add("public", colabfold::ID, None);
        add("mirror", colabfold::ID, Some("http://msa.lab"));
        add("nonsense", "no-such-provider", None);
        graph
            .nodes
            .insert(NodeId::new("gate"), mold_graph::NodeData::new("pose_gate"));

        let found = msa_destinations(&graph, &registry, &providers);
        assert_eq!(
            found,
            vec![
                MsaDestination {
                    node: NodeId::new("mirror"),
                    provider: colabfold::ID.into(),
                    endpoint: "http://msa.lab".into(),
                },
                MsaDestination {
                    node: NodeId::new("public"),
                    provider: colabfold::ID.into(),
                    endpoint: colabfold::DEFAULT_ENDPOINT.into(),
                },
            ],
            "the import, the unknown provider and the gate reach nothing"
        );
    }

    #[test]
    fn nothing_is_allowed_by_default() {
        assert_eq!(NetworkAccess::default(), NetworkAccess::Denied);
        assert!(!NetworkAccess::default().allowed());
        assert!(NetworkAccess::from_flag(true).allowed());
    }

    #[test]
    fn a_consent_error_says_how_to_allow_it_and_how_to_avoid_it() {
        let e = MsaError::ConsentRequired {
            provider: "colabfold".into(),
            endpoint: "https://api.colabfold.com".into(),
        }
        .to_string();
        for want in [
            "nothing was sent",
            "--allow-network",
            "provider = \"a3m\"",
            "path =",
            "https://api.colabfold.com",
        ] {
            assert!(e.contains(want), "{e:?} should mention {want:?}");
        }
    }

    #[test]
    fn an_msa_round_trips_through_its_codec() {
        let msa = Msa::parse(">q\nMKV\n>o\nMK-\n", "a3m", "some.a3m", "MKV").expect("an a3m");
        assert_eq!((msa.depth, msa.query.as_str()), (2, "MKV"));
        let mut bytes = Vec::new();
        MsaCodec.encode(&msa, &mut bytes).expect("encode");
        assert_eq!(MsaCodec.decode(&bytes).expect("decode"), msa);
        // Truncation is a cache miss, not a panic.
        for n in 0..bytes.len() {
            assert!(MsaCodec.decode(&bytes[..n]).is_err(), "{n} bytes decoded");
        }
    }
}

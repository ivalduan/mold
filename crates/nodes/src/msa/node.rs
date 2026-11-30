//! **MSA Query**: `Sequence` → `Msa`, through an [`MsaProvider`].
//!
//! Its own node, not a parameter of co-fold, because it has its own cache key, its
//! own failure modes (a service that rate-limits) and its own runtime (seconds for an
//! import, minutes for a server). One target × 500 ligands is **one** MSA: the node
//! generates one item per sequence, and co-fold reads it as a broadcast input.
//!
//! What is in the cache key, and therefore what re-cooks:
//!
//! | | |
//! |---|---|
//! | the `provider` parameter | a different provider is a different database, so yes |
//! | every other parameter (`path`, `endpoint`, `mode`, `verify_query`) | yes, like any node |
//! | [`MsaProvider::fingerprint`] | yes: the imported file's bytes, the resolved endpoint |
//! | the upstream `Sequence` item's key | yes, through the Merkle chain |
//! | the `.a3m` file cache, the consent flag, the executor | **no**: none of them change the answer |
//!
//! Two caches, doing different jobs. The **item** cache (`graph`'s) is keyed by all of
//! the above and holds the parsed [`Msa`]. The **`.a3m` file** cache is keyed by the
//! sequence hash alone (plus which database answered) and sits beside the recipe, so
//! clearing the item cache, or pointing a second graph at the same target, does not
//! query a server again — the point of the product owner's second decision of
//! 2026-11-30 (ADR-0014).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mold_graph::{
    CookContext, NodeError, NodeSpec, Outputs, ParamSpec, Params, PortType, Processor, Value,
};

use super::a3m;
use super::{Msa, MsaError, MsaProvider, MsaProviders, MsaRequest, NetworkAccess};

pub const KIND: &str = "msa_query";

/// Characters of the provider fingerprint in a cached file's name: enough that two
/// databases never collide, short enough to read.
const REV_CHARS: usize = 8;

/// Retrieves one alignment for one sequence.
///
/// Built by the host, because two of its three fields are the host's to decide: which
/// providers exist, whether this process may reach the network, and where a fetched
/// alignment is cached. See [`crate::NodeEnv`].
#[derive(Debug, Clone)]
pub struct MsaQuery {
    providers: Arc<MsaProviders>,
    network: NetworkAccess,
    cache: Option<PathBuf>,
}

impl Default for MsaQuery {
    /// This build's providers, **no** network access and no file cache: the safe
    /// default, and what `mold_nodes::registry()` gives a host that says nothing.
    fn default() -> Self {
        Self {
            providers: Arc::new(MsaProviders::default()),
            network: NetworkAccess::Denied,
            cache: None,
        }
    }
}

impl MsaQuery {
    pub fn new(providers: Arc<MsaProviders>) -> Self {
        Self {
            providers,
            network: NetworkAccess::Denied,
            cache: None,
        }
    }

    /// Allow (or refuse) providers that send the sequence off this machine.
    pub fn with_network(mut self, network: NetworkAccess) -> Self {
        self.network = network;
        self
    }

    /// Where a fetched `.a3m` is kept, keyed by the sequence hash. Beside the recipe,
    /// never a shared user-level cache.
    pub fn with_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cache = Some(dir.into());
        self
    }

    pub fn providers(&self) -> &Arc<MsaProviders> {
        &self.providers
    }

    pub fn network(&self) -> NetworkAccess {
        self.network
    }

    /// The provider a parameter map names.
    fn provider(&self, params: &Params) -> Result<&Arc<dyn MsaProvider>, MsaError> {
        let name = params
            .str("provider")
            .map_err(|e| MsaError::Config(e.to_string()))?;
        self.providers.get(name).ok_or_else(|| {
            MsaError::Config(format!(
                "no MSA provider `{name}`; this build has {}",
                self.providers
                    .ids()
                    .map(|i| format!("`{i}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })
    }
}

impl Processor for MsaQuery {
    fn spec(&self) -> NodeSpec {
        let mut spec = NodeSpec::new(KIND)
            .input("sequence", PortType::Sequence)
            .output("msa", PortType::Msa)
            .param(ParamSpec::new("provider", a3m::ID).doc(
                "which MSA provider answers: `a3m` imports a local alignment and sends \
                 nothing; a provider with an endpoint needs `mold run --allow-network`",
            ))
            .param(
                ParamSpec::new("verify_query", true)
                    .doc("refuse an alignment whose query row is not this node's own sequence"),
            );
        // Every provider's own knobs, so adding a provider needs no change here.
        for param in self.providers.params() {
            spec = spec.param(param);
        }
        spec
    }

    /// Whatever the chosen provider says changes its answer and no parameter can see:
    /// the bytes of an imported file, the endpoint a server provider resolved to.
    fn fingerprint(&self, params: &Params) -> Vec<u8> {
        match self.provider(params) {
            Ok(p) => p.fingerprint(params),
            // An unknown provider: the cook reports it properly, so hash nothing.
            Err(_) => Vec::new(),
        }
    }

    fn cook(&self, ctx: &CookContext<'_>) -> Result<Outputs, NodeError> {
        let sequence: &String = ctx.input("sequence")?;
        if sequence.trim().is_empty() {
            return Err(NodeError::msg(
                "`sequence` is empty: there is nothing to search for",
            ));
        }
        let provider = self.provider(ctx.params)?;
        let hash = super::sequence_hash(sequence);
        let request = MsaRequest {
            sequence,
            hash: &hash,
            params: ctx.params,
            cancel: ctx.cancel,
        };

        // 1. The `.a3m` beside the recipe. A hit means no request, so it is checked
        //    before the consent gate: a cached alignment sends nothing either.
        let verify_query = ctx.params.bool("verify_query")?;
        let cached = self
            .cache_file(provider.as_ref(), ctx.params, &hash)
            .filter(|_| provider.cacheable(ctx.params));
        if let Some(msa) = cached
            .as_deref()
            .and_then(|path| read_cached(path, provider.id(), sequence))
        {
            // Checked here too, not only after a fetch: the file is derived data in a
            // directory a user can edit, and a wrong alignment must not slip in
            // through the cheap path.
            if verify_query {
                verify(&msa, sequence)?;
            }
            return outputs(msa, true, ctx.params, provider.as_ref());
        }

        // 2. Product principle #4: a provider that would send the sequence off this
        //    machine does not run unless the host said so. Before the first byte.
        if let Some(endpoint) = provider
            .endpoint(ctx.params)
            .filter(|_| !self.network.allowed())
        {
            return Err(MsaError::ConsentRequired {
                provider: provider.id().to_string(),
                endpoint,
            }
            .into());
        }

        let msa = provider.fetch(&request).map_err(NodeError::from)?;
        if verify_query {
            verify(&msa, sequence)?;
        }
        if let Some(path) = cached.as_deref() {
            write_cached(path, &msa)?;
        }
        outputs(msa, false, ctx.params, provider.as_ref())
    }
}

impl MsaQuery {
    /// `<cache dir>/<provider>/<sequence hash>.<provider revision>.a3m`.
    ///
    /// The sequence hash is the key, as `docs/architecture.md` says. The revision —
    /// eight hex characters of [`MsaProvider::fingerprint`] — says *which database*
    /// answered, so repointing `endpoint` at another server cannot be served the old
    /// server's alignment.
    fn cache_file(
        &self,
        provider: &dyn MsaProvider,
        params: &Params,
        hash: &str,
    ) -> Option<PathBuf> {
        let dir = self.cache.as_ref()?;
        let rev = blake3::hash(&provider.fingerprint(params)).to_hex()[..REV_CHARS].to_string();
        Some(dir.join(provider.id()).join(format!("{hash}.{rev}.a3m")))
    }
}

/// The node's outputs, plus the attributes the CLI lifts into `[provenance.<id>]`:
/// which provider answered, and where from.
fn outputs(
    msa: Msa,
    from_cache: bool,
    params: &Params,
    provider: &dyn MsaProvider,
) -> Result<Outputs, NodeError> {
    let mut out = Outputs::new()
        .attr("provider", msa.provider.clone())
        .attr("depth", msa.depth as i64)
        .attr("sequence_hash", msa.hash.clone())
        .attr("source", msa.source.clone())
        .attr("from_cache", from_cache);
    if let Some(endpoint) = provider.endpoint(params) {
        out = out.attr("endpoint", endpoint);
    }
    Ok(out.with("msa", Value::new(PortType::Msa, msa)))
}

/// The alignment must be about *this* sequence. Importing a colleague's `.a3m` for
/// the wrong construct is a silent, expensive mistake otherwise.
fn verify(msa: &Msa, sequence: &str) -> Result<(), NodeError> {
    let want = super::canonical_sequence(sequence).replace('/', "");
    if msa.query == want {
        return Ok(());
    }
    let at = msa
        .query
        .chars()
        .zip(want.chars())
        .position(|(a, b)| a != b);
    Err(NodeError::msg(format!(
        "{}: the alignment's query is {} residues and this node's sequence is {}{}. \
         Either it is an alignment of another target, or the receptor changed; set \
         `verify_query = false` if the difference is deliberate.",
        msa.source,
        msa.query.len(),
        want.len(),
        match at {
            Some(i) => format!(
                ", first differing at {} (`{}` against `{}`)",
                i + 1,
                &msa.query[i..(i + 1).min(msa.query.len())],
                &want[i..(i + 1).min(want.len())]
            ),
            None => String::new(),
        }
    )))
}

/// A cached alignment, or `None`. Derived data: an entry that is missing, unreadable
/// or no longer an alignment is a plain miss and is overwritten by the next fetch
/// (`graph`'s cache policy: no migration, ever).
fn read_cached(path: &Path, provider: &str, sequence: &str) -> Option<Msa> {
    let text = std::fs::read_to_string(path).ok()?;
    Msa::parse(text, provider, display(path), sequence).ok()
}

fn write_cached(path: &Path, msa: &Msa) -> Result<(), NodeError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| NodeError::msg(format!("cannot create {}: {e}", display(parent))))?;
    }
    std::fs::write(path, msa.a3m.as_bytes())
        .map_err(|e| NodeError::msg(format!("cannot write {}: {e}", display(path))))
}

/// A path with forward slashes, so a message reads the same on every platform.
fn display(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spec_declares_every_providers_parameters_once() {
        let spec = MsaQuery::default().spec();
        assert_eq!(spec.kind, KIND);
        let names: Vec<&str> = spec.params.iter().map(|p| p.name.as_str()).collect();
        for want in ["provider", "verify_query", "path", "endpoint", "mode"] {
            assert_eq!(names.iter().filter(|n| **n == want).count(), 1, "{want}");
        }
        assert_eq!(spec.inputs.len(), 1);
        assert_eq!(spec.outputs[0].ty, PortType::Msa);
    }

    #[test]
    fn an_unknown_provider_lists_the_ones_there_are() {
        let mut params = Params::new();
        params.0.insert("provider".into(), "mmseqs2".into());
        let m = MsaQuery::default()
            .provider(&params)
            .expect_err("no such provider")
            .to_string();
        assert!(m.contains("no MSA provider `mmseqs2`"), "{m}");
        assert!(m.contains("`a3m`") && m.contains("`colabfold`"), "{m}");
    }

    #[test]
    fn a_cached_file_is_named_by_the_sequence_hash_under_its_provider() {
        let node = MsaQuery::default().with_cache_dir("/r/.mold-msa");
        let mut params = Params::new();
        params
            .0
            .insert("endpoint".into(), "https://a.example".into());
        let server = super::super::ColabFoldServer::new();
        let hash = super::super::sequence_hash("MKVL");
        let one = node
            .cache_file(&server, &params, &hash)
            .expect("a cache dir");
        let text = display(&one);
        assert!(text.contains("/.mold-msa/colabfold/"), "{text}");
        assert!(text.contains(&hash) && text.ends_with(".a3m"), "{text}");

        // Another endpoint is another database, so another file.
        params
            .0
            .insert("endpoint".into(), "https://b.example".into());
        let two = node
            .cache_file(&server, &params, &hash)
            .expect("a cache dir");
        assert_ne!(one, two);
        assert_eq!(
            two.parent(),
            one.parent(),
            "same provider directory, different revision"
        );

        // No cache directory configured: nothing is written anywhere.
        assert_eq!(
            MsaQuery::default().cache_file(&server, &params, &hash),
            None
        );
    }

    #[test]
    fn the_query_check_names_the_first_difference() {
        let msa = Msa::parse(">q\nMKVL\n", "a3m", "some.a3m", "MKVL").expect("an a3m");
        assert!(verify(&msa, "MKVL").is_ok());
        assert!(verify(&msa, "mkvl").is_ok(), "case is not a difference");
        let m = verify(&msa, "MKVA").expect_err("a mismatch").to_string();
        assert!(m.contains("first differing at 4"), "{m}");
        assert!(m.contains("verify_query = false"), "{m}");
        let m = verify(&msa, "MKV").expect_err("a mismatch").to_string();
        assert!(
            m.contains("4 residues") && m.contains("sequence is 3"),
            "{m}"
        );
    }
}

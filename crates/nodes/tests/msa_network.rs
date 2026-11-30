//! The network MSA provider, against a **local test double** — never the real server.
//!
//! CI has no network and a test must never depend on one, so every test here starts an
//! HTTP listener on `127.0.0.1:0`, reads the port the OS actually gave it, and points
//! the node's `endpoint` parameter at that. Nothing is assumed about the machine: not
//! that a port is free, not that a server came up (the listener is **bound and
//! listening before** its address is handed out), and nothing is ever waited on by
//! sleeping — the provider under test is built with a zero poll interval.
//!
//! What is covered: a successful query, rate limiting and the back-off, a service
//! error, a malformed answer, the consent gate (and that the double received *nothing*
//! when consent is missing), the `.a3m` cache beside the recipe, and the provider
//! being part of the cache key.
//!
//! What can only be proved against the real server: that `api.colabfold.com` still
//! speaks this API, and the shape of the archive it returns.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mold_graph::{Cache, Editor, Engine, ItemState, MemoryCache, NodeId, OutputRef, Registry};
use mold_jobs::{Executors, Profiles};
use mold_nodes::{
    A3mImport, ColabFoldServer, Msa, MsaProviders, MsaQuery, NodeEnv, Poll, kinds, sequence_hash,
};

// ---- The test double ----------------------------------------------------------------

/// One request the double received.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    method: String,
    path: String,
    body: String,
}

/// What to answer with.
#[derive(Debug, Clone)]
struct Reply {
    status: u16,
    body: Vec<u8>,
}

impl Reply {
    fn json(text: &str) -> Self {
        Self {
            status: 200,
            body: text.as_bytes().to_vec(),
        }
    }

    fn bytes(body: Vec<u8>) -> Self {
        Self { status: 200, body }
    }

    fn status(status: u16, text: &str) -> Self {
        Self {
            status,
            body: text.as_bytes().to_vec(),
        }
    }
}

type Script = Arc<dyn Fn(&Seen, usize) -> Reply + Send + Sync>;

/// A one-connection-at-a-time HTTP/1.1 server on the loopback interface.
struct Double {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Double {
    /// Bound and listening when this returns, so a caller never races it.
    fn new(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let addr = listener.local_addr().expect("the port the OS gave us");
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (seen, stop) = (seen.clone(), stop.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let Ok(stream) = stream else { continue };
                    let n = seen.lock().expect("the request log").len();
                    if let Some(request) = read_request(&stream) {
                        let reply = script(&request, n);
                        seen.lock().expect("the request log").push(request);
                        write_reply(&stream, &reply);
                    }
                }
            })
        };
        Self {
            addr,
            seen,
            stop,
            thread: Some(thread),
        }
    }

    fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("the request log").clone()
    }

    fn count(&self) -> usize {
        self.seen.lock().expect("the request log").len()
    }
}

impl Drop for Double {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking `accept` rather than waiting for it to time out.
        let _ = TcpStream::connect(self.addr);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn read_request(stream: &TcpStream) -> Option<Seen> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut start = String::new();
    reader.read_line(&mut start).ok()?;
    let mut parts = start.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some(Seen {
        method,
        path,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn write_reply(stream: &TcpStream, reply: &Reply) {
    let mut stream = stream;
    let head = format!(
        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\n\
         Connection: close\r\n\r\n",
        reply.status,
        reply.body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&reply.body);
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

// ---- Fixtures for the double to serve -----------------------------------------------

/// The alignment the double hands back, as the real server would: a gzipped tar whose
/// one `.a3m` member is the committed fixture.
fn archive(a3m: &str) -> Vec<u8> {
    let mut tar = Vec::new();
    let mut header = [0u8; 512];
    header[..10].copy_from_slice(b"uniref.a3m");
    let size = format!("{:011o}\0", a3m.len());
    header[124..124 + size.len()].copy_from_slice(size.as_bytes());
    header[156] = b'0';
    header[257..262].copy_from_slice(b"ustar");
    header[263..265].copy_from_slice(b"00");
    let checksum: u32 = header.iter().map(|b| *b as u32).sum::<u32>() + 8 * 32;
    let chk = format!("{checksum:06o}\0 ");
    header[148..148 + chk.len()].copy_from_slice(chk.as_bytes());
    tar.extend_from_slice(&header);
    tar.extend_from_slice(a3m.as_bytes());
    tar.resize(tar.len().next_multiple_of(512), 0);
    tar.extend_from_slice(&[0u8; 1024]);

    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).expect("gzip");
    gz.finish().expect("gzip")
}

fn fixture_a3m() -> String {
    std::fs::read_to_string(common::fixture("egfr/receptor.a3m")).expect("the fixture alignment")
}

/// The sequence the node will ask about: the committed receptor's.
fn receptor_sequence() -> String {
    mold_nodes::sequence(&common::receptor("egfr/receptor.cif"), mold_mol::PoseId(0))
}

// ---- The graph under test -----------------------------------------------------------

fn id(s: &str) -> NodeId {
    NodeId::new(s)
}

/// A registry whose `colabfold` provider never sleeps, with `allow_network` and the
/// `.a3m` cache directory the test wants.
fn registry(allow_network: bool, cache: Option<&Path>) -> Arc<Registry> {
    let mut providers = MsaProviders::empty();
    providers.register(Arc::new(A3mImport));
    providers.register(Arc::new(ColabFoldServer::with_poll(Poll {
        interval: Duration::ZERO,
        max_wait: Duration::from_secs(30),
        rate_limit_retries: 2,
        request_timeout: Duration::from_secs(30),
    })));
    let mut env = NodeEnv::new()
        .with_workers(common::workers())
        .with_msa_providers(Arc::new(providers))
        .allow_network(allow_network);
    if let Some(dir) = cache {
        env = env.with_msa_cache(dir);
    }
    Arc::new(env.registry())
}

/// `load_structure -> msa_query`, the node under test and nothing else.
fn graph(reg: &Arc<Registry>, endpoint: &str) -> mold_graph::Graph {
    let mut ed = Editor::new(reg.clone());
    ed.add_node_with_id("receptor", kinds::LOAD_STRUCTURE)
        .expect("load_structure");
    ed.add_node_with_id("msa", kinds::MSA_QUERY)
        .expect("msa_query");
    ed.set_param(
        &id("receptor"),
        "path",
        common::fixture("egfr/receptor.cif")
            .to_str()
            .expect("utf-8"),
    )
    .expect("a path");
    ed.set_param(&id("msa"), "provider", "colabfold")
        .expect("the provider");
    ed.set_param(&id("msa"), "endpoint", endpoint)
        .expect("the endpoint");
    ed.connect(
        OutputRef::new("receptor", "sequence"),
        &id("msa"),
        "sequence",
    )
    .expect("sequence");
    ed.into_graph()
}

fn cook(
    reg: &Arc<Registry>,
    g: &mold_graph::Graph,
    cache: Arc<dyn Cache>,
) -> mold_graph::ItemGraph {
    Engine::new(reg.clone(), cache)
        .cook(g, &[])
        .expect("the cook runs")
}

/// The MSA item's error message, or a panic naming its state.
fn failure(items: &mold_graph::ItemGraph) -> String {
    let item = &items.items(&id("msa"))[0];
    assert_eq!(item.state, ItemState::Failed, "{item:#?}");
    item.error.as_ref().expect("an error").to_string()
}

fn msa_of(items: &mold_graph::ItemGraph) -> Msa {
    let item = &items.items(&id("msa"))[0];
    let out = item
        .result
        .as_ref()
        .unwrap_or_else(|| panic!("{} is {:?}: {:?}", item.id, item.state, item.error));
    out.get("msa")
        .expect("the msa port")
        .downcast_ref::<Msa>()
        .expect("an Msa")
        .clone()
}

/// Every `.a3m` under `dir`, sorted. The `.a3m` cache beside the recipe.
fn cached_files(dir: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "a3m") {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out.sort();
    out
}

// ---- A successful query -------------------------------------------------------------

#[test]
fn a_query_submits_polls_downloads_and_caches_the_alignment() {
    let a3m = fixture_a3m();
    let served = archive(&a3m);
    let double = Double::new(Arc::new(move |seen, n| match n {
        0 => {
            assert_eq!(
                (seen.method.as_str(), seen.path.as_str()),
                ("POST", "/ticket/msa")
            );
            Reply::json(r#"{"id":"T1","status":"PENDING"}"#)
        }
        1 => {
            assert_eq!(
                (seen.method.as_str(), seen.path.as_str()),
                ("GET", "/ticket/T1")
            );
            Reply::json(r#"{"id":"T1","status":"RUNNING"}"#)
        }
        2 => Reply::json(r#"{"id":"T1","status":"COMPLETE"}"#),
        3 => {
            assert_eq!(seen.path, "/result/download/T1");
            Reply::bytes(served.clone())
        }
        other => panic!("a fourth request: {other} {seen:?}"),
    }));

    let tmp = common::TempDir::new("msa-net-ok");
    let cache_dir = tmp.path().join(".mold-msa");
    let reg = registry(true, Some(&cache_dir));
    let g = graph(&reg, &double.endpoint());
    let items = cook(&reg, &g, Arc::new(MemoryCache::new()));

    let msa = msa_of(&items);
    let sequence = receptor_sequence();
    assert_eq!(msa.provider, "colabfold");
    assert_eq!(msa.source, double.endpoint());
    assert_eq!(msa.hash, sequence_hash(&sequence));
    assert_eq!(
        msa.query, sequence,
        "the server answered about our sequence"
    );
    assert_eq!(msa.depth, 3);

    // Submission, two polls and the download: four requests, strictly serial.
    let seen = double.seen();
    assert_eq!(seen.len(), 4, "{seen:#?}");
    assert!(
        seen[0].body.starts_with("q=%3E101%0A"),
        "the query goes out as a form-encoded FASTA record: {:?}",
        seen[0].body
    );
    assert!(seen[0].body.contains("&mode=env"), "{:?}", seen[0].body);
    assert!(
        seen[0].body.contains(&sequence[..40]),
        "the sequence itself is in the body"
    );

    // The fetched alignment is cached beside the recipe, keyed by the sequence hash.
    let files = cached_files(&cache_dir);
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0]
        .file_name()
        .expect("a name")
        .to_string_lossy()
        .to_string();
    assert!(
        name.starts_with(&msa.hash),
        "{name} should start with the hash"
    );
    assert_eq!(
        files[0]
            .parent()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().to_string()),
        Some("colabfold".to_string()),
        "under the provider that answered"
    );
    assert_eq!(
        std::fs::read_to_string(&files[0]).expect("the cached a3m"),
        msa.a3m
    );

    // A cold item cache, the same `.a3m` cache: the sequence hash is the key, so the
    // server is not asked again. This is what makes one target x 500 ligands one MSA
    // even across runs.
    let again = cook(&reg, &g, Arc::new(MemoryCache::new()));
    assert_eq!(double.count(), 4, "no further request");
    let from_cache = msa_of(&again);
    assert_eq!(from_cache.a3m, msa.a3m);
    assert_eq!(
        again.items(&id("msa"))[0]
            .result
            .as_ref()
            .expect("a result")
            .attrs
            .get("from_cache"),
        Some(&true.into())
    );
}

// ---- Rate limiting ------------------------------------------------------------------

#[test]
fn a_rate_limited_submission_backs_off_and_then_succeeds() {
    let served = archive(&fixture_a3m());
    let double = Double::new(Arc::new(move |_, n| match n {
        0 | 1 => Reply::json(r#"{"status":"RATELIMIT"}"#),
        2 => Reply::json(r#"{"id":"T9","status":"COMPLETE"}"#),
        _ => Reply::bytes(served.clone()),
    }));

    let tmp = common::TempDir::new("msa-net-slow");
    let cache_dir = tmp.path().join(".mold-msa");
    let reg = registry(true, Some(&cache_dir));
    let g = graph(&reg, &double.endpoint());
    let items = cook(&reg, &g, Arc::new(MemoryCache::new()));

    assert_eq!(items.count(&id("msa"), ItemState::Cooked), 1);
    let seen = double.seen();
    assert_eq!(seen.len(), 4, "two refusals, one accepted, one download");
    assert!(
        seen[..3].iter().all(|s| s.path == "/ticket/msa"),
        "the submission is retried, never the download: {seen:#?}"
    );
    assert_eq!(msa_of(&items).depth, 3);
}

#[test]
fn a_server_that_never_stops_rate_limiting_gives_up_and_caches_nothing() {
    let double = Double::new(Arc::new(|_, _| Reply::json(r#"{"status":"RATELIMIT"}"#)));
    let tmp = common::TempDir::new("msa-net-limit");
    let cache_dir = tmp.path().join(".mold-msa");
    let reg = registry(true, Some(&cache_dir));
    let g = graph(&reg, &double.endpoint());
    let items = cook(&reg, &g, Arc::new(MemoryCache::new()));

    let e = failure(&items);
    assert!(e.contains("rate-limiting"), "{e}");
    assert!(e.contains("refused 3 submissions"), "{e}");
    assert!(e.contains("provider = \"a3m\""), "a way forward: {e}");
    assert_eq!(double.count(), 3, "the retry budget, and not one more");
    assert_eq!(cached_files(&cache_dir), Vec::<PathBuf>::new());
}

#[test]
fn http_429_is_rate_limiting_too() {
    let double = Double::new(Arc::new(|_, _| Reply::status(429, "slow down")));
    let tmp = common::TempDir::new("msa-net-429");
    let reg = registry(true, Some(&tmp.path().join(".mold-msa")));
    let g = graph(&reg, &double.endpoint());
    let e = failure(&cook(&reg, &g, Arc::new(MemoryCache::new())));
    assert!(e.contains("rate-limiting") && e.contains("HTTP 429"), "{e}");
    assert!(e.contains("slow down"), "the server's own words: {e}");
}

// ---- Service failures ---------------------------------------------------------------

#[test]
fn a_service_error_is_reported_in_the_services_own_words_and_caches_nothing() {
    let tmp = common::TempDir::new("msa-net-error");
    let cache_dir = tmp.path().join(".mold-msa");
    let reg = registry(true, Some(&cache_dir));

    for (script, want) in [
        (
            Arc::new(|_: &Seen, _: usize| Reply::json(r#"{"id":"T1","status":"ERROR"}"#)) as Script,
            "`ERROR`",
        ),
        (
            Arc::new(|_: &Seen, _: usize| Reply::json(r#"{"status":"MAINTENANCE"}"#)),
            "`MAINTENANCE`",
        ),
        (
            Arc::new(|_: &Seen, _: usize| Reply::status(503, "<html>down for now</html>")),
            "HTTP 503",
        ),
        (
            Arc::new(|_: &Seen, n: usize| match n {
                0 => Reply::json(r#"{"id":"T1","status":"COMPLETE"}"#),
                _ => Reply::status(500, "boom"),
            }),
            "HTTP 500",
        ),
    ] {
        let double = Double::new(script);
        let g = graph(&reg, &double.endpoint());
        let e = failure(&cook(&reg, &g, Arc::new(MemoryCache::new())));
        assert!(
            e.contains("MSA service failed") && e.contains(want),
            "{e:?} should mention {want:?}"
        );
        assert_eq!(cached_files(&cache_dir), Vec::<PathBuf>::new(), "{want}");
    }
}

#[test]
fn an_unreachable_endpoint_names_where_it_was_going() {
    // Establish the premise rather than inherit it: bind a port, learn its number,
    // then close it, so nothing is listening there and no other service can be.
    let addr = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        listener.local_addr().expect("its address")
    };
    let tmp = common::TempDir::new("msa-net-down");
    let reg = registry(true, Some(&tmp.path().join(".mold-msa")));
    let g = graph(&reg, &format!("http://{addr}"));
    let e = failure(&cook(&reg, &g, Arc::new(MemoryCache::new())));
    assert!(
        e.contains("cannot reach") && e.contains(&addr.to_string()),
        "{e}"
    );
}

// ---- Malformed answers --------------------------------------------------------------

#[test]
fn a_malformed_answer_is_reported_not_guessed_at_and_caches_nothing() {
    let tmp = common::TempDir::new("msa-net-bad");
    let cache_dir = tmp.path().join(".mold-msa");
    let reg = registry(true, Some(&cache_dir));
    let complete = r#"{"id":"T1","status":"COMPLETE"}"#;

    for (script, want) in [
        (
            Arc::new(|_: &Seen, _: usize| Reply::json("<html>a proxy, not the server</html>"))
                as Script,
            "did not answer JSON",
        ),
        (
            Arc::new(|_: &Seen, _: usize| Reply::json(r#"{"ticket":"T1"}"#)),
            "without a `status`",
        ),
        (
            Arc::new(move |_: &Seen, n: usize| match n {
                0 => Reply::json(complete),
                _ => Reply::bytes(vec![0x1f, 0x8b, 0x08, 0x00, 1, 2, 3]),
            }),
            "not valid gzip",
        ),
        (
            Arc::new(move |_: &Seen, n: usize| match n {
                0 => Reply::json(complete),
                _ => Reply::bytes(b"this is not an alignment".to_vec()),
            }),
            "a sequence before any `>` header",
        ),
        (
            Arc::new(move |_: &Seen, n: usize| match n {
                0 => Reply::json(complete),
                _ => Reply::bytes(Vec::new()),
            }),
            "returned no bytes",
        ),
    ] {
        let double = Double::new(script);
        let g = graph(&reg, &double.endpoint());
        let e = failure(&cook(&reg, &g, Arc::new(MemoryCache::new())));
        assert!(e.contains(want), "{e:?} should mention {want:?}");
        assert_eq!(cached_files(&cache_dir), Vec::<PathBuf>::new(), "{want}");
    }
}

/// An answer about another sequence is refused as loudly as a corrupt one: it is the
/// one failure a caller cannot see for themselves.
#[test]
fn an_alignment_of_another_sequence_is_refused() {
    let served = archive(">101\nMKVLAA\n>h\nMKVLA-\n");
    let double = Double::new(Arc::new(move |_, n| match n {
        0 => Reply::json(r#"{"id":"T1","status":"COMPLETE"}"#),
        _ => Reply::bytes(served.clone()),
    }));
    let tmp = common::TempDir::new("msa-net-other");
    let cache_dir = tmp.path().join(".mold-msa");
    let reg = registry(true, Some(&cache_dir));
    let g = graph(&reg, &double.endpoint());
    let e = failure(&cook(&reg, &g, Arc::new(MemoryCache::new())));
    assert!(e.contains("6 residues") && e.contains("297"), "{e}");
    assert_eq!(
        cached_files(&cache_dir),
        Vec::<PathBuf>::new(),
        "nothing wrong is cached"
    );
}

// ---- Consent ------------------------------------------------------------------------

/// Product owner, 2026-11-30: a headless run must **fail before sending anything**.
/// The double is the witness — it received nothing at all.
#[test]
fn without_permission_nothing_is_sent_at_all() {
    let double = Double::new(Arc::new(|seen, _| {
        panic!("a request was made without permission: {seen:?}")
    }));
    let tmp = common::TempDir::new("msa-net-denied");
    let cache_dir = tmp.path().join(".mold-msa");
    let reg = registry(false, Some(&cache_dir));
    let g = graph(&reg, &double.endpoint());
    let items = cook(&reg, &g, Arc::new(MemoryCache::new()));

    let e = failure(&items);
    assert_eq!(double.count(), 0, "not one byte left this machine");
    assert!(e.contains("nothing was sent"), "{e}");
    assert!(e.contains("--allow-network"), "how to allow it: {e}");
    assert!(e.contains("provider = \"a3m\""), "how to avoid it: {e}");
    assert!(
        e.contains(&double.endpoint()),
        "where it would have gone: {e}"
    );
    assert_eq!(cached_files(&cache_dir), Vec::<PathBuf>::new());

    // The receptor still loaded: refusing to query is not refusing to cook.
    assert_eq!(items.count(&id("receptor"), ItemState::Cooked), 1);
}

/// An alignment already cached beside the recipe needs no permission, because it needs
/// no request.
#[test]
fn a_cached_alignment_is_served_without_permission() {
    let served = archive(&fixture_a3m());
    let double = Double::new(Arc::new(move |_, n| match n {
        0 => Reply::json(r#"{"id":"T1","status":"COMPLETE"}"#),
        _ => Reply::bytes(served.clone()),
    }));
    let tmp = common::TempDir::new("msa-net-warm");
    let cache_dir = tmp.path().join(".mold-msa");
    let endpoint = double.endpoint();

    // Once, with permission, to fill the cache.
    let allowed = registry(true, Some(&cache_dir));
    let g = graph(&allowed, &endpoint);
    let warm = cook(&allowed, &g, Arc::new(MemoryCache::new()));
    assert_eq!(warm.count(&id("msa"), ItemState::Cooked), 1);
    assert_eq!(double.count(), 2);

    // Then without, and with nothing in the item cache: it is a hit, not a refusal.
    let denied = registry(false, Some(&cache_dir));
    let g = graph(&denied, &endpoint);
    let items = cook(&denied, &g, Arc::new(MemoryCache::new()));
    assert_eq!(items.count(&id("msa"), ItemState::Cooked), 1);
    assert_eq!(double.count(), 2, "no further request");
}

/// The `.a3m` cache is a directory a user can open and edit, so the query check runs
/// on the cheap path too: a hand-edited entry cannot slip a wrong alignment in.
#[test]
fn an_edited_cache_entry_is_checked_like_a_fresh_answer() {
    let served = archive(&fixture_a3m());
    let double = Double::new(Arc::new(move |_, n| match n {
        0 => Reply::json(r#"{"id":"T1","status":"COMPLETE"}"#),
        _ => Reply::bytes(served.clone()),
    }));
    let tmp = common::TempDir::new("msa-net-edited");
    let cache_dir = tmp.path().join(".mold-msa");
    let reg = registry(true, Some(&cache_dir));
    let g = graph(&reg, &double.endpoint());
    cook(&reg, &g, Arc::new(MemoryCache::new()));
    let files = cached_files(&cache_dir);
    assert_eq!(files.len(), 1, "{files:?}");

    std::fs::write(
        &files[0],
        ">someone else
MKVLAA
",
    )
    .expect("edit the cache entry");
    let requests = double.count();
    let e = failure(&cook(&reg, &g, Arc::new(MemoryCache::new())));
    assert!(e.contains("6 residues") && e.contains("297"), "{e}");
    assert_eq!(
        double.count(),
        requests,
        "it failed on the cache, not on a query"
    );
}

// ---- The provider is in the cache key -----------------------------------------------

/// A different provider, or the same provider against a different database, is a
/// different answer — so it must re-cook the MSA node and everything downstream.
#[test]
fn changing_the_provider_or_the_endpoint_re_cooks_the_node_and_co_fold() {
    let served = archive(&fixture_a3m());
    let double = Double::new(Arc::new(move |_, n| {
        if n % 2 == 0 {
            Reply::json(r#"{"id":"T1","status":"COMPLETE"}"#)
        } else {
            Reply::bytes(served.clone())
        }
    }));
    let tmp = common::TempDir::new("msa-net-key");
    let reg = registry(true, Some(&tmp.path().join(".mold-msa")));

    // The graph of the headline test, plus a co-fold reading the MSA.
    let mut g = graph(&reg, &double.endpoint());
    {
        let mut ed = Editor::from_graph(g.clone(), reg.clone()).expect("a valid graph");
        ed.add_node_with_id("ligands", kinds::LOAD_LIGANDS)
            .expect("load_ligands");
        ed.add_node_with_id("cofold", kinds::COFOLD)
            .expect("cofold");
        ed.set_param(
            &id("ligands"),
            "path",
            common::ligands_file(tmp.path()).to_str().expect("utf-8"),
        )
        .expect("a path");
        ed.set_param(&id("cofold"), "samples", 1i64)
            .expect("samples");
        ed.connect(
            OutputRef::new("ligands", "ligands"),
            &id("cofold"),
            "ligands",
        )
        .expect("ligands");
        ed.connect(
            OutputRef::new("receptor", "structure"),
            &id("cofold"),
            "receptor",
        )
        .expect("receptor");
        ed.connect(OutputRef::new("msa", "msa"), &id("cofold"), "msa")
            .expect("msa");
        g = ed.into_graph();
        g.executor = Some(mold_jobs::LOCAL.to_string());
        g.nodes.get_mut(&id("cofold")).expect("cofold").timeout = Some(120.0);
    }

    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new());
    let run = |g: &mold_graph::Graph, cache: Arc<dyn Cache>| -> mold_graph::ItemGraph {
        let executors = Executors::new(
            Profiles::builtin(),
            common::workers(),
            tmp.path().join("runs"),
        );
        executors
            .attach(Engine::new(reg.clone(), cache), g)
            .expect("the built-in `local` executor")
            .cook(g, &[])
            .expect("the cook runs")
    };
    let keys = |items: &mold_graph::ItemGraph, node: &str| -> Vec<String> {
        items
            .items(&id(node))
            .iter()
            .map(|it| it.key.to_string())
            .collect()
    };

    let before = run(&g, cache.clone());
    assert_eq!(
        before.count(&id("msa"), ItemState::Cooked),
        1,
        "{before:#?}"
    );
    assert_eq!(before.count(&id("cofold"), ItemState::Cooked), 2);
    let (msa_key, cofold_key, receptor_key) = (
        keys(&before, "msa"),
        keys(&before, "cofold"),
        keys(&before, "receptor"),
    );

    // Same provider, another database: a mirror at the same host, another path.
    let mut moved = g.clone();
    moved
        .nodes
        .get_mut(&id("msa"))
        .expect("msa")
        .params
        .0
        .insert(
            "endpoint".into(),
            format!("{}/mirror", double.endpoint()).into(),
        );
    let after = run(&moved, cache.clone());
    assert_ne!(
        keys(&after, "msa"),
        msa_key,
        "another endpoint, another key"
    );
    assert_ne!(keys(&after, "cofold"), cofold_key, "co-fold re-cooks");
    assert_eq!(
        keys(&after, "receptor"),
        receptor_key,
        "and nothing upstream"
    );
    assert_eq!(after.count(&id("msa"), ItemState::Cooked), 1);
    assert!(
        double.seen().iter().any(|s| s.path.starts_with("/mirror")),
        "the mirror was the one queried: {:#?}",
        double.seen()
    );

    // Another provider entirely: the local import, which sends nothing.
    let mut imported = g.clone();
    {
        let node = imported.nodes.get_mut(&id("msa")).expect("msa");
        node.params.0.insert("provider".into(), "a3m".into());
        node.params.0.insert(
            "path".into(),
            common::fixture("egfr/receptor.a3m")
                .to_str()
                .expect("utf-8")
                .into(),
        );
    }
    let requests = double.count();
    let local = run(&imported, cache);
    assert_ne!(
        keys(&local, "msa"),
        msa_key,
        "another provider, another key"
    );
    assert_ne!(keys(&local, "cofold"), cofold_key);
    assert_eq!(local.count(&id("msa"), ItemState::Cooked), 1);
    assert_eq!(msa_of(&local).provider, "a3m");
    assert_eq!(double.count(), requests, "the import asked no server");
}

/// The node is not reachable from a worker host: it implements `cook` and no command
/// path, so `prepare` returns `None` and the sequence cannot leave twice (ADR-0009 §2).
#[test]
fn the_msa_node_has_no_command_path() {
    use mold_graph::Processor;
    let node = MsaQuery::default();
    assert!(
        !node.network().allowed(),
        "a node built with no host decision refuses the network"
    );
    // `Processor::prepare`'s default is `Ok(None)`, and this node does not override it;
    // `crates/jobs/src/sched.rs` then cooks the item in this process. Asserting the
    // observable half of that (the executor's notice) is in `msa_a3m.rs`.
    let spec = node.spec();
    assert_eq!(spec.kind, kinds::MSA_QUERY);
}

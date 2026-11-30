//! The public **ColabFold MSA server** (MMseqs2 over HTTP), the one provider in this
//! build that sends anything off the machine.
//!
//! Three requests, strictly serial — one target, one MSA, never a fan-out
//! (`docs/architecture.md#msa`):
//!
//! 1. `POST <endpoint>/ticket/msa` with the query as a form body → a ticket
//!    `{"id": …, "status": …}`;
//! 2. `GET <endpoint>/ticket/<id>` until the status is `COMPLETE`, waiting the
//!    provider's [`Poll::interval`] between tries and polling the cancel token;
//! 3. `GET <endpoint>/result/download/<id>` → a gzipped tar whose `*.a3m` members are
//!    the alignment.
//!
//! The statuses are the server's own: `RATELIMIT` is retried (that is what "serial
//! and rate-limited" means in practice), `MAINTENANCE`, `ERROR` and `UNKNOWN` fail
//! with the service's word for it, and anything unparseable is
//! [`MsaError::Malformed`] rather than a panic or a silent empty alignment.
//!
//! **`endpoint` is a node parameter**, not a constant, which is what makes this
//! provider testable: `crates/nodes/tests/msa_network.rs` points it at a local
//! listener and the real server is never contacted. It is also how a mirror or a
//! self-hosted MMseqs2 with the same API is used — and because it is a parameter it
//! is in the node's cache key, so moving to another database re-cooks.
//!
//! The transport is `ureq`: blocking, no async runtime (ADR-0014).

use std::io::Read;
use std::time::{Duration, Instant};

use mold_graph::{CancelToken, ParamSpec, Params};

use super::{Msa, MsaError, MsaProvider, MsaRequest, parse_a3m};
use crate::msa::a3m::{A3mRecord, format_a3m};

/// The provider id a recipe names. Stable forever.
pub const ID: &str = "colabfold";

/// The public server. Overridable per node, so a mirror or a self-hosted MMseqs2 with
/// the same API needs no code.
pub const DEFAULT_ENDPOINT: &str = "https://api.colabfold.com";

/// The server's default search mode (UniRef + environmental), ColabFold's own default.
pub const DEFAULT_MODE: &str = "env";

/// How long a `.a3m` the server may return. Deep alignments are tens of megabytes,
/// well past `ureq`'s 10 MB default for a buffered body.
const MAX_ARCHIVE: u64 = 256 * 1024 * 1024;

/// A3M output wrapping, matching what hhsuite and ColabFold write.
const WRAP: usize = 0;

/// How long the provider waits, and how often.
///
/// Not node parameters: a timing knob must not change a result, and every node
/// parameter is in the cache key. A host (or a test) that wants different timing
/// registers the provider built with its own [`Poll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Poll {
    /// Between status polls, and between rate-limit retries.
    pub interval: Duration,
    /// Total budget for one query, submission included.
    pub max_wait: Duration,
    /// How many times a `RATELIMIT` answer to the submission is retried.
    pub rate_limit_retries: u32,
    /// Per-request network timeout.
    pub request_timeout: Duration,
}

impl Default for Poll {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(3),
            max_wait: Duration::from_secs(30 * 60),
            rate_limit_retries: 10,
            request_timeout: Duration::from_secs(120),
        }
    }
}

/// Queries a ColabFold-compatible MSA server.
#[derive(Debug, Clone, Default)]
pub struct ColabFoldServer {
    poll: Poll,
}

impl ColabFoldServer {
    pub fn new() -> Self {
        Self::default()
    }

    /// With different timing (a test, or a site that knows its own server).
    pub fn with_poll(poll: Poll) -> Self {
        Self { poll }
    }

    pub fn poll(&self) -> &Poll {
        &self.poll
    }

    fn agent(&self) -> ureq::Agent {
        ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                // Statuses carry meaning here (429 is "wait", 503 is "maintenance"),
                // so they are read, not turned into transport errors.
                .http_status_as_error(false)
                .timeout_global(Some(self.poll.request_timeout))
                .user_agent("mold/0.1 (+https://github.com/ivalduan/mold)")
                .build(),
        )
    }
}

impl MsaProvider for ColabFoldServer {
    fn id(&self) -> &str {
        ID
    }

    /// Always `Some`: this provider's whole job is to send the sequence somewhere,
    /// which is what the node's consent gate keys on.
    fn endpoint(&self, params: &Params) -> Option<String> {
        Some(endpoint(params))
    }

    fn params(&self) -> Vec<ParamSpec> {
        vec![
            ParamSpec::new("endpoint", DEFAULT_ENDPOINT).doc(
                "the MSA server to query: the public ColabFold server, a mirror, or a \
                 self-hosted MMseqs2 with the same API",
            ),
            ParamSpec::new("mode", DEFAULT_MODE)
                .doc("the server's search mode (`env` = UniRef + environmental)"),
        ]
    }

    fn fetch(&self, request: &MsaRequest<'_>) -> Result<Msa, MsaError> {
        let endpoint = endpoint(request.params);
        let mode = request
            .params
            .str("mode")
            .unwrap_or(DEFAULT_MODE)
            .to_string();
        let agent = self.agent();
        let deadline = Instant::now() + self.poll.max_wait;

        let mut ticket = self.submit(&agent, &endpoint, &mode, request, deadline)?;
        let mut polls = 0u64;
        while ticket.status != Status::Complete {
            match ticket.status {
                Status::Pending | Status::Running => {}
                Status::RateLimited => {
                    // A ticket that exists is not re-submitted; waiting is the fix.
                }
                Status::Error | Status::Maintenance | Status::Unknown(_) => {
                    return Err(MsaError::Service(format!(
                        "{endpoint} reports `{}` for ticket {}",
                        ticket.status, ticket.id
                    )));
                }
                Status::Complete => break,
            }
            if Instant::now() >= deadline {
                return Err(MsaError::Service(format!(
                    "{endpoint} was still `{}` for ticket {} after {:?} ({polls} polls)",
                    ticket.status, ticket.id, self.poll.max_wait
                )));
            }
            wait(request.cancel, self.poll.interval)?;
            polls += 1;
            let url = format!("{endpoint}/ticket/{}", ticket.id);
            ticket = self.ticket(&agent, &url, request)?;
        }

        let url = format!("{endpoint}/result/download/{}", ticket.id);
        let archive = self.bytes(&agent, &url, request)?;
        let a3m = alignment(&archive)?;
        Msa::parse(a3m, ID, endpoint, request.sequence)
    }
}

// ---- The three requests -------------------------------------------------------------

impl ColabFoldServer {
    /// `POST /ticket/msa`, retrying only while the server says `RATELIMIT`.
    fn submit(
        &self,
        agent: &ureq::Agent,
        endpoint: &str,
        mode: &str,
        request: &MsaRequest<'_>,
        deadline: Instant,
    ) -> Result<Ticket, MsaError> {
        let url = format!("{endpoint}/ticket/msa");
        let body = format!(
            "q={}&mode={}",
            form_encode(&fasta(request.sequence)),
            form_encode(mode)
        );
        for attempt in 0..=self.poll.rate_limit_retries {
            request.cancel.check()?;
            let (status, text) = send(
                agent
                    .post(&url)
                    .content_type("application/x-www-form-urlencoded")
                    .send(body.as_str()),
                endpoint,
            )?;
            http_ok(status, &text, endpoint, &url)?;
            let ticket = Ticket::parse(&text, &url)?;
            if ticket.status != Status::RateLimited {
                return Ok(ticket);
            }
            if attempt == self.poll.rate_limit_retries || Instant::now() >= deadline {
                return Err(MsaError::RateLimited(format!(
                    "{endpoint} refused {} submissions in a row; try again later, or \
                     import an alignment with `provider = \"{}\"`",
                    attempt + 1,
                    super::a3m::ID,
                )));
            }
            wait(request.cancel, self.poll.interval)?;
        }
        unreachable!("the loop returns on its last attempt")
    }

    /// `GET /ticket/<id>`.
    fn ticket(
        &self,
        agent: &ureq::Agent,
        url: &str,
        request: &MsaRequest<'_>,
    ) -> Result<Ticket, MsaError> {
        request.cancel.check()?;
        let endpoint = url;
        let (status, text) = send(agent.get(url).call(), endpoint)?;
        http_ok(status, &text, endpoint, url)?;
        Ticket::parse(&text, url)
    }

    /// `GET /result/download/<id>`: the archive, as bytes.
    fn bytes(
        &self,
        agent: &ureq::Agent,
        url: &str,
        request: &MsaRequest<'_>,
    ) -> Result<Vec<u8>, MsaError> {
        request.cancel.check()?;
        let mut response = agent
            .get(url)
            .call()
            .map_err(|e| MsaError::Service(format!("cannot reach {url}: {e}")))?;
        let status = response.status().as_u16();
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_ARCHIVE)
            .read_to_vec()
            .map_err(|e| MsaError::Service(format!("{url}: {e}")))?;
        if !(200..300).contains(&status) {
            return Err(MsaError::Service(format!(
                "{url} answered HTTP {status}: {}",
                snippet(&String::from_utf8_lossy(&bytes))
            )));
        }
        if bytes.is_empty() {
            return Err(MsaError::Malformed(format!("{url} returned no bytes")));
        }
        Ok(bytes)
    }
}

/// Read a response's status and body, mapping a transport failure to a message that
/// names where it was going.
fn send(
    result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    endpoint: &str,
) -> Result<(u16, String), MsaError> {
    let mut response =
        result.map_err(|e| MsaError::Service(format!("cannot reach {endpoint}: {e}")))?;
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|e| MsaError::Service(format!("{endpoint}: {e}")))?;
    Ok((status, text))
}

/// A non-2xx answer, told apart so the message is actionable: 429 is the one worth
/// retrying later, 5xx is the service's problem, anything else is ours.
fn http_ok(status: u16, body: &str, endpoint: &str, url: &str) -> Result<(), MsaError> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let what = format!("{url} answered HTTP {status}: {}", snippet(body));
    Err(if status == 429 {
        MsaError::RateLimited(format!(
            "{what}; try again later, or import an alignment with `provider = \"{}\"`",
            super::a3m::ID
        ))
    } else {
        let _ = endpoint;
        MsaError::Service(what)
    })
}

fn snippet(body: &str) -> String {
    let one_line: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.is_empty() {
        return "(no body)".into();
    }
    match one_line.char_indices().nth(200) {
        Some((at, _)) => format!("{}…", &one_line[..at]),
        None => one_line,
    }
}

// ---- The ticket ---------------------------------------------------------------------

/// The server's job states, as it spells them.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    Pending,
    Running,
    Complete,
    Error,
    RateLimited,
    Maintenance,
    Unknown(String),
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => f.write_str("PENDING"),
            Self::Running => f.write_str("RUNNING"),
            Self::Complete => f.write_str("COMPLETE"),
            Self::Error => f.write_str("ERROR"),
            Self::RateLimited => f.write_str("RATELIMIT"),
            Self::Maintenance => f.write_str("MAINTENANCE"),
            Self::Unknown(s) => write!(f, "{s}"),
        }
    }
}

impl From<&str> for Status {
    fn from(s: &str) -> Self {
        match s.trim().to_ascii_uppercase().as_str() {
            "PENDING" => Self::Pending,
            "RUNNING" => Self::Running,
            "COMPLETE" => Self::Complete,
            "ERROR" => Self::Error,
            "RATELIMIT" => Self::RateLimited,
            "MAINTENANCE" => Self::Maintenance,
            other => Self::Unknown(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Ticket {
    id: String,
    status: Status,
}

impl Ticket {
    /// `{"id": "…", "status": "…"}`. A body that is not that is malformed, with the
    /// text quoted: a proxy's HTML error page is the usual cause and the usual
    /// surprise.
    fn parse(text: &str, url: &str) -> Result<Self, MsaError> {
        let value: serde_json::Value = serde_json::from_str(text).map_err(|e| {
            MsaError::Malformed(format!(
                "{url} did not answer JSON ({e}): {}",
                snippet(text)
            ))
        })?;
        let status = value
            .get("status")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                MsaError::Malformed(format!(
                    "{url} answered JSON without a `status` string: {}",
                    snippet(text)
                ))
            })?;
        let status = Status::from(status);
        // Only a rate-limited or maintenance answer is allowed to carry no id.
        let id = value
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if id.is_empty() && !matches!(status, Status::RateLimited | Status::Maintenance) {
            return Err(MsaError::Malformed(format!(
                "{url} answered `{status}` without a ticket id: {}",
                snippet(text)
            )));
        }
        Ok(Self { id, status })
    }
}

// ---- Request and response bodies ----------------------------------------------------

/// The node's `Sequence` as the server wants it: one FASTA record, chains separated by
/// `:` (the MSA world's separator; `nodes` joins them with `/`).
fn fasta(sequence: &str) -> String {
    format!(
        ">101\n{}\n",
        super::canonical_sequence(sequence).replace('/', ":")
    )
}

/// `application/x-www-form-urlencoded`, written out rather than pulled in: the only
/// characters a sequence and a mode can hold are letters, digits, `>`, `:`, `_`, `-`
/// and newlines.
fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// The alignment inside the server's answer.
///
/// Tolerant by design, because "a ColabFold-compatible endpoint" covers more than one
/// shape: a gzipped tar of `*.a3m` members (the public server), a bare gzipped `.a3m`,
/// or plain A3M text (a small self-hosted service). Several `.a3m` members are
/// concatenated in name order with each later member's own query record dropped, so
/// the result still begins with exactly one query row.
fn alignment(bytes: &[u8]) -> Result<String, MsaError> {
    let plain = if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        flate2::read::MultiGzDecoder::new(bytes)
            .take(MAX_ARCHIVE)
            .read_to_end(&mut out)
            .map_err(|e| MsaError::Malformed(format!("the answer is not valid gzip: {e}")))?;
        out
    } else {
        bytes.to_vec()
    };

    let members = tar_members(&plain);
    if members.is_empty() {
        let text = String::from_utf8(plain)
            .map_err(|e| MsaError::Malformed(format!("the answer is not UTF-8 text: {e}")))?;
        return Ok(text);
    }
    let mut a3m: Vec<(String, &[u8])> = members
        .into_iter()
        .filter(|(name, _)| name.to_ascii_lowercase().ends_with(".a3m"))
        .collect();
    if a3m.is_empty() {
        return Err(MsaError::Malformed(
            "the archive holds no `.a3m` member".into(),
        ));
    }
    a3m.sort_by(|a, b| a.0.cmp(&b.0));

    let mut records: Vec<A3mRecord> = Vec::new();
    let mut query = None;
    for (name, data) in a3m {
        let text = std::str::from_utf8(data)
            .map_err(|e| MsaError::Malformed(format!("{name} is not UTF-8 text: {e}")))?;
        let mut parsed = parse_a3m(text)
            .map_err(|e| MsaError::Malformed(format!("{name}: {}", strip(e))))?
            .into_iter();
        match &query {
            None => {
                let first = parsed.next().expect("parse_a3m rejects an empty file");
                query = Some(super::ungapped(&first.sequence));
                records.push(first);
            }
            Some(q) => {
                // Every member repeats the query as its first record; keep one.
                let first = parsed.next().expect("parse_a3m rejects an empty file");
                if super::ungapped(&first.sequence) != *q {
                    records.push(first);
                }
            }
        }
        records.extend(parsed);
    }
    Ok(format_a3m(&records, WRAP))
}

fn strip(e: MsaError) -> String {
    match e {
        MsaError::Malformed(m) => m,
        other => other.to_string(),
    }
}

/// The regular-file members of a tar archive, as `(name, contents)`.
///
/// 40 lines instead of a dependency: the only tar this reads is one MMseqs2 wrote, and
/// the `tar` crate would bring filetime and xattr along for file-system features
/// nothing here uses. Anything that does not parse yields no members, which the caller
/// reads as "this was not a tar".
fn tar_members(bytes: &[u8]) -> Vec<(String, &[u8])> {
    const BLOCK: usize = 512;
    let mut out = Vec::new();
    let mut at = 0;
    while at + BLOCK <= bytes.len() {
        let header = &bytes[at..at + BLOCK];
        if header.iter().all(|b| *b == 0) {
            break; // the end-of-archive marker
        }
        if &header[257..262] != b"ustar" {
            return Vec::new(); // not a tar at all
        }
        let Some(size) = octal(&header[124..136]) else {
            return out;
        };
        let size = size as usize;
        let data = at + BLOCK;
        let end = match data.checked_add(size) {
            Some(end) if end <= bytes.len() => end,
            _ => return out,
        };
        // '0' and NUL are a regular file; a directory, link or PAX header is skipped.
        if matches!(header[156], b'0' | 0) {
            let name = cstr(&header[0..100]);
            let prefix = cstr(&header[345..500]);
            let name = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if !name.is_empty() {
                out.push((name, &bytes[data..end]));
            }
        }
        at = data + size.next_multiple_of(BLOCK);
    }
    out
}

/// A NUL-padded octal field.
fn octal(field: &[u8]) -> Option<u64> {
    let text: String = field
        .iter()
        .take_while(|b| **b != 0 && **b != b' ')
        .map(|b| *b as char)
        .collect();
    u64::from_str_radix(text.trim(), 8).ok()
}

/// A NUL-padded name field.
fn cstr(field: &[u8]) -> String {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).trim().to_string()
}

fn endpoint(params: &Params) -> String {
    params
        .str("endpoint")
        .unwrap_or(DEFAULT_ENDPOINT)
        .trim()
        .trim_end_matches('/')
        .to_string()
}

/// Wait, in slices, so a cancelled cook stops promptly. A zero interval never sleeps,
/// which is what the tests use: a test must wait on a condition, never on a clock.
fn wait(cancel: &CancelToken, how_long: Duration) -> Result<(), MsaError> {
    const SLICE: Duration = Duration::from_millis(50);
    let until = Instant::now() + how_long;
    loop {
        cancel.check()?;
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(SLICE));
    }
}

trait Check {
    fn check(&self) -> Result<(), MsaError>;
}

impl Check for CancelToken {
    fn check(&self) -> Result<(), MsaError> {
        if self.is_cancelled() {
            return Err(MsaError::Cancelled);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> Params {
        let mut p = Params::new();
        for (k, v) in pairs {
            p.0.insert((*k).into(), (*v).into());
        }
        p
    }

    /// A tar of `(name, contents)`, to read back.
    fn tar(members: &[(&str, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, body) in members {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            let size = format!("{:011o}\0", body.len());
            header[124..124 + size.len()].copy_from_slice(size.as_bytes());
            header[156] = b'0';
            header[257..262].copy_from_slice(b"ustar");
            header[263..265].copy_from_slice(b"00");
            let checksum: u32 = header.iter().map(|b| *b as u32).sum::<u32>() + 8 * 32;
            let chk = format!("{checksum:06o}\0 ");
            header[148..148 + chk.len()].copy_from_slice(chk.as_bytes());
            out.extend_from_slice(&header);
            out.extend_from_slice(body.as_bytes());
            out.resize(out.len().next_multiple_of(512), 0);
        }
        out.extend_from_slice(&[0u8; 1024]);
        out
    }

    #[test]
    fn the_endpoint_is_a_parameter_and_is_always_announced() {
        let p = ColabFoldServer::new();
        assert_eq!(
            p.endpoint(&Params::new()).as_deref(),
            Some(DEFAULT_ENDPOINT)
        );
        assert_eq!(
            p.endpoint(&params(&[("endpoint", "http://msa.lab/ ")]))
                .as_deref(),
            Some("http://msa.lab"),
            "trailing slash and spaces trimmed"
        );
        // A different database must re-cook, so the endpoint is in the fingerprint.
        assert_ne!(
            p.fingerprint(&Params::new()),
            p.fingerprint(&params(&[("endpoint", "http://msa.lab")]))
        );
    }

    #[test]
    fn the_query_goes_out_as_one_fasta_record_with_colon_separated_chains() {
        assert_eq!(fasta("mkv/gga"), ">101\nMKV:GGA\n");
        assert_eq!(form_encode(">101\nMK:V\n"), "%3E101%0AMK%3AV%0A");
    }

    #[test]
    fn a_ticket_is_read_or_refused_with_the_body_quoted() {
        assert_eq!(
            Ticket::parse(r#"{"id":"abc","status":"RUNNING"}"#, "u").expect("a ticket"),
            Ticket {
                id: "abc".into(),
                status: Status::Running
            }
        );
        // Rate-limited and maintenance answers carry no id, and that is legal.
        assert_eq!(
            Ticket::parse(r#"{"status":"RATELIMIT"}"#, "u")
                .expect("rate limited")
                .status,
            Status::RateLimited
        );
        for (body, want) in [
            ("<html>502 Bad Gateway</html>", "did not answer JSON"),
            ("{}", "without a `status`"),
            (r#"{"status":"RUNNING"}"#, "without a ticket id"),
            (r#"{"id":"a","status":7}"#, "without a `status`"),
        ] {
            let m = Ticket::parse(body, "u").expect_err(body).to_string();
            assert!(m.contains(want), "{m:?} should mention {want:?}");
        }
        // An unknown status is reported as the server spelled it, never guessed at.
        assert_eq!(
            Ticket::parse(r#"{"id":"a","status":"WAT"}"#, "u")
                .expect("parsed")
                .status
                .to_string(),
            "WAT"
        );
    }

    #[test]
    fn an_http_failure_separates_rate_limiting_from_everything_else() {
        assert!(http_ok(200, "", "e", "u").is_ok());
        assert!(matches!(
            http_ok(429, "slow down", "e", "u"),
            Err(MsaError::RateLimited(_))
        ));
        let m = http_ok(503, "<html>down</html>", "e", "u")
            .expect_err("5xx")
            .to_string();
        assert!(m.contains("HTTP 503") && m.contains("down"), "{m}");
        assert!(
            http_ok(404, "", "e", "u")
                .expect_err("404")
                .to_string()
                .contains("(no body)")
        );
    }

    #[test]
    fn plain_text_a_bare_gzip_and_a_tar_of_members_all_read() {
        let one = ">101\nMKVL\n>h1\nMK-L\n";
        assert_eq!(alignment(one.as_bytes()).expect("plain text"), one);

        let gz = {
            use std::io::Write;
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(one.as_bytes()).expect("gzip");
            e.finish().expect("gzip")
        };
        assert_eq!(alignment(&gz).expect("a bare gzip"), one);

        // Two members, each repeating the query: the query survives exactly once.
        let archive = tar(&[
            ("uniref.a3m", ">101\nMKVL\n>u1\nMK-L\n"),
            ("bfd.a3m", ">101\nMKVL\n>b1\nMKVV\n"),
            ("notes.txt", "ignored"),
        ]);
        let merged = alignment(&archive).expect("a tar");
        assert_eq!(
            merged, ">101\nMKVL\n>b1\nMKVV\n>u1\nMK-L\n",
            "members in name order, one query row"
        );
    }

    #[test]
    fn a_damaged_answer_is_a_message_not_a_panic() {
        for (bytes, want) in [
            (vec![0x1f, 0x8b, 0, 1, 2, 3], "not valid gzip"),
            (b"\xff\xfe not text".to_vec(), "not UTF-8"),
            (
                tar(&[("notes.txt", "no alignment here")]),
                "no `.a3m` member",
            ),
            (tar(&[("x.a3m", "not an alignment")]), "x.a3m"),
        ] {
            let m = alignment(&bytes)
                .expect_err(&format!("{want} must fail"))
                .to_string();
            assert!(m.contains(want), "{m:?} should mention {want:?}");
        }
        // A truncated tar yields what it could read, never a panic.
        let archive = tar(&[("uniref.a3m", ">101\nMKVL\n")]);
        for n in 0..archive.len() {
            let _ = alignment(&archive[..n]);
        }
    }

    #[test]
    fn waiting_stops_as_soon_as_the_cook_is_cancelled() {
        let cancel = CancelToken::new();
        assert!(wait(&cancel, Duration::ZERO).is_ok(), "zero never sleeps");
        cancel.cancel();
        assert_eq!(
            wait(&cancel, Duration::from_secs(600)),
            Err(MsaError::Cancelled),
            "a cancelled token returns at once"
        );
    }
}

//! The client: list, head, ranged reads, whole-object downloads and uploads, each signed, timed,
//! counted and (when idempotent) retried.

use sha2::Digest;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};

use crate::counters::{Counters, OpKind, Record};
use crate::http::{Body, HttpError, Limits, Pool, Response, Target};
use crate::profile::{AddressingStyle, Profile};
use crate::sigv4::{self, EMPTY_SHA256};
use crate::{Error, xml};

/// Timeouts, retries and pool size.
#[derive(Clone, Debug)]
pub struct Config {
    /// Longest wait for the name lookup and TCP connection together.
    pub connect_timeout: Duration,
    /// Longest wait for the next bytes once connected (also bounds the TLS handshake).
    pub idle_timeout: Duration,
    /// Extra tries for an idempotent request after a 5xx, a 429 or a broken connection.
    pub retries: u32,
    /// The first wait before a retry; each later one doubles it.
    pub backoff: Duration,
    /// Idle connections kept per host (0: no keep-alive).
    pub max_idle_per_host: usize,
    /// How long an idle connection is kept (servers close them after a while: S3 after about 20 s).
    pub pool_idle_time: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            connect_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(30),
            retries: 3,
            backoff: Duration::from_millis(200),
            max_idle_per_host: 8,
            pool_idle_time: Duration::from_secs(15),
        }
    }
}

/// One object in a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectSummary {
    /// The key, without the profile's prefix.
    pub key: String,
    pub size: u64,
    /// Without quotes. An MD5 hex for a simple upload on S3; other forms elsewhere (multipart: `-N`).
    pub etag: String,
    pub last_modified: Option<DateTime<Utc>>,
}

/// One page of a listing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListPage {
    pub objects: Vec<ObjectSummary>,
    /// With a delimiter: the "folders" (without the profile's prefix), each ending in the delimiter.
    pub common_prefixes: Vec<String>,
    /// Pass to the next [`Client::list`] call; `None` on the last page.
    pub next_token: Option<String>,
    /// Keys (objects and folders) of this page left out because no request could name them safely ([`valid_key`]):
    /// a `.` or `..` segment, or a control character. Logged once per page.
    pub skipped_keys: usize,
}

/// Whether `key` can be named in a request as it is: not empty, no control character, and no `.` or `..` segment
/// (an HTTP stack normalises those away, so the request would name another object, or none). A key that isn't is
/// refused before any request ([`Error::Config`]) and left out of listings ([`ListPage::skipped_keys`]).
pub fn valid_key(key: &str) -> bool {
    !key.is_empty() && !key.chars().any(char::is_control) && !key.split('/').any(|seg| seg == "." || seg == "..")
}

/// Whether `host` is this computer: exactly `localhost`, a `127.0.0.0/8` address or `::1`, written as such (no other
/// name, which could resolve anywhere). The only hosts a plain `http://` endpoint may name.
fn is_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let ip = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(v6) => v6.parse::<std::net::Ipv6Addr>().map(std::net::IpAddr::V6),
        // (a URL parser may hand an IPv6 host over without its brackets)
        None => host.parse::<std::net::IpAddr>(),
    };
    ip.is_ok_and(|ip| ip.is_loopback())
}

/// Whether `name` is a bucket name a request can carry in its host or path as it is: 3 to 63 of lower-case letters,
/// digits, `-` and `.`, in labels separated by single dots that start and end with a letter or digit, and not an IPv4
/// address (the S3 rules, which R2 and B2 keep too).
pub fn valid_bucket_name(name: &str) -> bool {
    (3..=63).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        && name.split('.').all(|label| {
            let b = label.as_bytes();
            matches!((b.first(), b.last()), (Some(f), Some(l)) if f.is_ascii_alphanumeric() && l.is_ascii_alphanumeric())
        })
        && name.parse::<std::net::Ipv4Addr>().is_err()
}

/// What `HEAD` says about an object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectMeta {
    pub size: u64,
    /// Without quotes.
    pub etag: String,
    pub last_modified: Option<DateTime<Utc>>,
    pub content_type: Option<String>,
    /// User metadata (`x-amz-meta-*`), names lower-case and without the prefix.
    pub metadata: Vec<(String, String)>,
    /// The service's own SHA-256 of the whole object, in lower-case hex (`x-amz-checksum-sha256`, never a multipart
    /// upload's composite checksum): only where it was asked for ([`crate::Capabilities::checksum_mode`]) and the
    /// object has one. See [`crate::content_sha256`].
    pub checksum_sha256: Option<String>,
    /// The SHA-256 (lower-case hex) of the bytes a download just wrote, hashed as they came
    /// ([`GetOptions::sha256`]); `None` from `HEAD`.
    pub body_sha256: Option<String>,
}

/// How [`Client::put_file_with`] uploads.
#[derive(Clone, Copy)]
pub struct PutOptions<'a> {
    pub content_type: &'a str,
    /// `x-amz-meta-<name>` values (see [`Client::put_file`]).
    pub metadata: &'a [(String, String)],
    /// Refuse to replace an existing object (`If-None-Match: *`; only where
    /// [`crate::Capabilities::conditional_put`]).
    pub if_none_match: bool,
    /// Also send the body's SHA-256 as `x-amz-checksum-sha256` (only where
    /// [`crate::Capabilities::checksum_sha256_put`]): the service refuses a body that differs and keeps the checksum
    /// with the object, where a later `HEAD` reads it.
    pub checksum_sha256: bool,
    /// The file's SHA-256 (lower-case hex) when the caller already has it: the file is then not read again to hash
    /// it. It is what the request is signed with (`x-amz-content-sha256`) and what `checksum_sha256` sends, so a file
    /// that no longer holds those bytes is refused by the service (HTTP 400 `XAmzContentSHA256Mismatch` or
    /// `BadDigest`) and nothing is stored. `None`: the file is hashed here first.
    pub payload_sha256: Option<&'a str>,
    /// Told the body bytes sent so far and the file's length as the upload goes (from 0 again
    /// when a failed try is retried).
    pub progress: Option<&'a (dyn Fn(u64, u64) + Sync)>,
    /// Raised: the upload stops with [`Error::Cancelled`].
    pub cancel: Option<&'a AtomicBool>,
}

/// What a `PUT` returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PutResult {
    pub etag: Option<String>,
    /// The SHA-256 (lower-case hex) the service says it checked the body against and keeps with the object: the
    /// answer's `x-amz-checksum-sha256`, when the upload carried one ([`PutOptions::checksum_sha256`]) and the service
    /// repeats it.
    pub checksum_sha256: Option<String>,
}

/// Largest XML body read (a list page of 1000 long keys is well under 1 MiB).
const MAX_XML: usize = 16 * 1024 * 1024;
/// Largest error body read for its code.
const MAX_ERROR_BODY: usize = 64 * 1024;
/// Most pages [`Client::list_all`] follows.
const MAX_PAGES: usize = 100_000;

/// One request to sign and send.
struct Call<'a> {
    method: &'a str,
    key: Option<&'a str>,
    query: &'a [(String, String)],
    headers: Vec<(String, String)>,
    body: &'a Body<'a>,
    payload_hash: &'a str,
}

impl<'a> Call<'a> {
    fn new(method: &'a str, key: Option<&'a str>) -> Call<'a> {
        Call { method, key, query: &[], headers: Vec::new(), body: &Body::Empty, payload_hash: EMPTY_SHA256 }
    }
}

/// Per-operation accounting, recorded once when the operation ends.
#[derive(Default)]
struct Tally {
    requests: u64,
    retries: u64,
    down: u64,
    up: u64,
}

/// Conditions of a whole-object download ([`Client::get_to_file_with`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct GetOptions<'a> {
    /// Only this object version (its ETag): `If-Match`.
    pub if_match: Option<&'a str>,
    /// At most this many bytes: a larger object is refused before or while it is read.
    pub max_bytes: Option<u64>,
    /// Hash the bytes as they are written ([`ObjectMeta::body_sha256`]): no second read of the file.
    pub sha256: bool,
}

/// A client for one bucket. Cheap to share by reference between threads (`Sync`); connections are
/// pooled per host.
pub struct Client {
    profile: Profile,
    endpoint: Target,
    config: Config,
    pool: Pool,
    counters: Arc<Counters>,
    never: AtomicBool,
}

fn http_error(e: HttpError) -> Error {
    match e {
        HttpError::Connect(m) => Error::Offline(m),
        HttpError::Stalled => Error::Offline("the server stopped answering".into()),
        HttpError::Cancelled => Error::Cancelled,
        HttpError::Tls(m) => Error::Protocol(format!("TLS: {m}")),
        HttpError::Closed(m) => Error::Connection(m),
        HttpError::Protocol(m) => Error::Protocol(m),
        HttpError::File(m) => Error::Io(m),
        HttpError::Changed(m) => Error::Damaged(m),
    }
}

/// `bytes <first>-<last>/<total or *>`.
fn content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = v.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    let num = |s: &str| if !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()) { s.parse::<u64>().ok() } else { None };
    let (a, b) = (num(a)?, num(b)?);
    let total = if total == "*" { None } else { Some(num(total)?) };
    (a <= b && total.is_none_or(|t| b < t)).then_some((a, b, total))
}

/// Check that a range answer is the range asked for: `[offset, offset + len)`, cut short only where
/// the object ends. `status` 200 is accepted only when the whole object lies inside the range.
/// Returns the number of body bytes to expect.
pub(crate) fn expected_range_len(
    status: u16,
    content_range_header: Option<&str>,
    content_length: Option<u64>,
    offset: u64,
    len: u64,
) -> Result<u64, Error> {
    let last = offset.saturating_add(len) - 1;
    match status {
        206 => {
            let header = content_range_header.ok_or_else(|| Error::Protocol("a partial response without Content-Range".into()))?;
            let (a, b, total) = content_range(header).ok_or_else(|| Error::Protocol(format!("bad Content-Range `{header}`")))?;
            if a != offset || b > last {
                return Err(Error::Protocol(format!("asked for bytes {offset}-{last}, got {header}")));
            }
            if b < last && total.is_none_or(|t| b + 1 != t) {
                return Err(Error::Protocol(format!("asked for bytes {offset}-{last}, got {header} (short, not at the end)")));
            }
            let n = b - a + 1;
            if content_length.is_some_and(|c| c != n) {
                return Err(Error::Protocol(format!("Content-Range {header} disagrees with Content-Length {content_length:?}")));
            }
            Ok(n)
        }
        200 => match content_length {
            Some(n) if offset == 0 && n <= len => Ok(n),
            _ => Err(Error::Protocol(format!("asked for bytes {offset}-{last}, got the whole object ({content_length:?} bytes)"))),
        },
        s => Err(Error::Protocol(format!("unexpected HTTP {s} for a range"))),
    }
}

fn path_with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Where requests for `profile` connect, or why a client can't be made for it: the endpoint is a scheme, host and
/// port only, the bucket name can be carried in a request, and plain `http://` is path-style and to this computer only.
fn target(profile: &Profile) -> Result<Target, Error> {
    let url = profile.endpoint_url()?;
    let parsed = craft_http_url::Url::parse(&url).map_err(|e| Error::Config(format!("endpoint: {}", e.0)))?;
    if parsed.path != "/" {
        return Err(Error::Config("the endpoint must be a scheme, host and port only (no path)".into()));
    }
    if !valid_bucket_name(&profile.bucket) {
        return Err(Error::Config(
            "the bucket name must be 3 to 63 lower-case letters, digits, `-` and `.` (labels between dots start and end with a letter or digit; not an IP address)".into(),
        ));
    }
    if !parsed.tls && profile.addressing == AddressingStyle::VirtualHosted {
        return Err(Error::Config("plain http:// needs path-style addressing (`addressing = path`)".into()));
    }
    let mut endpoint = Target { tls: parsed.tls, host: parsed.host, port: parsed.port };
    if profile.addressing == AddressingStyle::VirtualHosted {
        endpoint.host = format!("{}.{}", profile.bucket, endpoint.host);
    }
    // (on the host actually connected to)
    if !endpoint.tls && !is_loopback(&endpoint.host) {
        return Err(Error::Config("the endpoint must be https:// (plain http:// only for a server on this computer)".into()));
    }
    Ok(endpoint)
}

/// Whether a [`Client`] can be made for `profile` (its endpoint, bucket name and addressing; see
/// [`Client::with_config`]), without making one: no request, for a form that checks what was typed.
pub fn check_profile(profile: &Profile) -> Result<(), Error> {
    target(profile).map(|_| ())
}

impl Client {
    pub fn new(profile: Profile) -> Result<Client, Error> {
        Client::with_config(profile, Config::default(), Arc::new(Counters::new()))
    }

    /// A client with its own settings, recording into `counters` (which may be shared).
    pub fn with_config(profile: Profile, config: Config, counters: Arc<Counters>) -> Result<Client, Error> {
        let endpoint = target(&profile)?;
        let pool = Pool::new(config.max_idle_per_host, config.pool_idle_time);
        Ok(Client { profile, endpoint, config, pool, counters, never: AtomicBool::new(false) })
    }

    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    pub fn counters(&self) -> &Arc<Counters> {
        &self.counters
    }

    fn full_key(&self, key: &str) -> String {
        format!("{}{key}", self.profile.prefix.as_deref().unwrap_or(""))
    }

    fn strip_prefix(&self, key: String) -> String {
        match self.profile.prefix.as_deref() {
            Some(p) => key.strip_prefix(p).map(str::to_string).unwrap_or(key),
            None => key,
        }
    }

    /// The encoded path for an object (or the bucket, for `None`).
    fn path(&self, key: Option<&str>) -> String {
        let key = key.map(|k| sigv4::uri_encode(&self.full_key(k), true));
        match (self.profile.addressing, key) {
            (AddressingStyle::VirtualHosted, Some(k)) => format!("/{k}"),
            (AddressingStyle::VirtualHosted, None) => "/".into(),
            (AddressingStyle::Path, Some(k)) => format!("/{}/{k}", sigv4::uri_encode(&self.profile.bucket, false)),
            (AddressingStyle::Path, None) => format!("/{}", sigv4::uri_encode(&self.profile.bucket, false)),
        }
    }

    /// Whether reads ask for the object's checksums ([`crate::Capabilities::checksum_mode`]).
    fn asks_checksums(&self) -> bool {
        self.profile.provider.capabilities().checksum_mode
    }

    /// The header that asks a `HEAD` or `GET` for the object's checksums, where the provider takes it.
    fn checksum_mode(&self) -> Vec<(String, String)> {
        if self.asks_checksums() { vec![(crate::CHECKSUM_MODE.into(), crate::CHECKSUM_MODE_ENABLED.into())] } else { Vec::new() }
    }

    fn limits<'a>(&self, cancel: &'a AtomicBool) -> Limits<'a> {
        Limits { connect: self.config.connect_timeout, idle: self.config.idle_timeout, cancel }
    }

    /// Send one signed request and read its status and headers.
    fn send(&self, tally: &mut Tally, call: Call, cancel: &AtomicBool) -> Result<Response, Error> {
        let Call { method, key, query, mut headers, body, payload_hash } = call;
        if let Some(k) = key
            && !valid_key(&self.full_key(k))
        {
            return Err(Error::Config("the object key has a `.` or `..` segment or a control character: no request can name it".into()));
        }
        let path = self.path(key);
        let amz_date = sigv4::amz_date(SystemTime::now());
        headers.push(("x-amz-date".into(), amz_date.clone()));
        headers.push(("x-amz-content-sha256".into(), payload_hash.into()));
        let mut signed = headers.clone();
        signed.push(("host".into(), self.endpoint.host_header()));
        let req = sigv4::Request { method, path: &path, query, headers: &signed, payload_hash };
        let scope = sigv4::Scope { region: &self.profile.region, service: "s3", amz_date: &amz_date };
        headers
            .push(("Authorization".into(), sigv4::authorization(&req, &scope, &self.profile.credentials.key_id, &self.profile.credentials.secret)));
        let q = sigv4::canonical_query(query);
        let target = if q.is_empty() { path } else { format!("{path}?{q}") };
        log::debug!("{method} {}{}", self.profile.display(), key.unwrap_or(""));
        tally.requests += 1;
        let mut sent = 0;
        let req = crate::http::Request { method, path: &target, headers: &headers, body };
        let r = self.pool.send(&self.endpoint, &req, &self.limits(cancel), &mut sent);
        tally.up += sent;
        r.map_err(http_error)
    }

    /// Turn a non-2xx response into an error (reading its XML body for the code).
    fn fail(&self, mut r: Response, key: Option<&str>, tally: &mut Tally) -> Error {
        let limits = self.limits(&self.never);
        let body = r.read_to_end(MAX_ERROR_BODY, &limits).unwrap_or_default();
        tally.down += r.body_read;
        let status = r.status;
        self.pool.release(r);
        let (code, message) = xml::error_body(&body);
        match status {
            404 if code.as_deref().is_none_or(|c| c == "NoSuchKey") && key.is_some() => Error::NotFound { key: key.unwrap_or_default().to_string() },
            401 | 403 => Error::AccessDenied { code, message },
            412 => Error::PreconditionFailed { code },
            _ => Error::Http { status, code, message },
        }
    }

    /// Run `attempt` with bounded retries (only when `idempotent`), and record the operation.
    fn run<T>(&self, op: OpKind, idempotent: bool, cancel: &AtomicBool, mut attempt: impl FnMut(&mut Tally) -> Result<T, Error>) -> Result<T, Error> {
        let start = Instant::now();
        let mut tally = Tally::default();
        let mut tries = 0u32;
        let result = loop {
            let r = attempt(&mut tally);
            match r {
                Err(e) if idempotent && e.retryable() && tries < self.config.retries => {
                    let wait = self.config.backoff.saturating_mul(1u32 << tries.min(10));
                    log::debug!("{} failed ({e}); retrying in {wait:?}", op.name());
                    tries += 1;
                    tally.retries += 1;
                    let until = Instant::now() + wait;
                    while Instant::now() < until {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(until.saturating_duration_since(Instant::now()).min(Duration::from_millis(50)));
                    }
                    if cancel.load(Ordering::Relaxed) {
                        break Err(Error::Cancelled);
                    }
                }
                r => break r,
            }
        };
        let errors = u64::from(result.is_err());
        let record = Record {
            requests: tally.requests,
            retries: tally.retries,
            errors,
            bytes_down: tally.down,
            bytes_up: tally.up,
            wall: start.elapsed(),
            ..Record::default()
        };
        self.counters.record(op, record);
        result
    }

    /// One page of keys under `prefix` (relative to the profile's prefix). With a `delimiter`,
    /// keys below the next delimiter are grouped into [`ListPage::common_prefixes`].
    pub fn list(&self, prefix: &str, delimiter: Option<char>, continuation: Option<&str>) -> Result<ListPage, Error> {
        let mut query = vec![("list-type".to_string(), "2".to_string()), ("prefix".to_string(), self.full_key(prefix))];
        if let Some(d) = delimiter {
            query.push(("delimiter".into(), d.to_string()));
        }
        if let Some(t) = continuation {
            query.push(("continuation-token".into(), t.to_string()));
        }
        self.run(OpKind::List, true, &self.never, |tally| {
            let mut r = self.send(tally, Call { query: &query, ..Call::new("GET", None) }, &self.never)?;
            if r.status != 200 {
                return Err(self.fail(r, None, tally));
            }
            let body = r.read_to_end(MAX_XML, &self.limits(&self.never)).map_err(http_error);
            tally.down += r.body_read;
            self.pool.release(r);
            let mut page = xml::list_page(&body?)?;
            let (objects, prefixes) = (page.objects.len(), page.common_prefixes.len());
            page.objects.retain(|o| valid_key(&o.key));
            page.common_prefixes.retain(|p| valid_key(p));
            page.skipped_keys = objects - page.objects.len() + prefixes - page.common_prefixes.len();
            if page.skipped_keys > 0 {
                log::warn!(
                    "{}: {} listed key(s) with a `.` or `..` segment or a control character left out",
                    self.profile.display(),
                    page.skipped_keys
                );
            }
            for o in &mut page.objects {
                o.key = self.strip_prefix(std::mem::take(&mut o.key));
            }
            page.common_prefixes = page.common_prefixes.into_iter().map(|p| self.strip_prefix(p)).collect();
            Ok(page)
        })
    }

    /// Every page of [`Client::list`], joined.
    pub fn list_all(&self, prefix: &str, delimiter: Option<char>) -> Result<ListPage, Error> {
        let mut all = ListPage::default();
        let mut token: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let page = self.list(prefix, delimiter, token.as_deref())?;
            all.objects.extend(page.objects);
            all.common_prefixes.extend(page.common_prefixes);
            all.skipped_keys += page.skipped_keys;
            match page.next_token {
                None => return Ok(all),
                Some(t) if Some(&t) == token.as_ref() => return Err(Error::Protocol("the listing repeated its continuation token".into())),
                t => token = t,
            }
        }
        Err(Error::Protocol(format!("the listing went on for more than {MAX_PAGES} pages")))
    }

    /// What the bucket says about `key`; `None` when there is no such object.
    pub fn head(&self, key: &str) -> Result<Option<ObjectMeta>, Error> {
        self.run(OpKind::Head, true, &self.never, |tally| {
            let r = self.send(tally, Call { headers: self.checksum_mode(), ..Call::new("HEAD", Some(key)) }, &self.never)?;
            match r.status {
                200 => {
                    let meta = meta_of(&r, self.asks_checksums())?;
                    self.pool.release(r);
                    Ok(Some(meta))
                }
                404 => {
                    // (a HEAD error has no body: a missing bucket also looks like this)
                    self.pool.release(r);
                    Ok(None)
                }
                _ => Err(self.fail(r, Some(key), tally)),
            }
        })
    }

    /// Bytes `[offset, offset + len)` of `key` (fewer only where the object ends).
    pub fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        self.range(key, None, offset, len)
    }

    /// Like [`Client::get_range`], but only from the object version with `etag` (`If-Match`): if
    /// the object was replaced since, [`Error::PreconditionFailed`].
    pub fn get_range_if_match(&self, key: &str, etag: &str, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        self.range(key, Some(etag), offset, len)
    }

    fn range(&self, key: &str, etag: Option<&str>, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        let last = offset.checked_add(len).filter(|_| len > 0).ok_or_else(|| Error::Config("a range must be non-empty and inside u64".into()))? - 1;
        let max = usize::try_from(len).map_err(|_| Error::Config("range too large for memory".into()))?;
        let mut headers = vec![("range".to_string(), format!("bytes={offset}-{last}"))];
        if let Some(e) = etag {
            headers.push(("if-match".into(), format!("\"{}\"", xml::unquote_etag(e))));
        }
        self.run(OpKind::GetRange, true, &self.never, |tally| {
            let mut r = self.send(tally, Call { headers: headers.clone(), ..Call::new("GET", Some(key)) }, &self.never)?;
            if r.status != 200 && r.status != 206 {
                return Err(self.fail(r, Some(key), tally));
            }
            other_version(&r, etag)?;
            let want = expected_range_len(r.status, r.header("content-range"), r.content_length(), offset, len)?;
            let body = r.read_to_end(max, &self.limits(&self.never)).map_err(http_error);
            tally.down += r.body_read;
            self.pool.release(r);
            let body = body?;
            if body.len() as u64 != want {
                return Err(Error::Protocol(format!("expected {want} bytes, got {}", body.len())));
            }
            Ok(body)
        })
    }

    /// Download `key` to `dest`: written to `<dest>.partial`, renamed when complete; the partial
    /// file is removed on failure or cancel. `progress(bytes_done, total)` is called as data
    /// arrives (`total` when the server announced it).
    pub fn get_to_file(&self, key: &str, dest: &Path, progress: &mut dyn FnMut(u64, Option<u64>), cancel: &AtomicBool) -> Result<ObjectMeta, Error> {
        self.get_to_file_with(key, dest, &GetOptions::default(), progress, cancel)
    }

    /// [`Client::get_to_file`] with conditions: only the object version `if_match` names ([`Error::PreconditionFailed`]
    /// once it changed), and at most `max_bytes` (an object said or found to be larger is refused, nothing kept).
    pub fn get_to_file_with(
        &self,
        key: &str,
        dest: &Path,
        opts: &GetOptions<'_>,
        progress: &mut dyn FnMut(u64, Option<u64>),
        cancel: &AtomicBool,
    ) -> Result<ObjectMeta, Error> {
        let part = path_with_suffix(dest, ".partial");
        let mut headers = self.checksum_mode();
        if let Some(e) = opts.if_match.filter(|e| !e.is_empty()) {
            headers.push(("if-match".to_string(), format!("\"{}\"", xml::unquote_etag(e))));
        }
        let result = self.run(OpKind::GetFile, true, cancel, |tally| {
            let mut r = self.send(tally, Call { headers: headers.clone(), ..Call::new("GET", Some(key)) }, cancel)?;
            if r.status != 200 {
                return Err(self.fail(r, Some(key), tally));
            }
            other_version(&r, opts.if_match.filter(|e| !e.is_empty()))?;
            let mut meta = meta_of(&r, self.asks_checksums())?;
            if let Some(max) = opts.max_bytes
                && meta.size > max
            {
                return Err(Error::Protocol(format!("the object is {} bytes, over the {max} allowed", meta.size)));
            }
            let mut hasher = opts.sha256.then(sha2::Sha256::new);
            let out = stream_to(&mut r, &part, progress, &self.limits(cancel), opts.max_bytes, hasher.as_mut());
            tally.down += r.body_read;
            if out.is_ok() {
                self.pool.release(r);
            }
            out?;
            let got = std::fs::metadata(&part).map_err(|e| Error::Io(format!("{}: {e}", part.display())))?.len();
            if got != meta.size {
                return Err(Error::Connection(format!("got {got} of {} bytes", meta.size)));
            }
            meta.body_sha256 = hasher.map(|h| sigv4::hex(&h.finalize()));
            Ok(meta)
        });
        match result {
            Ok(meta) => {
                std::fs::rename(&part, dest).map_err(|e| {
                    let _ = std::fs::remove_file(&part);
                    Error::Io(format!("{}: {e}", dest.display()))
                })?;
                Ok(meta)
            }
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                Err(e)
            }
        }
    }

    /// For the live smoke tests, which find out what a provider accepts: one signed `HEAD` of `key`, or `PUT` of the
    /// file `body` as `key`, with the headers `extra` added as they are, whatever the provider's
    /// [`crate::Capabilities`] say. Never retried. The answer's status and headers for a 2xx; any other status is the
    /// error it would be anywhere else (with the service's code when the body gives one).
    #[doc(hidden)]
    pub fn probe(&self, key: &str, extra: &[(String, String)], body: Option<&Path>) -> Result<(u16, Vec<(String, String)>), Error> {
        let (method, op) = if body.is_some() { ("PUT", OpKind::Put) } else { ("HEAD", OpKind::Head) };
        let hashed = body.map(hash_file).transpose()?;
        let payload = match (body, &hashed) {
            (Some(path), Some((len, _))) => Body::File { path, len: *len, progress: None, sha256: None },
            _ => Body::Empty,
        };
        let payload_hash = hashed.as_ref().map_or(EMPTY_SHA256, |(_, h)| h.as_str());
        self.run(op, false, &self.never, |tally| {
            let call = Call { headers: extra.to_vec(), body: &payload, payload_hash, ..Call::new(method, Some(key)) };
            let mut r = self.send(tally, call, &self.never)?;
            if !(200..300).contains(&r.status) {
                return Err(self.fail(r, Some(key), tally));
            }
            let answer = (r.status, r.headers().to_vec());
            if body.is_some() {
                let _ = r.read_to_end(MAX_ERROR_BODY, &self.limits(&self.never));
                tally.down += r.body_read;
            }
            self.pool.release(r);
            Ok(answer)
        })
    }

    /// Upload `src` as `key`. The body is streamed from the file; its SHA-256 is computed first
    /// and signed (`x-amz-content-sha256`), so the service rejects the upload if the file changed
    /// in between. `metadata` becomes `x-amz-meta-<name>` (names: letters, digits, `-`, `_`;
    /// values: printable ASCII). With `if_none_match`, the upload must not replace an existing
    /// object (`If-None-Match: *`), and is never retried (a retry could see its own first try).
    pub fn put_file(
        &self,
        key: &str,
        src: &Path,
        content_type: &str,
        metadata: &[(String, String)],
        if_none_match: bool,
    ) -> Result<PutResult, Error> {
        self.put_file_with(
            key,
            src,
            &PutOptions { content_type, metadata, if_none_match, checksum_sha256: false, payload_sha256: None, progress: None, cancel: None },
        )
    }

    /// [`Client::put_file`] with progress and a cancel flag ([`PutOptions`]). A raised flag stops
    /// the upload within a quarter of a second, before or while the body is sent
    /// ([`Error::Cancelled`]): the service then has no new object (a `PUT` is all or nothing).
    pub fn put_file_with(&self, key: &str, src: &Path, opts: &PutOptions) -> Result<PutResult, Error> {
        let cancel = opts.cancel.unwrap_or(&self.never);
        let mut headers = vec![("content-type".to_string(), opts.content_type.to_string())];
        for (k, v) in opts.metadata {
            let name_ok = !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
            if !name_ok || !v.bytes().all(|b| (0x20..0x7f).contains(&b)) {
                return Err(Error::Config(format!("metadata `{k}`: the name must be letters, digits, `-` or `_` and the value printable ASCII")));
            }
            headers.push((format!("x-amz-meta-{}", k.to_ascii_lowercase()), v.trim().to_string()));
        }
        if opts.if_none_match {
            headers.push(("if-none-match".into(), "*".into()));
        }
        let (len, hash) = match opts.payload_sha256 {
            Some(known) if crate::is_sha256_hex(known) => {
                let len = std::fs::metadata(src).map_err(|e| Error::Io(format!("{}: {e}", src.display())))?.len();
                (len, known.to_ascii_lowercase())
            }
            Some(_) => return Err(Error::Config("the payload's SHA-256 must be 64 hex digits".into())),
            None => hash_file(src)?,
        };
        if opts.checksum_sha256
            && let Some(digest) = crate::checksum::unhex(&hash)
        {
            headers.push((crate::CHECKSUM_SHA256.into(), crate::checksum::base64_encode(&digest)));
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let report = |sent: u64| {
            if let Some(p) = opts.progress {
                p(sent, len);
            }
        };
        // (hashed again as it is read to be sent, by the same read: a file that changed since `hash` was taken is
        // never sent whole, whether or not the endpoint compares the body with what it was told)
        if len == 0 && hash != sigv4::sha256_hex(b"") {
            return Err(Error::Damaged(format!("{} is no longer the content that was hashed", src.display())));
        }
        let body = Body::File { path: src, len, progress: Some(&report), sha256: Some(&hash) };
        self.run(OpKind::Put, !opts.if_none_match, cancel, |tally| {
            report(0);
            let r = self.send(tally, Call { headers: headers.clone(), body: &body, payload_hash: &hash, ..Call::new("PUT", Some(key)) }, cancel)?;
            if r.status != 200 {
                return Err(self.fail(r, Some(key), tally));
            }
            let etag = r.header("etag").map(xml::unquote_etag);
            let checksum_sha256 = r
                .header(crate::CHECKSUM_SHA256)
                .filter(|_| opts.checksum_sha256)
                .and_then(|v| crate::checksum::provider_sha256(v, r.header(crate::CHECKSUM_TYPE)));
            let mut r = r;
            let _ = r.read_to_end(MAX_ERROR_BODY, &self.limits(cancel));
            tally.down += r.body_read;
            self.pool.release(r);
            Ok(PutResult { etag, checksum_sha256 })
        })
    }
}

/// A read sent with `If-Match: etag` was answered with the object: refused as [`Error::PreconditionFailed`] when the
/// answer names another ETag. A service that honours `If-Match` never gets here with another version (it answers
/// 412); one that ignores the header would otherwise hand over a replaced object's bytes as the version asked for,
/// to be mixed with what was read of the old one. (An answer with no ETag can't be told either way and is taken.)
fn other_version(r: &Response, etag: Option<&str>) -> Result<(), Error> {
    match (etag, r.header("etag")) {
        (Some(want), Some(got)) if xml::unquote_etag(got) != xml::unquote_etag(want) => {
            Err(Error::PreconditionFailed { code: Some("the object's ETag is not the one asked for".into()) })
        }
        _ => Ok(()),
    }
}

/// What the answer's headers say of the object; its `x-amz-checksum-sha256` only when `checksums` (it was asked for).
fn meta_of(r: &Response, checksums: bool) -> Result<ObjectMeta, Error> {
    let size = r.content_length().ok_or_else(|| Error::Protocol("no Content-Length".into()))?;
    let metadata = r
        .headers()
        .iter()
        .filter_map(|(k, v)| {
            let k = k.to_ascii_lowercase();
            k.strip_prefix("x-amz-meta-").map(|n| (n.to_string(), v.clone()))
        })
        .collect();
    Ok(ObjectMeta {
        size,
        etag: r.header("etag").map(xml::unquote_etag).unwrap_or_default(),
        last_modified: r.header("last-modified").and_then(|v| DateTime::parse_from_rfc2822(v).ok()).map(|d| d.with_timezone(&Utc)),
        content_type: r.header("content-type").map(str::to_string),
        metadata,
        checksum_sha256: r
            .header(crate::CHECKSUM_SHA256)
            .filter(|_| checksums)
            .and_then(|v| crate::checksum::provider_sha256(v, r.header(crate::CHECKSUM_TYPE))),
        body_sha256: None,
    })
}

/// Stream the body into a new `part` file.
fn stream_to(
    r: &mut Response,
    part: &Path,
    progress: &mut dyn FnMut(u64, Option<u64>),
    limits: &Limits,
    max: Option<u64>,
    mut hasher: Option<&mut sha2::Sha256>,
) -> Result<(), Error> {
    let disk = |e: std::io::Error| Error::Io(format!("{}: {e}", part.display()));
    // (a fresh file: whatever was at that name, a link included, is replaced, never written through)
    if std::fs::symlink_metadata(part).is_ok() {
        std::fs::remove_file(part).map_err(disk)?;
    }
    let mut f: File = OpenOptions::new().write(true).create_new(true).open(part).map_err(disk)?;
    let total = r.content_length();
    progress(0, total);
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = r.read(&mut buf, limits).map_err(http_error)?;
        if n == 0 {
            break;
        }
        let chunk = buf.get(..n).unwrap_or_default();
        f.write_all(chunk).map_err(disk)?;
        if let Some(h) = hasher.as_mut() {
            h.update(chunk);
        }
        if let Some(max) = max
            && r.body_read > max
        {
            return Err(Error::Protocol(format!("the object sent more than the {max} bytes allowed")));
        }
        progress(r.body_read, total);
    }
    f.sync_all().map_err(disk)
}

/// The file's length and hex SHA-256.
fn hash_file(p: &Path) -> Result<(u64, String), Error> {
    use sha2::Sha256;
    use std::io::Read;
    let io = |e: std::io::Error| Error::Io(format!("{}: {e}", p.display()));
    let mut f = File::open(p).map_err(io)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut len = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(io)?;
        if n == 0 {
            break;
        }
        h.update(buf.get(..n).unwrap_or_default());
        len += n as u64;
    }
    Ok((len, sigv4::hex(&h.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_answer_must_be_the_range_asked_for() {
        // exact
        assert_eq!(expected_range_len(206, Some("bytes 10-19/100"), Some(10), 10, 10).ok(), Some(10));
        // short only at the end of the object
        assert_eq!(expected_range_len(206, Some("bytes 95-99/100"), Some(5), 95, 10).ok(), Some(5));
        assert!(expected_range_len(206, Some("bytes 95-98/100"), Some(4), 95, 10).is_err());
        assert!(expected_range_len(206, Some("bytes 95-98/*"), Some(4), 95, 10).is_err());
        // wrong start, too long, disagreeing lengths, missing or broken header
        assert!(expected_range_len(206, Some("bytes 0-9/100"), Some(10), 10, 10).is_err());
        assert!(expected_range_len(206, Some("bytes 10-29/100"), Some(20), 10, 10).is_err());
        assert!(expected_range_len(206, Some("bytes 10-19/100"), Some(11), 10, 10).is_err());
        assert!(expected_range_len(206, None, Some(10), 10, 10).is_err());
        assert!(expected_range_len(206, Some("bytes 19-10/100"), None, 10, 10).is_err());
        assert!(expected_range_len(206, Some("bytes 10-19/15"), None, 10, 10).is_err());
        // a whole-object answer only when the object fits inside the range from 0
        assert_eq!(expected_range_len(200, None, Some(5), 0, 10).ok(), Some(5));
        assert!(expected_range_len(200, None, Some(50), 0, 10).is_err());
        assert!(expected_range_len(200, None, Some(5), 1, 10).is_err());
        assert!(expected_range_len(200, None, None, 0, 10).is_err());
    }
}

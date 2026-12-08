//! A tiny in-memory S3-compatible HTTP/1.1 server for the tests: path-style addressing, keep-alive,
//! GET (with `Range` and `If-Match`), HEAD, PUT (with `If-None-Match: *`), paged ListObjectsV2,
//! 403/404 XML errors, and faults on demand (503s, dropped connections, stalls, cut-short bodies,
//! slow uploads, a provider without conditional writes, a bucket that stores or reports the wrong
//! thing). Also used by `crates/bucket-upload`'s tests (through `#[path]`).
//! It does not check signatures; it records every request's line and headers.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const BUCKET: &str = "testbucket";
/// Keys under this prefix answer 403.
pub const FORBIDDEN: &str = "forbidden/";
/// Keys under this prefix answer GET with a body that trickles (10 bytes every 50 ms).
pub const SLOW: &str = "slow/";
/// Keys under this prefix answer GET with half the announced body, then close.
pub const SHORT: &str = "short/";
/// Objects per list page.
pub const PAGE: usize = 2;

#[derive(Clone, Debug)]
pub struct Obj {
    pub data: Vec<u8>,
    pub etag: String,
    pub content_type: String,
    pub meta: Vec<(String, String)>,
    /// What `x-amz-checksum-sha256` and `x-amz-checksum-type` answer when a read asks for checksums.
    pub checksum: Option<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    /// The request target as sent (path and query).
    pub target: String,
    pub headers: Vec<(String, String)>,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

#[derive(Default)]
pub struct State {
    pub objects: Mutex<BTreeMap<String, Obj>>,
    pub requests: Mutex<Vec<Recorded>>,
    /// Connections accepted.
    pub accepted: AtomicUsize,
    /// Answer this many next requests with 503 SlowDown.
    pub fail_next: AtomicUsize,
    /// Close this many next requests' connections without answering.
    pub drop_next: AtomicUsize,
    /// Read this many next requests and never answer.
    pub stall_next: AtomicUsize,
    /// Read request bodies slowly (16 KiB every 20 ms), so an upload is still sending when a test
    /// cancels it.
    pub slow_puts: AtomicBool,
    /// Answer a PUT with `If-None-Match` with 501 NotImplemented, as Backblaze B2 does.
    pub no_conditional_put: AtomicBool,
    /// Keep one byte less of each uploaded body than was sent (a bucket that stored the wrong size).
    pub truncate_puts: AtomicBool,
    /// Answer a GET or HEAD sent with `If-Match` as if the header weren't there (an endpoint that ignores it).
    pub ignore_if_match: AtomicBool,
    /// Store whatever body a PUT carries, without comparing it with `x-amz-content-sha256` or
    /// `x-amz-checksum-sha256` (an S3-compatible endpoint that checks neither).
    pub accept_any_body: AtomicBool,
    /// Answer GET and HEAD with this ETag instead of the object's.
    pub lie_etag: Mutex<Option<String>>,
    /// Make each new object's ETag from its bytes (an MD5 hex, as S3 does for a simple upload);
    /// `None`: a counter.
    pub etag_of: Mutex<Option<fn(&[u8]) -> String>>,
    /// Once the next PUT is stored and answered, replace that object's bytes with these (a new ETag, its metadata
    /// kept): another writer replacing it before the uploader looks it up again.
    pub replace_after_put: Mutex<Option<Vec<u8>>>,
    etags: AtomicUsize,
}

pub struct Server {
    pub port: u16,
    pub state: Arc<State>,
}

impl Server {
    pub fn start() -> Server {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let state = Arc::new(State::default());
        let s = state.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(c) = c else { break };
                s.accepted.fetch_add(1, Ordering::SeqCst);
                let s = s.clone();
                std::thread::spawn(move || serve(c, &s));
            }
        });
        Server { port, state }
    }

    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn put(&self, key: &str, data: &[u8]) -> String {
        let etag = self.state.new_etag(data);
        let obj = Obj { data: data.to_vec(), etag: etag.clone(), content_type: "application/octet-stream".into(), meta: vec![], checksum: None };
        self.state.objects.lock().unwrap().insert(key.to_string(), obj);
        etag
    }

    pub fn object(&self, key: &str) -> Option<Obj> {
        self.state.objects.lock().unwrap().get(key).cloned()
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.state.requests.lock().unwrap().clone()
    }
}

impl State {
    fn new_etag(&self, data: &[u8]) -> String {
        match *self.etag_of.lock().unwrap() {
            Some(f) => f(data),
            None => format!("etag{:08x}", self.etags.fetch_add(1, Ordering::SeqCst) + 1),
        }
    }
}

fn take(n: &AtomicUsize) -> bool {
    n.try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1)).is_ok()
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn xml_error(code: &str) -> String {
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>{code}</Code><Message>{code} &amp; more</Message></Error>")
}

fn respond(c: &mut TcpStream, status: u16, headers: &[(&str, String)], body: &[u8], head_only: bool) -> std::io::Result<()> {
    let mut out = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    c.write_all(out.as_bytes())?;
    if !head_only {
        c.write_all(body)?;
    }
    Ok(())
}

fn serve(mut c: TcpStream, s: &State) {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        // the request head
        let end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
            let mut tmp = [0u8; 8192];
            match c.read(&mut tmp) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        buf.drain(..end + 4);
        let mut lines = head.split("\r\n");
        let mut first = lines.next().unwrap_or_default().split(' ');
        let method = first.next().unwrap_or_default().to_string();
        let target = first.next().unwrap_or_default().to_string();
        let headers: Vec<(String, String)> =
            lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
        let rec = Recorded { method, target, headers };
        let len: usize = rec.header("content-length").map(|v| v.parse().unwrap()).unwrap_or(0);
        let slow = s.slow_puts.load(Ordering::SeqCst);
        while buf.len() < len {
            let mut tmp = [0u8; 65536];
            if slow {
                std::thread::sleep(Duration::from_millis(20));
            }
            let want = if slow { 16 * 1024 } else { tmp.len() };
            match c.read(&mut tmp[..want]) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        }
        let body: Vec<u8> = buf.drain(..len).collect();
        s.requests.lock().unwrap().push(rec.clone());
        if take(&s.drop_next) {
            return;
        }
        if take(&s.stall_next) {
            std::thread::sleep(Duration::from_secs(30));
            return;
        }
        if take(&s.fail_next) {
            if respond(&mut c, 503, &[], xml_error("SlowDown").as_bytes(), rec.method == "HEAD").is_err() {
                return;
            }
            continue;
        }
        if handle(&mut c, s, &rec, body).is_err() {
            return;
        }
    }
}

fn handle(c: &mut TcpStream, s: &State, rec: &Recorded, body: Vec<u8>) -> std::io::Result<()> {
    let head_only = rec.method == "HEAD";
    let (path, query) = rec.target.split_once('?').unwrap_or((&rec.target, ""));
    let query: BTreeMap<String, String> =
        query.split('&').filter(|p| !p.is_empty()).map(|p| p.split_once('=').unwrap_or((p, ""))).map(|(k, v)| (decode(k), decode(v))).collect();
    let rest = path.strip_prefix(&format!("/{BUCKET}")).unwrap();
    let key = decode(rest.strip_prefix('/').unwrap_or(""));
    let xml = [("Content-Type", "application/xml".to_string())];
    if key.starts_with(FORBIDDEN) || query.get("prefix").is_some_and(|p| p.starts_with(FORBIDDEN)) {
        return respond(c, 403, &xml, xml_error("AccessDenied").as_bytes(), head_only);
    }
    match rec.method.as_str() {
        "GET" if key.is_empty() => list(c, s, &query),
        "PUT" => {
            let mut objects = s.objects.lock().unwrap();
            if rec.header("if-none-match").is_some() && s.no_conditional_put.load(Ordering::SeqCst) {
                return respond(c, 501, &xml, xml_error("NotImplemented").as_bytes(), false);
            }
            if rec.header("if-none-match") == Some("*") && objects.contains_key(&key) {
                return respond(c, 412, &xml, xml_error("PreconditionFailed").as_bytes(), false);
            }
            let meta = rec
                .headers
                .iter()
                .filter_map(|(k, v)| k.to_ascii_lowercase().strip_prefix("x-amz-meta-").map(|n| (n.to_string(), v.clone())))
                .collect();
            // (as S3, R2 and B2 answered the live probe: a wrong checksum is refused and nothing is kept)
            let checks = !s.accept_any_body.load(Ordering::SeqCst);
            if checks && rec.header("x-amz-checksum-sha256").is_some_and(|c| c != lightcraft_bucket::sha256_base64(&body)) {
                return respond(c, 400, &xml, xml_error("BadDigest").as_bytes(), false);
            }
            // (a body that isn't what the request was signed for is refused, as SigV4 says)
            if checks && rec.header("x-amz-content-sha256").is_some_and(|h| h != lightcraft_bucket::sigv4::sha256_hex(&body)) {
                return respond(c, 400, &xml, xml_error("XAmzContentSHA256Mismatch").as_bytes(), false);
            }
            let etag = s.new_etag(&body);
            let content_type = rec.header("content-type").unwrap_or("binary/octet-stream").to_string();
            let mut body = body;
            if s.truncate_puts.load(Ordering::SeqCst) {
                body.pop();
            }
            let checksum = rec.header("x-amz-checksum-sha256").map(|v| (v.to_string(), "FULL_OBJECT".to_string()));
            objects.insert(key.clone(), Obj { data: body, etag: etag.clone(), content_type, meta, checksum });
            drop(objects);
            let mut answer = vec![("ETag", format!("\"{etag}\""))];
            if let Some(sent) = rec.header("x-amz-checksum-sha256") {
                answer.push(("x-amz-checksum-sha256", sent.to_string()));
            }
            let answered = respond(c, 200, &answer, b"", false);
            if let Some(other) = s.replace_after_put.lock().unwrap().take() {
                let new = format!("{}-replaced", s.new_etag(&other));
                if let Some(o) = s.objects.lock().unwrap().get_mut(&key) {
                    o.data = other;
                    o.etag = new;
                }
            }
            answered
        }
        "GET" | "HEAD" => {
            let Some(mut o) = s.objects.lock().unwrap().get(&key).cloned() else {
                return respond(c, 404, &xml, xml_error("NoSuchKey").as_bytes(), head_only);
            };
            if let Some(e) = s.lie_etag.lock().unwrap().clone() {
                o.etag = e;
            }
            if !s.ignore_if_match.load(Ordering::SeqCst) && rec.header("if-match").is_some_and(|m| m.trim_matches('"') != o.etag) {
                return respond(c, 412, &xml, xml_error("PreconditionFailed").as_bytes(), head_only);
            }
            let mut headers = vec![
                ("ETag", format!("\"{}\"", o.etag)),
                ("Last-Modified", "Mon, 07 Dec 2026 10:00:00 GMT".to_string()),
                ("Content-Type", o.content_type.clone()),
            ];
            let meta: Vec<(String, String)> = o.meta.iter().map(|(k, v)| (format!("x-amz-meta-{k}"), v.clone())).collect();
            let meta_refs: Vec<(&str, String)> = meta.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
            headers.extend(meta_refs);
            if let Some((value, kind)) = o.checksum.clone().filter(|_| rec.header("x-amz-checksum-mode") == Some("ENABLED")) {
                headers.push(("x-amz-checksum-sha256", value));
                if !kind.is_empty() {
                    headers.push(("x-amz-checksum-type", kind));
                }
            }
            let total = o.data.len();
            let (status, data) = match rec.header("range").and_then(|r| r.strip_prefix("bytes=")) {
                Some(r) => {
                    let (a, b) = r.split_once('-').unwrap();
                    let a: usize = a.parse().unwrap();
                    let b: usize = b.parse::<usize>().unwrap().min(total.saturating_sub(1));
                    if a >= total {
                        return respond(c, 416, &xml, xml_error("InvalidRange").as_bytes(), head_only);
                    }
                    headers.push(("Content-Range", format!("bytes {a}-{b}/{total}")));
                    (206, o.data[a..=b].to_vec())
                }
                None => (200, o.data.clone()),
            };
            if !head_only && key.starts_with(SHORT) {
                let mut out = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n", data.len()).into_bytes();
                out.extend_from_slice(&data[..data.len() / 2]);
                c.write_all(&out)?;
                return Err(std::io::ErrorKind::ConnectionAborted.into());
            }
            if !head_only && key.starts_with(SLOW) {
                let out = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n", data.len());
                c.write_all(out.as_bytes())?;
                for chunk in data.chunks(10) {
                    c.write_all(chunk)?;
                    std::thread::sleep(Duration::from_millis(50));
                }
                return Ok(());
            }
            respond(c, status, &headers, &data, head_only)
        }
        _ => respond(c, 405, &xml, xml_error("MethodNotAllowed").as_bytes(), head_only),
    }
}

fn list(c: &mut TcpStream, s: &State, q: &BTreeMap<String, String>) -> std::io::Result<()> {
    assert_eq!(q.get("list-type").map(String::as_str), Some("2"));
    let prefix = q.get("prefix").cloned().unwrap_or_default();
    let delim = q.get("delimiter").cloned().filter(|d| !d.is_empty());
    let after = q.get("continuation-token").map(|t| t.strip_prefix("after/").unwrap().to_string());
    // entries in key order: objects, and with a delimiter the common prefixes they roll up into
    let mut entries: Vec<(String, Option<Obj>)> = Vec::new();
    for (k, o) in s.objects.lock().unwrap().iter() {
        let Some(rest) = k.strip_prefix(&prefix) else { continue };
        match delim.as_deref().and_then(|d| rest.find(d).map(|i| (i, d))) {
            Some((i, d)) => {
                let p = format!("{prefix}{}{d}", &rest[..i]);
                if entries.last().map(|(k, _)| k) != Some(&p) {
                    entries.push((p, None));
                }
            }
            None => entries.push((k.clone(), Some(o.clone()))),
        }
    }
    let start = after.map(|a| entries.iter().position(|(k, _)| *k > a).unwrap_or(entries.len())).unwrap_or(0);
    let page: Vec<_> = entries.iter().skip(start).take(PAGE).collect();
    let more = start + page.len() < entries.len();
    let mut x = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">");
    x.push_str(&format!("<Name>{BUCKET}</Name><Prefix>{}</Prefix><IsTruncated>{more}</IsTruncated>", esc(&prefix)));
    if more {
        // a token with characters that need encoding in a query
        x.push_str(&format!("<NextContinuationToken>after/{}</NextContinuationToken>", esc(&page.last().unwrap().0)));
    }
    for (k, o) in &page {
        match o {
            Some(o) => x.push_str(&format!(
                "<Contents><Key>{}</Key><LastModified>2026-12-07T10:00:00.000Z</LastModified><ETag>&quot;{}&quot;</ETag><Size>{}</Size></Contents>",
                esc(k),
                o.etag,
                o.data.len()
            )),
            None => x.push_str(&format!("<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>", esc(k))),
        }
    }
    x.push_str("</ListBucketResult>");
    respond(c, 200, &[("Content-Type", "application/xml".into())], x.as_bytes(), false)
}

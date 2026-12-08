//! Integration tests: the client against an in-memory S3-compatible server (`server.rs`), and live
//! smoke tests against real buckets (`live.rs`, ignored by default).

mod live;
mod server;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use lightcraft_bucket::{Client, Config, Counters, Credentials, Error, GetOptions, OpKind, Profile, Provider, PutOptions, Secret};
use server::{BUCKET, FORBIDDEN, SHORT, SLOW, Server};

const SECRET: &str = "TestSecret/with+chars=EXAMPLE";

fn profile(endpoint: String) -> Profile {
    let credentials = Credentials { key_id: "TESTKEYID".into(), secret: Secret::new(SECRET) };
    Profile::new(Provider::Other, Some(endpoint), "us-east-1", BUCKET, credentials)
}

fn config() -> Config {
    Config {
        connect_timeout: Duration::from_secs(2),
        idle_timeout: Duration::from_millis(800),
        retries: 2,
        backoff: Duration::from_millis(5),
        ..Config::default()
    }
}

fn client(s: &Server) -> Client {
    Client::with_config(profile(s.endpoint()), config(), Arc::new(Counters::new())).unwrap()
}

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("lc-bucket-it-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn every_request_is_signed_and_the_secret_never_leaves() {
    let s = Server::start();
    s.put("a.txt", b"hello world");
    let c = client(&s);
    c.head("a.txt").unwrap();
    c.get_range("a.txt", 0, 5).unwrap();
    c.list_all("", None).unwrap();
    let dir = tmp("sign");
    let src = dir.join("up.txt");
    std::fs::write(&src, b"data").unwrap();
    c.put_file("b.txt", &src, "text/plain", &[("note".into(), "x".into())], false).unwrap();
    let reqs = s.requests();
    assert!(reqs.len() >= 4);
    for r in &reqs {
        let auth = r.header("authorization").unwrap_or_default();
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=TESTKEYID/"), "{auth}");
        assert!(r.header("x-amz-date").is_some() && r.header("x-amz-content-sha256").is_some());
        assert!(!r.target.contains(SECRET), "{}", r.target);
        for (k, v) in &r.headers {
            assert!(!v.contains(SECRET) && !k.contains(SECRET), "{k}");
        }
    }
    // the upload's payload hash is the body's, not UNSIGNED-PAYLOAD
    let put = reqs.iter().find(|r| r.method == "PUT").unwrap();
    assert_eq!(put.header("x-amz-content-sha256"), Some(lightcraft_bucket::sigv4::sha256_hex(b"data").as_str()));
    assert!(put.header("authorization").unwrap().contains("x-amz-meta-note"));
}

#[test]
fn keys_with_spaces_unicode_and_plus_round_trip() {
    let s = Server::start();
    let c = client(&s);
    let dir = tmp("keys");
    let src = dir.join("f");
    std::fs::write(&src, b"0123456789").unwrap();
    let keys = ["photos/2024 trip/a+b é.jpg", "x/100%.raw", "x/&amp;<tag>.txt"];
    for k in keys {
        c.put_file(k, &src, "image/jpeg", &[], false).unwrap();
        assert_eq!(s.object(k).map(|o| o.data), Some(b"0123456789".to_vec()), "{k}");
        assert_eq!(c.head(k).unwrap().map(|m| m.size), Some(10), "{k}");
    }
    let listed: Vec<String> = c.list_all("", None).unwrap().objects.into_iter().map(|o| o.key).collect();
    let mut want: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
    want.sort();
    assert_eq!(listed, want);
}

#[test]
fn listing_pages_and_groups_by_delimiter() {
    let s = Server::start();
    for k in ["_rig/a", "_rig/b", "_rig/c", "_rig/sub/d", "_rig/sub/e", "_rig/z/f", "other/x"] {
        s.put(k, k.as_bytes());
    }
    let c = client(&s);
    let first = c.list("_rig/", Some('/'), None).unwrap();
    assert!(first.next_token.is_some() && first.objects.len() + first.common_prefixes.len() <= server::PAGE);
    let all = c.list_all("_rig/", Some('/')).unwrap();
    let keys: Vec<_> = all.objects.iter().map(|o| o.key.as_str()).collect();
    assert_eq!(keys, ["_rig/a", "_rig/b", "_rig/c"]);
    assert_eq!(all.common_prefixes, ["_rig/sub/", "_rig/z/"]);
    assert!(all.objects.iter().all(|o| !o.etag.is_empty() && !o.etag.contains('"') && o.last_modified.is_some()));
    // without a delimiter every key below the prefix, across pages
    assert_eq!(c.list_all("_rig/", None).unwrap().objects.len(), 6);
    let lists = s.requests().iter().filter(|r| r.target.contains("list-type=2")).count();
    assert!(lists > 3, "paged: {lists}");
}

#[test]
fn a_profile_prefix_is_added_to_keys_and_taken_off_listings() {
    let s = Server::start();
    s.put("lib/one/a.jpg", b"aaaa");
    s.put("elsewhere/a.jpg", b"b");
    let mut p = profile(s.endpoint());
    p.prefix = Some("lib/".into());
    let c = Client::with_config(p, config(), Arc::new(Counters::new())).unwrap();
    assert_eq!(c.get_range("one/a.jpg", 0, 4).unwrap(), b"aaaa");
    let all = c.list_all("", Some('/')).unwrap();
    assert_eq!(all.common_prefixes, ["one/"]);
}

#[test]
fn head_reports_metadata_and_none_for_a_missing_key() {
    let s = Server::start();
    let c = client(&s);
    let dir = tmp("head");
    let src = dir.join("f");
    std::fs::write(&src, b"abc").unwrap();
    let meta = [("Original-Name".to_string(), "IMG 0001.CR3".to_string()), ("sha256".to_string(), "ff".to_string())];
    let put = c.put_file("k", &src, "image/x-canon-cr3", &meta, false).unwrap();
    let m = c.head("k").unwrap().unwrap();
    assert_eq!(m.size, 3);
    assert_eq!(Some(m.etag), put.etag);
    assert_eq!(m.content_type.as_deref(), Some("image/x-canon-cr3"));
    assert!(m.last_modified.is_some());
    assert!(m.metadata.contains(&("original-name".to_string(), "IMG 0001.CR3".to_string())), "{:?}", m.metadata);
    assert_eq!(c.head("missing").unwrap(), None);
    // metadata that can't go in a header is refused before sending
    let bad = [("a b".to_string(), "x".to_string())];
    assert!(matches!(c.put_file("k2", &src, "x/y", &bad, false), Err(Error::Config(_))));
    let bad = [("n".to_string(), "é".to_string())];
    assert!(matches!(c.put_file("k2", &src, "x/y", &bad, false), Err(Error::Config(_))));
}

#[test]
fn ranges_are_sent_and_checked() {
    let s = Server::start();
    let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
    s.put("big", &data);
    let c = client(&s);
    assert_eq!(c.get_range("big", 100, 50).unwrap(), &data[100..150]);
    let r = s.requests();
    assert_eq!(r.last().and_then(|r| r.header("range")), Some("bytes=100-149"));
    // a range past the end comes back short, ending with the object
    assert_eq!(c.get_range("big", 990, 100).unwrap(), &data[990..]);
    // a range starting past the end is an HTTP error, not data
    assert!(matches!(c.get_range("big", 5000, 10), Err(Error::Http { status: 416, .. })));
    assert!(matches!(c.get_range("big", 0, 0), Err(Error::Config(_))));
    assert!(matches!(c.get_range("missing", 0, 10), Err(Error::NotFound { .. })));
}

/// An endpoint that ignores `If-Match` answers a read of the old version with the new object. The client compares
/// the answer's ETag with the one it asked for, so those bytes are never taken for the old version's: the read
/// fails as a failed precondition, for a range and for a whole download (which leaves no file).
#[test]
fn a_replaced_object_is_detected_where_if_match_is_ignored() {
    let s = Server::start();
    s.state.ignore_if_match.store(true, Ordering::SeqCst);
    let c = client(&s);
    let etag = s.put("obj", b"first version");
    assert_eq!(c.get_range_if_match("obj", &etag, 0, 5).unwrap(), b"first");
    s.put("obj", b"other content");
    assert!(matches!(c.get_range_if_match("obj", &etag, 0, 5), Err(Error::PreconditionFailed { .. })));
    let dir = std::env::temp_dir().join(format!("lc-bucket-ifmatch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.join("obj");
    let opts = lightcraft_bucket::GetOptions { if_match: Some(&etag), ..Default::default() };
    let whole = c.get_to_file_with("obj", &dest, &opts, &mut |_, _| {}, &AtomicBool::new(false));
    assert!(matches!(whole, Err(Error::PreconditionFailed { .. })), "{whole:?}");
    assert!(!dest.exists() && std::fs::read_dir(&dir).unwrap().next().is_none(), "nothing is left of it");
    // (the version that is there reads as before)
    let now = c.head("obj").unwrap().unwrap().etag;
    assert_eq!(c.get_range_if_match("obj", &now, 0, 5).unwrap(), b"other");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn if_match_detects_a_replaced_object() {
    let s = Server::start();
    let etag = s.put("obj", b"first version");
    let c = client(&s);
    assert_eq!(c.get_range_if_match("obj", &etag, 0, 5).unwrap(), b"first");
    // quoted the way HEAD and list return it is fine too
    assert_eq!(c.get_range_if_match("obj", &format!("\"{etag}\""), 6, 7).unwrap(), b"version");
    s.put("obj", b"second version");
    assert!(matches!(c.get_range_if_match("obj", &etag, 6, 7), Err(Error::PreconditionFailed { .. })));
    assert!(s.requests().iter().any(|r| r.header("if-match").is_some_and(|m| m.contains(&etag))));
}

#[test]
fn access_denied_and_not_found_are_told_apart_with_their_codes() {
    let s = Server::start();
    let c = client(&s);
    match c.get_range(&format!("{FORBIDDEN}x"), 0, 1) {
        Err(Error::AccessDenied { code, message }) => {
            assert_eq!(code.as_deref(), Some("AccessDenied"));
            assert!(message.is_some_and(|m| m.contains('&')));
        }
        r => panic!("{r:?}"),
    }
    assert!(matches!(c.get_range("nope", 0, 1), Err(Error::NotFound { key }) if key == "nope"));
    assert!(matches!(c.list_all(FORBIDDEN, None), Err(Error::AccessDenied { .. })));
}

#[test]
fn if_none_match_refuses_to_replace_and_is_not_retried() {
    let s = Server::start();
    let c = client(&s);
    let dir = tmp("inm");
    let src = dir.join("f");
    std::fs::write(&src, b"one").unwrap();
    c.put_file("k", &src, "text/plain", &[], true).unwrap();
    std::fs::write(&src, b"two").unwrap();
    assert!(matches!(c.put_file("k", &src, "text/plain", &[], true), Err(Error::PreconditionFailed { .. })));
    assert_eq!(s.object("k").map(|o| o.data), Some(b"one".to_vec()));
    // without the condition it replaces
    c.put_file("k", &src, "text/plain", &[], false).unwrap();
    assert_eq!(s.object("k").map(|o| o.data), Some(b"two".to_vec()));
    // a conditional upload that meets a 503 is not retried; a plain one is
    c.counters().reset();
    s.state.fail_next.store(1, Ordering::SeqCst);
    assert!(matches!(c.put_file("k3", &src, "text/plain", &[], true), Err(Error::Http { status: 503, .. })));
    assert_eq!(c.counters().snapshot().total.requests, 1);
    s.state.fail_next.store(1, Ordering::SeqCst);
    c.put_file("k3", &src, "text/plain", &[], false).unwrap();
    assert_eq!(s.object("k3").map(|o| o.data), Some(b"two".to_vec()));
}

#[test]
fn server_errors_and_dropped_connections_are_retried_and_counted() {
    let s = Server::start();
    s.put("a", b"abcdef");
    let c = client(&s);
    s.state.fail_next.store(2, Ordering::SeqCst);
    assert_eq!(c.get_range("a", 0, 3).unwrap(), b"abc");
    let snap = c.counters().take();
    assert_eq!((snap.total.requests, snap.total.retries, snap.total.errors), (3, 2, 0));
    // more failures than retries: the last error comes back, with its code
    s.state.fail_next.store(10, Ordering::SeqCst);
    assert!(matches!(c.get_range("a", 0, 1), Err(Error::Http { status: 503, code: Some(ref code), .. }) if code == "SlowDown"));
    let snap = c.counters().take();
    assert_eq!((snap.total.requests, snap.total.errors), (u64::from(config().retries) + 1, 1));
    s.state.fail_next.store(0, Ordering::SeqCst);
    // a connection dropped without an answer is retried
    s.state.drop_next.store(1, Ordering::SeqCst);
    assert_eq!(c.get_range("a", 3, 3).unwrap(), b"def");
}

#[test]
fn keep_alive_serves_many_range_reads_on_one_connection() {
    let s = Server::start();
    s.put("a", &[7u8; 4096]);
    let c = client(&s);
    for i in 0..20 {
        assert_eq!(c.get_range("a", i * 100, 100).unwrap().len(), 100);
    }
    c.head("a").unwrap();
    assert_eq!(s.state.accepted.load(Ordering::SeqCst), 1);
}

#[test]
fn an_unreachable_bucket_is_offline_not_missing() {
    // a port nothing listens on
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let c = Client::with_config(profile(format!("http://127.0.0.1:{port}")), config(), Arc::new(Counters::new())).unwrap();
    assert!(matches!(c.head("a"), Err(Error::Offline(_))), "{:?}", c.head("a"));
    // a name that can't resolve
    let c = Client::with_config(profile("https://bucket.invalid".into()), config(), Arc::new(Counters::new())).unwrap();
    assert!(matches!(c.get_range("a", 0, 1), Err(Error::Offline(_))));
    // connecting fails at once: not retried
    assert_eq!(c.counters().snapshot().total.retries, 0);
}

#[test]
fn a_server_that_stops_answering_times_out() {
    let s = Server::start();
    s.put("a", b"x");
    let c = client(&s);
    s.state.stall_next.store(1, Ordering::SeqCst);
    let t = Instant::now();
    assert!(matches!(c.get_range("a", 0, 1), Err(Error::Offline(_))));
    assert!(t.elapsed() < Duration::from_secs(10), "bounded by the idle timeout: {:?}", t.elapsed());
}

#[test]
fn get_to_file_streams_reports_progress_and_renames() {
    let s = Server::start();
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    s.put("big.raw", &data);
    let c = client(&s);
    let dir = tmp("dl");
    let dest = dir.join("big.raw");
    let mut seen = Vec::new();
    let meta = c.get_to_file("big.raw", &dest, &mut |done, total| seen.push((done, total)), &AtomicBool::new(false)).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    assert_eq!(meta.size, data.len() as u64);
    assert!(seen.windows(2).all(|w| w[0].0 <= w[1].0), "progress only grows");
    assert_eq!(seen.last(), Some(&(data.len() as u64, Some(data.len() as u64))));
    assert!(!dir.join("big.raw.partial").exists());
    let snap = c.counters().snapshot();
    let rec = snap.by_op.iter().find(|r| r.op == Some(OpKind::GetFile)).unwrap();
    assert_eq!(rec.bytes_down, data.len() as u64);
}

/// A client of `provider` at the test server (path-style, as the server reads requests).
fn client_of(s: &Server, provider: Provider) -> Client {
    let mut p = profile(s.endpoint());
    p.provider = provider;
    p.addressing = lightcraft_bucket::AddressingStyle::Path;
    Client::with_config(p, config(), Arc::new(Counters::new())).unwrap()
}

/// Reads ask for the object's checksums (`x-amz-checksum-mode: ENABLED`) only where the provider is known to take
/// the header, and only then is the answer's `x-amz-checksum-sha256` taken: the SHA-256 of the whole object, never a
/// multipart upload's composite. An upload carries `x-amz-checksum-sha256` only when asked to. A download can hash
/// what it writes.
#[test]
fn checksums_are_asked_for_and_sent_only_where_the_provider_takes_them() {
    use lightcraft_bucket::{CHECKSUM_MODE, CHECKSUM_SHA256};
    let data: Vec<u8> = (0..70_000u32).map(|i| (i % 249) as u8).collect();
    let sha256 = lightcraft_bucket::sigv4::sha256_hex(&data);
    for provider in [Provider::S3, Provider::R2, Provider::B2, Provider::Other] {
        let asks = provider.capabilities().checksum_mode;
        assert_eq!(asks, provider != Provider::Other, "{provider:?}");
        assert_eq!(provider.capabilities().checksum_sha256_put, asks, "{provider:?}");
        let s = Server::start();
        let c = client_of(&s, provider);
        let dir = tmp(&format!("checksum-{}", provider.name()));
        let src = dir.join("f");
        std::fs::write(&src, &data).unwrap();
        let put = |key: &str, checksum_sha256: bool| {
            let opts = PutOptions {
                content_type: "image/x-test",
                metadata: &[],
                if_none_match: false,
                checksum_sha256,
                payload_sha256: None,
                progress: None,
                cancel: None,
            };
            c.put_file_with(key, &src, &opts).unwrap();
            s.requests().iter().rev().find(|q| q.method == "PUT").unwrap().header(CHECKSUM_SHA256).map(str::to_string)
        };
        assert_eq!(put("plain", false), None, "{provider:?}: not sent unless asked to");
        let sent = put("k", true).expect("sent when the caller says the provider takes it");
        // (what the server keeps is what was sent: the same value read back below is the body's SHA-256)
        let head = c.head("k").unwrap().unwrap();
        let dest = dir.join("out");
        let got =
            c.get_to_file_with("k", &dest, &GetOptions { sha256: true, ..GetOptions::default() }, &mut |_, _| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(got.body_sha256.as_deref(), Some(sha256.as_str()), "{provider:?}: hashed as it was written");
        assert_eq!(c.get_to_file("k", &dest, &mut |_, _| {}, &AtomicBool::new(false)).unwrap().body_sha256, None, "only when asked");
        let reads: Vec<_> = s.requests().into_iter().filter(|q| q.method != "PUT").collect();
        assert_eq!(reads.len(), 3);
        for q in &reads {
            assert_eq!(q.header(CHECKSUM_MODE), asks.then_some("ENABLED"), "{provider:?} {}", q.method);
        }
        let expected = asks.then(|| sha256.clone());
        assert_eq!((head.checksum_sha256, got.checksum_sha256), (expected.clone(), expected), "{provider:?}");
        // a service that names no type (R2) and gives a plain SHA-256: taken
        s.state.objects.lock().unwrap().get_mut("k").unwrap().checksum = Some((sent.clone(), String::new()));
        assert_eq!(c.head("k").unwrap().unwrap().checksum_sha256, asks.then(|| sha256.clone()), "{provider:?}: no type header");
        // a wrong checksum is refused by the service and nothing is kept
        let wrong = PutOptions {
            content_type: "image/x-test",
            metadata: &[],
            if_none_match: false,
            checksum_sha256: true,
            payload_sha256: None,
            progress: None,
            cancel: None,
        };
        let other = dir.join("other");
        std::fs::write(&other, b"other bytes").unwrap();
        assert_eq!(
            c.put_file_with("fresh", &other, &wrong).unwrap().checksum_sha256.as_deref(),
            Some(lightcraft_bucket::sigv4::sha256_hex(b"other bytes").as_str())
        );
        // a multipart upload's checksum of checksums, by its type or by its `-<parts>`, is not the object's hash
        for (value, kind) in
            [(sent.clone(), "COMPOSITE"), (format!("{sent}-2"), "COMPOSITE"), (format!("{sent}-2"), ""), ("not base64".to_string(), "FULL_OBJECT")]
        {
            s.state.objects.lock().unwrap().get_mut("k").unwrap().checksum = Some((value.clone(), kind.to_string()));
            assert_eq!(c.head("k").unwrap().unwrap().checksum_sha256, None, "{provider:?} {value} {kind}");
        }
    }
}

/// A bounded whole download takes only the object version it names (`If-Match`) and never more than its byte limit:
/// a replaced or larger object is refused with nothing left behind.
#[test]
fn a_bounded_download_takes_only_that_version_within_its_size() {
    let s = Server::start();
    let etag = s.put("a.jpg", &[3u8; 5000]);
    let c = client(&s);
    let dir = tmp("bounded");
    let dest = dir.join("a.jpg");
    let get = |opts: GetOptions<'_>| c.get_to_file_with("a.jpg", &dest, &opts, &mut |_, _| {}, &AtomicBool::new(false));
    let r = get(GetOptions { if_match: Some(&etag), max_bytes: Some(4999), sha256: false });
    assert!(r.is_err(), "over the limit: {r:?}");
    assert!(!dest.exists() && !dir.join("a.jpg.partial").exists());
    s.put("a.jpg", &[4u8; 5000]);
    let r = get(GetOptions { if_match: Some(&etag), max_bytes: Some(5000), sha256: false });
    assert!(matches!(r, Err(Error::PreconditionFailed { .. })), "replaced since: {r:?}");
    assert!(!dest.exists() && !dir.join("a.jpg.partial").exists());
    get(GetOptions { if_match: None, max_bytes: Some(5000), sha256: false }).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), [4u8; 5000]);
}

#[test]
fn a_cancelled_or_broken_download_leaves_no_file() {
    let s = Server::start();
    s.put(&format!("{SLOW}a"), &[1u8; 2000]);
    s.put(&format!("{SHORT}a"), &[2u8; 2000]);
    s.put("ok", b"fine");
    let c = client(&s);
    let dir = tmp("cancel");
    // cancelled while the body trickles in
    let dest = dir.join("slow");
    let cancel = AtomicBool::new(false);
    let mut progress = |done: u64, _| {
        if done > 0 {
            cancel.store(true, Ordering::Relaxed);
        }
    };
    let r = c.get_to_file(&format!("{SLOW}a"), &dest, &mut progress, &cancel);
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert!(!dest.exists() && !dir.join("slow.partial").exists());
    // the server closes halfway through the body (every try): an error, nothing left behind
    let dest = dir.join("short");
    let r = c.get_to_file(&format!("{SHORT}a"), &dest, &mut |_, _| {}, &AtomicBool::new(false));
    assert!(matches!(r, Err(Error::Connection(_))), "{r:?}");
    assert!(!dest.exists() && !dir.join("short.partial").exists());
    // a missing object: not found, nothing left behind
    let dest = dir.join("missing");
    assert!(matches!(c.get_to_file("missing", &dest, &mut |_, _| {}, &AtomicBool::new(false)), Err(Error::NotFound { .. })));
    assert!(!dir.join("missing.partial").exists());
    // the same client still works afterwards
    assert_eq!(c.get_range("ok", 0, 4).unwrap(), b"fine");
}

/// An upload reports its progress as the body goes out, and a cancel raised in the middle of it
/// stops it at once and leaves no object; the same client uploads afterwards.
#[test]
fn an_upload_reports_progress_and_a_cancel_leaves_no_object() {
    let s = Server::start();
    s.state.slow_puts.store(true, Ordering::SeqCst);
    let c = client(&s);
    let dir = tmp("put-cancel");
    let src = dir.join("big");
    let data: Vec<u8> = (0..4_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &data).unwrap();
    let cancel = AtomicBool::new(false);
    let seen = std::sync::Mutex::new(Vec::new());
    let progress = |sent: u64, total: u64| {
        seen.lock().unwrap().push((sent, total));
        if sent >= 512 * 1024 {
            cancel.store(true, Ordering::Relaxed);
        }
    };
    let opts = PutOptions {
        content_type: "image/x-test",
        metadata: &[],
        if_none_match: false,
        checksum_sha256: false,
        payload_sha256: None,
        progress: Some(&progress),
        cancel: Some(&cancel),
    };
    let start = Instant::now();
    let r = c.put_file_with("big", &src, &opts);
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert!(start.elapsed() < Duration::from_secs(4), "the cancel stopped the upload ({:?})", start.elapsed());
    let seen = seen.lock().unwrap().clone();
    assert!(seen.iter().all(|(_, total)| *total == data.len() as u64), "the total is the file's length");
    assert!(seen.windows(2).all(|w| w[0].0 <= w[1].0), "progress only grows within a try");
    let last = seen.last().map_or(0, |p| p.0);
    assert!(last > 0 && last < data.len() as u64, "{last}");
    // (the server sees the connection close before the body ends)
    std::thread::sleep(Duration::from_millis(100));
    assert!(s.object("big").is_none(), "a cancelled upload leaves no object");
    s.state.slow_puts.store(false, Ordering::SeqCst);
    let done = std::sync::atomic::AtomicU64::new(0);
    let progress = |sent: u64, _: u64| done.store(sent, Ordering::Relaxed);
    let never = AtomicBool::new(false);
    let opts = PutOptions {
        content_type: "image/x-test",
        metadata: &[],
        if_none_match: false,
        checksum_sha256: false,
        payload_sha256: None,
        progress: Some(&progress),
        cancel: Some(&never),
    };
    c.put_file_with("big", &src, &opts).unwrap();
    assert_eq!(done.load(Ordering::Relaxed), data.len() as u64);
    assert_eq!(s.object("big").map(|o| o.data.len()), Some(data.len()));
}

#[test]
fn counters_attribute_requests_to_the_callers_label() {
    let s = Server::start();
    s.put("a", &[0u8; 100]);
    let c = client(&s);
    {
        let _g = c.counters().scope("thumbnail:a");
        c.head("a").unwrap();
        c.get_range("a", 0, 10).unwrap();
    }
    c.get_range("a", 0, 30).unwrap();
    let snap = c.counters().snapshot();
    let labelled: Vec<_> = snap.by_op.iter().filter(|r| r.label.as_deref() == Some("thumbnail:a")).collect();
    assert_eq!(labelled.iter().map(|r| r.requests).sum::<u64>(), 2);
    assert_eq!(labelled.iter().map(|r| r.bytes_down).sum::<u64>(), 10);
    assert_eq!(snap.total.bytes_down, 40);
    assert!(snap.total.wall > Duration::ZERO);
}

/// Plain `http://` goes only to this computer: any other host is refused before a client exists, so no request (and
/// no signature) ever crosses a network unencrypted.
#[test]
fn plain_http_is_refused_except_to_this_computer() {
    for refused in ["http://s3.example.com", "http://10.0.0.2:9000", "http://bucket.invalid"] {
        let e = Client::with_config(profile(refused.into()), config(), Arc::new(Counters::new())).err();
        assert!(matches!(&e, Some(Error::Config(m)) if m.contains("https")), "{refused}: {e:?}");
    }
    for allowed in ["http://127.0.0.1:9000", "http://localhost:9000", "http://[::1]:9000", "https://s3.example.com"] {
        assert!(Client::with_config(profile(allowed.into()), config(), Arc::new(Counters::new())).is_ok(), "{allowed}");
    }
}

/// A key with a `.` or `..` segment or a control character is refused before any request (an HTTP stack would
/// normalise it into another object's name); a listing leaves such keys out and counts them.
#[test]
fn keys_that_cant_be_named_safely_are_refused_and_left_out_of_listings() {
    let s = Server::start();
    s.put("photos/a.jpg", b"a");
    s.put("photos/../escape.jpg", b"x");
    s.put("photos/./b.jpg", b"x");
    s.put("photos/c\td.jpg", b"x");
    s.put("photos/sub/../d.jpg", b"x");
    let c = client(&s);
    let before = s.requests().len();
    for k in ["../x.jpg", "a/./b.jpg", "a/../b.jpg", "a\nb.jpg", ".", ""] {
        assert!(matches!(c.head(k), Err(Error::Config(_))), "{k:?}");
        assert!(matches!(c.get_range(k, 0, 1), Err(Error::Config(_))), "{k:?}");
    }
    assert_eq!(s.requests().len(), before, "nothing was sent");
    let page = c.list_all("photos/", None).unwrap();
    let keys: Vec<&str> = page.objects.iter().map(|o| o.key.as_str()).collect();
    assert_eq!(keys, ["photos/a.jpg"]);
    assert_eq!(page.skipped_keys, 4);
    // names that only look like dots are fine
    assert!(lightcraft_bucket::valid_key("a/..b/c.d/...jpg"));
}

/// The loopback check is on the host actually connected to, and strict: a bucket name can't turn `localhost` into
/// another host (plain http is path-style only), and names that only look like loopback are refused.
#[test]
fn plain_http_loopback_is_checked_on_the_connected_host_and_strictly() {
    use lightcraft_bucket::AddressingStyle;
    let mut virt = profile("http://localhost:9000".into());
    virt.addressing = AddressingStyle::VirtualHosted;
    assert!(matches!(Client::with_config(virt, config(), Arc::new(Counters::new())), Err(Error::Config(m)) if m.contains("path-style")));
    for host in ["localhost.evil.com", "127.0.0.1.nip.io", "notlocalhost", "0.0.0.0", "[::ffff:10.0.0.1]", "127.1"] {
        let e = Client::with_config(profile(format!("http://{host}:9000")), config(), Arc::new(Counters::new())).err();
        assert!(matches!(&e, Some(Error::Config(m)) if m.contains("https")), "{host}: {e:?}");
    }
    assert!(Client::with_config(profile("http://127.8.9.10:9000".into()), config(), Arc::new(Counters::new())).is_ok());
    // a bucket name that isn't a DNS-safe name is refused in the client too
    let mut odd = profile("http://127.0.0.1:9000".into());
    odd.bucket = "x.evil.com@127".into();
    assert!(matches!(Client::with_config(odd, config(), Arc::new(Counters::new())), Err(Error::Config(m)) if m.contains("bucket name")));
}

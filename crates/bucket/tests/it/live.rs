//! Live smoke tests against real buckets, ignored by default. They read the credentials file
//! (`~/.config/lightcraft-proto/credentials`, or `LIGHTCRAFT_BUCKET_CREDENTIALS`) and need its
//! profiles `s3-read`, `b2-read`, `r2-read` (read and list) and `s3-upload`, `b2-upload`,
//! `r2-write` (write). Each bucket must hold `_rig/test.txt` starting with `hello`. Run with:
//!
//! `cargo test -p lightcraft-bucket --test it live_ -- --ignored --nocapture --test-threads=1`
//!
//! The three `live_checksum…`, `live_wrong_checksum…` and `live_plain_head…` tests find out what each provider does
//! with the additional-checksum headers (sent whatever `Capabilities` say). They write small new objects, never over
//! one and never deleting, under `LIGHTCRAFT_LIVE_PREFIX` (default `_rig/checksum-test/`), and take the providers
//! named in `LIGHTCRAFT_LIVE_PROVIDERS` (default `s3,b2,r2`).
//!
//! Only profile names, providers, statuses and error codes are printed: never a secret, key id or
//! bucket name.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use lightcraft_bucket::{Client, Config, Counters, Error, load_profile};

fn credentials() -> Option<PathBuf> {
    std::env::var_os("LIGHTCRAFT_BUCKET_CREDENTIALS").map(PathBuf::from)
}

fn client(name: &str, counters: &Arc<Counters>) -> Client {
    let p = load_profile(credentials().as_deref(), name).unwrap_or_else(|e| panic!("profile {name}: {e}"));
    Client::with_config(p, Config::default(), counters.clone()).unwrap_or_else(|e| panic!("profile {name}: {e}"))
}

/// What a result was, for the report (no secrets in any `Error`).
fn outcome<T>(r: &Result<T, Error>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(Error::PreconditionFailed { code }) => format!("412 PreconditionFailed (code {code:?})"),
        Err(Error::Http { status, code, .. }) => format!("HTTP {status} (code {code:?})"),
        Err(Error::AccessDenied { code, .. }) => format!("403 AccessDenied (code {code:?})"),
        Err(e) => format!("error: {e}"),
    }
}

#[test]
#[ignore = "live: needs the credentials file and network"]
fn live_read_profiles() {
    let counters = Arc::new(Counters::new());
    let mut failed = Vec::new();
    for name in ["s3-read", "b2-read", "r2-read"] {
        // one provider's failure doesn't hide the others' results
        if let Err(e) = std::panic::catch_unwind(|| read_one(name, &counters)) {
            failed.push((name, e.downcast_ref::<String>().cloned().unwrap_or_default()));
        }
    }
    report(&counters);
    assert!(failed.is_empty(), "{failed:#?}");
}

fn read_one(name: &str, counters: &Arc<Counters>) {
    {
        let c = client(name, counters);
        let _label = counters.scope(format!("smoke:{name}"));
        let page = c.list("_rig/", Some('/'), None).unwrap_or_else(|e| panic!("{name} list: {e}"));
        let keys: Vec<&str> = page.objects.iter().map(|o| o.key.as_str()).collect();
        println!("{name}: list _rig/ -> {} objects {keys:?}, prefixes {:?}, more: {}", keys.len(), page.common_prefixes, page.next_token.is_some());
        if !keys.contains(&"_rig/test.txt") {
            let top = c.list("", Some('/'), None).map(|p| (p.objects.len(), p.common_prefixes));
            let head = c.head("_rig/test.txt").map(|m| m.map(|m| m.size));
            panic!("{name}: _rig/test.txt not listed; top level {top:?}; head {head:?}");
        }
        let listed_etag = page.objects.iter().find(|o| o.key == "_rig/test.txt").map(|o| o.etag.clone()).unwrap_or_default();
        let meta = c.head("_rig/test.txt").unwrap_or_else(|e| panic!("{name} head: {e}")).unwrap_or_else(|| panic!("{name}: no _rig/test.txt"));
        println!(
            "{name}: head -> size {}, etag {:?} (list etag equal: {}), content-type {:?}, last-modified {:?}",
            meta.size,
            meta.etag,
            meta.etag == listed_etag,
            meta.content_type,
            meta.last_modified
        );
        let bytes = c.get_range("_rig/test.txt", 0, 5).unwrap_or_else(|e| panic!("{name} range: {e}"));
        assert_eq!(bytes, b"hello", "{name}");
        let again = c.get_range_if_match("_rig/test.txt", &meta.etag, 0, 5);
        assert!(again.is_ok(), "{name} if-match: {}", outcome(&again));
        let stale = c.get_range_if_match("_rig/test.txt", "0123456789abcdef0123456789abcdef", 0, 5);
        println!("{name}: range with a wrong If-Match -> {}", outcome(&stale));
        assert!(matches!(stale, Err(Error::PreconditionFailed { .. })), "{name}");
        let missing = c.get_range("_rig/no-such-key-for-the-smoke-test", 0, 5);
        println!("{name}: missing key get -> {:?}", missing.as_ref().err());
        assert!(matches!(missing, Err(Error::NotFound { .. })), "{name}");
        assert_eq!(c.head("_rig/no-such-key-for-the-smoke-test").ok(), Some(None), "{name}");
    }
}

#[test]
#[ignore = "live: needs the credentials file and network; writes _rig/client-test/<provider>.txt"]
fn live_write_profiles() {
    let counters = Arc::new(Counters::new());
    let dir = std::env::temp_dir().join(format!("lc-bucket-live-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (write, read, provider) in [("s3-upload", "s3-read", "s3"), ("b2-upload", "b2-read", "b2"), ("r2-write", "r2-read", "r2")] {
        let w = client(write, &counters);
        let r = client(read, &counters);
        let _label = counters.scope(format!("smoke:{write}"));
        let key = format!("_rig/client-test/{provider}.txt");
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let first = format!("first {stamp}\n");
        let src = dir.join(format!("{provider}.txt"));
        std::fs::write(&src, &first).unwrap();
        let meta = [("smoke-test".to_string(), "lightcraft-bucket".to_string())];
        let put = w.put_file(&key, &src, "text/plain", &meta, false);
        println!("{write}: put {key} -> {} etag {:?}", outcome(&put), put.as_ref().ok().and_then(|p| p.etag.clone()));
        assert!(put.is_ok(), "{write}");
        let put = put.as_ref().ok().cloned();
        let back = r.get_range(&key, 0, first.len() as u64).unwrap_or_else(|e| panic!("{read} read back: {e}"));
        assert_eq!(back, first.as_bytes(), "{read}");
        let head = r.head(&key).unwrap_or_else(|e| panic!("{read} head: {e}")).unwrap_or_else(|| panic!("{read}: no {key}"));
        println!(
            "{read}: head of the upload -> etag {:?} (put's: {}), metadata {:?}",
            head.etag,
            put.and_then(|p| p.etag) == Some(head.etag.clone()),
            head.metadata
        );
        let matching = r.get_range_if_match(&key, &head.etag, 0, 5);
        let stale = r.get_range_if_match(&key, "0123456789abcdef0123456789abcdef", 0, 5);
        println!("{read}: If-Match with its etag -> {}, with a wrong one -> {}", outcome(&matching), outcome(&stale));
        assert!(matching.is_ok() && matches!(stale, Err(Error::PreconditionFailed { .. })), "{read}");
        // a write-only key can't read: what does it say?
        let w_read = w.get_range(&key, 0, 1);
        println!("{write}: reading with the write key -> {}", outcome(&w_read));
        // the second, conditional PUT of the same key
        let second = format!("second {stamp}\n");
        std::fs::write(&src, &second).unwrap();
        let cond = w.put_file(&key, &src, "text/plain", &[], true);
        let after = r.get_range(&key, 0, 64).unwrap_or_default();
        let verdict = match (&cond, after == second.as_bytes()) {
            (Err(Error::PreconditionFailed { .. }), false) => "HONOURED (412, object kept)",
            (Ok(_), true) => "SILENTLY IGNORED (200, object replaced)",
            (Err(_), false) => "REJECTED WITH AN ERROR (object kept)",
            (Err(_), true) => "ERROR BUT OBJECT REPLACED",
            (Ok(_), false) => "200 BUT OBJECT NOT REPLACED",
        };
        println!("{write}: If-None-Match: * on an existing key -> {} => {verdict}", outcome(&cond));
    }
    let _ = std::fs::remove_dir_all(&dir);
    report(&counters);
}

/// (write profile, read profile) of each provider asked for (`LIGHTCRAFT_LIVE_PROVIDERS`, default all three).
fn providers() -> Vec<(&'static str, &'static str, &'static str)> {
    let asked = std::env::var("LIGHTCRAFT_LIVE_PROVIDERS").unwrap_or_else(|_| "s3,b2,r2".into());
    [("s3", "s3-upload", "s3-read"), ("b2", "b2-upload", "b2-read"), ("r2", "r2-write", "r2-read")]
        .into_iter()
        .filter(|(p, _, _)| asked.split(',').any(|a| a.trim() == *p))
        .collect()
}

/// A key of this run's own under the test prefix (`LIGHTCRAFT_LIVE_PREFIX`): never one that exists.
fn fresh_key(provider: &str, what: &str) -> String {
    let prefix = std::env::var("LIGHTCRAFT_LIVE_PREFIX").unwrap_or_else(|_| "_rig/checksum-test/".into());
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{prefix}{provider}-{what}-{stamp}.bin")
}

/// About 1 KB of this run's own content, in a file.
fn small_file(name: &str) -> (PathBuf, Vec<u8>) {
    let dir = std::env::temp_dir().join(format!("lc-bucket-live-checksum-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut data = format!("lightcraft checksum probe {name} {stamp}\n").into_bytes();
    data.extend((0..1000u32).map(|i| (i % 251) as u8));
    let path = dir.join(name);
    std::fs::write(&path, &data).unwrap();
    (path, data)
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// A probe's status, or the error it was answered with (no secrets in any `Error`).
fn status(r: &Result<(u16, Vec<(String, String)>), Error>) -> String {
    match r {
        Ok((status, _)) => format!("HTTP {status}"),
        Err(Error::NotFound { .. }) => "404 NotFound".into(),
        Err(_) => outcome(r),
    }
}

/// `HEAD` of `key` with `x-amz-checksum-mode: ENABLED`, reported: the status, and which checksum headers came back.
fn head_with_mode(c: &Client, who: &str, key: &str, ours: Option<&str>) -> Result<(u16, Vec<(String, String)>), Error> {
    use lightcraft_bucket::{CHECKSUM_MODE, CHECKSUM_MODE_ENABLED, CHECKSUM_SHA256, CHECKSUM_TYPE};
    let r = c.probe(key, &[(CHECKSUM_MODE.to_string(), CHECKSUM_MODE_ENABLED.to_string())], None);
    let theirs = r.as_ref().ok().and_then(|(_, h)| header(h, CHECKSUM_SHA256).map(str::to_string));
    let kind = r.as_ref().ok().and_then(|(_, h)| header(h, CHECKSUM_TYPE).map(str::to_string));
    println!(
        "{who}: HEAD with {CHECKSUM_MODE}: {CHECKSUM_MODE_ENABLED} -> {}; {CHECKSUM_SHA256} returned: {}; {CHECKSUM_TYPE}: {kind:?}; equals ours: {}",
        status(&r),
        theirs.is_some(),
        match (&theirs, ours) {
            (Some(t), Some(o)) => (t == o).to_string(),
            _ => "n/a".into(),
        }
    );
    r
}

/// What each provider does with an upload that carries its SHA-256 and a `HEAD` that asks for checksums. Nothing is
/// asserted of the provider: the lines printed are the result. One provider's failure doesn't hide the others'.
#[test]
#[ignore = "live: needs the credentials file and network; writes one new ~1 KB object per provider under LIGHTCRAFT_LIVE_PREFIX"]
fn live_checksum_roundtrip() {
    use lightcraft_bucket::CHECKSUM_SHA256;
    let counters = Arc::new(Counters::new());
    for (provider, write, read) in providers() {
        let ran = std::panic::catch_unwind(|| {
            let (w, r) = (client(write, &counters), client(read, &counters));
            let (src, data) = small_file(&format!("{provider}-roundtrip"));
            let ours = lightcraft_bucket::sha256_base64(&data);
            let key = fresh_key(provider, "roundtrip");
            let put = w.probe(&key, &[(CHECKSUM_SHA256.to_string(), ours.clone())], Some(&src));
            let echoed = put.as_ref().ok().and_then(|(_, h)| header(h, CHECKSUM_SHA256)).map(|v| v == ours);
            println!("{write}: PUT with {CHECKSUM_SHA256} -> {}; the answer repeats it: {echoed:?}", status(&put));
            head_with_mode(&r, read, &key, Some(&ours)).ok();
        });
        if ran.is_err() {
            println!("{provider}: not run to its end (see the panic above)");
        }
    }
}

/// What each provider does with an upload whose `x-amz-checksum-sha256` is not its body's: a conforming one answers
/// 400 `BadDigest` and keeps no object. Printed, not asserted.
#[test]
#[ignore = "live: needs the credentials file and network; may write one new ~1 KB object per provider under LIGHTCRAFT_LIVE_PREFIX"]
fn live_wrong_checksum_is_refused() {
    use lightcraft_bucket::CHECKSUM_SHA256;
    let counters = Arc::new(Counters::new());
    for (provider, write, read) in providers() {
        let ran = std::panic::catch_unwind(|| {
            let (w, r) = (client(write, &counters), client(read, &counters));
            let (src, _) = small_file(&format!("{provider}-wrong"));
            let wrong = lightcraft_bucket::sha256_base64(b"not the body");
            let key = fresh_key(provider, "wrong");
            let put = w.probe(&key, &[(CHECKSUM_SHA256.to_string(), wrong)], Some(&src));
            println!("{write}: PUT with a wrong {CHECKSUM_SHA256} -> {}", status(&put));
            let there = r.probe(&key, &[], None);
            let verdict = match (&put, &there) {
                (Err(_), Err(Error::NotFound { .. })) => "REFUSED, no object",
                (Err(_), Ok(_)) => "REFUSED BUT AN OBJECT EXISTS",
                (Ok(_), Ok(_)) => "ACCEPTED: the header is not checked",
                (Ok(_), Err(Error::NotFound { .. })) => "ANSWERED 2xx BUT NO OBJECT",
                _ => "the lookup after it failed",
            };
            println!("{read}: HEAD of that key -> {} => {verdict}", status(&there));
        });
        if ran.is_err() {
            println!("{provider}: not run to its end (see the panic above)");
        }
    }
}

/// What each provider answers a `HEAD` of an existing object (`_rig/test.txt`) that asks for checksums: an error
/// status here means the header must never be sent there. Printed, not asserted.
#[test]
#[ignore = "live: needs the credentials file and network"]
fn live_plain_head_has_no_checksum_error() {
    let counters = Arc::new(Counters::new());
    for (provider, _, read) in providers() {
        let ran = std::panic::catch_unwind(|| {
            let r = client(read, &counters);
            let plain = r.probe("_rig/test.txt", &[], None);
            println!("{read}: HEAD without the header -> {}", status(&plain));
            head_with_mode(&r, read, "_rig/test.txt", None).ok();
        });
        if ran.is_err() {
            println!("{provider}: not run to its end (see the panic above)");
        }
    }
}

fn report(counters: &Counters) {
    let snap = counters.snapshot();
    for r in &snap.by_op {
        println!(
            "counters {:<24} {:<9} requests {:>3} retries {} errors {} down {:>6} B up {:>5} B wall {:>7.1} ms",
            r.label.as_deref().unwrap_or("-"),
            r.op.map(|o| o.name()).unwrap_or("-"),
            r.requests,
            r.retries,
            r.errors,
            r.bytes_down,
            r.bytes_up,
            r.wall.as_secs_f64() * 1000.0
        );
    }
    let t = &snap.total;
    println!(
        "counters TOTAL requests {} retries {} errors {} down {} B up {} B wall {:.1} ms",
        t.requests,
        t.retries,
        t.errors,
        t.bytes_down,
        t.bytes_up,
        t.wall.as_secs_f64() * 1000.0
    );
}

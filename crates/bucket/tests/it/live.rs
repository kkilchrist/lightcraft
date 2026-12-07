//! Live smoke tests against real buckets, ignored by default. They read the credentials file
//! (`~/.config/lightcraft-proto/credentials`, or `LIGHTCRAFT_BUCKET_CREDENTIALS`) and need its
//! profiles `s3-read`, `b2-read`, `r2-read` (read and list) and `s3-upload`, `b2-upload`,
//! `r2-write` (write). Each bucket must hold `_rig/test.txt` starting with `hello`. Run with:
//!
//! `cargo test -p lightcraft-bucket --test it live_ -- --ignored --nocapture --test-threads=1`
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

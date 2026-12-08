//! The uploader against the in-memory S3-compatible server of `lightcraft-bucket`'s tests (the same file, so both
//! crates test against one server).

#[path = "../../../bucket/tests/it/server.rs"]
mod server;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use lightcraft_bucket::{Client, Config, Counters, Credentials, OpKind, Profile, Provider, Secret};
use lightcraft_bucket_upload::{
    Check, LABEL, MANIFESTS, Options, Outcome, Progress, Source, UploadError, Uploader, VERIFY_LABEL, hash_file, object_key, percent_encode,
};
use md5::Digest;
use server::{BUCKET, FORBIDDEN, Server};

const SECRET: &str = "UploadSecret/with+chars=EXAMPLE";

fn md5_hex(data: &[u8]) -> String {
    md5::Md5::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// A server whose ETags are the MD5 of the bytes, as S3's are for a simple upload.
fn server() -> Server {
    let s = Server::start();
    *s.state.etag_of.lock().unwrap() = Some(md5_hex);
    s
}

fn client(s: &Server) -> Client {
    let credentials = Credentials { key_id: "UPLOADKEYID".into(), secret: Secret::new(SECRET) };
    let profile = Profile::new(Provider::Other, Some(s.endpoint()), "us-east-1", BUCKET, credentials);
    let config = Config { retries: 1, backoff: std::time::Duration::from_millis(5), ..Config::default() };
    Client::with_config(profile, config, Arc::new(Counters::new())).unwrap()
}

fn opts(conditional_put: bool) -> Options {
    Options {
        prefix: "lib/".into(),
        conditional_put,
        parallel: 3,
        work_dir: None,
        read_back_limit: lightcraft_bucket_upload::READ_BACK_LIMIT,
        checksum_sha256: false,
    }
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lc-upload-it-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Three files of their own content, one with a name outside ASCII.
fn files(dir: &Path) -> Vec<Source> {
    let names = ["DSC0001.ARW", "DSC0001.HIF", "Été 写真.jpg"];
    names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let p = dir.join(n);
            let data: Vec<u8> = (0..(50_000 + i * 1000)).map(|j| ((j * (i + 3)) % 251) as u8).collect();
            std::fs::write(&p, data).unwrap();
            Source { path: p, name: n.to_string(), captured: Some(format!("2026-12-0{}T10:00:00", i + 1)) }
        })
        .collect()
}

fn none(_: Progress) {}

fn keys_under(s: &Server, prefix: &str) -> Vec<String> {
    s.state.objects.lock().unwrap().keys().filter(|k| k.starts_with(prefix)).cloned().collect()
}

fn puts(s: &Server) -> usize {
    s.requests().iter().filter(|r| r.method == "PUT").count()
}

/// Each file goes to `originals/<2 hex>/<sha256>.<ext>` under the prefix with its name, capture date and hash as
/// metadata, verified; then one manifest lists them all.
#[test]
fn files_are_named_by_content_with_metadata_and_a_manifest() {
    let s = server();
    let c = client(&s);
    let dir = tmp("names");
    let sources = files(&dir);
    let up = Uploader::new(&c, Some(&c), opts(true)).unwrap().with_counters(c.counters().clone());
    let r = up.run(&sources, &none, &AtomicBool::new(false));
    assert_eq!(r.count(Outcome::Uploaded), 3, "{:?}", r.files);
    for (src, done) in sources.iter().zip(&r.files) {
        let done = done.as_ref().unwrap();
        let h = hash_file(&src.path, &AtomicBool::new(false)).unwrap();
        let ext = src.name.rsplit('.').next().unwrap().to_lowercase();
        assert_eq!(done.key, format!("lib/originals/{}/{}.{ext}", &h.sha256[..2], h.sha256));
        assert_eq!(done.key, object_key("lib/", &h.sha256, &src.name));
        assert!(done.verified && done.md5_checked, "{done:?}");
        let obj = s.object(&done.key).unwrap();
        assert_eq!(obj.data, std::fs::read(&src.path).unwrap());
        let meta = |k: &str| obj.meta.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(meta("original-name"), Some(percent_encode(&src.name)));
        assert_eq!(meta("capture-date"), src.captured);
        assert_eq!(meta("content-sha256"), Some(h.sha256.clone()));
    }
    // the non-ASCII name went as percent escapes
    let odd = s.object(&r.files[2].as_ref().unwrap().key).unwrap();
    assert!(odd.meta.iter().any(|(k, v)| k == "original-name" && v.contains("%C3%89t%C3%A9")), "{:?}", odd.meta);
    // the manifest: written once, after the files, listing them
    let manifest = r.manifest.clone().unwrap();
    assert!(manifest.starts_with(&format!("lib/{MANIFESTS}")) && manifest.ends_with(".json"), "{manifest}");
    let last_put = s.requests().into_iter().rfind(|q| q.method == "PUT").unwrap();
    assert!(last_put.target.contains("manifests"), "the manifest is written last");
    let m: serde_json::Value = serde_json::from_slice(&s.object(&manifest).unwrap().data).unwrap();
    let listed: Vec<&str> = m["files"].as_array().unwrap().iter().map(|f| f["key"].as_str().unwrap()).collect();
    let keys: Vec<&str> = r.files.iter().map(|f| f.as_ref().unwrap().key.as_str()).collect();
    assert_eq!(listed, keys);
    assert_eq!(m["files"][2]["name"], "Été 写真.jpg");
    assert_eq!(m["files"][0]["size"], 50_000);
    // requests are counted under the upload labels
    let snap = c.counters().snapshot();
    let under =
        |op, label: &str| snap.by_op.iter().filter(|x| x.op == Some(op) && x.label.as_deref() == Some(label)).map(|x| x.requests).sum::<u64>();
    assert_eq!(under(OpKind::Put, LABEL), 4);
    assert!(under(OpKind::Head, VERIFY_LABEL) >= 6);
    assert_eq!(snap.by_op.iter().filter(|x| x.label.is_none()).count(), 0, "{snap:?}");
}

/// Running the same files again sends nothing and writes no manifest: every file is `skipped`.
#[test]
fn a_rerun_uploads_nothing() {
    let s = server();
    let c = client(&s);
    let dir = tmp("rerun");
    let sources = files(&dir);
    let up = Uploader::new(&c, Some(&c), opts(true)).unwrap();
    let first = up.run(&sources, &none, &AtomicBool::new(false));
    assert_eq!(first.count(Outcome::Uploaded), 3);
    let (puts_before, manifests) = (puts(&s), keys_under(&s, "lib/manifests/"));
    let again = up.run(&sources, &none, &AtomicBool::new(false));
    assert_eq!(again.count(Outcome::Skipped), 3, "{:?}", again.files);
    assert!(again.files.iter().all(|f| f.as_ref().is_ok_and(|d| d.verified && d.md5_checked)));
    assert_eq!(puts(&s), puts_before, "nothing sent");
    assert!(again.manifest.is_none());
    assert_eq!(keys_under(&s, "lib/manifests/"), manifests);
}

/// An object already at a file's name with another size (or MD5) is never replaced: the file fails with a conflict.
#[test]
fn an_object_of_the_same_name_that_differs_is_a_conflict_and_kept() {
    let s = server();
    let c = client(&s);
    let dir = tmp("conflict");
    let sources = files(&dir);
    let h = hash_file(&sources[0].path, &AtomicBool::new(false)).unwrap();
    let key = object_key("lib/", &h.sha256, &sources[0].name);
    s.put(&key, b"something else");
    let up = Uploader::new(&c, Some(&c), opts(true)).unwrap();
    let r = up.upload_file(&sources[0], &|_, _| {}, &AtomicBool::new(false));
    assert!(matches!(r, Err(UploadError::Conflict { .. })), "{r:?}");
    assert_eq!(s.object(&key).unwrap().data, b"something else");
    assert_eq!(puts(&s), 0);
    // the same size but another MD5
    let same_size = vec![0u8; h.size as usize];
    s.put(&key, &same_size);
    assert!(matches!(up.upload_file(&sources[0], &|_, _| {}, &AtomicBool::new(false)), Err(UploadError::Conflict { .. })));
    assert_eq!(puts(&s), 0);
}

/// A bucket that stored one byte short, or reports another MD5, fails the file's verification.
#[test]
fn a_bucket_that_reports_another_size_or_md5_fails_verification() {
    let s = server();
    let c = client(&s);
    let dir = tmp("verify");
    let sources = files(&dir);
    let up = Uploader::new(&c, Some(&c), opts(true)).unwrap();
    s.state.truncate_puts.store(true, Ordering::SeqCst);
    let r = up.upload_file(&sources[0], &|_, _| {}, &AtomicBool::new(false));
    assert!(matches!(&r, Err(UploadError::Verify { what, .. }) if what.contains("bytes")), "{r:?}");
    s.state.truncate_puts.store(false, Ordering::SeqCst);
    // an ETag of an MD5's shape that isn't the file's (an encrypted bucket's) isn't a failure: verified another way
    *s.state.lie_etag.lock().unwrap() = Some("0123456789abcdef0123456789abcdef".into());
    let r = up.upload_file(&sources[1], &|_, _| {}, &AtomicBool::new(false)).unwrap();
    assert!(r.verified && r.check != Check::Md5, "{r:?}");
    // a run with failed files still lists what is in the bucket, and reports the failures
    *s.state.lie_etag.lock().unwrap() = None;
    let r = up.run(&sources, &none, &AtomicBool::new(false));
    assert_eq!(r.failed(), 1, "the truncated object stays a conflict: {:?}", r.files);
    assert!(r.manifest.is_some());
}

/// Cancelling in the middle of a run stops the upload in flight and writes no manifest.
#[test]
fn a_cancel_mid_upload_leaves_no_manifest() {
    let s = server();
    s.state.slow_puts.store(true, Ordering::SeqCst);
    let c = client(&s);
    let dir = tmp("cancel");
    let big = dir.join("BIG.ARW");
    std::fs::write(&big, vec![7u8; 3_000_000]).unwrap();
    let mut sources = vec![Source::new(&big)];
    sources.extend(files(&dir));
    let cancel = AtomicBool::new(false);
    let seen = Mutex::new(Vec::<String>::new());
    let progress = |p: Progress| {
        seen.lock().unwrap().push(format!("{} {} {}/{}", p.index, p.key, p.done, p.total));
        if p.index == 0 && p.done >= 256 * 1024 && p.done < p.total {
            cancel.store(true, Ordering::Relaxed);
        }
    };
    let up = Uploader::new(&c, Some(&c), Options { parallel: 1, ..opts(true) }).unwrap();
    let r = up.run(&sources, &progress, &cancel);
    assert!(r.cancelled);
    assert!(matches!(r.files[0], Err(UploadError::Cancelled)), "{:?}", r.files[0]);
    assert!(r.files[1..].iter().all(|f| matches!(f, Err(UploadError::Cancelled))), "nothing after the cancel starts");
    assert!(r.manifest.is_none());
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(keys_under(&s, "lib/").is_empty(), "{:?}", keys_under(&s, "lib/"));
    assert!(!seen.lock().unwrap().is_empty());
}

/// On a provider without conditional writes (B2) `If-None-Match` is never sent: existence is checked with the read
/// client instead. Without a read client there, the uploader refuses to start.
#[test]
fn a_provider_without_conditional_writes_never_gets_if_none_match() {
    let s = server();
    s.state.no_conditional_put.store(true, Ordering::SeqCst);
    let c = client(&s);
    let dir = tmp("b2");
    let sources = files(&dir);
    let mut b2 = Options::new(Provider::B2, "lib/");
    assert!(!b2.conditional_put);
    b2.parallel = 2;
    let up = Uploader::new(&c, Some(&c), b2.clone()).unwrap();
    let r = up.run(&sources, &none, &AtomicBool::new(false));
    assert_eq!(r.count(Outcome::Uploaded), 3, "{:?}", r.files);
    assert!(r.manifest.is_some());
    assert_eq!(up.run(&sources, &none, &AtomicBool::new(false)).count(Outcome::Skipped), 3);
    assert!(s.requests().iter().all(|q| q.header("if-none-match").is_none()));
    assert!(matches!(Uploader::new(&c, None, b2), Err(UploadError::Config(_))));
    // (S3 and R2 do send it)
    assert!(Options::new(Provider::S3, "").conditional_put && Options::new(Provider::R2, "").conditional_put);
}

/// Without a read client (an upload-only key) a provider's conditional write still keeps an existing object: the
/// file counts as skipped, unverified.
#[test]
fn without_a_reader_a_conditional_write_keeps_an_existing_object() {
    let s = server();
    let c = client(&s);
    let dir = tmp("noreader");
    let sources = files(&dir);
    let up = Uploader::new(&c, None, opts(true)).unwrap();
    let first = up.upload_file(&sources[0], &|_, _| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!((first.outcome, first.verified, first.md5_checked), (Outcome::Uploaded, true, true), "the PUT's ETag is checked");
    let again = up.upload_file(&sources[0], &|_, _| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!((again.outcome, again.verified), (Outcome::Skipped, false));
    assert!(s.requests().iter().all(|q| q.method == "PUT"), "no lookups without a reader");
}

/// The secret never shows in an error or a progress report, whatever fails.
#[test]
fn the_secret_never_appears_in_errors_or_progress() {
    let s = server();
    let c = client(&s);
    let dir = tmp("secret");
    let sources = files(&dir);
    let seen = Mutex::new(Vec::<String>::new());
    let progress = |p: Progress| seen.lock().unwrap().push(format!("{p:?}"));
    let mut texts = Vec::new();
    // refused by the bucket (403 everywhere under the prefix), unreachable, and a verification failure
    let up = Uploader::new(&c, Some(&c), Options { prefix: FORBIDDEN.into(), ..opts(true) }).unwrap();
    let r = up.run(&sources, &progress, &AtomicBool::new(false));
    assert_eq!(r.failed(), 3);
    texts.extend(r.files.iter().map(|f| format!("{:?} {}", f, f.as_ref().err().map(ToString::to_string).unwrap_or_default())));
    let dead = {
        let credentials = Credentials { key_id: "UPLOADKEYID".into(), secret: Secret::new(SECRET) };
        let profile = Profile::new(Provider::Other, Some("http://127.0.0.1:9".into()), "us-east-1", BUCKET, credentials);
        Client::with_config(profile, Config { retries: 0, ..Config::default() }, Arc::new(Counters::new())).unwrap()
    };
    let up = Uploader::new(&dead, Some(&dead), opts(true)).unwrap();
    let r = up.run(&sources[..1], &progress, &AtomicBool::new(false));
    assert_eq!(r.failed(), 1);
    texts.extend(r.files.iter().map(|f| format!("{f:?} {}", f.as_ref().err().map(ToString::to_string).unwrap_or_default())));
    s.state.truncate_puts.store(true, Ordering::SeqCst);
    let up = Uploader::new(&c, Some(&c), opts(true)).unwrap();
    let r = up.run(&sources, &progress, &AtomicBool::new(false));
    texts.extend(r.files.iter().map(|f| format!("{f:?}")));
    texts.extend(seen.lock().unwrap().iter().cloned());
    assert!(texts.len() > 6);
    for t in &texts {
        assert!(!t.contains(SECRET) && !t.contains("UploadSecret"), "{t}");
    }
}

/// A client of `provider` at the test server (path-style, as the server reads requests).
fn client_of(s: &Server, provider: Provider) -> Client {
    let credentials = Credentials { key_id: "UPLOADKEYID".into(), secret: Secret::new(SECRET) };
    let mut profile = Profile::new(provider, Some(s.endpoint()), "us-east-1", BUCKET, credentials);
    profile.addressing = lightcraft_bucket::AddressingStyle::Path;
    Client::with_config(profile, Config { retries: 1, ..Config::default() }, Arc::new(Counters::new())).unwrap()
}

/// The local file is read again for its MD5 only where the ETag is all there is to tell an object by: an object
/// that was at the key already with no SHA-256 of the service's own (from before uploads carried one), or a provider
/// that is sent none. A new upload is told by the service's SHA-256 (from the lookup, or without a reader from the
/// upload's own answer), whatever its ETag looks like.
#[test]
fn the_files_md5_is_read_only_where_the_etag_is_all_there_is() {
    let s = server();
    let c = client_of(&s, Provider::S3);
    let dir = tmp("lazyMd5");
    let sources = files(&dir);
    let never = AtomicBool::new(false);
    let with = |conditional_put: bool, prefix: &str| Options { conditional_put, ..Options::new(Provider::S3, prefix) };
    let up = Uploader::new(&c, Some(&c), with(false, "lib/")).unwrap();
    let sent = up.upload_file(&sources[0], &|_, _| {}, &never).unwrap();
    let again = up.upload_file(&sources[0], &|_, _| {}, &never).unwrap();
    assert_eq!((sent.outcome, sent.check, sent.md5_checked), (Outcome::Uploaded, Check::Sha256Provider, false));
    assert_eq!((again.outcome, again.check), (Outcome::Skipped, Check::Sha256Provider));
    assert_eq!(up.md5_reads(), 0, "the service's SHA-256 told both");
    // an object from before uploads carried a checksum: its ETag is what there is
    let h = hash_file(&sources[1].path, &never).unwrap();
    s.put(&up.key_for(&h.sha256, &sources[1].name), &std::fs::read(&sources[1].path).unwrap());
    let found = up.upload_file(&sources[1], &|_, _| {}, &never).unwrap();
    assert_eq!((found.outcome, found.check, found.md5_checked), (Outcome::Skipped, Check::Md5, true));
    assert_eq!(up.md5_reads(), 1);
    // without a reader the upload's own answer says the service checked the SHA-256
    let blind = Uploader::new(&c, None, with(true, "blind/")).unwrap();
    let unseen = blind.upload_file(&sources[2], &|_, _| {}, &never).unwrap();
    assert_eq!((unseen.outcome, unseen.check, unseen.verified), (Outcome::Uploaded, Check::Sha256Provider, true));
    assert_eq!(blind.md5_reads(), 0);
    // a provider that is sent no checksum: by its ETag, as ever, with and without a reader
    let plain = client_of(&s, Provider::Other);
    for (reader, prefix) in [(Some(&plain as &dyn lightcraft_bucket_upload::Reader), "other/"), (None, "other-blind/")] {
        let old = Uploader::new(&plain, reader, Options { conditional_put: true, ..Options::new(Provider::Other, prefix) }).unwrap();
        let done = old.upload_file(&sources[2], &|_, _| {}, &never).unwrap();
        assert_eq!((done.outcome, done.check, old.md5_reads()), (Outcome::Uploaded, Check::Md5, 1), "{prefix}");
        assert!(!s.requests().iter().any(|q| q.target.contains(prefix) && q.header("x-amz-checksum-sha256").is_some()), "{prefix}");
    }
}

/// A file is hashed once, by whoever names it: the upload is signed for that SHA-256 (and carries it as its checksum
/// where the provider takes one) without reading the file a second time. The read that sends it hashes it as it
/// goes, and a file that is no longer those bytes is never sent whole: reported as damaged, never retried, nothing
/// stored. That doesn't depend on the bucket: an endpoint that would store any body it is sent gets none to store.
/// One whose size changed isn't even sent.
#[test]
fn a_file_that_changed_since_it_was_hashed_is_never_sent_whole() {
    for (provider, lenient) in [(Provider::S3, false), (Provider::Other, false), (Provider::S3, true), (Provider::Other, true)] {
        let s = server();
        s.state.accept_any_body.store(lenient, Ordering::SeqCst);
        let c = client_of(&s, provider);
        let dir = tmp(&format!("damaged-{}", provider.name()));
        let sources = files(&dir);
        let never = AtomicBool::new(false);
        let up = Uploader::new(&c, Some(&c), Options { conditional_put: false, ..Options::new(provider, "lib/") }).unwrap();
        let hashed = hash_file(&sources[0].path, &never).unwrap();
        let key = up.key_for(&hashed.sha256, &sources[0].name);
        // the same size, other bytes
        let mut bytes = std::fs::read(&sources[0].path).unwrap();
        bytes[100] ^= 0xff;
        std::fs::write(&sources[0].path, &bytes).unwrap();
        let refused = up.upload(&sources[0], &hashed, &key, &|_, _| {}, &never);
        assert!(matches!(&refused, Err(UploadError::Damaged { .. })), "{provider:?} {lenient}: {refused:?}");
        assert!(refused.unwrap_err().to_string().contains("damaged"));
        let before = puts(&s);
        assert!(before <= 1 && s.object(&key).is_none(), "{provider:?} {lenient}: tried once at most, nothing stored");
        // another size: not sent at all
        bytes.push(0);
        std::fs::write(&sources[0].path, &bytes).unwrap();
        assert!(matches!(up.upload(&sources[0], &hashed, &key, &|_, _| {}, &never), Err(UploadError::Damaged { .. })));
        assert_eq!(puts(&s), before, "{provider:?}");
        // (the same file, as it was hashed, is stored)
        bytes.pop();
        bytes[100] ^= 0xff;
        std::fs::write(&sources[0].path, &bytes).unwrap();
        up.upload(&sources[0], &hashed, &key, &|_, _| {}, &never).unwrap();
        assert!(s.object(&key).is_some_and(|o| o.data == bytes), "{provider:?} {lenient}");
    }
}

/// Where the provider takes it, the upload carries the file's SHA-256 (`x-amz-checksum-sha256`) and the bucket's own
/// SHA-256 of the object, read with `HEAD`, is the proof: nothing is read back, whatever the ETag looks like. A
/// provider that doesn't take the header never gets it. A bucket whose SHA-256 of the object differs fails.
#[test]
fn the_buckets_own_sha256_verifies_an_upload_where_the_provider_keeps_one() {
    use lightcraft_bucket::CHECKSUM_SHA256;
    for provider in [Provider::S3, Provider::R2, Provider::B2, Provider::Other] {
        let allowed = Options::new(provider, "lib/").checksum_sha256;
        assert_eq!(allowed, provider != Provider::Other, "{provider:?}");
        let s = Server::start();
        *s.state.etag_of.lock().unwrap() = Some(|b: &[u8]| format!("opaque-{}", b.len()));
        let c = client_of(&s, provider);
        let dir = tmp(&format!("provider-sha-{}", provider.name()));
        let sources = files(&dir);
        let up = Uploader::new(&c, Some(&c), Options { conditional_put: false, ..Options::new(provider, "lib/") }).unwrap();
        let sent = up.upload_file(&sources[0], &|_, _| {}, &AtomicBool::new(false)).unwrap();
        let put = s.requests().into_iter().find(|q| q.method == "PUT").unwrap();
        assert_eq!(put.header(CHECKSUM_SHA256).is_some(), allowed, "{provider:?}");
        let expected = if allowed { Check::Sha256Provider } else { Check::Sha256Metadata };
        assert_eq!((sent.outcome, sent.check, sent.verified), (Outcome::Uploaded, expected, true), "{provider:?}");
        assert!(!s.requests().iter().any(|q| q.method == "GET"), "{provider:?}: nothing read back");
        if !allowed {
            continue;
        }
        // found there on a second run: the bucket's SHA-256 is proof for an object someone else wrote too
        let again = up.upload_file(&sources[0], &|_, _| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!((again.outcome, again.check), (Outcome::Skipped, Check::Sha256Provider));
        // a bucket that holds other content under the name says so by its own SHA-256
        let key = sent.key.clone();
        let theirs = s.object(&key).unwrap().checksum.unwrap().0;
        let wrong = if theirs.starts_with('A') { theirs.replacen('A', "B", 1) } else { format!("A{}", &theirs[1..]) };
        s.state.objects.lock().unwrap().get_mut(&key).unwrap().checksum = Some((wrong, "FULL_OBJECT".into()));
        let refused = up.upload_file(&sources[0], &|_, _| {}, &AtomicBool::new(false));
        assert!(matches!(refused, Err(UploadError::Conflict { .. })), "{refused:?}");
    }
}

/// Where the bucket's ETag isn't an MD5 (multipart uploads, some providers), an object is verified by the
/// content-sha256 it was sent with, else by reading it back (up to the limit); only its size matching leaves it
/// unverified, never verified; other content of the same size is an error.
#[test]
fn an_object_without_an_md5_etag_is_verified_by_its_hash_or_read_back() {
    let s = Server::start();
    *s.state.etag_of.lock().unwrap() = Some(|b: &[u8]| format!("opaque-{}-{}", b.len(), b.first().copied().unwrap_or(0)));
    let c = client(&s);
    let dir = tmp("noMd5");
    let sources = files(&dir);
    let up = Uploader::new(&c, Some(&c), opts(false)).unwrap();
    let sent = up.upload_file(&sources[0], &|_, _| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!((sent.outcome, sent.check, sent.verified), (Outcome::Uploaded, Check::Sha256Metadata, true));
    // there already, without the metadata (put by another tool): read back and hashed
    let h = hash_file(&sources[1].path, &AtomicBool::new(false)).unwrap();
    let key = up.key_for(&h.sha256, &sources[1].name);
    s.put(&key, &std::fs::read(&sources[1].path).unwrap());
    let found = up.upload_file(&sources[1], &|_, _| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!((found.outcome, found.check, found.verified), (Outcome::Skipped, Check::ReadBack, true));
    assert!(s.requests().iter().any(|q| q.method == "GET" && q.header("range").is_some()));
    // over the read-back limit: only its size is known, so it is unverified (never taken as verified)
    let no_read = Uploader::new(&c, Some(&c), Options { read_back_limit: 0, ..opts(false) }).unwrap();
    let left = no_read.upload_file(&sources[1], &|_, _| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!((left.check, left.verified), (Check::SizeOnly, false));
    // other content of the same size under that key: refused
    let h = hash_file(&sources[2].path, &AtomicBool::new(false)).unwrap();
    let key = up.key_for(&h.sha256, &sources[2].name);
    let mut other = std::fs::read(&sources[2].path).unwrap();
    other[10] ^= 0xff;
    s.put(&key, &other);
    assert!(matches!(up.upload_file(&sources[2], &|_, _| {}, &AtomicBool::new(false)), Err(UploadError::Conflict { .. })));
}

/// An object already at a file's key is the file only when its ETag is the file's MD5 or its bytes read back as the
/// file: metadata on it is whatever its writer put, so a same-size object claiming the file's SHA-256 is a conflict.
/// One whose ETag is an MD5's shape but not an MD5 (an encrypted bucket's) is read back, never a conflict by itself.
#[test]
fn an_object_found_at_the_key_is_trusted_only_by_its_md5_or_its_bytes() {
    let s = Server::start();
    *s.state.etag_of.lock().unwrap() = Some(|b: &[u8]| format!("opaque-{}", b.len()));
    let c = client(&s);
    let dir = tmp("planted");
    let sources = files(&dir);
    let up = Uploader::new(&c, Some(&c), opts(false)).unwrap();
    // planted: other bytes of the same size, carrying the file's content-sha256
    let h = hash_file(&sources[0].path, &AtomicBool::new(false)).unwrap();
    let key = up.key_for(&h.sha256, &sources[0].name);
    let mut other = std::fs::read(&sources[0].path).unwrap();
    other[7] ^= 0xff;
    s.put(&key, &other);
    s.state.objects.lock().unwrap().get_mut(&key).unwrap().meta.push(("content-sha256".into(), h.sha256.clone()));
    let r = up.upload_file(&sources[0], &|_, _| {}, &AtomicBool::new(false));
    assert!(matches!(r, Err(UploadError::Conflict { .. })), "{r:?}");
    // the file itself, with an ETag of MD5's shape that isn't its MD5
    let h = hash_file(&sources[1].path, &AtomicBool::new(false)).unwrap();
    let key = up.key_for(&h.sha256, &sources[1].name);
    s.put(&key, &std::fs::read(&sources[1].path).unwrap());
    s.state.objects.lock().unwrap().get_mut(&key).unwrap().etag = "fedcba9876543210fedcba9876543210".into();
    let found = up.upload_file(&sources[1], &|_, _| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!((found.outcome, found.check, found.verified), (Outcome::Skipped, Check::ReadBack, true));
}

/// An object replaced by another writer between the upload and its lookup (same size, carrying the file's
/// content-sha256 the upload sent) isn't taken as the upload by its metadata: it is read back, its other bytes fail
/// verification, and the file is left where it is.
#[test]
fn an_object_replaced_after_the_upload_is_judged_by_its_bytes() {
    let s = Server::start();
    *s.state.etag_of.lock().unwrap() = Some(|b: &[u8]| format!("opaque-{}-{}", b.len(), b.iter().map(|&x| x as usize).sum::<usize>()));
    let c = client(&s);
    let dir = tmp("replaced");
    let sources = files(&dir);
    let up = Uploader::new(&c, Some(&c), opts(false)).unwrap();
    let mut other = std::fs::read(&sources[0].path).unwrap();
    other[3] ^= 0xff;
    *s.state.replace_after_put.lock().unwrap() = Some(other);
    let r = up.upload_file(&sources[0], &|_, _| {}, &AtomicBool::new(false));
    assert!(matches!(&r, Err(UploadError::Verify { what, .. }) if what.contains("other content")), "{r:?}");
    assert!(sources[0].path.exists(), "the file stays");
}

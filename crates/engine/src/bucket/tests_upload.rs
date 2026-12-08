//! `bucket.import` and the upload queue against the in-memory bucket ([`super::fake::FakeBucket`]): nothing is read
//! from the bucket for an import, the photo works at once from its pinned original, the states it goes through, the
//! pin while it waits, restarts, a missing write profile, duplicates, failures and cancelling.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use lightcraft_catalog::PhotoId;
use lightcraft_codecs::{ChromaSubsampling, EncodeImage, EncodeMeta, Samples, encode_jpeg};
use serde_json::{Value, json};

use super::fake::{Call, FakeBucket};
use super::{BucketRef, BucketState, BucketStore, Connector, ObjectStore};
use crate::Session;

fn reference() -> BucketRef {
    BucketRef {
        id: "main".into(),
        provider: "s3".into(),
        bucket: "photos-1".into(),
        prefix: "lib/".into(),
        read_profile: "read".into(),
        write_profile: Some("upload".into()),
        ..Default::default()
    }
}

/// A connector to `fake` that refuses the write profile while `write_ok` is down (as a credentials file without it).
fn connector(fake: &Arc<FakeBucket>, write_ok: &Arc<AtomicBool>) -> Connector {
    let (fake, ok) = (fake.clone(), write_ok.clone());
    Arc::new(move |r: &BucketRef, _| {
        if r.read_profile == "upload" && !ok.load(Ordering::Relaxed) {
            return Err("credentials: no profile 'upload' in /x/credentials".to_string());
        }
        Ok(fake.clone() as Arc<dyn ObjectStore>)
    })
}

struct Rig {
    s: Session,
    store: Arc<BucketStore>,
}

/// A session on the library in `dir` (created when new), its cache in `dir/cache`, reaching `fake`.
fn session(dir: &Path, fake: &Arc<FakeBucket>, write_ok: &Arc<AtomicBool>) -> Rig {
    let mut s = Session::new().with_fs();
    s.open_library(dir.join("Library"), false).unwrap();
    let store = Arc::new(BucketStore::with_connector(s.activity.clone(), connector(fake, write_ok)));
    s.install_bucket(store.clone());
    s.bucket_refs = vec![reference()];
    s.bucket_cache_dir = Some(dir.join("cache"));
    s.reload_buckets();
    Rig { s, store }
}

fn jpeg(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let rgb: Vec<u8> = (0..w * h * 3).map(|i| ((i * 13 + seed * 7) % 251) as u8).collect();
    encode_jpeg(&EncodeImage::new(w, h, 3, Samples::U8(&rgb)), 90, ChromaSubsampling::S420, &EncodeMeta::default()).unwrap()
}

/// A folder of `n` JPEGs of their own content.
fn photos(dir: &Path, n: u32) -> PathBuf {
    let src = dir.join("card");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..n {
        std::fs::write(src.join(format!("IMG_{i:04}.JPG")), jpeg(96, 64, i + 1)).unwrap();
    }
    src
}

fn import(s: &mut Session, paths: &[&Path], extra: Value) -> Value {
    let mut p = json!({"ref": "main", "paths": paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>()});
    if let (Some(o), Some(e)) = (p.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    s.execute("bucket.import", &p).unwrap()
}

/// `bucket.import` of `paths` with this computer's write profile there when the import starts and gone before its
/// uploads (the credentials file changed meanwhile): an import that can't upload at all is refused up front.
fn import_then_lose_profile(s: &mut Session, ok: &AtomicBool, paths: &[&Path]) -> Value {
    ok.store(true, Ordering::Relaxed);
    let p = json!({"ref": "main", "paths": paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>()});
    let mut job = super::UploadImport::new(s, &p).unwrap();
    ok.store(false, Ordering::Relaxed);
    job.prepare();
    let out = job.finish(s).unwrap();
    s.persist().unwrap();
    out
}

fn uploads(s: &mut Session, p: Value) -> Value {
    s.execute("bucket.uploads", &p).unwrap()
}

fn ids(r: &Value) -> Vec<PhotoId> {
    r["imported"].as_array().unwrap().iter().map(|v| PhotoId(v.as_u64().unwrap())).collect()
}

fn path_of(s: &Session, id: PhotoId) -> String {
    match &s.catalog.photo(id).unwrap().source {
        lightcraft_catalog::Source::File { path } => path.clone(),
        other => panic!("{other:?}"),
    }
}

fn no_reads(fake: &FakeBucket) {
    assert!(!fake.calls().iter().any(|c| matches!(c, Call::Whole(_) | Call::Range { .. } | Call::List(_))), "{:?}", fake.calls());
}

fn until(mut f: impl FnMut() -> bool) -> bool {
    (0..2000).any(|_| {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
        false
    })
}

/// An import with upload reads nothing from the bucket: the photos (named as their files), thumbnails and smart
/// previews come from the local files, pinned in the cache; they render while the upload is held; the state goes
/// pendingUpload/uploading → local, the objects are in the bucket under content names and a manifest follows.
#[test]
fn an_import_with_upload_reads_nothing_from_the_bucket_and_works_at_once() {
    let dir = crate::tests_xmp::temp_dir("bucket-import");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(true)));
    let mut r = session(&dir, &fake, &ok);
    let src = photos(&dir, 3);
    fake.hold_uploads.store(true, Ordering::Relaxed);
    let out = import(&mut r.s, &[&src], json!({"smartPreviews": true}));
    let ids = ids(&out);
    assert_eq!(ids.len(), 3, "{out}");
    assert_eq!((&out["smartPreviews"]["built"], &out["smartPreviews"]["failed"]), (&out["imported"], &json!([])), "{out}");
    // each grid thumbnail kept from the file in hand, nothing read for it
    assert!(out["files"].as_array().unwrap().iter().all(|f| f["thumbnail"]["stored"] == true && f["thumbnail"]["bytesDown"] == 0), "{out}");
    assert!(out["undo"].as_str().unwrap().contains("ever deleted"));
    // named as the files were; at their content's key
    let ph = r.s.catalog.photo(ids[0]).unwrap();
    assert!(ph.file_name.starts_with("IMG_"), "{}", ph.file_name);
    let path = path_of(&r.s, ids[0]);
    assert!(path.starts_with("bucket://main/lib/originals/") && path.ends_with(".jpg"), "{path}");
    // waiting or being uploaded; pinned; renders from the cache with the bucket held
    let states: Vec<BucketState> = ids.iter().map(|id| r.store.state(&path_of(&r.s, *id))).collect();
    assert!(states.iter().all(|s| matches!(s, BucketState::PendingUpload | BucketState::Uploading { .. })), "{states:?}");
    assert!(until(|| ids.iter().any(|id| matches!(r.store.state(&path_of(&r.s, *id)), BucketState::Uploading { .. }))));
    assert!(r.s.activity.list().iter().any(|t| t.kind == "bucketUpload"));
    r.s.media.forget(ids[0]);
    r.s.render_now(ids[0], 48, 32).expect("renders from the pinned original");
    no_reads(&fake);
    // released: verified, unpinned, local
    fake.hold_uploads.store(false, Ordering::Relaxed);
    let u = uploads(&mut r.s, json!({"wait": true}));
    assert_eq!((u["pending"].as_u64(), u["finished"].as_bool()), (Some(0), Some(true)), "{u}");
    for id in &ids {
        let p = path_of(&r.s, *id);
        assert_eq!(r.store.state(&p), BucketState::Local);
        assert!(fake.has(super::Location::parse(&p).unwrap().key.as_str()));
    }
    assert!(until(|| uploads(&mut r.s, json!({}))["imports"].as_array().is_some_and(|a| !a.is_empty())));
    let report = &uploads(&mut r.s, json!({}))["imports"][0];
    assert_eq!(report["uploaded"], 3, "{report}");
    let manifest = report["manifest"].as_str().unwrap().to_string();
    assert!(manifest.starts_with("lib/manifests/") && fake.has(&manifest), "{manifest}");
    no_reads(&fake);
    assert!(until(|| !r.s.activity.list().iter().any(|t| t.kind == "bucketUpload")), "the row goes when the uploads end");
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pinned original is never evicted while it waits, even far past the cache's limit; once verified it is.
#[test]
fn a_pinned_original_outlives_the_cache_limit_until_its_upload() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-pin");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(true)));
    let mut r = session(&dir, &fake, &ok);
    r.s.execute("bucket.cache", &json!({"limitMb": 0})).unwrap();
    let src = photos(&dir, 2);
    fake.hold_uploads.store(true, Ordering::Relaxed);
    let ids = ids(&import(&mut r.s, &[&src], json!({})));
    // a download makes the cache evict down to its limit: the pinned files stay
    fake.put("lib/other.jpg", jpeg(32, 32, 9));
    let _ = r.store.fetch(&super::Location::new("main", "lib/other.jpg").to_path());
    let ev = r.s.execute("bucket.evict", &json!({})).unwrap();
    assert!(ev["kept"].as_array().unwrap().iter().filter(|k| k["reason"] == "pendingUpload").count() == 2, "{ev}");
    assert!(ids.iter().all(|id| r.store.is_local(&path_of(&r.s, *id))));
    fake.hold_uploads.store(false, Ordering::Relaxed);
    uploads(&mut r.s, json!({"wait": true}));
    // (verified, each became an ordinary cached original: with a limit of 0 the cache keeps at most the newest)
    let ev = r.s.execute("bucket.evict", &json!({})).unwrap();
    assert!(ev["kept"].as_array().unwrap().is_empty(), "{ev}");
    assert!(ids.iter().all(|id| !r.store.is_local(&path_of(&r.s, *id))));
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Without the write profile on this computer the uploads wait, saying why; a later session with it (a restart)
/// resumes them from the cache, writes the import's manifest, and nothing was read from the bucket.
#[test]
fn uploads_wait_for_a_write_profile_and_resume_after_a_restart() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-restart");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(false)));
    let mut r = session(&dir, &fake, &ok);
    let src = photos(&dir, 2);
    let ids = ids(&import_then_lose_profile(&mut r.s, &ok, &[&src]));
    assert!(until(|| uploads(&mut r.s, json!({}))["uploads"].as_array().unwrap().iter().all(|u| u["state"] == "waiting")));
    let u = uploads(&mut r.s, json!({}));
    assert_eq!(u["pending"], 2);
    assert!(u["uploads"][0]["reason"].as_str().unwrap().contains("upload"), "{u}");
    assert!(ids.iter().all(|id| r.store.state(&path_of(&r.s, *id)) == BucketState::PendingUpload));
    assert_eq!(fake.puts(), 0);
    // the reference's profile now resolves to another bucket on this computer: no request at all, and the reason
    ok.store(true, Ordering::Relaxed);
    *fake.identity.lock().unwrap() = Some(super::Destination { bucket: "photos-2".into(), ..FakeBucket::default_identity() });
    let calls = fake.calls().len();
    let u = uploads(&mut r.s, json!({"retry": true, "wait": true}));
    assert!(u["uploads"].as_array().unwrap().iter().all(|x| x["reason"].as_str().is_some_and(|t| t.contains("photos-2"))), "{u}");
    assert_eq!(fake.calls().len(), calls, "{:?}", fake.calls());
    ok.store(false, Ordering::Relaxed);
    *fake.identity.lock().unwrap() = None;
    let paths: Vec<String> = ids.iter().map(|id| path_of(&r.s, *id)).collect();
    drop(r);
    // the next session has the profile
    ok.store(true, Ordering::Relaxed);
    let mut r = session(&dir, &fake, &ok);
    let u = uploads(&mut r.s, json!({"wait": true}));
    assert_eq!(u["pending"], 0, "{u}");
    assert_eq!(fake.puts(), 3, "two originals and the manifest: {:?}", fake.calls());
    for p in &paths {
        assert_eq!(r.store.state(p), BucketState::Local);
    }
    assert!(until(|| uploads(&mut r.s, json!({}))["imports"][0]["manifest"].is_string()), "the import's manifest survives the restart");
    no_reads(&fake);
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An original an older version pinned in the cache index is moved, when the cache opens, into the folder of pending
/// uploads (copied and recorded before it leaves the cache). One pinned with no recorded bucket never uploads (not on a
/// retry either) until the person confirms the reference; the recorded one goes to its bucket.
#[test]
fn an_original_pinned_by_an_older_version_moves_to_the_pending_folder_and_goes_only_where_recorded() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-destination");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(true)));
    // the cache folder as an older version left it: two pinned originals, one with its bucket recorded
    let cache = dir.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join(super::cache::MARKER), b"x").unwrap();
    let body = jpeg(96, 64, 1);
    let sha = lightcraft_bucket::sigv4::sha256_hex(&body);
    let recorded = super::Location::new("main", &format!("lib/originals/{}/{sha}.jpg", &sha[..2]));
    let legacy = super::Location::new("main", "lib/originals/aa/legacy.jpg");
    let mut entries = Vec::new();
    for (l, dest) in [(&recorded, Some(FakeBucket::default_identity())), (&legacy, None)] {
        let mut st = super::cache::Cache::default();
        st.open(cache.clone());
        let f = st.file_for(l).unwrap();
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, &body).unwrap();
        entries.push(json!({"reference": "main", "key": l.key, "size": body.len(), "pin": "pendingUpload", "destination": dest}));
    }
    std::fs::write(cache.join("index.json"), serde_json::to_vec(&json!({"version": 1, "entries": entries})).unwrap()).unwrap();
    std::fs::write(cache.join("uploads.json"), serde_json::to_vec(&json!({"jobs": {recorded.to_path(): {"name": "IMG_1.JPG"}}})).unwrap()).unwrap();
    let mut r = session(&dir, &fake, &ok);
    let pending = r.store.pending_dir().unwrap();
    assert!(!pending.dir().starts_with(&cache));
    let u = uploads(&mut r.s, json!({"retry": true, "wait": true}));
    assert_eq!(r.store.state(&recorded.to_path()), BucketState::Local, "{u}");
    assert!(fake.has(&recorded.key));
    assert_eq!(fake.metadata_of(&recorded.key).and_then(|m| m.get("original-name").cloned()).as_deref(), Some("IMG_1.JPG"));
    let left = u["uploads"].as_array().unwrap();
    assert_eq!(left.len(), 1, "{u}");
    assert!(left[0]["reason"].as_str().unwrap().contains("isn't recorded"), "{u}");
    assert!(!fake.calls().iter().any(|c| format!("{c:?}").contains("legacy")), "{:?}", fake.calls());
    assert_eq!(r.store.state(&legacy.to_path()), BucketState::PendingUpload, "still waiting, never lost");
    assert_eq!(r.store.cache_report().pinned, 1);
    // confirming the reference records where it goes; then it is tried (and fails its content check: not a real key)
    let c = uploads(&mut r.s, json!({"confirm": "main", "retry": true, "wait": true}));
    assert_eq!(c["confirmed"], 1, "{c}");
    let item = r.store.pending_item(&legacy.to_path()).unwrap();
    assert_eq!(item.record.destination, Some(FakeBucket::default_identity()));
    assert_eq!(c["uploads"][0]["state"], "failed", "{c}");
    assert!(item.file.is_file(), "a failed upload keeps its original");
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file already in the library is a duplicate and isn't uploaded again; nor is a second copy in the same import.
#[test]
fn a_duplicate_is_reported_and_not_uploaded_again() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-dup");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(true)));
    let mut r = session(&dir, &fake, &ok);
    let src = photos(&dir, 1);
    import(&mut r.s, &[&src], json!({"wait": true}));
    let puts = fake.puts();
    let copy = dir.join("copy");
    std::fs::create_dir_all(&copy).unwrap();
    std::fs::copy(src.join("IMG_0000.JPG"), copy.join("renamed.jpg")).unwrap();
    let out = import(&mut r.s, &[&src, &copy], json!({"wait": true}));
    assert!(out["imported"].as_array().unwrap().is_empty(), "{out}");
    assert_eq!(out["duplicates"].as_array().unwrap().len(), 2, "{out}");
    assert_eq!(out["uploads"]["queued"], 0);
    assert_eq!(fake.puts(), puts, "nothing uploaded again");
    assert!(out["files"][0]["upload"]["state"] == "duplicate", "{out}");
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A failing upload is reported with its error and stays pinned; a retry finishes it.
#[test]
fn a_failed_upload_is_reported_and_retried() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-fail");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(true)));
    let mut r = session(&dir, &fake, &ok);
    let src = photos(&dir, 1);
    fake.fail_uploads.store(true, Ordering::Relaxed);
    let out = import(&mut r.s, &[&src], json!({"wait": true}));
    assert_eq!(out["files"][0]["upload"]["state"], "failed", "{out}");
    assert!(out["files"][0]["upload"]["error"].as_str().unwrap().contains("500"), "{out}");
    let u = uploads(&mut r.s, json!({}));
    assert_eq!(u["uploads"][0]["state"], "failed");
    let id = PhotoId(out["imported"][0].as_u64().unwrap());
    assert_eq!(r.store.state(&path_of(&r.s, id)), BucketState::PendingUpload);
    fake.fail_uploads.store(false, Ordering::Relaxed);
    let u = uploads(&mut r.s, json!({"retry": true, "wait": true}));
    assert_eq!((u["retried"].as_u64(), u["pending"].as_u64()), (Some(1), Some(0)), "{u}");
    assert_eq!(r.store.state(&path_of(&r.s, id)), BucketState::Local);
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Cancelling the `bucketUpload` row stops the uploads; they stay pinned, listed as cancelled, until a retry.
#[test]
fn cancelling_the_upload_row_keeps_the_originals_pinned() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-cancel");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(true)));
    let mut r = session(&dir, &fake, &ok);
    let src = photos(&dir, 6);
    fake.hold_uploads.store(true, Ordering::Relaxed);
    let ids = ids(&import(&mut r.s, &[&src], json!({})));
    let row = (0..2000)
        .find_map(|_| {
            std::thread::sleep(Duration::from_millis(5));
            r.s.activity.list().into_iter().find(|t| t.kind == "bucketUpload")
        })
        .expect("an upload row");
    r.s.activity.cancel(row.id).unwrap();
    let u = uploads(&mut r.s, json!({"wait": true}));
    assert_eq!(u["pending"], 6, "{u}");
    assert!(u["uploads"].as_array().unwrap().iter().all(|x| x["state"] == "cancelled"), "{u}");
    assert!(ids.iter().all(|id| r.store.state(&path_of(&r.s, *id)) == BucketState::PendingUpload));
    assert!(fake.calls().iter().all(|c| !matches!(c, Call::Put(k) if fake.has(k))), "nothing reached the bucket");
    fake.hold_uploads.store(false, Ordering::Relaxed);
    let u = uploads(&mut r.s, json!({"retry": true, "wait": true}));
    assert_eq!(u["pending"], 0, "{u}");
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An original waiting for its upload is never lost or forgotten: not when the cache's index is damaged, the import is
/// undone, the reference disconnected, or another process holds it; a later session with the write profile uploads
/// it, and only then does it leave the folder of pending uploads (into the cache).
#[test]
fn a_waiting_original_survives_a_bad_index_undo_disconnect_and_another_process() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-survives");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(false)));
    let mut r = session(&dir, &fake, &ok);
    let src = photos(&dir, 2);
    let ids = ids(&import_then_lose_profile(&mut r.s, &ok, &[&src]));
    let paths: Vec<String> = ids.iter().map(|id| path_of(&r.s, *id)).collect();
    let pending = r.store.pending_dir().unwrap().dir().to_path_buf();
    r.s.execute("edit.undo", &json!({})).unwrap();
    assert!(r.s.catalog.photo(ids[0]).is_none_or(|p| p.deleted), "the import is undone");
    r.s.execute("bucket.disconnect", &json!({"ref": "main"})).unwrap();
    drop(r);
    std::fs::write(dir.join("cache").join("index.json"), b"{\"entries\": [").unwrap();
    // another process holds one of them
    let other = super::pending::PendingDir::open(&pending).unwrap();
    let scan = other.scan().unwrap();
    assert_eq!(scan.items.len(), 2, "{scan:?}");
    let held = other.lock(&scan.items[0].id).unwrap().unwrap();
    ok.store(true, Ordering::Relaxed);
    let mut r = session(&dir, &fake, &ok);
    assert!(r.store.cache_report().notice.is_some_and(|n| n.contains("set aside")));
    let u = uploads(&mut r.s, json!({"wait": true, "timeoutS": 1}));
    assert_eq!(u["finished"], false, "{u}");
    assert_eq!(u["uploads"].as_array().unwrap().iter().filter(|x| x["state"] == "elsewhere").count(), 1, "{u}");
    assert_eq!(fake.puts(), 1);
    drop(held);
    let u = uploads(&mut r.s, json!({"wait": true}));
    assert_eq!((u["pending"].as_u64(), u["finished"].as_bool()), (Some(0), Some(true)), "{u}");
    for p in &paths {
        assert!(fake.has(&super::Location::parse(p).unwrap().key), "{p}");
        assert_eq!(r.store.state(p), BucketState::Local, "into the cache once verified");
    }
    let left: Vec<_> = std::fs::read_dir(&pending).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().len() > 64).collect();
    assert!(left.is_empty(), "{left:?}");
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An import that fails after adding its photos (a commit that applied part of its batch) still queues their uploads,
/// and a failure after the import (naming the photos) is reported with the result: no photo is left without its
/// upload, and no original of a photo the library doesn't have is kept.
#[test]
fn an_import_that_fails_after_adding_photos_still_uploads_them() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-tail");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(true)));
    let mut r = session(&dir, &fake, &ok);
    let src = photos(&dir, 2);
    super::IMPORT_FAIL_AT.with(|f| f.set(Some("rename")));
    let out = import(&mut r.s, &[&src], json!({"wait": true}));
    assert!(out["errors"][0].as_str().is_some(), "{out}");
    assert_eq!(out["uploads"]["queued"], 2, "{out}");
    assert_eq!(out["uploads"]["finished"], true, "{out}");
    super::IMPORT_FAIL_AT.with(|f| f.set(Some("import")));
    let more = dir.join("more");
    std::fs::create_dir_all(&more).unwrap();
    std::fs::write(more.join("NEW.JPG"), jpeg(96, 64, 77)).unwrap();
    let e = r.s.execute("bucket.import", &json!({"ref": "main", "paths": [more.to_string_lossy()]})).unwrap_err();
    super::IMPORT_FAIL_AT.with(|f| f.set(None));
    assert!(e.to_string().contains("test"), "{e}");
    let u = uploads(&mut r.s, json!({"wait": true}));
    assert_eq!(u["pending"], 0, "{u}");
    assert_eq!(fake.calls().iter().filter(|c| matches!(c, Call::Put(k) if k.contains("/originals/"))).count(), 3, "{:?}", fake.calls());
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The client that verifies an upload must reach the bucket recorded at import as the writer does: a read profile
/// that now resolves elsewhere stops the upload before any request, saying so; the original waits.
#[test]
fn an_upload_waits_when_its_reader_is_another_bucket() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-reader");
    // imported where the write profile is missing: it waits
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(false)));
    let mut r = session(&dir, &fake, &ok);
    let src = photos(&dir, 1);
    let id = ids(&import_then_lose_profile(&mut r.s, &ok, &[&src]))[0];
    drop(r);
    // a session whose read profile reaches another bucket
    let elsewhere = FakeBucket::new();
    *elsewhere.identity.lock().unwrap() = Some(super::Destination { bucket: "photos-2".into(), ..FakeBucket::default_identity() });
    let (w, rd) = (fake.clone(), elsewhere.clone());
    let split: Connector =
        Arc::new(move |b: &BucketRef, _| Ok(if b.read_profile == "upload" { w.clone() } else { rd.clone() } as Arc<dyn ObjectStore>));
    let mut s = Session::new().with_fs();
    s.open_library(dir.join("Library"), false).unwrap();
    let store = Arc::new(BucketStore::with_connector(s.activity.clone(), split));
    s.install_bucket(store.clone());
    s.bucket_refs = vec![reference()];
    s.bucket_cache_dir = Some(dir.join("cache"));
    s.reload_buckets();
    fake.clear_calls();
    let u = uploads(&mut s, json!({"retry": true, "wait": true}));
    assert!(u["uploads"][0]["reason"].as_str().is_some_and(|t| t.contains("photos-2")), "{u}");
    assert!(fake.calls().is_empty() && elsewhere.calls().is_empty(), "{:?}", fake.calls());
    assert_eq!(store.state(&path_of(&s, id)), BucketState::PendingUpload);
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A session on library `name` under `dir`, sharing this computer's folders (`dir/machine`: the folder of pending
/// uploads) with every other session made so.
fn session_on(dir: &Path, name: &str, fake: &Arc<FakeBucket>, write_ok: &Arc<AtomicBool>) -> Rig {
    let mut s = Session::new().with_fs();
    s.open_library(dir.join(name), false).unwrap();
    let store = Arc::new(BucketStore::with_connector(s.activity.clone(), connector(fake, write_ok)));
    s.install_bucket(store.clone());
    s.bucket_refs = vec![reference()];
    s.bucket_cache_dir = Some(dir.join(format!("{name}-cache")));
    s.bucket_machine_dir = Some(dir.join("machine"));
    s.reload_buckets();
    Rig { s, store }
}

fn import_params(paths: &[&Path]) -> Value {
    json!({"ref": "main", "paths": paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>()})
}

/// Two imports of the same bytes overlap (two windows, or the app and the CLI): the one that goes no further never
/// removes the original the other one adds, and that original is uploaded.
#[test]
fn an_import_that_goes_no_further_never_removes_what_another_import_adds() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-overlap");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(true)));
    let (mut a, mut b) = (session_on(&dir, "A", &fake, &ok), session_on(&dir, "B", &fake, &ok));
    let src = photos(&dir, 2);
    let mut ia = super::UploadImport::new(&mut a.s, &import_params(&[&src])).unwrap();
    ia.prepare();
    let mut ib = super::UploadImport::new(&mut b.s, &import_params(&[&src])).unwrap();
    ib.prepare();
    // while both decide, nothing is uploaded, whoever looks at the folder
    uploads(&mut a.s, json!({"retry": true}));
    let u = uploads(&mut b.s, json!({"wait": true, "timeoutS": 1}));
    assert_eq!(fake.puts(), 0, "{u}");
    // A goes no further (another library was opened in its window)
    ia.abandon(&mut a.s);
    let left = b.store.pending_dir().unwrap().scan().unwrap();
    assert_eq!(left.items.len(), 2, "B still needs them: {left:?}");
    // B adds its photos: their originals are uploaded
    let out = ib.finish(&mut b.s).unwrap();
    let ids = ids(&out);
    assert_eq!(ids.len(), 2, "{out}");
    let u = uploads(&mut b.s, json!({"wait": true}));
    assert_eq!(u["pending"], 0, "{u}");
    for id in ids {
        let p = path_of(&b.s, id);
        assert!(fake.has(&super::Location::parse(&p).unwrap().key), "{p}");
    }
    drop((a, b));
    let _ = std::fs::remove_dir_all(&dir);
}

/// An import that goes no further uploads nothing, even when the queue looks at the folder meanwhile (Try Again,
/// another process): its originals were only staging, and are taken back.
#[test]
fn an_import_that_goes_no_further_uploads_nothing() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-cancelled");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(true)));
    let (mut a, mut other) = (session_on(&dir, "A", &fake, &ok), session_on(&dir, "O", &fake, &ok));
    let src = photos(&dir, 3);
    let mut ia = super::UploadImport::new(&mut a.s, &import_params(&[&src])).unwrap();
    ia.prepare();
    uploads(&mut a.s, json!({"retry": true}));
    uploads(&mut other.s, json!({"retry": true, "wait": true, "timeoutS": 1}));
    assert_eq!(fake.puts(), 0);
    ia.abandon(&mut a.s);
    uploads(&mut other.s, json!({"retry": true, "wait": true, "timeoutS": 1}));
    assert_eq!(fake.puts(), 0, "nothing of a cancelled import reaches the bucket");
    let left = a.store.pending_dir().unwrap().scan().unwrap();
    assert!(left.items.is_empty() && left.missing.is_empty(), "taken back: {left:?}");
    drop((a, other));
    let _ = std::fs::remove_dir_all(&dir);
}

/// An original another session uploads while an import still claims it is in the bucket for that import: no record
/// of a file that is gone comes back, and the import's manifest is written.
#[test]
fn an_original_uploaded_elsewhere_meanwhile_completes_the_import() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-elsewhere");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(true)));
    let (mut a, mut b) = (session_on(&dir, "A", &fake, &ok), session_on(&dir, "B", &fake, &ok));
    let src = photos(&dir, 1);
    // B imports and uploads; A staged the same bytes meanwhile and adds its photo after
    let mut ia = super::UploadImport::new(&mut a.s, &import_params(&[&src])).unwrap();
    ia.prepare();
    import(&mut b.s, &[&src], json!({"wait": true}));
    assert_eq!(fake.puts(), 2, "B's original and its manifest");
    let out = ia.finish(&mut a.s).unwrap();
    assert_eq!(ids(&out).len(), 1, "{out}");
    let u = uploads(&mut a.s, json!({"wait": true}));
    assert!(u["missing"].as_array().unwrap().is_empty(), "no record of nothing: {u}");
    assert_eq!(u["pending"], 0, "{u}");
    let manifests = fake.calls().iter().filter(|c| format!("{c:?}").contains("manifests/")).count();
    assert!(manifests >= 2, "A's manifest too: {:?}", fake.calls());
    drop((a, b));
    let _ = std::fs::remove_dir_all(&dir);
}

/// An import whose originals could never upload from this computer (no write profile here, or one that reaches
/// another bucket) is refused before anything is copied: "import into a bucket" never quietly becomes "keep here".
#[test]
fn an_import_that_could_never_upload_is_refused_up_front() {
    let dir = crate::tests_xmp::temp_dir("bucket-import-refused");
    let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(false)));
    let mut r = session(&dir, &fake, &ok);
    let src = photos(&dir, 1);
    let p = json!({"ref": "main", "paths": [src.to_string_lossy()]});
    let e = r.s.execute("bucket.import", &p).unwrap_err().to_string();
    assert!(e.contains("can't upload"), "{e}");
    // the write profile reaches another bucket than the read profile
    let other = FakeBucket::new();
    *other.identity.lock().unwrap() = Some(super::Destination { bucket: "photos-2".into(), ..FakeBucket::default_identity() });
    let (w, rd) = (other.clone(), fake.clone());
    r.store
        .set_connector(Arc::new(move |b: &BucketRef, _| Ok(if b.read_profile == "upload" { w.clone() } else { rd.clone() } as Arc<dyn ObjectStore>)));
    let e = r.s.execute("bucket.import", &p).unwrap_err().to_string();
    assert!(e.contains("photos-2"), "{e}");
    assert!(r.s.catalog.photos().next().is_none(), "nothing added");
    assert!(r.store.pending_items().0.is_empty(), "nothing copied");
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An upload carries the file's SHA-256 for the provider to keep (`x-amz-checksum-sha256`) only where the provider
/// is known to take it; there the bucket's own SHA-256 of the object is the proof and what the photo's SHA-256 is
/// taken from. Elsewhere the upload is verified as before, and the photo's SHA-256 is the metadata this upload sent,
/// already known to be the content. Either way nothing is read back and nothing is hashed again.
#[test]
fn an_upload_carries_its_sha256_only_where_the_provider_keeps_one() {
    for (provider, endpoint, carried) in
        [("s3", None, true), ("b2", Some("https://s3.us-west-004.backblazeb2.com"), true), ("other", Some("https://objects.example.com"), false)]
    {
        let dir = crate::tests_xmp::temp_dir(&format!("bucket-upload-sha-{provider}"));
        let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(true)));
        fake.keeps_checksums.store(true, Ordering::Relaxed);
        if let Some(e) = endpoint {
            *fake.identity.lock().unwrap() = Some(super::Destination { provider: provider.into(), endpoint: e.into(), bucket: "photos-1".into() });
        }
        let mut r = session(&dir, &fake, &ok);
        r.s.bucket_refs = vec![BucketRef { provider: provider.into(), endpoint: endpoint.map(str::to_string), ..reference() }];
        r.s.reload_buckets();
        let src = photos(&dir, 2);
        let out = import(&mut r.s, &[&src], json!({}));
        let ids = ids(&out);
        assert_eq!(ids.len(), 2, "{provider}: {out}");
        let u = uploads(&mut r.s, json!({"wait": true}));
        assert_eq!((u["pending"].as_u64(), u["finished"].as_bool()), (Some(0), Some(true)), "{provider}: {u}");
        let puts = fake.put_checksums.lock().unwrap().clone();
        let originals: Vec<_> = puts.iter().filter(|(k, _)| k.contains("/originals/")).collect();
        assert_eq!(originals.len(), 2, "{provider}: {puts:?}");
        assert!(originals.iter().all(|(_, with)| *with == carried), "{provider}: {puts:?}");
        no_reads(&fake);
        assert_eq!(fake.hashed_downloads.load(Ordering::Relaxed), 0);
        let status = r.s.execute("bucket.status", &json!({"ids": ids.iter().map(|i| i.0).collect::<Vec<_>>()})).unwrap();
        for photo in status["photos"].as_array().unwrap() {
            let key = photo["key"].as_str().unwrap();
            let expected = json!({"value": fake.sha256_of(key), "source": if carried { "provider" } else { "metadata" }, "verified": true});
            assert_eq!(photo["sha256"], expected, "{provider}: {photo}");
            assert!(key.contains(expected["value"].as_str().unwrap()), "{key}");
        }
        drop(r);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn files_in(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() { files_in(&p, out) } else { out.push(p) }
    }
}

/// The SHA-256 taken when an original was copied into the folder of waiting uploads is the one its upload is sent
/// with: the copy isn't read a second time to hash it. A copy damaged since (the same size) is caught by the read that
/// sends it: the upload fails once, saying the copy is damaged, nothing is stored, the copy and its record are kept,
/// and it isn't tried again by itself. That is so for every kind of provider, also an S3-compatible endpoint that
/// checks no body and returns no checksum (where the object's own metadata would otherwise have "proved" it).
#[test]
fn a_damaged_waiting_original_is_refused_and_not_retried() {
    for (provider, endpoint, checks) in
        [("s3", None, true), ("s3", Some("https://objects.example.com"), false), ("other", Some("https://objects.example.com"), false)]
    {
        let dir = crate::tests_xmp::temp_dir(&format!("bucket-upload-damaged-{provider}-{checks}"));
        let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(false)));
        fake.keeps_checksums.store(checks, Ordering::Relaxed);
        if let Some(e) = endpoint {
            *fake.identity.lock().unwrap() = Some(super::Destination { provider: provider.into(), endpoint: e.into(), bucket: "photos-1".into() });
        }
        let mut r = session(&dir, &fake, &ok);
        r.s.bucket_refs = vec![BucketRef { provider: provider.into(), endpoint: endpoint.map(str::to_string), ..reference() }];
        r.s.reload_buckets();
        let src = photos(&dir, 1);
        let original = std::fs::read(src.join("IMG_0000.JPG")).unwrap();
        let out = import_then_lose_profile(&mut r.s, &ok, &[&src]);
        let id = ids(&out)[0];
        assert!(until(|| uploads(&mut r.s, json!({}))["uploads"][0]["state"] == "waiting"), "{provider}");
        // the copy waiting on this computer goes bad (same size, another byte)
        let mut copies = Vec::new();
        files_in(r.store.pending_dir().unwrap().dir(), &mut copies);
        copies.retain(|p| std::fs::read(p).is_ok_and(|b| b == original));
        assert!(!copies.is_empty(), "{provider}: the original waits on this computer");
        let mut bad = original.clone();
        bad[200] ^= 0xff;
        for copy in &copies {
            std::fs::write(copy, &bad).unwrap();
        }
        ok.store(true, Ordering::Relaxed);
        let u = uploads(&mut r.s, json!({"retry": true, "wait": true}));
        assert_eq!(u["uploads"][0]["state"], "failed", "{provider}: {u}");
        let error = u["uploads"][0]["error"].as_str().unwrap();
        assert!(error.contains("damaged"), "{provider}: {error}");
        std::thread::sleep(Duration::from_millis(150));
        let originals = fake.calls().iter().filter(|c| matches!(c, Call::Put(k) if k.contains("/originals/"))).count();
        assert_eq!(originals, 1, "{provider}: tried once, never again by itself: {:?}", fake.calls());
        let key = super::Location::parse(&path_of(&r.s, id)).unwrap().key;
        assert!(!fake.has(&key), "{provider}: nothing is stored");
        assert_eq!(r.store.state(&path_of(&r.s, id)), BucketState::PendingUpload, "{provider}: the copy is kept");
        assert_eq!(uploads(&mut r.s, json!({}))["uploads"].as_array().map(Vec::len), Some(1), "{provider}: and its record");
        drop(r);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// An original whose object is in the bucket already (uploaded from elsewhere meanwhile) isn't sent, so its upload
/// never reads the waiting copy. That copy is hashed once before it becomes the cached original: one that went bad
/// while it waited is removed, not kept as a download (the bucket's is the good one); a good one is kept.
#[test]
fn a_damaged_copy_of_an_original_already_in_the_bucket_is_not_kept_as_its_download() {
    for damaged in [true, false] {
        let dir = crate::tests_xmp::temp_dir(&format!("bucket-upload-skipped-{damaged}"));
        let (fake, ok) = (FakeBucket::new(), Arc::new(AtomicBool::new(false)));
        let mut r = session(&dir, &fake, &ok);
        let src = photos(&dir, 1);
        let original = std::fs::read(src.join("IMG_0000.JPG")).unwrap();
        let out = import_then_lose_profile(&mut r.s, &ok, &[&src]);
        let id = ids(&out)[0];
        assert!(until(|| uploads(&mut r.s, json!({}))["uploads"][0]["state"] == "waiting"));
        let path = path_of(&r.s, id);
        let key = super::Location::parse(&path).unwrap().key;
        // the same original reached the bucket from another computer, with the provider's checksum
        fake.put(&key, original.clone());
        fake.set_checksum(&key, &fake.sha256_of(&key));
        let mut copies = Vec::new();
        files_in(r.store.pending_dir().unwrap().dir(), &mut copies);
        copies.retain(|p| std::fs::read(p).is_ok_and(|b| b == original));
        assert!(!copies.is_empty());
        if damaged {
            let mut bad = original.clone();
            bad[200] ^= 0xff;
            for copy in &copies {
                std::fs::write(copy, &bad).unwrap();
            }
        }
        ok.store(true, Ordering::Relaxed);
        let u = uploads(&mut r.s, json!({"retry": true, "wait": true}));
        assert_eq!(u["pending"], 0, "{damaged}: {u}");
        assert!(!fake.calls().iter().any(|c| matches!(c, Call::Put(k) if k.contains("/originals/"))), "{damaged}: not sent: {:?}", fake.calls());
        assert!(copies.iter().all(|c| !c.exists()), "{damaged}: the waiting copy is gone");
        let state = r.store.state(&path);
        assert_eq!(state, if damaged { BucketState::Remote } else { BucketState::Local }, "{damaged}");
        if let Some((file, _lease)) = r.store.local_file(&path) {
            assert_eq!(std::fs::read(file).unwrap(), original, "{damaged}: only the true bytes are ever the download");
        }
        drop(r);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

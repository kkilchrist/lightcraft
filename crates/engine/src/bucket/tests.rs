//! Originals in a bucket, against the in-memory bucket ([`super::fake::FakeBucket`]): what is read from the bucket
//! (ranges, downloads, none at all) for each kind of load, the cache, reachability, adding photos, and the features
//! a photo in a bucket refuses.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lightcraft_catalog::PhotoId;
use lightcraft_codecs::{ChromaSubsampling, EncodeImage, EncodeMeta, Samples, encode_jpeg};
use serde_json::{Value, json};

use super::fake::{Call, FakeBucket};
use super::{BUCKET_CANCELLED, BUCKET_OFFLINE, BUCKET_REMOTE, BucketRef, BucketState, BucketStore, Location};
use crate::Session;
use crate::media::RawDecode;

struct Rig {
    s: Session,
    fake: Arc<FakeBucket>,
    store: Arc<BucketStore>,
    lib: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.lib);
    }
}

fn reference() -> BucketRef {
    BucketRef { id: "main".into(), provider: "s3".into(), bucket: "photos-1".into(), read_profile: "test".into(), ..Default::default() }
}

/// A library on disk reading reference `main` (an S3 bucket `photos-1`) from an in-memory bucket, with its cache in
/// the library's folder.
fn rig(tag: &str) -> Rig {
    let lib = crate::tests_xmp::temp_dir(&format!("bucket-{tag}"));
    let mut s = Session::new().with_fs();
    s.open_library(lib.join("Library"), false).unwrap();
    let fake = FakeBucket::new();
    let store = Arc::new(BucketStore::with_connector(s.activity.clone(), fake.connector()));
    s.install_bucket(store.clone());
    s.bucket_refs = vec![reference()];
    s.bucket_cache_dir = Some(lib.join("cache"));
    s.reload_buckets();
    Rig { s, fake, store, lib }
}

fn jpeg(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let rgb: Vec<u8> = (0..w * h * 3).map(|i| ((i * 13 + seed * 7) % 251) as u8).collect();
    encode_jpeg(&EncodeImage::new(w, h, 3, Samples::U8(&rgb)), 90, ChromaSubsampling::S420, &EncodeMeta::default()).unwrap()
}

/// A Sony DNG-shaped raw: a JPEG preview strip, then a big sensor strip no preview read needs.
fn raw_with_preview(tail: usize) -> Vec<u8> {
    let fixture = crate::files::tests::Fixture { dng: true, sony: true, ..Default::default() };
    crate::files::tests::tiff_with_preview_strip(&jpeg(48, 32, 1), tail, fixture)
}

fn path(key: &str) -> String {
    Location::new("main", key).to_path()
}

/// (with `wait`: an original the add downloaded whole has its Smart Preview when this returns, not a build still
/// running behind the test)
fn add(s: &mut Session, keys: &[&str]) -> Value {
    s.execute("bucket.add", &json!({"ref": "main", "keys": keys, "wait": true})).unwrap()
}

/// As [`add`], for a test of a photo that has no Smart Preview: the ones made by themselves are discarded.
fn add_bare(s: &mut Session, keys: &[&str]) -> Value {
    let v = add(s, keys);
    s.execute("library.smartPreviews", &json!({"ids": v["imported"], "discard": true})).unwrap();
    v
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files_under(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// A photo in a bucket with a smart preview renders from it without one request to the bucket, its original not
/// downloaded, and while the bucket can't be reached; building the smart preview downloads the original once.
#[test]
fn a_smart_preview_renders_a_bucket_photo_with_no_request() {
    let mut r = rig("smart");
    r.fake.put("shoot/a.jpg", jpeg(96, 64, 3));
    add(&mut r.s, &["shoot/a.jpg"]);
    let id = r.s.active().unwrap();
    let built = r.s.execute("library.smartPreviews", &json!({})).unwrap();
    assert_eq!(built["built"], 1, "{built}");
    assert_eq!(r.fake.whole_downloads(), 1, "the original is downloaded once for the import and the smart preview: {:?}", r.fake.calls());

    r.s.execute("bucket.evict", &json!({})).unwrap();
    assert!(!r.store.is_local(&path("shoot/a.jpg")));
    assert_eq!(r.s.execute("photo.smartPreview", &json!({"id": id.0})).unwrap(), json!({"smartPreview": true, "originalOnline": false}));
    r.fake.clear_calls();
    r.s.media.rendered.clear();
    r.s.media.clear_sources();
    r.s.media.forget(id);
    let shown = r.s.render_now(id, 48, 32).expect("renders from the smart preview").image;
    assert!(r.fake.calls().is_empty(), "no request for a photo with a smart preview: {:?}", r.fake.calls());

    // the bucket goes away: the photo still renders, edits apply, and still nothing is asked of the bucket
    r.store.set_backoff(Duration::from_millis(100));
    r.fake.offline.store(true, Ordering::Relaxed);
    r.s.execute("develop.set", &json!({"control": "light.exposure", "value": 1.0})).unwrap();
    r.s.media.forget(id);
    let edited = r.s.render_now(id, 48, 32).expect("renders offline").image;
    assert_ne!(edited.data, shown.data, "the edit applies to the smart preview");
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());

    // an export is made from the original, never silently from the smart preview: unreachable, it fails
    use lightcraft_pipeline::{OutputDepth, OutputSpace};
    let job = r.s.export_job(id, 96, 64, OutputSpace::Srgb, OutputDepth::U8).unwrap();
    assert_eq!(job.run().rendered.map(|_| ()).unwrap_err(), BUCKET_OFFLINE);
    // reachable again (after the backoff), the export downloads the original
    r.fake.offline.store(false, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(150));
    let job = r.s.export_job(id, 96, 64, OutputSpace::Srgb, OutputDepth::U8).unwrap();
    job.run().rendered.expect("exports from the downloaded original");
    assert!(r.store.is_local(&path("shoot/a.jpg")), "the export downloaded the original");
}

/// The grid's thumbnail of a raw in the bucket comes from ranged reads of its embedded preview, in the background,
/// for less than the object: the original is never downloaded there.
#[test]
fn a_background_raw_thumbnail_reads_ranges_only() {
    let r = rig("ranged");
    let raw = raw_with_preview(3_000_000);
    let size = raw.len() as u64;
    r.fake.put("shoot/DSC0001.dng", raw);
    let loader = r.s.media.preview_loader.clone().unwrap();
    let p = path("shoot/DSC0001.dng");
    let img = crate::memory::in_background(|| loader(&p, 256)).expect("the embedded preview loads");
    assert!(img.width > 0 && img.height > 0);
    assert_eq!(r.fake.whole_downloads(), 0, "{:?}", r.fake.calls());
    assert!(r.fake.calls().iter().all(|c| matches!(c, Call::Range { .. } | Call::Head(_))), "{:?}", r.fake.calls());
    assert!(r.fake.range_bytes() < size / 2, "{} of {size} bytes read", r.fake.range_bytes());
    assert!(!r.store.is_local(&p), "nothing was downloaded into the cache");
    // the tally the stats report agrees
    let (_, ranged) = r.store.stats(false);
    let t = ranged.get("preview:dng").expect("a ranged tally under the preview label");
    assert!(t.bytes_fetched < t.object_bytes, "{t:?}");
}

/// A photo with no ranged route (a JPEG's pixels, a raw's full decode) answers `BUCKET_REMOTE` in the background and
/// asks nothing of the bucket's object but its size: a full decode always, a thumbnail when the original is larger
/// than this computer downloads without asking (else see `a_thumbnail_downloads_an_original_whole_within_the_limit`).
#[test]
fn background_loads_of_a_remote_original_answer_remote() {
    let r = rig("remote");
    r.fake.put("shoot/a.jpg", jpeg(64, 48, 1));
    r.fake.put("shoot/b.dng", raw_with_preview(200_000));
    let reduced = r.s.media.reduced_loader.clone().unwrap();
    let full = r.s.media.file_loader.clone().unwrap();
    for key in ["shoot/a.jpg", "shoot/b.dng"] {
        let p = path(key);
        let e = crate::bucket::without_downloads(|| full(&p, 256, RawDecode::default())).map(|_| ()).unwrap_err();
        assert_eq!(e, BUCKET_REMOTE, "{key}");
        r.store.set_max_unprompted_download(0, 0);
        let e = crate::memory::in_background(|| reduced(&p, 256, RawDecode::default())).map(|_| ()).unwrap_err();
        assert_eq!(e, BUCKET_REMOTE, "{key}");
    }
    assert_eq!(r.fake.whole_downloads(), 0, "{:?}", r.fake.calls());
}

/// An interactive load downloads the original once, with a row on the activity stack; a second load reads the cache.
/// A download cancelled from its row leaves neither a partial file nor a cache entry.
#[test]
fn an_interactive_load_downloads_once_and_a_cancel_leaves_nothing() {
    let r = rig("download");
    r.fake.put("shoot/a.jpg", jpeg(64, 48, 1));
    let full = r.s.media.file_loader.clone().unwrap();
    let p = path("shoot/a.jpg");
    full(&p, 64, RawDecode::default()).expect("loads");
    full(&p, 64, RawDecode::default()).expect("loads again");
    assert_eq!(r.fake.whole_downloads(), 1, "{:?}", r.fake.calls());
    assert!(r.store.is_local(&p));
    assert_eq!(r.store.state(&p), BucketState::Local);

    r.fake.put("shoot/b.jpg", jpeg(64, 48, 2));
    r.fake.hold_downloads.store(true, Ordering::Relaxed);
    let q = path("shoot/b.jpg");
    let (store, q2) = (r.store.clone(), q.clone());
    let worker = std::thread::spawn(move || store.fetch(&q2).map(|_| ()));
    let row = (0..400)
        .find_map(|_| {
            std::thread::sleep(Duration::from_millis(5));
            r.s.activity.list().into_iter().find(|t| t.kind == "bucketDownload")
        })
        .expect("the download has a row on the activity stack");
    assert!(matches!(r.store.state(&q), BucketState::Downloading { .. }), "{:?}", r.store.state(&q));
    r.s.activity.cancel(row.id).unwrap();
    assert_eq!(worker.join().unwrap().unwrap_err(), BUCKET_CANCELLED);
    assert!(!r.store.is_local(&q), "no cache entry");
    let cache = r.lib.join("cache");
    let partial: Vec<_> = files_under(&cache).into_iter().filter(|f| f.to_string_lossy().ends_with(".partial")).collect();
    assert!(partial.is_empty(), "{partial:?}");
    assert_eq!(r.store.cache_report().files, 1, "only the first original is cached");
    assert!(r.s.activity.list().iter().all(|t| t.kind != "bucketDownload"), "the row is gone");
}

/// The cache stays under its limit, dropping the least recently used original first, and never one waiting for its
/// upload.
#[test]
fn the_cache_keeps_to_its_limit_and_keeps_pinned_files() {
    let r = rig("limit");
    let mb = |n: u8| vec![n; 700 * 1024];
    for (i, k) in ["a", "b", "c", "d"].iter().enumerate() {
        r.fake.put(&format!("shoot/{k}.jpg"), mb(i as u8));
    }
    r.store.configure_cache(Some(r.lib.join("cache")), 2);
    let limit = 2 * 1024 * 1024;
    let fetch = |k: &str| r.store.fetch(&path(&format!("shoot/{k}.jpg"))).map(|_| ()).unwrap();
    fetch("a");
    fetch("b");
    fetch("c");
    let report = r.store.cache_report();
    assert!(report.used_bytes <= limit, "{report:?}");
    assert!(r.store.is_local(&path("shoot/c.jpg")), "the newest stays");
    assert!(!r.store.is_local(&path("shoot/a.jpg")), "the least recently used goes first");

    // an original waiting for its upload is in a folder of its own, outside the cache: no limit or eviction reaches it
    let src = r.lib.join("new.jpg");
    std::fs::write(&src, mb(9)).unwrap();
    let claim = r.store.claim_pending().unwrap();
    let staged = r
        .store
        .stage_pending(&src, &reference(), &super::fake::FakeBucket::default_identity(), "", &claim, &std::sync::atomic::AtomicBool::new(false))
        .unwrap();
    let pending = staged.item.record.path();
    fetch("a");
    fetch("b");
    fetch("d");
    assert!(r.store.is_local(&pending), "waiting is never evicted");
    assert_eq!(r.store.state(&pending), BucketState::PendingUpload);
    assert!(r.store.is_local(&path("shoot/d.jpg")));
    assert!(r.store.cache_report().used_bytes <= limit, "the waiting original doesn't count against the cache");
    assert!(r.store.evict(&pending).is_none(), "nor evicted by hand");
    assert!(!staged.item.file.starts_with(r.lib.join("cache")), "{}", staged.item.file.display());
    assert!(staged.item.file.is_file());
}

/// An unreachable bucket answers `BUCKET_OFFLINE` at once; while it backs off, loads ask nothing of it; once the
/// backoff ends a load reaches it again.
#[test]
fn an_unreachable_bucket_backs_off_and_recovers() {
    let r = rig("offline");
    r.fake.put("shoot/a.jpg", jpeg(64, 48, 1));
    r.store.set_backoff(Duration::from_millis(300));
    let full = r.s.media.file_loader.clone().unwrap();
    let p = path("shoot/a.jpg");
    r.fake.offline.store(true, Ordering::Relaxed);
    assert_eq!(full(&p, 64, RawDecode::default()).map(|_| ()).unwrap_err(), BUCKET_OFFLINE);
    let asked = r.fake.calls().len();
    assert!(asked >= 1);
    for _ in 0..20 {
        assert_eq!(full(&p, 64, RawDecode::default()).map(|_| ()).unwrap_err(), BUCKET_OFFLINE);
    }
    assert_eq!(r.fake.calls().len(), asked, "no request while the bucket backs off");
    assert_eq!(r.store.state(&p), BucketState::Unreachable);
    assert!(r.store.in_backoff("main"));

    r.fake.offline.store(false, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(400));
    full(&p, 64, RawDecode::default()).expect("loads once the bucket answers again");
    assert_eq!(r.store.state(&p), BucketState::Local);
}

/// `bucket.add` adds the objects as photos at their `bucket://` location: not missing, shown at the bucket's own
/// address, one undo step that takes them out again.
#[test]
fn bucket_add_imports_photos_in_place() {
    let mut r = rig("add");
    r.fake.put("shoot/a.jpg", jpeg(64, 48, 1));
    // (the fixture's sensor IFD follows its strip: the probe reads the file's end too)
    r.fake.put("shoot/b.dng", raw_with_preview(3_000_000));
    r.fake.put("shoot/notes.txt", b"not a photo".to_vec());
    let before = r.s.catalog.photos().count();
    let out = r.s.execute("bucket.add", &json!({"ref": "main", "prefix": "shoot/"})).unwrap();
    let ids: Vec<u64> = out["imported"].as_array().unwrap().iter().filter_map(Value::as_u64).collect();
    assert_eq!(ids.len(), 2, "{out}");
    for id in &ids {
        let ph = r.s.catalog.photo(PhotoId(*id)).unwrap();
        let lightcraft_catalog::Source::File { path } = &ph.source else { panic!("a file") };
        assert!(super::is_bucket_path(path), "{path}");
        assert!(ph.library_file().is_none(), "not a library file the disk checks");
    }
    assert_eq!(r.s.execute("library.missing", &json!({})).unwrap(), json!([]), "not missing");
    let status = r.s.execute("bucket.status", &json!({"ids": ids})).unwrap();
    let locations: Vec<&str> = status["photos"].as_array().unwrap().iter().filter_map(|p| p["location"].as_str()).collect();
    assert!(locations.contains(&"s3://photos-1/shoot/a.jpg"), "{status}");
    assert!(locations.contains(&"s3://photos-1/shoot/b.dng"), "{status}");
    // the raw is described from part of it, without downloading it
    let raw = out["files"].as_array().unwrap().iter().find(|f| f["key"] == "shoot/b.dng").unwrap();
    assert!(raw["bytes"].as_u64().unwrap() < raw["size"].as_u64().unwrap(), "{raw}");
    assert!(!r.store.is_local(&path("shoot/b.dng")));
    // adding again finds them in the library
    let again = add(&mut r.s, &["shoot/a.jpg"]);
    assert_eq!(again["imported"], json!([]), "{again}");

    r.s.execute("edit.undo", &json!({})).unwrap();
    let live = r.s.catalog.photos().filter(|p| !p.deleted).count();
    assert_eq!(live, before, "undo takes the added photos out");
}

/// A ranged read of an object that changed since the first answers an error rather than mixing two versions.
#[test]
fn a_changed_object_is_noticed_between_ranged_reads() {
    let r = rig("etag");
    let raw = raw_with_preview(1_200_000);
    let len = raw.len();
    r.fake.put("shoot/c.dng", raw.clone());
    let mut file = r.store.open_range(&path("shoot/c.dng")).unwrap();
    let mut buf = vec![0u8; 1024];
    file.read_at(0, &mut buf).unwrap();
    let mut changed = raw;
    changed.iter_mut().skip(len / 2).for_each(|b| *b ^= 0xff);
    r.fake.put("shoot/c.dng", changed);
    assert!(file.read_at(len as u64 - 600_000, &mut buf).is_err(), "a read of the new version is refused");
    let end = len as u64;
    assert!(file.prefetch(&[(end - 500_000, end - 499_000), (end - 200_000, end - 199_000)]).is_err(), "and so is a round of them");
    assert!(file.read_at(end - 200_000, &mut buf).is_err(), "nothing of the new version was kept");
    file.read_at(0, &mut buf).expect("what was read of the old version still reads");
}

/// The references and cache settings are saved with the library and read back when it opens.
#[test]
fn bucket_prefs_round_trip() {
    let mut r = rig("prefs");
    let other = BucketRef {
        id: "b2-archive".into(),
        provider: "b2".into(),
        endpoint: Some("https://s3.us-west-004.backblazeb2.com".into()),
        region: Some("us-west-004".into()),
        bucket: "archive".into(),
        prefix: "photos/".into(),
        read_profile: "b2-read".into(),
        write_profile: Some("b2-upload".into()),
    };
    r.s.bucket_refs.push(other);
    r.s.save_prefs().unwrap();
    let refs = r.s.bucket_refs.clone();
    // (the library is open in one session at a time)
    drop(std::mem::take(&mut r.s));
    // a library can't choose the folder that is cleaned as the cache, nor carry a prefix that climbs out
    let prefs_path = r.lib.join("Library").join("prefs.json");
    let mut prefs: Value = serde_json::from_slice(&std::fs::read(&prefs_path).unwrap()).unwrap();
    prefs["bucketCacheDir"] = json!(r.lib.join("victim").to_string_lossy());
    prefs["bucketCacheMb"] = json!(0);
    prefs["buckets"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "climb", "provider": "s3", "bucket": "b", "prefix": "../x/", "readProfile": "s3-read"}));
    std::fs::write(&prefs_path, serde_json::to_vec(&prefs).unwrap()).unwrap();
    let mut t = Session::new().with_fs();
    t.open_library(r.lib.join("Library"), false).unwrap();
    assert_eq!((&t.bucket_refs, &t.bucket_cache_dir), (&refs, &None));
    t.save_prefs().unwrap();
    let saved: Value = serde_json::from_slice(&std::fs::read(&prefs_path).unwrap()).unwrap();
    assert!(saved.get("bucketCacheMb").is_none(), "a library carries no cache limit: {saved}");
}

/// Where a reference's requests go is the credentials profile's to say: a library recording another bucket or
/// endpoint (a copied or crafted library) is refused before any request, never signed for that place.
#[test]
fn a_reference_cant_redirect_the_machines_credentials() {
    let r = rig("redirect");
    let creds = r.lib.join("credentials");
    std::fs::write(&creds, "[s3-read]\nprovider = s3\nregion = us-west-2\nbucket = photos-1\nkey_id = AKIDEXAMPLE\nsecret = notasecret\n").unwrap();
    let base = BucketRef { read_profile: "s3-read".into(), ..reference() };
    // what the profile says, recorded in other spellings, matches
    for same in [
        base.clone(),
        BucketRef { endpoint: Some("HTTPS://S3.US-WEST-2.AMAZONAWS.COM/".into()), ..base.clone() },
        BucketRef { provider: "S3".into(), ..base.clone() },
    ] {
        assert_eq!(super::check_against_profile(&same, &creds), Ok(()), "{same:?}");
    }
    let store = Arc::new(BucketStore::new(r.s.activity.clone()));
    store.set_credentials_file(creds.clone());
    for other in [
        BucketRef { bucket: "attacker-bucket".into(), ..base.clone() },
        BucketRef { endpoint: Some("http://127.0.0.1:9".into()), ..base.clone() },
        BucketRef { endpoint: Some("https://evil.example.com".into()), ..base.clone() },
        BucketRef { provider: "r2".into(), ..base.clone() },
        // a reference that records no bucket or provider is refused, never matched to whatever the profile says
        BucketRef { provider: String::new(), bucket: String::new(), ..base.clone() },
        BucketRef { bucket: " ".into(), ..base.clone() },
    ] {
        let e = super::check_against_profile(&other, &creds).unwrap_err();
        assert!(e.contains("doesn't match the credentials profile 's3-read'") || e.contains("records no provider or bucket"), "{e}");
        // the store refuses it the same way, without a request (an attempt would fail as unreachable instead)
        let e = store.check_reference(&other).map(|_| ()).unwrap_err();
        assert!(e.contains("doesn't match") || e.contains("records no provider or bucket"), "{e}");
        assert_eq!(store.counters().snapshot().total.requests, 0);
    }
}

const SECRET: &str = "zq9SECRETxk7Wv3notReallyAKeyButDistinct";

/// The secret of a credentials profile is never written into the library (prefs, catalog) nor shown in any error.
#[test]
fn credentials_stay_out_of_the_library_and_errors() {
    let mut r = rig("secret");
    let creds = r.lib.join("credentials");
    std::fs::write(
        &creds,
        format!(
            "[test]\nprovider = s3\nregion = us-west-2\nbucket = photos-1\nkey_id = AKIAEXAMPLEDISTINCT\nsecret = {SECRET}\n\n[broken]\nprovider = s3\nsecret = {SECRET}\n"
        ),
    )
    .unwrap();
    r.store.set_credentials_file(creds.clone());
    r.store.set_connector(r.fake.connector());
    r.fake.put("shoot/a.jpg", jpeg(32, 24, 1));
    let out = r.s.execute("bucket.connect", &json!({"id": "second", "readProfile": "test", "prefix": "shoot"})).unwrap();
    assert_eq!(out["display"], "s3://photos-1/shoot/", "{out}");
    add(&mut r.s, &["shoot/a.jpg"]);
    r.s.execute("develop.set", &json!({"control": "light.exposure", "value": 0.5})).unwrap();
    r.s.save_prefs().unwrap();
    let refs = r.s.execute("bucket.references", &json!({})).unwrap();
    assert!(!refs.to_string().contains(SECRET));

    let mut errors = Vec::new();
    // a profile that doesn't parse, one that isn't there, and a bucket that can't be reached with a real client
    for profile in ["broken", "absent"] {
        errors.push(r.s.execute("bucket.connect", &json!({"id": "third", "readProfile": profile})).unwrap_err().to_string());
    }
    let real = Arc::new(BucketStore::new(r.s.activity.clone()));
    real.set_credentials_file(creds.clone());
    let unreachable = BucketRef { endpoint: Some("http://127.0.0.1:9".into()), ..reference() };
    real.set_references(std::slice::from_ref(&unreachable));
    real.configure_cache(Some(r.lib.join("cache-real")), 10);
    errors.push(real.check_reference(&unreachable).map(|_| ()).unwrap_err());
    errors.push(real.fetch(&path("shoot/a.jpg")).map(|_| ()).unwrap_err());
    errors.push(real.object_info(&path("shoot/a.jpg")).map(|_| ()).unwrap_err());
    for e in &errors {
        assert!(!e.contains(SECRET) && !e.contains("AKIAEXAMPLEDISTINCT"), "{e}");
    }

    let library_dir = r.lib.join("Library");
    for f in files_under(&library_dir) {
        let bytes = std::fs::read(&f).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(SECRET), "{}", f.display());
    }
    let prefs = std::fs::read_to_string(library_dir.join("prefs.json")).unwrap();
    assert!(prefs.contains("\"readProfile\": \"test\"") || prefs.contains("\"readProfile\":\"test\""), "the profile is named, not copied");
}

/// Each feature that needs a local file refuses a photo in a bucket with the reason, and still works for a local one.
#[test]
fn features_that_need_a_local_file_refuse_bucket_photos() {
    let mut r = rig("refuse");
    r.fake.put("shoot/a.jpg", jpeg(64, 48, 1));
    add(&mut r.s, &["shoot/a.jpg"]);
    let remote = r.s.active().unwrap();
    let local_dir = r.lib.join("local");
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::write(local_dir.join("l.jpg"), jpeg(64, 48, 2)).unwrap();
    r.s.execute("library.import", &json!({"paths": [local_dir.join("l.jpg").to_string_lossy()]})).unwrap();
    let local = r.s.active().unwrap();
    let target = r.lib.join("elsewhere");
    std::fs::create_dir_all(&target).unwrap();
    let target = target.to_string_lossy().into_owned();

    let refused = |s: &mut Session, cmd: &str, p: Value| {
        let e = s.execute(cmd, &p).map(|_| ()).expect_err(cmd).to_string();
        assert!(e.contains("isn't available for a photo in a bucket"), "{cmd}: {e}");
    };
    refused(&mut r.s, "photo.rename", json!({"ids": [remote.0], "template": "x-{name}"}));
    refused(&mut r.s, "photo.renamePreview", json!({"ids": [remote.0], "template": "x-{name}"}));
    refused(&mut r.s, "photo.moveToFolder", json!({"ids": [remote.0], "folder": target}));
    refused(&mut r.s, "photo.duplicate", json!({"ids": [remote.0]}));
    refused(&mut r.s, "photo.saveMetadataToFile", json!({"ids": [remote.0]}));
    refused(&mut r.s, "photo.readMetadataFromFile", json!({"ids": [remote.0]}));
    refused(&mut r.s, "photo.relink", json!({"id": remote.0, "path": local_dir.join("l.jpg").to_string_lossy()}));
    refused(&mut r.s, "folder.synchronize", json!({"path": "bucket://main/shoot"}));
    assert!(crate::open_path::openable(&path("shoot/a.jpg"), "").unwrap_err().contains("isn't available for a photo in a bucket"));

    // automatic sidecar writing passes a photo in a bucket by quietly
    r.s.xmp.auto_write = true;
    r.s.execute("photo.rate", &json!({"ids": [remote.0], "rating": 3})).unwrap();
    assert_eq!(r.s.unsaved_sidecars(), 0, "nothing waits to be written for it");

    // the local photo is served
    r.s.execute("photo.renamePreview", &json!({"ids": [local.0], "template": "x-{name}"})).unwrap();
    let saved = r.s.execute("photo.saveMetadataToFile", &json!({"ids": [local.0]})).unwrap();
    assert_eq!(saved["written"].as_array().map(Vec::len), Some(1), "{saved}");
    r.s.execute("photo.duplicate", &json!({"ids": [local.0]})).unwrap();
    r.s.execute("photo.moveToFolder", &json!({"ids": [local.0], "folder": target})).unwrap();
    assert!(crate::open_path::openable(&local_dir.join("l.jpg").to_string_lossy(), "").is_ok() || !local_dir.join("l.jpg").exists());
}

/// A listing is followed for a bounded number of pages and folders, and one that repeats its continuation token stops
/// with an error: a service that never ends a listing can't keep a command (or the sidebar) going forever.
#[test]
fn a_listing_that_never_ends_is_cut_short() {
    let r = rig("endless");
    *r.fake.endless_listing.lock().unwrap() = Some(false);
    let (page, truncated) = r.store.list_all("main", "", Some('/'), 10_000).unwrap();
    assert!(truncated);
    assert!(page.common_prefixes.len() <= 10_000, "{}", page.common_prefixes.len());
    let pages = r.fake.pages_listed.load(std::sync::atomic::Ordering::Relaxed);
    assert!(pages <= super::store::MAX_LIST_PAGES, "{pages}");
    *r.fake.endless_listing.lock().unwrap() = Some(true);
    r.fake.pages_listed.store(0, std::sync::atomic::Ordering::Relaxed);
    let e = r.store.list_all("main", "", Some('/'), usize::MAX).unwrap_err();
    assert!(e.contains("repeated"), "{e}");
    assert!(r.fake.pages_listed.load(std::sync::atomic::Ordering::Relaxed) <= 2);
}

/// A download that fails leaves no gate behind, and one that completes is held from the moment it is recorded: with
/// the cache at a limit of 0 and many downloads at once, none finds its own original evicted by another.
#[test]
fn a_finished_download_is_held_before_another_can_evict_it() {
    let mut r = rig("download-race");
    r.s.execute("bucket.cache", &json!({"limitMb": 0})).unwrap();
    assert!(r.store.fetch(&path("lib/none.jpg")).is_err());
    assert_eq!(r.store.inflight_len(), 0, "a failed download's gate is gone");
    let keys: Vec<String> = (0..8).map(|i| format!("lib/race-{i}.jpg")).collect();
    for (i, k) in keys.iter().enumerate() {
        r.fake.put(k, jpeg(48, 32, i as u32));
    }
    std::thread::scope(|sc| {
        for k in &keys {
            let store = r.store.clone();
            sc.spawn(move || {
                for _ in 0..25 {
                    let got = store.fetch(&path(k));
                    assert!(got.is_ok(), "{:?}", got.err());
                }
            });
        }
    });
    assert_eq!(r.store.inflight_len(), 0);
}

/// The cache limit is this computer's: `bucket.cache {limitMb}` keeps it outside the library, and a library whose
/// prefs.json says `bucketCacheMb: 0` (a shared or crafted one) evicts nothing when it opens.
#[test]
fn the_cache_limit_is_the_machines_and_a_library_cant_set_it() {
    let mut r = rig("machine-limit");
    r.fake.put("lib/kept.jpg", jpeg(48, 32, 1));
    r.store.fetch(&path("lib/kept.jpg")).unwrap();
    let c = r.s.execute("bucket.cache", &json!({"limitMb": 777})).unwrap();
    assert_eq!((c["limitMb"].as_u64(), c["limitFrom"].as_str()), (Some(777), Some("settings")), "{c}");
    let prefs_path = r.lib.join("Library").join("prefs.json");
    let prefs = std::fs::read_to_string(&prefs_path).unwrap_or_default();
    assert!(!prefs.contains("777"), "not in the library: {prefs}");
    // a library that says 0
    let mut prefs: Value = serde_json::from_str(&prefs).unwrap_or(json!({}));
    prefs["bucketCacheMb"] = json!(0);
    std::fs::write(&prefs_path, serde_json::to_vec(&prefs).unwrap()).unwrap();
    let (store, cache) = (r.store.clone(), r.lib.join("cache"));
    drop(std::mem::take(&mut r.s));
    let mut t = Session::new().with_fs();
    t.bucket_cache_dir = Some(cache);
    t.install_bucket(store.clone());
    t.open_library(r.lib.join("Library"), false).unwrap();
    assert!(store.is_local(&path("lib/kept.jpg")), "nothing was evicted by the library's setting");
    assert_eq!(t.execute("bucket.cache", &json!({})).unwrap()["limitMb"], 777);
}

/// A reference found in a library's prefs.json makes no request on a computer that hasn't approved it (a shared or
/// crafted library would otherwise use this computer's credentials): bucket.references says needsApproval, loads and
/// listings are refused with the reason, and bucket.approve (checked against the profile, no request) lets it in. One
/// that records no provider or bucket is skipped when the library opens.
#[test]
fn a_reference_from_a_library_waits_for_this_computers_approval() {
    let mut r = rig("approval");
    let creds = r.lib.join("credentials");
    std::fs::write(&creds, "[test]\nprovider = s3\nregion = us-east-1\nbucket = photos-1\nkey_id = k\nsecret = s\n").unwrap();
    r.fake.put("lib/a.jpg", jpeg(32, 24, 1));
    r.s.save_prefs().unwrap();
    let prefs_path = r.lib.join("Library").join("prefs.json");
    let mut prefs: Value = serde_json::from_slice(&std::fs::read(&prefs_path).unwrap()).unwrap();
    prefs["buckets"].as_array_mut().unwrap().push(json!({"id": "blank", "readProfile": "test"}));
    std::fs::write(&prefs_path, serde_json::to_vec(&prefs).unwrap()).unwrap();
    let (store, cache) = (r.store.clone(), r.lib.join("cache"));
    drop(std::mem::take(&mut r.s));
    // another computer's view: its own machine folder, no approvals
    let mut t = Session::new().with_fs();
    t.bucket_cache_dir = Some(cache);
    t.bucket_machine_dir = Some(r.lib.join("other-machine"));
    store.set_credentials_file(creds);
    store.set_connector(r.fake.connector());
    t.install_bucket(store.clone());
    t.open_library(r.lib.join("Library"), false).unwrap();
    assert!(t.bucket_refs.iter().all(|b| b.id != "blank"), "a reference with no provider or bucket is skipped");
    let refs = t.execute("bucket.references", &json!({})).unwrap();
    assert_eq!(refs["references"][0]["needsApproval"], true, "{refs}");
    r.fake.clear_calls();
    let e = t.execute("bucket.list", &json!({"ref": "main"})).unwrap_err().to_string();
    assert!(e.contains("isn't approved on this computer"), "{e}");
    assert!(store.fetch(&path("lib/a.jpg")).is_err());
    assert!(r.fake.calls().is_empty(), "no request: {:?}", r.fake.calls());
    let a = t.execute("bucket.approve", &json!({"ref": "main"})).unwrap();
    assert_eq!(a["approved"], "main");
    assert!(r.fake.calls().is_empty(), "approving makes no request");
    assert_eq!(t.execute("bucket.references", &json!({})).unwrap()["references"][0]["needsApproval"], false);
    t.execute("bucket.list", &json!({"ref": "main"})).unwrap();
    // the approval is this computer's: it holds when the library opens again here
    drop(t);
    let mut u = Session::new().with_fs();
    u.bucket_machine_dir = Some(r.lib.join("other-machine"));
    u.open_library(r.lib.join("Library"), false).unwrap();
    assert!(u.bucket_unapproved.is_empty(), "{:?}", u.bucket_unapproved);
}

/// A library not on disk has no folder to name it by: an approval given to one is its session's, never written for
/// another such library (one opened later, in this process or another) to match.
#[test]
fn an_approval_of_a_library_not_on_disk_is_never_anothers() {
    let r = rig("memory-approval");
    let creds = r.lib.join("credentials");
    std::fs::write(&creds, "[test]\nprovider = s3\nregion = us-east-1\nbucket = photos-1\nkey_id = k\nsecret = s\n").unwrap();
    r.store.set_credentials_file(creds);
    let machine = r.lib.join("memory-machine");
    let open = |store: &Arc<BucketStore>| {
        let mut s = Session::new();
        s.bucket_machine_dir = Some(machine.clone());
        s.install_bucket(store.clone());
        let stores = crate::library::LibraryStores {
            dir: "memory".into(),
            catalog: Box::new(lightcraft_catalog::MemStore::new()),
            files: Box::new(lightcraft_catalog::MemStore::new()),
            on_disk: false,
        };
        s.open_library_in(stores, false).unwrap();
        s.bucket_refs = vec![reference()];
        s.bucket_unapproved = s.unapproved_bucket_refs();
        s
    };
    let mut a = open(&r.store);
    assert_eq!(a.bucket_unapproved, ["main"], "not approved to begin with");
    a.execute("bucket.approve", &json!({"ref": "main"})).unwrap();
    assert!(a.bucket_unapproved.is_empty(), "approved in its session");
    let b = open(&r.store);
    assert_eq!(b.bucket_unapproved, ["main"], "another library not on disk isn't approved by it");
}

/// `bucket.connect` right after a window checked the reference off its UI thread doesn't list the bucket again (on
/// the window's thread); once the check is used, or two minutes on, it lists.
#[test]
fn connect_after_a_check_lists_the_bucket_once() {
    let mut r = rig("connect-once");
    let creds = r.lib.join("credentials");
    std::fs::write(&creds, "[test]\nprovider = s3\nregion = us-east-1\nbucket = photos-1\nkey_id = k\nsecret = s\n").unwrap();
    r.store.set_credentials_file(creds);
    r.store.set_connector(r.fake.connector());
    let checked =
        BucketRef { id: "second".into(), provider: "s3".into(), bucket: "photos-1".into(), read_profile: "test".into(), ..Default::default() };
    r.store.check_reference(&checked).unwrap();
    r.fake.clear_calls();
    r.s.execute("bucket.connect", &json!({"id": "second", "readProfile": "test"})).unwrap();
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
    r.s.execute("bucket.connect", &json!({"id": "second", "readProfile": "test"})).unwrap();
    assert_eq!(r.fake.calls().len(), 1, "a check is used once");
}

/// Credentials a person typed are checked before anything is saved; saved, they are a new section under a free name
/// with the rest of the file as it was, and `bucket.connect` with it lists nothing again. A store that reaches a test
/// bucket never checks typed credentials against a real service, and a refusal never holds the key.
#[test]
fn typed_credentials_are_checked_then_saved_under_a_free_name() {
    use lightcraft_bucket::{Credentials, Error, Profile, Provider, Secret};
    let mut r = rig("typed");
    let creds = r.lib.join("credentials");
    let old = "# by hand\n[second]\nprovider = s3\nregion = us-east-1\nbucket = photos-1\nkey_id = k\nsecret = s\n";
    std::fs::write(&creds, old).unwrap();
    r.store.set_credentials_file(creds.clone());
    r.store.set_connector(r.fake.connector());
    let typed = Credentials { key_id: "TYPED-NOT-A-KEY".into(), secret: Secret::new("typed-not-a-secret") };
    let profile = Profile::new(Provider::S3, None, "us-east-1", "photos-1", typed);

    let e = r.store.check_profile(&profile, "").unwrap_err();
    assert!(e.contains("typed credentials"), "a replaced connector is never bypassed for a real request: {e}");
    assert!(r.fake.calls().is_empty());

    r.store.set_profile_connector(r.fake.profile_connector());
    let refusal = Error::AccessDenied { code: Some("SignatureDoesNotMatch".into()), message: Some("the signature does not match".into()) };
    *r.fake.list_error.lock().unwrap() = Some(refusal);
    let e = r.store.check_profile(&profile, "").unwrap_err();
    assert!(e.contains("SignatureDoesNotMatch") && e.contains("s3://photos-1/"), "{e}");
    assert!(!e.contains("typed-not-a-secret") && !e.contains("TYPED-NOT-A-KEY"), "{e}");
    *r.fake.list_error.lock().unwrap() = None;

    let seen = r.store.check_profile(&profile, "").unwrap();
    assert_eq!(std::fs::read_to_string(&creds).unwrap(), old, "a check saves nothing");
    let saved = r.store.save_profile("second", &profile, "second", "", seen).unwrap();
    assert_eq!(saved, "second-2", "the section already there is not overwritten");
    assert!(std::fs::read_to_string(&creds).unwrap().starts_with(old));
    assert_eq!(lightcraft_bucket::load_profile(Some(&creds), &saved).unwrap(), profile);

    r.fake.clear_calls();
    let v = r.s.execute("bucket.connect", &json!({"id": "second", "readProfile": saved})).unwrap();
    assert!(r.fake.calls().is_empty(), "the check stands for the listing: {:?}", r.fake.calls());
    assert_eq!(v["reference"]["readProfile"], "second-2");
    let prefs = std::fs::read_to_string(r.lib.join("Library").join("prefs.json")).unwrap();
    assert!(
        prefs.contains("second-2") && !prefs.contains("typed-not-a-secret") && !prefs.contains("TYPED-NOT-A-KEY"),
        "the library names the profile only"
    );
}

/// What a person types for reference `main`: fake keys, for the bucket `bucket`.
fn typed_keys(bucket: &str) -> lightcraft_bucket::Profile {
    use lightcraft_bucket::{Credentials, Profile, Provider, Secret};
    let typed = Credentials { key_id: "TYPED-NOT-A-KEY".into(), secret: Secret::new("typed-not-a-secret") };
    Profile::new(Provider::S3, None, "us-east-1", bucket, typed)
}

/// The rig's store reading the credentials file `creds`, as on a computer that just opened the library: no
/// connection made yet, and a reference without keys there is said to have none.
fn on_this_computer(r: &Rig, creds: &Path) {
    r.store.set_credentials_file(creds.to_path_buf());
    r.store.set_connector(r.fake.connector());
    r.store.set_profile_connector(r.fake.profile_connector());
    r.store.set_keys_checked(true);
}

/// A library whose keys aren't on this computer (no credentials file, or one without the section its connection reads
/// with): every load says so with one sentinel and asks nothing of the bucket, the state is found once and logged
/// once per change, a photo with a smart preview still renders, and `bucket.status` and `bucket.references` say it as
/// a value. Keys saved under the name the connection expects clear it without a restart.
#[test]
fn a_connection_without_keys_on_this_computer_says_so_once_and_asks_nothing() {
    use super::{BUCKET_NO_KEYS, NoKeys};
    let mut r = rig("no-keys");
    let creds = r.lib.join("credentials");
    r.fake.put("shoot/a.jpg", jpeg(96, 64, 3));
    r.fake.put("shoot/b.jpg", jpeg(64, 48, 4));
    add(&mut r.s, &["shoot/a.jpg", "shoot/b.jpg"]);
    let ids: Vec<PhotoId> = r.s.catalog.photos().map(|p| p.id).collect();
    let (a, b) = (path("shoot/a.jpg"), path("shoot/b.jpg"));
    let smart = r.s.catalog.photos().find(|p| matches!(&p.source, lightcraft_catalog::Source::File { path } if *path == a)).unwrap().id;
    r.s.execute("library.smartPreviews", &json!({"ids": [smart.0]})).unwrap();
    r.s.execute("bucket.evict", &json!({"ids": ids.iter().map(|i| i.0).collect::<Vec<_>>()})).unwrap();
    assert!(!r.store.is_local(&a) && !r.store.is_local(&b));

    // (a) no credentials file
    on_this_computer(&r, &creds);
    r.fake.clear_calls();
    let full = r.s.media.file_loader.clone().unwrap();
    assert_eq!(r.store.state(&b), BucketState::Remote, "nothing was asked of it yet");
    for _ in 0..20 {
        assert_eq!(full(&b, 64, RawDecode::default()).map(|_| ()).unwrap_err(), BUCKET_NO_KEYS);
    }
    assert_eq!(r.store.fetch(&b).map(|_| ()).unwrap_err(), BUCKET_NO_KEYS);
    assert!(r.s.execute("bucket.list", &json!({"ref": "main"})).unwrap_err().to_string().contains(BUCKET_NO_KEYS));
    assert!(r.fake.calls().is_empty(), "no request without keys: {:?}", r.fake.calls());
    assert_eq!(r.store.keys_logged(), 1, "said once for the reference, not once per load");
    assert_eq!(r.store.state(&b), BucketState::NoKeys);
    let missing = r.store.without_keys("main").unwrap();
    assert_eq!((missing.why, missing.profile.as_str(), missing.file.as_path()), (NoKeys::NoFile, "test", creds.as_path()));
    let status = r.s.execute("bucket.status", &json!({"ids": ids.iter().map(|i| i.0).collect::<Vec<_>>()})).unwrap();
    assert!(status["photos"].as_array().unwrap().iter().all(|p| p["state"] == "noKeys"), "{status}");
    assert_eq!(r.s.execute("bucket.references", &json!({})).unwrap()["references"][0]["keys"], "noFile");

    // a photo with a smart preview renders as it does while the bucket can't be reached
    r.s.media.rendered.clear();
    r.s.media.clear_sources();
    r.s.media.forget(smart);
    r.s.render_now(smart, 48, 32).expect("renders from the smart preview");
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());

    // (b) a credentials file without the section: the same state, said once more because it changed
    std::fs::write(&creds, "# mine\n[elsewhere]\nprovider = s3\nregion = us-east-1\nbucket = other-photos\nkey_id = k\nsecret = s\n").unwrap();
    for _ in 0..20 {
        assert_eq!(full(&b, 64, RawDecode::default()).map(|_| ()).unwrap_err(), BUCKET_NO_KEYS);
    }
    assert_eq!(r.store.without_keys("main").unwrap().why, NoKeys::NoSection);
    assert_eq!(r.store.keys_logged(), 2);
    assert_eq!(r.s.execute("bucket.references", &json!({})).unwrap()["references"][0]["keys"], "noSection");
    assert_eq!(r.store.keys_logged(), 2, "asking again logs nothing");
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
    keys_for_the_bucket_clear_it(&mut r, &creds, &b);
}

/// Keys for another bucket are refused before any request and nothing is saved; the connection's own are saved as the
/// section it reads with, and its photos load.
fn keys_for_the_bucket_clear_it(r: &mut Rig, creds: &Path, b: &str) {
    let full = r.s.media.file_loader.clone().unwrap();
    let before = std::fs::read_to_string(creds).unwrap();
    let e = r.store.save_keys(&reference(), &typed_keys("other-photos"), false).unwrap_err();
    assert!(e.contains("doesn't match") && e.contains("(bucket)"), "{e}");
    assert!(!e.contains("typed-not-a-secret") && !e.contains("TYPED-NOT-A-KEY"), "{e}");
    assert_eq!(std::fs::read_to_string(creds).unwrap(), before);
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
    assert_eq!(r.store.state(b), BucketState::NoKeys);

    // the keys, saved as the section the connection reads with: the rest of the file as it was, and the photos load
    let keys = typed_keys("photos-1");
    r.store.check_profile(&keys, "").unwrap();
    r.store.save_keys(&reference(), &keys, false).unwrap();
    let text = std::fs::read_to_string(creds).unwrap();
    assert!(text.starts_with(&before), "every other section is kept");
    assert_eq!(lightcraft_bucket::load_profile(Some(creds), "test").unwrap(), keys);
    assert_eq!(r.store.without_keys("main"), None);
    assert_eq!(r.store.state(b), BucketState::Remote, "cleared without a restart");
    assert_eq!(r.s.execute("bucket.references", &json!({})).unwrap()["references"][0]["keys"], "present");
    // (the store reaches the test bucket through its fake connector; the file only says the keys are here)
    full(b, 64, RawDecode::default()).expect("loads now");
    assert_eq!(r.store.keys_logged(), 2);
}

/// Keys are added, never replaced: a section of the name the connection reads with that is already in the file (one
/// for another bucket, say) is left as it is, and the refusal names the profile and the file. The upload profile's
/// section is checked before either is written.
#[test]
fn adding_keys_never_overwrites_a_section_that_is_there() {
    let r = rig("keys-taken");
    let creds = r.lib.join("credentials");
    let other = "[test]\nprovider = s3\nregion = us-east-1\nbucket = someone-elses\nkey_id = k\nsecret = s\n";
    std::fs::write(&creds, other).unwrap();
    on_this_computer(&r, &creds);
    let e = r.store.save_keys(&reference(), &typed_keys("photos-1"), false).unwrap_err();
    assert!(e.contains("[test]") && e.contains(&*creds.to_string_lossy()) && e.contains("left as it is"), "{e}");
    assert!(!e.contains("typed-not-a-secret") && !e.contains("TYPED-NOT-A-KEY"), "{e}");
    assert_eq!(std::fs::read_to_string(&creds).unwrap(), other);

    // the upload profile's name is taken: the read profile isn't written either
    let mut both = reference();
    both.read_profile = "reads".into();
    both.write_profile = Some("test".into());
    let e = r.store.save_keys(&both, &typed_keys("photos-1"), true).unwrap_err();
    assert!(e.contains("[test]"), "{e}");
    assert_eq!(std::fs::read_to_string(&creds).unwrap(), other);
    // not asked to upload with them: only the read profile is added
    r.store.save_keys(&both, &typed_keys("photos-1"), false).unwrap();
    assert_eq!(lightcraft_bucket::profile_names(&std::fs::read_to_string(&creds).unwrap()).unwrap(), ["test", "reads"]);
    // both, for a connection whose two profiles are missing
    both.read_profile = "reads-2".into();
    both.write_profile = Some("uploads-2".into());
    r.store.save_keys(&both, &typed_keys("photos-1"), true).unwrap();
    assert_eq!(lightcraft_bucket::profile_names(&std::fs::read_to_string(&creds).unwrap()).unwrap(), ["test", "reads", "reads-2", "uploads-2"]);
    assert!(r.fake.calls().is_empty(), "saving asks nothing of the bucket: {:?}", r.fake.calls());
}

/// Keys on this computer are not its approval: a reference a copied library brought still makes no request once its
/// keys are saved here, until `bucket.approve`. An upload profile that isn't here doesn't stand in the way of that
/// approval (uploads wait for it); one that is here and can't be read does.
#[test]
fn keys_added_for_a_reference_dont_approve_it() {
    let mut r = rig("keys-approval");
    let creds = r.lib.join("credentials");
    r.fake.put("lib/a.jpg", jpeg(32, 24, 1));
    r.s.bucket_refs[0].write_profile = Some("uploads".into());
    r.s.save_prefs().unwrap();
    let (store, cache) = (r.store.clone(), r.lib.join("cache"));
    drop(std::mem::take(&mut r.s));
    // another computer's view: its own machine folder, no approvals, no credentials file
    let mut t = Session::new().with_fs();
    t.bucket_cache_dir = Some(cache);
    t.bucket_machine_dir = Some(r.lib.join("other-machine"));
    on_this_computer(&r, &creds);
    t.install_bucket(store.clone());
    t.open_library(r.lib.join("Library"), false).unwrap();
    let main = t.bucket_refs[0].clone();
    let refs = t.execute("bucket.references", &json!({})).unwrap();
    assert_eq!((&refs["references"][0]["needsApproval"], &refs["references"][0]["keys"]), (&json!(true), &json!("noFile")), "{refs}");
    assert!(t.execute("bucket.approve", &json!({"ref": "main"})).is_err(), "nothing to check the reference against");

    store.save_keys(&main, &typed_keys("photos-1"), false).unwrap();
    let refs = t.execute("bucket.references", &json!({})).unwrap();
    assert_eq!((&refs["references"][0]["needsApproval"], &refs["references"][0]["keys"]), (&json!(true), &json!("present")), "{refs}");
    let e = t.execute("bucket.list", &json!({"ref": "main"})).unwrap_err().to_string();
    assert!(e.contains("isn't approved on this computer"), "{e}");
    assert!(store.fetch(&path("lib/a.jpg")).is_err());
    assert!(r.fake.calls().is_empty(), "keys alone let nothing through: {:?}", r.fake.calls());

    // an upload profile that is here and unreadable still refuses the approval
    let saved = std::fs::read_to_string(&creds).unwrap();
    std::fs::write(&creds, format!("{saved}\n[uploads]\nprovider = s3\n")).unwrap();
    let e = t.execute("bucket.approve", &json!({"ref": "main"})).unwrap_err().to_string();
    assert!(e.contains("writeProfile"), "{e}");
    std::fs::write(&creds, &saved).unwrap();
    // one that isn't here at all doesn't: reading is approved, and recorded for this computer
    assert_eq!(t.execute("bucket.approve", &json!({"ref": "main"})).unwrap()["approved"], "main");
    assert!(r.fake.calls().is_empty(), "approving makes no request");
    t.execute("bucket.list", &json!({"ref": "main"})).unwrap();
    let approvals = std::fs::read_to_string(r.lib.join("other-machine").join(super::approvals::FILE)).unwrap();
    assert!(approvals.contains("\"main\"") && !approvals.contains("typed-not-a-secret"), "{approvals}");
}

/// A bucket that can't be reached (or refuses, or lacks what was asked) is not the caller's parameters: its error kind
/// isn't BadParams, and the bucket's words (the sentinel) stay whole in the message.
#[test]
fn an_unreachable_bucket_is_not_a_bad_parameter() {
    let mut r = rig("error-kind");
    r.fake.offline.store(true, Ordering::Relaxed);
    for (cmd, p) in [("bucket.list", json!({"ref": "main"})), ("bucket.add", json!({"ref": "main", "prefix": "shoot/"}))] {
        let e = r.s.execute(cmd, &p).unwrap_err();
        assert_ne!(e.kind(), crate::ErrorKind::BadParams, "{cmd}: {e}");
        assert!(e.to_string().contains(BUCKET_OFFLINE), "{cmd}: {e}");
        assert!(!e.to_string().contains("invalid parameters"), "{cmd}: {e}");
    }
    // a parameter that is wrong still is
    assert_eq!(r.s.execute("bucket.list", &json!({"ref": "nope"})).unwrap_err().kind(), crate::ErrorKind::BadParams);
}

/// A raw in a bucket with a smart preview gets its grid thumbnail from the smart preview, with no request to the
/// bucket (measurement B: an ARW's thumbnail read its embedded preview by ranges, 4 requests, where a HIF's took none).
#[test]
fn a_raw_with_a_smart_preview_gets_its_grid_thumbnail_with_no_request() {
    let mut r = rig("smart-thumb");
    // (an embedded preview big enough to be the thumbnail)
    let fixture = crate::files::tests::Fixture { dng: true, sony: true, ..Default::default() };
    r.fake.put("shoot/b.dng", crate::files::tests::tiff_with_preview_strip(&jpeg(512, 342, 1), 3_000_000, fixture));
    add(&mut r.s, &["shoot/b.dng"]);
    let id = r.s.active().unwrap();
    let built = r.s.execute("library.smartPreviews", &json!({})).unwrap();
    assert_eq!(built["built"], 1, "{built}");
    r.s.execute("bucket.evict", &json!({})).unwrap();
    r.fake.clear_calls();
    let thumb = r.s.execute("photo.gridThumbnail", &json!({"id": id.0, "fresh": true})).unwrap();
    assert_eq!(thumb["ok"], true, "{thumb}");
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
}

/// A grid thumbnail that can't be made is the command's error, not `ok: true` around `ok: false` (measurement C), and
/// its text keeps the sentinel.
#[test]
fn a_grid_thumbnail_that_cant_be_made_is_an_error() {
    let mut r = rig("thumb-error");
    r.fake.put("shoot/a.jpg", jpeg(96, 64, 3));
    add_bare(&mut r.s, &["shoot/a.jpg"]);
    let id = r.s.active().unwrap();
    r.s.execute("bucket.evict", &json!({})).unwrap();
    r.s.execute("bucket.cache", &json!({"maxUnpromptedDownloadPerFileMb": 0})).unwrap();
    let e = r.s.execute("photo.gridThumbnail", &json!({"id": id.0, "fresh": true})).unwrap_err();
    assert!(e.to_string().contains(BUCKET_REMOTE), "{e}");
    assert_ne!(e.kind(), crate::ErrorKind::BadParams);
}

/// A grid thumbnail with no stored thumbnail and no ranged route downloads the original whole in the background, when
/// it is no larger than this computer downloads without asking (each cell is an action of its own): into the cache of
/// originals, counted as `thumbnail:whole`. A larger one is BUCKET_REMOTE and nothing is downloaded.
#[test]
fn a_thumbnail_downloads_an_original_whole_within_the_limit() {
    let mut r = rig("thumb-whole");
    r.fake.put("shoot/a.jpg", jpeg(96, 64, 3));
    add_bare(&mut r.s, &["shoot/a.jpg"]);
    r.fake.whole_labels.lock().unwrap().clear();
    let id = r.s.active().unwrap();
    let thumb = |r: &mut Rig| r.s.execute("photo.gridThumbnail", &json!({"id": id.0, "fresh": true}));

    // larger than the limit: refused, no download
    r.s.execute("bucket.evict", &json!({})).unwrap();
    r.store.set_max_unprompted_download(r.fake.meta_size("shoot/a.jpg") - 1, u64::MAX);
    r.fake.clear_calls();
    assert!(thumb(&mut r).unwrap_err().to_string().contains(BUCKET_REMOTE));
    assert_eq!(r.fake.whole_downloads(), 0, "{:?}", r.fake.calls());

    // exactly the limit: downloaded whole, once, into the cache, and counted as a thumbnail's
    r.store.set_max_unprompted_download(r.fake.meta_size("shoot/a.jpg"), 0);
    assert_eq!(thumb(&mut r).unwrap()["ok"], true);
    assert_eq!(r.fake.whole_downloads(), 1, "{:?}", r.fake.calls());
    assert!(r.store.is_local(&path("shoot/a.jpg")), "kept in the cache of originals");
    assert_eq!(*r.fake.whole_labels.lock().unwrap(), ["thumbnail:whole"], "counted as a thumbnail's");

    // the setting is this computer's: saved, reported, and back to the default with null
    r.s.execute("bucket.evict", &json!({})).unwrap();
    let report = r.s.execute("bucket.cache", &json!({"maxUnpromptedDownloadPerFileMb": 0})).unwrap();
    assert_eq!(
        (report["maxUnpromptedDownloadPerFileMb"].as_u64(), report["maxUnpromptedDownloadPerFileFrom"].as_str()),
        (Some(0), Some("settings")),
        "{report}"
    );
    assert_eq!(report["maxUnpromptedDownloadPerFolderFrom"], "default", "the other limit is its own setting: {report}");
    r.fake.clear_calls();
    assert!(thumb(&mut r).is_err());
    assert_eq!(r.fake.whole_downloads(), 0);
    let report = r.s.execute("bucket.cache", &json!({"maxUnpromptedDownloadPerFileMb": null, "maxUnpromptedDownloadPerFolderMb": 7})).unwrap();
    assert_eq!(report["maxUnpromptedDownloadPerFileFrom"], "default", "{report}");
    assert!(report["maxUnpromptedDownloadPerFileMb"].as_u64().unwrap() > 0, "{report}");
    assert_eq!(
        (report["maxUnpromptedDownloadPerFolderMb"].as_u64(), report["maxUnpromptedDownloadPerFolderFrom"].as_str()),
        (Some(7), Some("settings")),
        "{report}"
    );
    assert_eq!(r.store.max_unprompted_download().1, 7 << 20, "applied");
    assert!(report.get("thumbnailBudgetMb").is_none() && report.get("thumbnailDownloadMb").is_none(), "{report}");
    assert_eq!(thumb(&mut r).unwrap()["ok"], true, "the default limit downloads a small original");
}

/// A settings file an older version wrote (with the thumbnail limit and budget it had) still reads: its cache limit
/// is kept, the keys that are gone are passed over, and the new limit is the default.
#[test]
fn an_older_settings_file_still_reads() {
    let dir = crate::tests_xmp::temp_dir("bucket-old-settings");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(super::machine::SETTINGS), br#"{"cacheMb": 5000, "thumbnailDownloadMb": 64, "thumbnailBudgetMb": 2048}"#).unwrap();
    let settings = super::machine::read_settings(&dir);
    assert_eq!(settings.cache_mb, Some(5000));
    assert_eq!((settings.max_unprompted_download_per_file_mb, settings.max_unprompted_download_per_folder_mb), (None, None));
    let (per_file, per_folder) = super::machine::max_unprompted_download_mb(Some(&dir));
    assert_eq!((per_file.1, per_folder.1), (super::machine::LimitFrom::Default, super::machine::LimitFrom::Default));
    // written again, the old keys are gone and the rest is kept
    super::machine::write_settings(&dir, &super::machine::Settings { max_unprompted_download_per_file_mb: Some(100), ..settings }).unwrap();
    let text = std::fs::read_to_string(dir.join(super::machine::SETTINGS)).unwrap();
    assert!(!text.contains("thumbnail") && text.contains("cacheMb") && text.contains("maxUnpromptedDownloadPerFileMb"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `bucket.add` describes every object by ranged reads first; the ones that need a whole download are downloaded only
/// when they add up to no more than this computer downloads without asking. Over it, they are neither downloaded nor
/// added: they come back in `needsDownload` and the rest is added. With `allowDownloads` they are added.
#[test]
fn an_add_asks_before_downloading_more_than_the_limit() {
    let mut r = rig("add-confirm");
    r.fake.put("s/a.jpg", jpeg(96, 64, 1));
    r.fake.put("s/b.jpg", jpeg(96, 64, 2));
    r.fake.put("s/c.dng", raw_with_preview(3_000_000));
    let (a, b) = (r.fake.meta_size("s/a.jpg"), r.fake.meta_size("s/b.jpg"));
    // each JPEG fits the limit for one file, the two together are more than one action downloads
    r.store.set_max_unprompted_download(a.max(b), a.max(b) + 1);
    let added = add(&mut r.s, &["s/a.jpg", "s/b.jpg", "s/c.dng"]);
    assert_eq!(added["imported"].as_array().unwrap().len(), 1, "only the raw, described by ranges: {added}");
    assert_eq!(added["files"].as_array().unwrap().len(), 1, "{added}");
    assert_eq!(added["files"][0]["route"], "planned", "{added}");
    assert_eq!((added["needsDownload"]["bytes"].as_u64(), added["needsDownload"]["limit"].as_str()), (Some(a + b), Some("perFolder")), "{added}");
    let held: Vec<(&str, u64)> =
        added["needsDownload"]["files"].as_array().unwrap().iter().map(|f| (f["key"].as_str().unwrap(), f["size"].as_u64().unwrap())).collect();
    assert_eq!(held, [("s/a.jpg", a), ("s/b.jpg", b)]);
    assert_eq!(r.fake.whole_downloads(), 0, "nothing was downloaded whole: {:?}", r.fake.calls());
    assert!(r.s.catalog.photos().all(|p| !matches!(&p.source, lightcraft_catalog::Source::File { path } if path.ends_with(".jpg"))));

    // agreed: the ones left out are added, each downloaded once
    let keys: Vec<&str> = held.iter().map(|(k, _)| *k).collect();
    let added = r.s.execute("bucket.add", &json!({"ref": "main", "keys": keys, "allowDownloads": true})).unwrap();
    assert_eq!(added["imported"].as_array().unwrap().len(), 2, "{added}");
    assert_eq!(added["needsDownload"], json!({"files": [], "bytes": 0, "unknown": 0, "limit": null}), "{added}");
    assert_eq!(r.fake.whole_downloads(), 2, "{:?}", r.fake.calls());

    // under the limit nothing is asked: as before
    r.fake.put("s/d.jpg", jpeg(96, 64, 4));
    r.fake.put("s/e.jpg", jpeg(200, 150, 5));
    let (d, e) = (r.fake.meta_size("s/d.jpg"), r.fake.meta_size("s/e.jpg"));
    assert!(e > d);
    // one file larger than a single file may be, the total within what an action may download: only that one is
    // left out, and the limit is named
    r.store.set_max_unprompted_download(d, d + e);
    let added = add(&mut r.s, &["s/d.jpg", "s/e.jpg"]);
    assert_eq!((added["imported"].as_array().unwrap().len(), added["files"][0]["route"].as_str()), (1, Some("whole")), "{added}");
    assert_eq!(added["needsDownload"], json!({"files": [{"key": "s/e.jpg", "size": e}], "bytes": e, "unknown": 0, "limit": "perFile"}), "{added}");
}

/// While an add runs, its `bucketAdd` row says how many bytes were read for it so far (ranged reads and downloads)
/// beside its count, and stays cancellable.
#[test]
fn the_add_row_counts_the_bytes_read() {
    let mut r = rig("add-row");
    r.fake.put("s/a.dng", raw_with_preview(3_000_000));
    r.fake.put("s/b.jpg", jpeg(96, 64, 2));
    // (held at the JPEG's download, after the raw was described by ranges)
    r.fake.hold_downloads.store(true, Ordering::Relaxed);
    let mut job = crate::bucket::BucketAdd::new(&mut r.s, &json!({"ref": "main", "keys": ["s/a.dng", "s/b.jpg"]})).unwrap();
    let activity = r.s.activity.clone();
    let worker = std::thread::spawn(move || {
        job.prepare();
        job
    });
    let row = || activity.list().into_iter().find(|t| t.kind == "bucketAdd");
    let t0 = std::time::Instant::now();
    while r.fake.whole_downloads() == 0 && t0.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let held = row().expect("the row is there while the add runs");
    assert_eq!(held.bytes_read, r.fake.range_bytes(), "what the ranged reads took so far: {held:?}");
    assert!(held.bytes_read > 0 && held.cancellable, "{held:?}");
    r.fake.hold_downloads.store(false, Ordering::Relaxed);
    let job = worker.join().unwrap();
    let done = row().expect("still there until the photos are added");
    assert_eq!(done.bytes_read, held.bytes_read + r.fake.meta_size("s/b.jpg"), "and the download: {done:?}");
    let added = job.finish(&mut r.s).unwrap();
    assert_eq!(added["imported"].as_array().unwrap().len(), 2, "{added}");
    assert!(row().is_none());
}

/// An action that would download more whole originals than this computer does without asking is refused with
/// `BUCKET_CONFIRM` and what it would download; nothing is downloaded until the same action says `allowDownloads`.
/// `bucket.fetch`, building Smart Previews and opening one large photo all keep the rule.
#[test]
fn downloads_over_the_limit_need_agreement() {
    let mut r = rig("confirm");
    r.fake.put("s/a.jpg", jpeg(96, 64, 1));
    r.fake.put("s/b.jpg", jpeg(96, 64, 2));
    let added = add(&mut r.s, &["s/a.jpg", "s/b.jpg"]);
    let ids = added["imported"].clone();
    r.s.execute("bucket.evict", &json!({})).unwrap();
    let (a, b) = (r.fake.meta_size("s/a.jpg"), r.fake.meta_size("s/b.jpg"));
    r.store.set_max_unprompted_download(a.max(b), a.max(b));
    r.fake.clear_calls();

    for (cmd, params) in [("bucket.fetch", json!({"ids": ids})), ("library.smartPreviews", json!({"ids": ids}))] {
        let e = r.s.execute(cmd, &params).unwrap_err();
        // (told by its kind, which carries the numbers; its text says the same, after the command's name)
        let need = super::ConfirmNeed { files: 2, bytes: a + b, unknown: 0, limit: super::DownloadLimit::PerFolder };
        assert_eq!(e.kind(), crate::ErrorKind::ConfirmDownloads(need), "{cmd}: {e}");
        assert_eq!(super::confirm_of_command(cmd, &e.to_string()), Some(need), "{cmd}: {e}");
        assert!(e.to_string().contains(super::BUCKET_CONFIRM), "{e}");
    }
    assert_eq!(r.fake.whole_downloads(), 0, "refused: nothing downloaded: {:?}", r.fake.calls());

    // one at a time each fits: no question
    let one = r.s.execute("bucket.fetch", &json!({"ids": [ids[0]]})).unwrap();
    assert_eq!(one["fetched"].as_array().unwrap().len(), 1, "{one}");
    // what is here already doesn't count: the other one alone fits too
    let rest = r.s.execute("bucket.fetch", &json!({"ids": ids})).unwrap();
    assert_eq!((rest["fetched"].as_array().unwrap().len(), rest["alreadyLocal"].as_array().unwrap().len()), (1, 1), "{rest}");

    // agreed: both download
    r.s.execute("bucket.evict", &json!({})).unwrap();
    let all = r.s.execute("bucket.fetch", &json!({"ids": ids, "allowDownloads": true})).unwrap();
    assert_eq!(all["fetched"].as_array().unwrap().len(), 2, "{all}");

    // one original larger than the limit: opening it is refused too, with its size, until it is agreed to
    r.s.execute("bucket.evict", &json!({})).unwrap();
    r.store.set_max_unprompted_download(a - 1, u64::MAX);
    // (and a fetch of both names the per-file limit, with everything it would download)
    let e = r.s.execute("bucket.fetch", &json!({"ids": ids})).unwrap_err();
    let need = super::ConfirmNeed { files: 2, bytes: a + b, unknown: 0, limit: super::DownloadLimit::PerFile };
    assert_eq!(e.kind(), crate::ErrorKind::ConfirmDownloads(need), "{e}");
    let full = r.s.media.file_loader.clone().unwrap();
    let before = r.fake.whole_downloads();
    let e = full(&path("s/a.jpg"), 64, RawDecode::default()).map(|_| ()).unwrap_err();
    let alone = super::ConfirmNeed { files: 1, bytes: a, unknown: 0, limit: super::DownloadLimit::PerFile };
    assert_eq!(e, alone.text(), "the sentinel and what it would download, alone");
    assert_eq!(r.fake.whole_downloads(), before, "{:?}", r.fake.calls());
    let agreed = r.store.allow_downloads(&[path("s/a.jpg")]);
    full(&path("s/a.jpg"), 64, RawDecode::default()).expect("agreed: downloaded and loaded");
    drop(agreed);
    // (the agreement was for that action only)
    r.s.execute("bucket.evict", &json!({})).unwrap();
    assert!(full(&path("s/a.jpg"), 64, RawDecode::default()).is_err());
}

/// Whole downloads for grid thumbnails run at most THUMBNAIL_DOWNLOADS at once: a grid scrolled through a folder of
/// small originals doesn't start one per cell.
#[test]
fn thumbnail_downloads_wait_their_turn() {
    let r = rig("thumb-turns");
    let keys = ["s/a.jpg", "s/b.jpg", "s/c.jpg"];
    for (i, k) in keys.iter().enumerate() {
        r.fake.put(k, jpeg(64, 48, i as u32));
    }
    r.fake.hold_downloads.store(true, Ordering::Relaxed);
    let workers: Vec<_> = keys
        .iter()
        .map(|k| {
            let (store, p) = (r.store.clone(), path(k));
            std::thread::spawn(move || crate::memory::in_background(|| super::for_grid_thumbnail(|| store.thumbnail_original(&p).map(|_| ()))))
        })
        .collect();
    let started = || r.fake.whole_downloads();
    let t0 = std::time::Instant::now();
    while started() < super::store::THUMBNAIL_DOWNLOADS && t0.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(started(), super::store::THUMBNAIL_DOWNLOADS, "the third waits: {:?}", r.fake.calls());
    r.fake.hold_downloads.store(false, Ordering::Relaxed);
    for w in workers {
        let _ = w.join().unwrap();
    }
    assert_eq!(started(), 3, "then it runs");
}

/// A grid thumbnail's whole download is bounded: only the object version that was sized (one replaced since by a
/// larger one isn't downloaded), and only in a grid thumbnail's job (Find Similar, look-ahead and other background
/// work never download). A turn not given soon is given up rather than waited for.
#[test]
fn a_thumbnails_whole_download_stays_within_its_bounds() {
    let mut r = rig("thumb-bounds");
    for (i, k) in ["s/a.jpg", "s/b.jpg", "s/c.jpg"].iter().enumerate() {
        r.fake.put(k, jpeg(96, 64, i as u32));
    }
    add(&mut r.s, &["s/a.jpg", "s/b.jpg", "s/c.jpg"]);
    r.s.execute("bucket.evict", &json!({})).unwrap();
    let grid = |store: &Arc<BucketStore>, k: &str| {
        crate::memory::in_background(|| super::for_grid_thumbnail(|| store.thumbnail_original(&path(k)).map(|(f, _)| f)))
    };

    // background work that isn't a grid thumbnail: nothing downloaded
    r.fake.clear_calls();
    let other = crate::memory::in_background(|| r.store.thumbnail_original(&path("s/a.jpg")).map(|(f, _)| f));
    assert_eq!(other.unwrap_err(), BUCKET_REMOTE);
    assert_eq!(r.fake.whole_downloads(), 0, "{:?}", r.fake.calls());

    // replaced since it was listed, by something larger: not downloaded, nothing kept
    r.fake.put("s/a.jpg", vec![7u8; 40 << 20]);
    assert!(grid(&r.store, "s/a.jpg").is_err());
    assert!(!r.store.is_local(&path("s/a.jpg")));
    assert_eq!(r.fake.whole_downloads(), 1, "asked for once, refused by its version: {:?}", r.fake.calls());

    // every turn taken by downloads that don't end: a third gives up while they still run
    r.s.execute("bucket.evict", &json!({})).unwrap();
    r.fake.hold_downloads.store(true, Ordering::Relaxed);
    let held: Vec<_> = ["s/b.jpg", "s/c.jpg"]
        .iter()
        .map(|k| {
            let (store, k) = (r.store.clone(), k.to_string());
            std::thread::spawn(move || grid(&store, &k).map(|_| ()))
        })
        .collect();
    let t0 = std::time::Instant::now();
    while r.fake.whole_downloads() < super::store::THUMBNAIL_DOWNLOADS && t0.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(5));
    }
    r.fake.put("s/a.jpg", jpeg(96, 64, 9));
    assert_eq!(grid(&r.store, "s/a.jpg").unwrap_err(), BUCKET_REMOTE, "no turn: given up");
    assert!(held.iter().all(|h| !h.is_finished()), "while the others still download");
    r.fake.hold_downloads.store(false, Ordering::Relaxed);
    for h in held {
        h.join().unwrap().unwrap();
    }
}

/// `bucket.add` keeps each photo's grid thumbnail while the bytes are in hand (an original downloaded whole, or the
/// ranged reads of a raw's embedded preview), and says so per file: after the originals leave the cache, the grid's
/// thumbnails come from the thumbnail cache with no request (measurement A1).
#[test]
fn an_added_photo_keeps_its_grid_thumbnail() {
    let mut r = rig("keep-thumbs");
    r.fake.put("shoot/a.jpg", jpeg(96, 64, 3));
    let fixture = crate::files::tests::Fixture { dng: true, sony: true, ..Default::default() };
    r.fake.put("shoot/b.dng", crate::files::tests::tiff_with_preview_strip(&jpeg(512, 342, 1), 3_000_000, fixture));
    let added = add(&mut r.s, &["shoot/a.jpg", "shoot/b.dng"]);
    for f in added["files"].as_array().unwrap() {
        assert_eq!(f["thumbnail"]["stored"], true, "{f}");
        assert!(f["thumbnail"]["bytesDown"].is_u64(), "{f}");
    }
    r.s.execute("bucket.evict", &json!({})).unwrap();
    r.s.execute("bucket.cache", &json!({"maxUnpromptedDownloadPerFileMb": 0})).unwrap();
    r.fake.clear_calls();
    for id in added["imported"].as_array().unwrap() {
        for edge in [128, 256] {
            // (nothing can be read from the bucket now: an answer is a kept thumbnail)
            let t = r.s.execute("photo.gridThumbnail", &json!({"id": id, "edge": edge})).unwrap();
            assert_eq!(t["ok"], true, "{t}");
        }
    }
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
}

/// One `bucket.add` asks for no byte of an object twice: describing a raw and making its grid thumbnail read the same
/// header and preview, through one set of fetched bytes kept for the add. After the add those bytes are gone.
#[test]
fn an_add_reads_no_range_twice() {
    let mut r = rig("add-once");
    let fixture = crate::files::tests::Fixture { dng: true, sony: true, ..Default::default() };
    let keys = ["shoot/a.dng", "shoot/b.dng", "shoot/c.dng"];
    for (i, k) in keys.iter().enumerate() {
        r.fake.put(k, crate::files::tests::tiff_with_preview_strip(&jpeg(256, 172, i as u32), 3_000_000, fixture));
    }
    let added = add(&mut r.s, &keys);
    assert_eq!(added["imported"].as_array().unwrap().len(), 3, "{added}");
    for f in added["files"].as_array().unwrap() {
        assert_eq!((f["route"].as_str(), f["thumbnail"]["stored"].as_bool()), (Some("planned"), Some(true)), "{f}");
    }
    assert_eq!(r.fake.whole_downloads(), 0, "{:?}", r.fake.calls());
    for k in keys {
        let mut ranges: Vec<(u64, u64)> = r
            .fake
            .calls()
            .iter()
            .filter_map(|c| if let Call::Range { key, offset, len } = c { (key == k).then_some((*offset, *len)) } else { None })
            .collect();
        ranges.sort();
        assert!(!ranges.is_empty(), "{k}: read by ranges");
        assert!(ranges.windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0), "{k}: a range was asked for twice: {ranges:?}");
    }
    assert_eq!(r.store.shared_range_bytes(), 0, "the add's bytes are let go when it ends");
}

/// Another session with the rig's cache folder, reading the same bucket (its library stays the rig's: open there): a
/// store of its own, which knows of the objects only what the first one kept on this computer.
fn reopened(r: &Rig) -> (Session, Arc<BucketStore>) {
    let mut s = Session::new().with_fs();
    let store = Arc::new(BucketStore::with_connector(s.activity.clone(), r.fake.connector()));
    s.install_bucket(store.clone());
    s.bucket_refs = vec![reference()];
    s.bucket_cache_dir = Some(r.lib.join("cache"));
    s.reload_buckets();
    (s, store)
}

/// What an add learned of its objects (size, ETag) is kept on this computer: a later session reads a photo's
/// thumbnail by ranges without asking for its size first.
#[test]
fn a_later_session_reads_ranges_without_asking_for_the_size() {
    let mut r = rig("objects-kept");
    r.fake.put("shoot/a.dng", raw_with_preview(3_000_000));
    add(&mut r.s, &["shoot/a.dng"]);
    assert!(r.lib.join("cache").join(super::objects::FILE).is_file(), "the index is written when the add ends");

    let (s, store) = reopened(&r);
    r.fake.clear_calls();
    let loader = s.media.preview_loader.clone().unwrap();
    let p = path("shoot/a.dng");
    crate::memory::in_background(|| loader(&p, 256)).expect("the embedded preview loads");
    let calls = r.fake.calls();
    assert!(!calls.is_empty() && calls.iter().all(|c| matches!(c, Call::Range { .. })), "ranges only, no HEAD: {calls:?}");
    assert!(!store.is_local(&p));
}

/// An object replaced since this computer kept its size and ETag: the first ranged read is refused by the bucket (it
/// asks for the version kept), the entry is dropped, the bucket is asked once what the object is now, and the read
/// is made again: the new object's picture, never a mix. What is kept afterwards is the new version.
#[test]
fn an_object_changed_since_it_was_kept_is_asked_for_afresh() {
    let mut r = rig("objects-changed");
    r.fake.put("shoot/a.dng", raw_with_preview(3_000_000));
    r.fake.put("shoot/b.dng", raw_with_preview(3_000_000));
    add(&mut r.s, &["shoot/a.dng", "shoot/b.dng"]);
    // a: another size; b: other bytes of the same size
    r.fake.put("shoot/a.dng", raw_with_preview(2_000_000));
    let mut same_size = raw_with_preview(3_000_000);
    *same_size.last_mut().unwrap() ^= 0xff;
    r.fake.put("shoot/b.dng", same_size);

    let (s, _store) = reopened(&r);
    let loader = s.media.preview_loader.clone().unwrap();
    for key in ["shoot/a.dng", "shoot/b.dng"] {
        r.fake.clear_calls();
        let p = path(key);
        crate::memory::in_background(|| loader(&p, 256)).unwrap_or_else(|| panic!("{key}: read again from the new object"));
        let heads = r.fake.calls().iter().filter(|c| matches!(c, Call::Head(_))).count();
        assert_eq!(heads, 1, "{key}: asked once what it is now: {:?}", r.fake.calls());
        // (and no more: the new version is what this session knows)
        r.fake.clear_calls();
        crate::memory::in_background(|| loader(&p, 256)).expect("reads");
        assert!(r.fake.calls().iter().all(|c| matches!(c, Call::Range { .. })), "{key}: {:?}", r.fake.calls());
    }
    drop(s);

    // the new versions are what a third session finds kept
    let (s, store) = reopened(&r);
    store.flush_objects();
    r.fake.clear_calls();
    let loader = s.media.preview_loader.clone().unwrap();
    crate::memory::in_background(|| loader(&path("shoot/a.dng"), 256)).expect("reads");
    assert!(r.fake.calls().iter().all(|c| matches!(c, Call::Range { .. })), "{:?}", r.fake.calls());
}

/// Writing the cache's index (which waits for another process's hold on `index.lock`) never holds up a look at what is
/// cached: the grid asks for every photo it draws.
#[test]
fn a_slow_index_write_doesnt_hold_up_the_grid() {
    let r = rig("index-lock");
    r.fake.put("shoot/a.jpg", vec![1; 1000]);
    let p = path("shoot/a.jpg");
    drop(r.store.fetch(&p).unwrap());
    // another process holds the index while it writes
    let held = std::fs::OpenOptions::new().write(true).open(r.lib.join("cache").join("index.lock")).unwrap();
    held.lock().unwrap();
    let store = r.store.clone();
    let p2 = p.clone();
    let evicting = std::thread::spawn(move || store.evict(&p2));
    std::thread::sleep(Duration::from_millis(100));
    let (tx, rx) = std::sync::mpsc::channel();
    let store = r.store.clone();
    std::thread::spawn(move || {
        let _ = tx.send(store.is_local(&p));
    });
    let answered = rx.recv_timeout(Duration::from_secs(2));
    held.unlock().unwrap();
    assert_eq!(answered, Ok(false), "answered while the index waits");
    assert!(evicting.join().unwrap().is_some());
}

/// Two processes putting one original into the cache at once (a finished upload, a download) never share a
/// temporary file.
#[test]
fn two_writers_of_one_cache_file_never_share_a_temporary_file() {
    let d = crate::tests_xmp::temp_dir("bucket-place");
    let dest = d.join("cache/main/aa").join(format!("{}.jpg", "a".repeat(64)));
    let (a, b) = (super::cache::temp_for(&dest), super::cache::temp_for(&dest));
    assert_ne!(a, b);
    let src = d.join("src.jpg");
    std::fs::write(&src, b"bytes").unwrap();
    // another writer's file in progress, at the name the old code used
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    let theirs = super::cache::path_with_suffix(&dest, ".partial");
    std::fs::write(&theirs, b"another writer's half").unwrap();
    super::cache::place_file(&src, &dest, false).unwrap();
    assert_eq!(std::fs::read(&theirs).unwrap(), b"another writer's half", "left alone");
    assert_eq!(std::fs::read(&dest).unwrap(), b"bytes");
    let _ = std::fs::remove_dir_all(&d);
}

/// `bucket.status` of `ids`, by photo id.
fn sha256_status(s: &mut Session, ids: &[u64]) -> Vec<Value> {
    let out = s.execute("bucket.status", &json!({"ids": ids})).unwrap();
    ids.iter().map(|id| out["photos"].as_array().unwrap().iter().find(|p| p["id"] == *id).unwrap().clone()).collect()
}

/// A photo's SHA-256 is what its bucket already holds, never computed here for the asking: the provider's own
/// checksum of the object, else the `content-sha256` its writer set, else its name in the uploader's layout. Only the
/// provider's counts as the content at once. Two sources that differ give none, and say so. `bucket.add` and
/// `bucket.status` report it, and a later session knows it without a request.
#[test]
fn a_photos_sha256_is_taken_from_what_the_bucket_holds() {
    let mut r = rig("sha256-sources");
    let raw = |n: usize| raw_with_preview(3_000_000 + n);
    let hex = |b: &[u8]| lightcraft_bucket::sigv4::sha256_hex(b);
    let (other, named) = ("5".repeat(64), raw(3));
    let named_key = lightcraft_bucket_upload::object_key("lib/", &hex(&named), "x.dng");
    for (key, bytes) in
        [("s/provider.dng", raw(0)), ("s/all.dng", raw(1)), ("s/metadata.dng", raw(2)), (named_key.as_str(), named), ("s/none.dng", raw(4))]
    {
        r.fake.put(key, bytes);
    }
    let sha = |key: &str| r.fake.sha256_of(key);
    r.fake.set_checksum("s/provider.dng", &sha("s/provider.dng"));
    r.fake.set_checksum("s/all.dng", &sha("s/all.dng"));
    r.fake.set_metadata("s/all.dng", "content-sha256", &sha("s/all.dng").to_uppercase());
    r.fake.set_metadata("s/metadata.dng", "content-sha256", &sha("s/metadata.dng"));
    r.fake.set_metadata("s/none.dng", "content-sha256", "not a hash");
    // two that differ: the provider's against the metadata's, and the metadata's against the name's
    let (differ_a, differ_b) = ("s/differs.dng", lightcraft_bucket_upload::object_key("lib/", &other, "y.dng"));
    r.fake.put(differ_a, raw(5));
    r.fake.set_checksum(differ_a, &sha(differ_a));
    r.fake.set_metadata(differ_a, "content-sha256", &other);
    r.fake.put(&differ_b, raw(6));
    r.fake.set_metadata(&differ_b, "content-sha256", &sha(&differ_b));

    let keys = ["s/provider.dng", "s/all.dng", "s/metadata.dng", named_key.as_str(), "s/none.dng", differ_a, differ_b.as_str()];
    let added = add(&mut r.s, &keys);
    assert_eq!(added["imported"].as_array().unwrap().len(), keys.len(), "{added}");
    assert_eq!(r.fake.whole_downloads(), 0, "nothing is downloaded to learn or to check a hash");
    let said = |key: &str, source: &str, verified: bool| json!({"value": sha(key), "source": source, "verified": verified});
    let expected = [
        said("s/provider.dng", "provider", true),
        said("s/all.dng", "provider", true),
        said("s/metadata.dng", "metadata", false),
        said(&named_key, "name", false),
        Value::Null,
        Value::Null,
        Value::Null,
    ];
    let files = added["files"].as_array().unwrap();
    let check = |what: &str, got: Vec<Value>| {
        for ((key, expected), got) in keys.iter().zip(&expected).zip(&got) {
            assert_eq!(&got["sha256"], expected, "{what} {key}: {got}");
            let warned = got["sha256Warning"].as_str();
            assert_eq!(warned.is_some(), *key == differ_a || *key == differ_b, "{what} {key}: {got}");
            assert!(!warned.is_some_and(|w| w.contains(&other) || w.contains(&sha(key))), "a warning names the sources, never a value: {got}");
        }
    };
    check("bucket.add", keys.iter().map(|k| files.iter().find(|f| f["key"] == *k).unwrap().clone()).collect());
    let ids: Vec<u64> = keys.iter().map(|k| files.iter().find(|f| f["key"] == *k).unwrap()["id"].as_u64().unwrap()).collect();
    check("bucket.status", sha256_status(&mut r.s, &ids));

    // kept on this computer with the object's size and ETag: no request in a later session
    let (_s, store) = reopened(&r);
    r.fake.clear_calls();
    for (key, expected) in keys.iter().zip(&expected) {
        assert_eq!(&json!(store.sha256_of(&path(key)).0.map(|s| s.json())), expected, "{key}");
    }
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
}

/// What an object's writer says its SHA-256 is (metadata, name) is checked the first time the whole original is
/// downloaded for any reason, by hashing it as it comes: confirmed, or dropped and said so. No download is ever
/// started for the check, the provider's own checksum is never hashed against, and a confirmed one isn't hashed
/// again.
#[test]
fn a_writers_sha256_is_checked_by_the_first_whole_download() {
    let mut r = rig("sha256-verify");
    let raw = |n: usize| raw_with_preview(3_000_000 + n);
    r.fake.put("s/true.dng", raw(0));
    r.fake.set_metadata("s/true.dng", "content-sha256", &r.fake.sha256_of("s/true.dng"));
    // named as content it doesn't hold
    let false_key = lightcraft_bucket_upload::object_key("lib/", &"7".repeat(64), "x.dng");
    r.fake.put(&false_key, raw(1));
    r.fake.put("s/provider.dng", raw(2));
    r.fake.set_checksum("s/provider.dng", &r.fake.sha256_of("s/provider.dng"));
    let keys = ["s/true.dng", false_key.as_str(), "s/provider.dng"];
    let added = add(&mut r.s, &keys);
    let ids: Vec<u64> = added["imported"].as_array().unwrap().iter().filter_map(Value::as_u64).collect();
    assert_eq!(ids.len(), 3, "{added}");
    let before = sha256_status(&mut r.s, &ids);
    assert_eq!((before[0]["sha256"]["verified"].as_bool(), before[1]["sha256"]["verified"].as_bool()), (Some(false), Some(false)), "{before:?}");
    assert_eq!((r.fake.whole_downloads(), r.fake.hashed_downloads.load(Ordering::Relaxed)), (0, 0), "no download to verify");

    // (`wait`: their Smart Previews are made before the answer, not by a build that still holds the originals)
    let fetched = r.s.execute("bucket.fetch", &json!({"ids": ids, "wait": true})).unwrap();
    assert_eq!(fetched["fetched"].as_array().unwrap().len(), 3, "{fetched}");
    assert_eq!(r.fake.hashed_downloads.load(Ordering::Relaxed), 2, "the provider's is never hashed against");
    let after = sha256_status(&mut r.s, &ids);
    assert_eq!(after[0]["sha256"], json!({"value": r.fake.sha256_of("s/true.dng"), "source": "metadata", "verified": true}));
    assert_eq!(after[1]["sha256"], Value::Null, "the name's claim was false: dropped");
    assert!(after[1]["sha256Warning"].as_str().is_some_and(|w| w.contains("isn't its content") && !w.contains(&"7".repeat(64))), "{}", after[1]);
    assert_eq!(after[2]["sha256"]["source"], "provider");

    // downloaded again: the confirmed one isn't hashed again; the false one stays dropped, here and in a later session
    r.s.execute("bucket.evict", &json!({"ids": ids})).unwrap();
    r.s.execute("bucket.fetch", &json!({"ids": [ids[0], ids[2]], "wait": true})).unwrap();
    assert_eq!(r.fake.whole_downloads(), 5);
    assert_eq!(r.fake.hashed_downloads.load(Ordering::Relaxed), 2);
    r.store.flush_objects();
    let (_s, store) = reopened(&r);
    assert_eq!(store.sha256_of(&path("s/true.dng")).0.map(|s| s.verified), Some(true));
    let (dropped, why) = store.sha256_of(&path(&false_key));
    assert!(dropped.is_none() && why.is_some(), "{dropped:?} {why:?}");
}

/// Stopping a download stops it for every load that was waiting for that original: a load queued behind the
/// download doesn't start it again by itself (the row would come straight back). A load that asks afterwards
/// downloads.
#[test]
fn a_stopped_download_is_not_started_again_by_a_load_that_waited_for_it() {
    let mut r = rig("cancel-waiters");
    r.fake.put("s/a.dng", raw_with_preview(3_000_000));
    add(&mut r.s, &["s/a.dng"]);
    let p = path("s/a.dng");
    r.fake.hold_downloads.store(true, Ordering::Relaxed);
    let rows = || r.s.activity.list().into_iter().filter(|t| t.kind == "bucketDownload").collect::<Vec<_>>();
    let (results, waiting) = std::thread::scope(|scope| {
        let first = scope.spawn(|| r.store.fetch(&p).map(|_| ()));
        let t0 = std::time::Instant::now();
        while r.fake.whole_downloads() == 0 && t0.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(2));
        }
        // a second load of the same original queues behind the first (no row of its own, no request)
        let second = scope.spawn(|| r.store.fetch(&p).map(|_| ()));
        while r.store.loads_waiting(&p) < 2 && t0.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(2));
        }
        let waiting = r.store.loads_waiting(&p);
        for row in rows() {
            r.s.activity.cancel(row.id).unwrap();
        }
        ([first.join().unwrap(), second.join().unwrap()], waiting)
    });
    assert_eq!(waiting, 2);
    for got in &results {
        assert_eq!(got.as_ref().err().map(String::as_str), Some(BUCKET_CANCELLED), "{results:?}");
    }
    assert_eq!(r.fake.whole_downloads(), 1, "the one that was stopped, and no other");
    assert!(rows().is_empty());
    r.fake.hold_downloads.store(false, Ordering::Relaxed);
    r.store.fetch(&p).expect("asked for again: downloaded");
    assert_eq!(r.fake.whole_downloads(), 2);
}

fn smart_file(r: &Rig, id: PhotoId) -> PathBuf {
    crate::smart::file_path(r.s.media.smart_dir.as_ref().unwrap(), r.s.catalog.photo(id).unwrap())
}

fn dng() -> Vec<u8> {
    let fixture = crate::files::tests::Fixture { dng: true, sony: true, ..Default::default() };
    crate::files::tests::tiff_with_preview_strip(&jpeg(256, 172, 1), 3_000_000, fixture)
}

/// Whenever a photo's original is on this computer whole, its Smart Preview is made by itself, so the original never
/// has to be downloaded again to look at the photo: here by `bucket.fetch`, which with `wait` answers once it is
/// there. A photo added by ranged reads had no content hash: it gets the one an import computes, from the same file,
/// and that is not "the file was replaced": what was found in the photo (its faces) is kept. With the original evicted
/// the photo then renders with no request at all.
#[test]
fn a_downloaded_original_gets_its_smart_preview_by_itself() {
    let mut r = rig("arrive-fetch");
    r.fake.put("shoot/b.dng", dng());
    let added = add(&mut r.s, &["shoot/b.dng"]);
    let id = r.s.active().unwrap();
    assert_eq!(r.fake.whole_downloads(), 0, "added by ranged reads");
    assert!(added.get("smartPreviews").is_none(), "nothing arrived: {added}");
    assert!(r.s.catalog.photo(id).unwrap().content_hash.is_none());
    r.s.faces.scanned.insert(id.0);
    let before = r.s.undo.len();

    let got = r.s.execute("bucket.fetch", &json!({"ids": [id.0], "wait": true})).unwrap();
    let sp = &got["smartPreviews"];
    assert_eq!((&sp["hashed"], &sp["built"], &sp["failed"]), (&json!([id.0]), &json!([id.0]), &json!([])), "{got}");
    assert!(crate::smart::is_valid(&smart_file(&r, id)), "under the name its content gives");
    let hash = r.s.catalog.photo(id).unwrap().content_hash.clone().expect("the hash an import computes");
    {
        let (file, _lease) = r.store.local_file(&path("shoot/b.dng")).unwrap();
        assert_eq!(Some(hash), crate::cmd::missing::file_hash(&file.to_string_lossy()));
    }
    assert!(r.s.faces.scanned.contains(id.0), "the same file: its faces are kept");
    assert_eq!(r.s.undo.len(), before, "not an undo step");
    assert_eq!(r.fake.whole_downloads(), 1);

    // asked again: nothing to do but say it is there
    let again = r.s.execute("bucket.fetch", &json!({"ids": [id.0], "wait": true})).unwrap();
    assert_eq!((&again["smartPreviews"]["existing"], &again["smartPreviews"]["built"]), (&json!([id.0]), &json!([])), "{again}");

    r.s.execute("bucket.evict", &json!({})).unwrap();
    assert!(!r.store.is_local(&path("shoot/b.dng")));
    r.fake.clear_calls();
    r.s.media.rendered.clear();
    r.s.media.clear_sources();
    r.s.media.forget(id);
    r.s.render_now(id, 48, 32).expect("renders from the smart preview");
    assert!(r.fake.calls().is_empty(), "no request once the smart preview is there: {:?}", r.fake.calls());
}

/// A Smart Preview made while the photo had no content hash is under the name its location gave. When the hash is
/// filled it is moved to the name the content gives, not built again.
#[test]
fn a_smart_preview_under_its_location_name_is_moved_not_rebuilt() {
    let mut r = rig("arrive-rename");
    r.fake.put("shoot/b.dng", dng());
    add(&mut r.s, &["shoot/b.dng"]);
    let id = r.s.active().unwrap();
    assert_eq!(r.s.execute("library.smartPreviews", &json!({})).unwrap()["built"], 1);
    let old = smart_file(&r, id);
    let bytes = std::fs::read(&old).unwrap();
    let got = r.s.execute("bucket.fetch", &json!({"ids": [id.0], "wait": true})).unwrap();
    let sp = &got["smartPreviews"];
    assert_eq!((&sp["hashed"], &sp["renamed"], &sp["built"]), (&json!([id.0]), &json!([id.0]), &json!([])), "{got}");
    let new = smart_file(&r, id);
    assert_ne!(old, new);
    assert!(!old.exists(), "moved");
    assert_eq!(std::fs::read(&new).unwrap(), bytes, "the same file");
    assert_eq!(r.fake.whole_downloads(), 1, "the one download the first build made");
}

/// The other ways an original arrives: an add that has to download it whole to describe it (no second download for
/// the Smart Preview), and a grid thumbnail's whole download, after which whoever drains the list (the window's frame
/// tick; here by hand) builds it in the background. A photo whose content already has a Smart Preview (made from a
/// file on this computer with the same bytes) gets none built.
#[test]
fn an_add_and_a_thumbnail_download_leave_a_smart_preview() {
    let mut r = rig("arrive-add");
    r.fake.put("shoot/a.jpg", jpeg(96, 64, 3));
    let added = r.s.execute("bucket.add", &json!({"ref": "main", "keys": ["shoot/a.jpg"], "wait": true})).unwrap();
    let id = PhotoId(added["imported"][0].as_u64().unwrap());
    assert_eq!(added["smartPreviews"]["built"], json!([id.0]), "{added}");
    assert!(crate::smart::is_valid(&smart_file(&r, id)));
    assert_eq!(r.fake.whole_downloads(), 1, "downloaded once, for the add and the smart preview: {:?}", r.fake.calls());

    // a photo added by ranged reads whose bytes are a file's on this computer that has its Smart Preview: once its
    // original is here and hashed, the content has one already, and none is built
    let local = r.lib.join("local.dng");
    std::fs::write(&local, dng()).unwrap();
    let here = r.s.execute("library.import", &json!({"paths": [local.to_string_lossy()]})).unwrap();
    assert_eq!(r.s.execute("library.smartPreviews", &json!({"ids": here["imported"]})).unwrap()["built"], 1, "{here}");
    r.fake.put("shoot/twin.dng", dng());
    let twin = r.s.execute("bucket.add", &json!({"ref": "main", "keys": ["shoot/twin.dng"]})).unwrap();
    let got = r.s.execute("bucket.fetch", &json!({"ids": twin["imported"], "wait": true})).unwrap();
    let sp = &got["smartPreviews"];
    assert_eq!((&sp["hashed"], &sp["existing"], &sp["built"]), (&twin["imported"], &twin["imported"], &json!([])), "{got}");
    r.fake.clear_calls();

    // a grid thumbnail downloads the original whole: listed, then built in the background, with no other download
    r.s.execute("library.smartPreviews", &json!({"ids": [id.0], "discard": true})).unwrap();
    r.s.execute("bucket.evict", &json!({})).unwrap();
    assert!(!r.store.has_arrivals());
    assert_eq!(r.s.execute("photo.gridThumbnail", &json!({"id": id.0, "fresh": true})).unwrap()["ok"], true);
    assert!(r.store.has_arrivals() && super::arrivals::ready(&r.s), "the download listed it");
    let started = super::arrivals::drain(&mut r.s, &[], false);
    assert_eq!(started["building"], json!([id.0]), "{started}");
    let t0 = std::time::Instant::now();
    while r.s.preview_build.as_ref().is_some_and(|b| b.running()) && t0.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(crate::smart::is_valid(&smart_file(&r, id)), "built in the background");
    assert_eq!(r.s.activity.list().iter().filter(|t| t.kind == "smartPreviews").count(), 0, "its row is gone with it");
    assert_eq!(r.fake.whole_downloads(), 1, "{:?}", r.fake.calls());
}

/// In the app, whether a file is there is checked in the background and unknown until answered. A photo whose original
/// is only in its bucket doesn't wait for that: it is known at once, and its Smart Preview is loaded first, so neither
/// its grid thumbnail nor its render downloads the original while the answers are still unknown (after a start, after
/// an original is removed).
#[test]
fn a_smart_preview_is_used_before_anything_is_known_of_the_files() {
    let mut r = rig("smart-first");
    r.fake.put("shoot/a.jpg", jpeg(96, 64, 3));
    add(&mut r.s, &["shoot/a.jpg"]);
    let id = r.s.active().unwrap();
    assert!(crate::smart::is_valid(&smart_file(&r, id)));
    r.s.execute("bucket.evict", &json!({})).unwrap();
    // as the app: answers come later, from a worker
    r.s.media.availability.run_in_background(Arc::new(|| {}));
    let probe = r.s.media.availability.probe();
    r.s.media.availability.set_probe(probe);
    assert!(r.s.media.availability.is_offline(&path("shoot/a.jpg")), "known at once, from memory");
    r.fake.clear_calls();
    r.s.media.rendered.clear();
    r.s.media.clear_sources();
    r.s.media.forget(id);
    assert_eq!(r.s.execute("photo.gridThumbnail", &json!({"id": id.0, "fresh": true})).unwrap()["ok"], true);
    assert!(r.fake.calls().is_empty(), "the grid thumbnail asked nothing of the bucket: {:?}", r.fake.calls());
    r.s.media.forget(id);
    r.s.render_now(id, 48, 32).expect("renders from the smart preview");
    assert!(r.fake.calls().is_empty(), "nor the render: {:?}", r.fake.calls());
    assert!(!r.store.is_local(&path("shoot/a.jpg")));
}

/// An object the bucket says nothing of (no provider checksum, no metadata, a name that isn't its content: one adopted
/// where it was) has no SHA-256 until its original is downloaded whole for any reason. That download is hashed as it
/// comes, so from then on its SHA-256 is known (`download`, verified), for that version of the object, in a later
/// session too; nothing is downloaded or read a second time for it. An object with the provider's checksum is never
/// hashed.
#[test]
fn a_whole_download_tells_the_sha256_of_an_object_the_bucket_says_nothing_of() {
    let mut r = rig("sha256-download");
    r.fake.put("adopt/a.dng", dng());
    r.fake.put("adopt/p.dng", raw_with_preview(3_000_001));
    r.fake.set_checksum("adopt/p.dng", &r.fake.sha256_of("adopt/p.dng"));
    let added = add(&mut r.s, &["adopt/a.dng", "adopt/p.dng"]);
    let ids: Vec<u64> = added["imported"].as_array().unwrap().iter().filter_map(Value::as_u64).collect();
    assert_eq!(sha256_status(&mut r.s, &ids)[0]["sha256"], Value::Null, "nothing says it yet");
    assert_eq!(r.fake.whole_downloads(), 0);

    let fetched = r.s.execute("bucket.fetch", &json!({"ids": ids, "wait": true})).unwrap();
    let want = json!({"value": r.fake.sha256_of("adopt/a.dng"), "source": "download", "verified": true});
    assert_eq!(fetched["fetched"][0]["sha256"], want, "{fetched}");
    assert_eq!(fetched["fetched"][1]["sha256"]["source"], "provider", "{fetched}");
    assert_eq!(fetched["smartPreviews"]["hashed"][0], ids[0], "{fetched}");
    let after = sha256_status(&mut r.s, &ids);
    assert_eq!((&after[0]["sha256"], after[1]["sha256"]["source"].as_str()), (&want, Some("provider")), "{after:?}");
    // one download each, hashed in its stream only where nothing was known; no second request for the hash
    assert_eq!((r.fake.whole_downloads(), r.fake.hashed_downloads.load(Ordering::Relaxed)), (2, 1), "{:?}", r.fake.calls());

    // asked of the bucket again (the same version): kept; and in a later session
    r.s.execute("bucket.evict", &json!({})).unwrap();
    r.store.forget_probed(&[path("adopt/a.dng")]);
    let loader = r.s.media.preview_loader.clone().unwrap();
    crate::memory::in_background(|| loader(&path("adopt/a.dng"), 256)).expect("read by ranges");
    assert_eq!(sha256_status(&mut r.s, &ids)[0]["sha256"], want);
    r.store.flush_objects();
    let (_s, store) = reopened(&r);
    assert_eq!(store.sha256_of(&path("adopt/a.dng")).0.map(|s| s.json()), Some(want));
}

/// What an action would download is counted from the object's size as this computer knows it, else from the size
/// the catalog records for the photo, so a computer that has never seen the bucket (an empty object index: a second
/// computer, a new cache folder) still asks. A photo with no size anywhere is never counted as nothing: the action
/// asks, and says how many it can't size. (On the window's thread, where no request is made to find out.)
#[test]
fn unknown_sizes_never_count_as_nothing() {
    let mut r = rig("confirm-sizes");
    r.fake.put("s/a.jpg", jpeg(96, 64, 1));
    r.fake.put("s/b.jpg", jpeg(96, 64, 2));
    let added = add(&mut r.s, &["s/a.jpg", "s/b.jpg"]);
    let ids: Vec<PhotoId> = added["imported"].as_array().unwrap().iter().filter_map(Value::as_u64).map(PhotoId).collect();
    let (a, b) = (r.fake.meta_size("s/a.jpg"), r.fake.meta_size("s/b.jpg"));
    let (paths, sizes) = super::catalog_sizes(&r.s, &ids);
    assert_eq!((paths.len(), sizes.get(&path("s/a.jpg")).copied()), (2, Some(a)), "the catalog records each size");

    // another computer: the same library, its own (empty) cache folder and object index
    let other = Arc::new(BucketStore::with_connector(r.s.activity.clone(), r.fake.connector()));
    other.set_references(&[reference()]);
    other.configure_cache(Some(r.lib.join("cache-2")), 1000);
    other.set_max_unprompted_download(a.max(b), a.max(b));
    r.fake.clear_calls();
    super::set_window_thread(true);
    let known = other.download_need(&paths, &|p| sizes.get(p).copied());
    let unknown = other.download_need(&paths, &|_| None);
    let half = other.download_need(&paths, &|p| sizes.get(p).copied().filter(|_| p.ends_with("a.jpg")));
    let refused = other.confirm_downloads(&paths, &|_| None, false).map(|_| ());
    super::set_window_thread(false);
    assert!(r.fake.calls().is_empty(), "nothing asked of the bucket: {:?}", r.fake.calls());

    assert_eq!((known.bytes, known.unknown(), other.limit_hit(&known)), (a + b, 0, Some(super::DownloadLimit::PerFolder)));
    assert_eq!((unknown.bytes, unknown.unknown(), other.limit_hit(&unknown)), (0, 2, Some(super::DownloadLimit::UnknownSize)));
    assert_eq!((half.bytes, half.unknown(), other.limit_hit(&half)), (a, 1, Some(super::DownloadLimit::UnknownSize)));
    let need = refused.unwrap_err();
    assert_eq!(need, super::ConfirmNeed { files: 2, bytes: 0, unknown: 2, limit: super::DownloadLimit::UnknownSize });
    assert!(need.text().contains("2 of unknown size") && super::confirm_of(&need.text()) == Some(need), "{}", need.text());
    let some = half.confirm(super::DownloadLimit::UnknownSize);
    assert!(some.text().contains(&format!("at least {a} bytes, 1 of unknown size")), "{}", some.text());
    assert_eq!(super::confirm_of(&some.text()), Some(some));
}

/// A refusal that asks before downloading is told by the error's kind, and as text only when the whole text is
/// exactly one. Text that merely holds the sentinel with numbers (an object's key can be anything) is an ordinary
/// error: nothing reads numbers out of it.
#[test]
fn text_that_only_holds_a_refusal_is_not_one() {
    let mut r = rig("confirm-spoof");
    let spoof = super::ConfirmNeed { files: 9, bytes: 5, unknown: 0, limit: super::DownloadLimit::PerFile }.text();
    let key = format!("s/{spoof}.jpg");
    r.fake.put(&key, jpeg(96, 64, 1));
    let added = add(&mut r.s, &[key.as_str()]);
    let ids = added["imported"].clone();
    assert_eq!(ids.as_array().map(Vec::len), Some(1), "{added}");
    r.s.execute("bucket.evict", &json!({})).unwrap();
    r.fake.remove(&key);
    r.store.forget_probed(&[path(&key)]);

    // its loader's error names the key, and is not taken for a refusal
    let full = r.s.media.file_loader.clone().unwrap();
    let e = full(&path(&key), 64, RawDecode::default()).map(|_| ()).unwrap_err();
    assert!(e.contains(&spoof), "the error names the key: {e}");
    assert_eq!(super::confirm_of(&e), None, "{e}");
    // nor is a command's error that carries it
    let fetched = r.s.execute("bucket.fetch", &json!({"ids": ids})).unwrap();
    let error = fetched["failed"][0]["error"].as_str().unwrap_or_default().to_string();
    assert!(error.contains(&spoof) && super::confirm_of(&error).is_none(), "{fetched}");
    let e = r.s.execute("bucket.list", &json!({"ref": spoof})).unwrap_err();
    assert!(!matches!(e.kind(), crate::ErrorKind::ConfirmDownloads(_)), "{e}");
    assert_eq!(super::confirm_of_command("bucket.list", &e.to_string()), None, "{e}");
    for text in [format!("x {spoof}"), format!("{spoof} y"), format!("bucket.list: {spoof}"), format!("{spoof}\n{spoof}")] {
        assert_eq!(super::confirm_of(&text), None, "{text}");
    }
    assert_eq!(super::confirm_of_command("bucket.fetch", &format!("bucket.list: {spoof}")), None);
    assert!(super::confirm_of(&spoof).is_some() && super::confirm_of_command("bucket.list", &format!("bucket.list: {spoof}")).is_some());
}

fn build_ended(s: &Session) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while s.preview_build.as_ref().is_some_and(|b| b.running()) {
        if std::time::Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    true
}

/// The Smart Preview build that starts by itself for arrived originals takes nobody's place: while the background
/// preparation (or any build) runs, the arrivals stay listed and nothing is stopped for them.
#[test]
fn arrived_originals_wait_for_a_running_build_and_stop_none() {
    let mut r = rig("arrive-waits");
    r.fake.put("shoot/a.dng", dng());
    r.fake.put("shoot/b.dng", dng());
    let ids: Vec<u64> =
        add_bare(&mut r.s, &["shoot/a.dng", "shoot/b.dng"])["imported"].as_array().unwrap().iter().filter_map(Value::as_u64).collect();
    // the background preparation runs (held at its first photo)
    let gate = crate::cmd::previews::test_gate::PreviewGate::new();
    crate::cmd::previews::test_gate::install(gate.clone());
    r.s.execute("library.buildPreviews", &json!({"ids": [ids[0]], "background": true, "force": true})).unwrap();
    let prep = r.s.preview_build.clone().unwrap();
    assert!(prep.background && prep.running());

    let got = r.s.execute("bucket.fetch", &json!({"ids": ids})).unwrap();
    assert_eq!(got["fetched"].as_array().map(Vec::len), Some(2), "{got}");
    assert!(!super::arrivals::ready(&r.s) && r.store.has_arrivals(), "they wait, listed: {got}");
    assert_eq!(got["smartPreviews"]["building"], json!([]), "{got}");
    assert!(Arc::ptr_eq(&prep, r.s.preview_build.as_ref().unwrap()), "the preparation keeps its place");
    assert!(!prep.cancel.load(Ordering::Relaxed), "and was not stopped");

    gate.release();
    assert!(build_ended(&r.s));
    // the next drain builds them
    assert!(super::arrivals::ready(&r.s));
    let v = super::arrivals::drain(&mut r.s, &[], true);
    assert_eq!(v["built"].as_array().map(Vec::len), Some(2), "{v}");
}

/// A build someone asks for is never refused, and never waits, because of the Smart Preview build that started by
/// itself: that one makes way (as the background preparation does), and what it didn't get to is listed again and
/// built afterwards.
#[test]
fn a_build_that_started_by_itself_gives_way_to_one_that_is_asked_for() {
    let mut r = rig("arrive-yields");
    for k in ["shoot/a.dng", "shoot/b.dng", "shoot/c.dng"] {
        r.fake.put(k, dng());
    }
    let ids: Vec<u64> =
        add_bare(&mut r.s, &["shoot/a.dng", "shoot/b.dng", "shoot/c.dng"])["imported"].as_array().unwrap().iter().filter_map(Value::as_u64).collect();
    // (held before its first Smart Preview is written)
    let gate = crate::cmd::previews::test_gate::PreviewGate::new();
    crate::cmd::previews::test_gate::install(gate.clone());
    let got = r.s.execute("bucket.fetch", &json!({"ids": ids})).unwrap();
    assert_eq!(got["smartPreviews"]["building"].as_array().map(Vec::len), Some(3), "{got}");
    let auto = r.s.preview_build.clone().unwrap();
    assert!(auto.automatic && auto.running() && gate.wait_entered(1));

    // Build Previews and Build Smart Previews, as the menu asks for them: both start
    let asked = r.s.execute("library.smartPreviews", &json!({"ids": [ids[0]], "background": true}));
    assert!(asked.is_ok(), "{asked:?}");
    assert!(auto.gave_way.load(Ordering::Relaxed) && auto.cancel.load(Ordering::Relaxed));
    let mine = r.s.preview_build.clone().unwrap();
    assert!(!Arc::ptr_eq(&auto, &mine) && !mine.automatic);
    gate.release();
    assert!(build_ended(&r.s));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while auto.running() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!auto.running());
    let previews = r.s.execute("library.buildPreviews", &json!({"ids": [ids[0]]}));
    assert!(previews.is_ok(), "{previews:?}");
    assert!(build_ended(&r.s));

    // what the first build didn't get to was listed again, and is built now; nothing is downloaded for it
    assert!(r.store.has_arrivals(), "listed again");
    let downloads = r.fake.whole_downloads();
    let v = super::arrivals::drain(&mut r.s, &[], true);
    assert_eq!(v["failed"], json!([]), "{v}");
    for id in &ids {
        assert!(crate::smart::is_valid(&smart_file(&r, PhotoId(*id))), "{id}: {v}");
    }
    assert_eq!(r.fake.whole_downloads(), downloads);
}

/// A photo's content hash filled from its arrived original renames what is kept under the photo's content key. A
/// file that can only be made again from the original (here its denoised picture; an AI Defringe correction goes
/// the same way) is kept under the new name, not left behind to be made again.
#[test]
fn a_denoised_picture_follows_its_photo_when_the_hash_is_filled() {
    let mut r = rig("arrive-products");
    r.fake.put("shoot/b.dng", dng());
    add(&mut r.s, &["shoot/b.dng"]);
    let id = r.s.active().unwrap();
    let before = r.s.catalog.photo(id).unwrap().clone();
    assert!(before.content_hash.is_none());
    // (the fixture is not a raw a denoiser takes, and the rig has no model: the plan `collect` makes for one that
    // is, is given here)
    let (dir, fingerprint) = (r.lib.join("Library").join(crate::denoise::DIR), "model-1".to_string());
    let old_key = crate::denoise::product_key(&fingerprint, &before);
    let old = crate::denoise::product_path(&dir, &old_key);
    let img = lightcraft_raster::Rgb32f { width: 8, height: 6, data: (0..48).map(|i| [i as f32 / 48.0, 0.25, 0.5]).collect() };
    lightcraft_denoise_core::product::write(&old, &img, &old_key).unwrap();

    // its original arrives (opened at full size), and the arrivals are looked at
    let full = r.s.media.file_loader.clone().unwrap();
    full(&path("shoot/b.dng"), 64, RawDecode::default()).map(|_| ()).unwrap();
    assert!(r.store.has_arrivals());
    let mut arrived = super::arrivals::collect(&mut r.s, &[]).unwrap().with_denoise_products(&dir, &fingerprint);
    arrived.work();
    let (got, build) = arrived.apply(&mut r.s, true).unwrap();
    drop(build);
    assert_eq!((&got["hashed"], &got["productsKept"]), (&json!([id.0]), &json!([id.0])), "{got}");
    let after = r.s.catalog.photo(id).unwrap().clone();
    let new_key = crate::denoise::product_key(&fingerprint, &after);
    let new = crate::denoise::product_path(&dir, &new_key);
    assert_ne!(old_key, new_key);
    assert!(!old.exists(), "not left under the old name");
    let kept = lightcraft_denoise_core::product::read(&new, &new_key, 1).expect("the same picture, under the new name");
    assert_eq!(kept.data, lightcraft_denoise_core::product::read_window(&new, &new_key, None, 1, None).unwrap().data);
    assert_eq!((kept.width, kept.height), (8, 6));
    assert!((kept.data[47][0] - img.data[47][0]).abs() < 1e-3, "{:?}", kept.data[47]);
}

/// An object whose description could not be read because the bucket wasn't reachable is not handed to the import:
/// its reader would download it whole once the bucket answers again, outside what the add counted and asked about.
/// It is left out and failed, with why; adding again when the bucket answers adds it.
#[test]
fn an_object_the_add_could_not_read_is_failed_not_downloaded_whole() {
    let mut r = rig("add-unread");
    r.store.set_backoff(Duration::ZERO);
    r.fake.put("shoot/a.dng", dng());
    r.fake.put("shoot/b.dng", dng());
    r.fake.ranges_offline.store(true, Ordering::Relaxed);
    let got = add(&mut r.s, &["shoot/a.dng", "shoot/b.dng"]);
    assert_eq!(got["imported"], json!([]), "{got}");
    let failed = got["failed"].as_array().unwrap();
    assert_eq!(failed.len(), 2, "{got}");
    assert!(failed.iter().all(|f| f["error"].as_str().is_some_and(|e| e.contains(BUCKET_OFFLINE))), "{got}");
    assert_eq!(got["needsDownload"]["files"], json!([]), "not counted as a download to agree to either: {got}");
    assert_eq!(r.fake.whole_downloads(), 0, "nothing was downloaded whole");
    assert!(!r.store.is_local(&path("shoot/a.dng")) && !r.store.is_local(&path("shoot/b.dng")));

    r.fake.ranges_offline.store(false, Ordering::Relaxed);
    let got = add(&mut r.s, &["shoot/a.dng", "shoot/b.dng"]);
    assert_eq!((got["imported"].as_array().map(Vec::len), &got["failed"]), (Some(2), &json!([])), "{got}");
}

/// The ranged requests made for `key` so far, as `(offset, len)` by offset.
fn range_calls(fake: &FakeBucket, key: &str) -> Vec<(u64, u64)> {
    let mut ranges: Vec<(u64, u64)> = fake
        .calls()
        .iter()
        .filter_map(|c| if let Call::Range { key: k, offset, len } = c { (k == key).then_some((*offset, *len)) } else { None })
        .collect();
    ranges.sort();
    ranges
}

/// Bytes that differ from place to place, so a range read from the wrong offset shows.
fn patterned(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8 ^ (i / 251) as u8).collect()
}

/// `file`'s bytes `start..end`.
fn read(file: &mut dyn crate::media::RangeFile, start: u64, end: u64) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; (end - start) as usize];
    file.read_at(start, &mut buf).map(|()| buf)
}

/// The ranges a caller announces are fetched as they are: those that lie close in one request with the bytes
/// between, the others one request each, nothing rounded up to a block. The reads that follow ask for nothing.
#[test]
fn an_announced_round_fetches_its_ranges_and_no_more() {
    use super::store::RANGE_MERGE_GAP as GAP;
    let r = rig("round");
    let o = patterned(4_000_000);
    r.fake.put("shoot/a.bin", o.clone());
    let mut file = r.store.open_range(&path("shoot/a.bin")).unwrap();
    r.fake.clear_calls();
    // a and b are as far apart as two ranges may be and still be fetched as one; c is one byte further from b; d and
    // e overlap, far from the rest, and are named first
    let a = (1_000_000, 1_000_500);
    let b = (a.1 + GAP, a.1 + GAP + 700);
    let c = (b.1 + GAP + 1, b.1 + GAP + 301);
    let (d, e) = ((3_000_000, 3_001_000), (3_000_500, 3_001_200));
    file.prefetch(&[d, e, a, b, c]).unwrap();
    assert_eq!(range_calls(&r.fake, "shoot/a.bin"), vec![(a.0, b.1 - a.0), (c.0, c.1 - c.0), (d.0, e.1 - d.0)]);
    for (start, end) in [a, b, c, d, e, (a.1, b.0)] {
        assert_eq!(read(&mut *file, start, end).unwrap(), o[start as usize..end as usize], "{start}..{end}");
    }
    file.prefetch(&[a, c, e]).unwrap();
    assert_eq!(range_calls(&r.fake, "shoot/a.bin").len(), 3, "what is held is not asked for again: {:?}", r.fake.calls());
    assert_eq!(r.fake.whole_downloads(), 0);
    // the tally counts the bytes the requests carried
    drop(file);
    let (_, ranged) = r.store.stats(false);
    let t = ranged.get("other").expect("a tally");
    assert_eq!((t.requests, t.bytes_fetched), (3, r.fake.range_bytes()), "{t:?}");
}

/// What one reader of an object being added fetched, the next one has: it asks only for the bytes it lacks.
#[test]
fn a_second_reader_fetches_only_what_the_first_lacks() {
    let r = rig("round-shared");
    let o = patterned(2_000_000);
    r.fake.put("shoot/a.bin", o.clone());
    let p = path("shoot/a.bin");
    r.store.share_ranges(std::slice::from_ref(&p));
    let mut first = r.store.open_range(&p).unwrap();
    first.prefetch(&[(100_000, 150_000), (900_000, 901_000)]).unwrap();
    read(&mut *first, 0, 1000).unwrap();
    drop(first);
    r.fake.clear_calls();

    let mut second = r.store.open_range(&p).unwrap();
    second.prefetch(&[(100_000, 150_000), (900_500, 901_000)]).unwrap();
    assert_eq!(read(&mut *second, 0, 1000).unwrap(), o[..1000]);
    assert_eq!(range_calls(&r.fake, "shoot/a.bin"), vec![], "all of it was the first reader's");
    second.prefetch(&[(120_000, 400_000)]).unwrap();
    assert_eq!(range_calls(&r.fake, "shoot/a.bin"), vec![(150_000, 250_000)], "only what is lacking");
    assert_eq!(read(&mut *second, 120_000, 400_000).unwrap(), o[120_000..400_000]);
    drop(second);
    r.store.release_shared(std::slice::from_ref(&p));
    assert_eq!(r.store.shared_range_bytes(), 0);
}

/// A reader that walks a file in small reads and announces nothing makes few requests, and fetches little more than
/// it walked. A read of some size is fetched as it is, and reading ahead stops at the object's end and at bytes held.
#[test]
fn small_reads_nobody_announced_are_few_requests() {
    use super::store::READ_AHEAD;
    let r = rig("read-ahead");
    let o = patterned(3_000_000);
    r.fake.put("shoot/a.bin", o.clone());
    let mut file = r.store.open_range(&path("shoot/a.bin")).unwrap();
    r.fake.clear_calls();
    let (step, walked) = (512u64, 300_000u64);
    let reads = walked / step;
    for i in 0..reads {
        assert_eq!(read(&mut *file, i * step, (i + 1) * step).unwrap(), o[(i * step) as usize..((i + 1) * step) as usize]);
    }
    let requests = range_calls(&r.fake, "shoot/a.bin").len() as u64;
    assert!(requests * 50 < reads, "{requests} requests for {reads} reads");
    assert!(r.fake.range_bytes() < walked + READ_AHEAD, "{} bytes fetched for {walked} walked", r.fake.range_bytes());

    r.fake.clear_calls();
    let big = (1_000_000, 1_000_000 + READ_AHEAD + 5);
    read(&mut *file, big.0, big.1).unwrap();
    let before = (big.0 - 1000, big.0 - 900);
    read(&mut *file, before.0, before.1).unwrap();
    let tail = (o.len() as u64 - 100, o.len() as u64);
    assert_eq!(read(&mut *file, tail.0, tail.1).unwrap(), o[tail.0 as usize..]);
    assert_eq!(
        range_calls(&r.fake, "shoot/a.bin"),
        vec![(before.0, big.0 - before.0), (big.0, big.1 - big.0), (tail.0, 100)],
        "up to the bytes held, as it is, and up to the end"
    );
}

/// In the background a reader may fetch a share of the object, counted in the bytes its requests carry: a round that
/// would pass it is refused before any request, and reading ahead never refuses a read that fits by itself.
#[test]
fn a_background_readers_share_counts_the_bytes_fetched() {
    let r = rig("round-share");
    r.fake.put("shoot/a.bin", patterned(1_000_000));
    let mut file = crate::memory::in_background(|| r.store.open_range(&path("shoot/a.bin"))).unwrap();
    file.prefetch(&[(0, 400_000)]).unwrap();
    r.fake.clear_calls();
    let e = file.prefetch(&[(500_000, 700_000), (750_000, 950_000)]).expect_err("past the share");
    assert!(e.to_string().contains(BUCKET_REMOTE), "{e}");
    assert_eq!(range_calls(&r.fake, "shoot/a.bin"), vec![], "refused before asking");
    file.prefetch(&[(500_000, 700_000), (750_000, 850_000)]).unwrap();
    // 70 % is fetched: a small read fits, the read-ahead that usually comes with it would not
    r.fake.clear_calls();
    read(&mut *file, 900_000, 900_100).unwrap();
    assert_eq!(range_calls(&r.fake, "shoot/a.bin"), vec![(900_000, 100)]);
    let e = read(&mut *file, 710_000, 740_000).and(read(&mut *file, 860_000, 890_000)).expect_err("past the share");
    assert!(e.to_string().contains(BUCKET_REMOTE), "{e}");
    assert_eq!(r.fake.whole_downloads(), 0);
}

/// A round announced as the first request for an object this computer kept from an earlier session, replaced since
/// by one of the same size: the bucket is asked once what it is now and the round is the new object's.
#[test]
fn an_announced_round_of_an_object_changed_since_it_was_kept_reads_the_new_one() {
    let mut r = rig("round-changed");
    r.fake.put("shoot/a.dng", raw_with_preview(3_000_000));
    add(&mut r.s, &["shoot/a.dng"]);
    let mut now = raw_with_preview(3_000_000);
    now.iter_mut().skip(1_000_000).for_each(|b| *b ^= 0xff);
    r.fake.put("shoot/a.dng", now.clone());

    let (_s, store) = reopened(&r);
    r.fake.clear_calls();
    let mut file = crate::memory::in_background(|| store.open_range(&path("shoot/a.dng"))).unwrap();
    let round = [(1_500_000, 1_501_000), (2_000_000, 2_001_000), (2_500_000, 2_501_000)];
    file.prefetch(&round).unwrap();
    assert_eq!(r.fake.calls().iter().filter(|c| matches!(c, Call::Head(_))).count(), 1, "{:?}", r.fake.calls());
    for (start, end) in round {
        assert_eq!(read(&mut *file, start, end).unwrap(), now[start as usize..end as usize]);
    }
}

/// A request answered with fewer bytes than it asked for fails the round, and the read; the ranges that were
/// answered in full are kept.
#[test]
fn a_short_answer_fails_the_round() {
    let r = rig("round-short");
    let o = patterned(500_000);
    r.fake.put("shoot/a.bin", o.clone());
    r.fake.claim_size("shoot/a.bin", 2_000_000);
    let mut file = r.store.open_range(&path("shoot/a.bin")).unwrap();
    let e = file.prefetch(&[(100_000, 101_000), (499_000, 501_000), (300_000, 301_000)]).expect_err("a short range");
    assert!(e.to_string().contains("short range"), "{e}");
    assert!(read(&mut *file, 499_000, 501_000).is_err());
    r.fake.clear_calls();
    assert_eq!(read(&mut *file, 100_000, 101_000).unwrap(), o[100_000..101_000]);
    assert_eq!(range_calls(&r.fake, "shoot/a.bin"), vec![]);
}

/// A bucket that stops answering fails the round with the offline sentinel, and the next round asks nothing while
/// the bucket is left alone.
#[test]
fn an_unreachable_bucket_fails_the_round_and_backs_off() {
    let r = rig("round-offline");
    r.fake.put("shoot/a.bin", patterned(2_000_000));
    let mut file = r.store.open_range(&path("shoot/a.bin")).unwrap();
    r.fake.ranges_offline.store(true, Ordering::Relaxed);
    let round = [(100_000, 101_000), (500_000, 501_000), (900_000, 901_000), (1_300_000, 1_301_000)];
    let e = file.prefetch(&round).expect_err("unreachable");
    assert!(e.to_string().contains(BUCKET_OFFLINE), "{e}");
    r.fake.ranges_offline.store(false, Ordering::Relaxed);
    r.fake.clear_calls();
    assert!(file.prefetch(&round).is_err(), "still in its backoff");
    assert_eq!(r.fake.calls(), vec![], "nothing is asked meanwhile");
    r.store.try_again("main");
    file.prefetch(&round).unwrap();
}

/// A file in memory that adds up the bytes its readers ask for.
struct Counted {
    bytes: Vec<u8>,
    asked: u64,
}

impl crate::media::RangeFile for Counted {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let from = self.bytes.get(offset as usize..offset as usize + buf.len()).ok_or(std::io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(from);
        self.asked += buf.len() as u64;
        Ok(())
    }
}

/// Describing a raw in a bucket from the ranges its header readers name fetches about the bytes they read: what
/// they ask of the file itself, and no more than one read-ahead over it.
#[test]
fn a_planned_probe_fetches_about_what_its_readers_ask_for() {
    let r = rig("planned-bytes");
    let fixture = crate::files::tests::Fixture { dng: true, sony: true, ..Default::default() };
    let raw = crate::files::tests::tiff_with_preview_strip(&jpeg(256, 172, 3), 3_000_000, fixture);
    let mut local = Counted { bytes: raw.clone(), asked: 0 };
    crate::files::planned_header_probe(&mut local, "a.dng").expect("described from its ranges").unwrap();
    r.fake.put("shoot/a.dng", raw);
    r.store.ranged_probe(&path("shoot/a.dng")).expect("described from its ranges").unwrap();
    let fetched = r.fake.range_bytes();
    assert!(fetched < local.asked + super::store::READ_AHEAD, "{fetched} bytes fetched for the {} its readers ask for", local.asked);
}

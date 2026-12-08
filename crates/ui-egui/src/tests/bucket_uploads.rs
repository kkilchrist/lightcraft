//! Importing into a bucket from the window (`docs/bucket-originals.md` "Importing with upload"), against the engine's
//! in-memory bucket: Import to Bucket adds the photos at once while their originals upload in the background, the
//! badge and Info follow the upload and say the original is only on this computer until it is in the bucket, Remove
//! Download and Clear Downloads never offer that original, a failed upload says why and Try Again sends it, an upload
//! that can't start waits with its reason in Bucket Uploads, Import is off with the reason without an upload profile
//! here, and Disconnect names the uploads that would wait.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use lightcraft_catalog::PhotoId;
use lightcraft_engine::bucket::fake::FakeBucket;
use lightcraft_engine::bucket::{BucketRef, BucketState, BucketStore, Connector, ObjectStore};
use serde_json::{Value, json};

use crate::headless::Headless;
use crate::state::Dialog;
use crate::{LightcraftApp, Services};

const T: Duration = Duration::from_secs(60);

/// A library reading and uploading to reference `main` (prefix `lib/`) in an in-memory bucket, with a credentials
/// file listing profiles `read` and `upload` (no real key), and a folder of `n` photos on this computer.
struct Rig {
    h: Headless,
    fake: Arc<FakeBucket>,
    store: Arc<BucketStore>,
    /// While down, the connector refuses the upload profile (as a credentials file without it would).
    write_ok: Arc<AtomicBool>,
    card: PathBuf,
    dir: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn png(seed: usize) -> Vec<u8> {
    let (w, h) = (48, 32);
    let data: Vec<[u8; 4]> =
        (0..w * h).map(|p| [((p * 5 + seed * 40) % 256) as u8, ((p / w) * 7 % 256) as u8, (seed * 90 % 256) as u8, 255]).collect();
    let img = lightcraft_raster::Rgba8 { width: w, height: h, data };
    lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&img), &lightcraft_codecs::EncodeMeta::default()).unwrap()
}

fn connector(fake: &Arc<FakeBucket>, write_ok: &Arc<AtomicBool>) -> Connector {
    let (fake, ok) = (fake.clone(), write_ok.clone());
    Arc::new(move |r: &BucketRef, _| {
        if r.read_profile == "upload" && !ok.load(Ordering::Relaxed) {
            return Err("credentials: no profile 'upload' in /x/credentials".to_string());
        }
        Ok(fake.clone() as Arc<dyn ObjectStore>)
    })
}

fn rig(tag: &str, n: usize, write_profile: Option<&str>) -> Rig {
    let dir = std::env::temp_dir().join(format!("lc-ui-upload-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let creds = dir.join("credentials");
    let section =
        |name: &str| format!("[{name}]\nprovider = s3\nregion = us-east-1\nbucket = photos-1\nkey_id = TEST-NOT-A-KEY\nsecret = test-not-a-secret\n");
    std::fs::write(&creds, format!("{}{}", section("read"), section("upload"))).unwrap();
    let card = dir.join("card");
    std::fs::create_dir_all(&card).unwrap();
    for i in 0..n {
        std::fs::write(card.join(format!("IMG_{i:04}.PNG")), png(i + 1)).unwrap();
    }
    let mut s = lightcraft_engine::Session::new().with_fs();
    s.open_library(dir.join("Library"), false).unwrap();
    let fake = FakeBucket::new();
    let write_ok = Arc::new(AtomicBool::new(true));
    let store = Arc::new(BucketStore::with_connector(s.activity.clone(), connector(&fake, &write_ok)));
    store.set_credentials_file(creds);
    store.set_connector(connector(&fake, &write_ok));
    s.install_bucket(store.clone());
    s.bucket_refs = vec![BucketRef {
        id: "main".into(),
        provider: "s3".into(),
        bucket: "photos-1".into(),
        region: Some("us-east-1".into()),
        prefix: "lib/".into(),
        read_profile: "read".into(),
        write_profile: write_profile.map(str::to_string),
        ..Default::default()
    }];
    s.bucket_cache_dir = Some(dir.join("cache"));
    s.reload_buckets();
    let mut app = LightcraftApp::new(s, Services { png: None, ..Default::default() });
    app.ui.left_panel = true;
    app.ui.view = crate::state::ViewMode::PhotoGrid;
    let mut h = Headless::new(app, [1400.0, 1200.0], 1.0);
    assert!(h.settle(T), "{tag}: settles");
    Rig { h, fake, store, write_ok, card, dir }
}

fn has(h: &Headless, id: &str) -> bool {
    h.app.widgets.iter().any(|(w, _)| w == id)
}

fn click(h: &mut Headless, id: &str) {
    h.step();
    assert_eq!(h.request("ui.clickWidget", json!({"id": id}), T)["ok"], true, "{id}");
    for _ in 0..4 {
        h.step();
    }
}

fn run(h: &mut Headless, command: &str, params: Value) -> Value {
    let r = h.request("engine.execute", json!({"command": command, "params": params}), T);
    assert_eq!(r["ok"], true, "{command}: {r}");
    r["result"].clone()
}

fn photos(h: &Headless) -> Vec<PhotoId> {
    let mut ids: Vec<PhotoId> = h.app.session.catalog.photos().filter(|p| p.in_library()).map(|p| p.id).collect();
    ids.sort();
    ids
}

fn path_of(h: &Headless, id: PhotoId) -> String {
    crate::bucket::path_of(h.app.session.catalog.photo(id).unwrap()).expect("in a bucket").to_string()
}

/// Import the rig's folder through the dialog, as a person would with its paths typed: the dialog closes at once and
/// the import's file work runs in the background until settled.
fn import_folder(r: &mut Rig) {
    let card = r.card.to_string_lossy().into_owned();
    run(&mut r.h, "dialog.importToBucket", json!({"ref": "main", "paths": [card]}));
    assert!(matches!(r.h.app.ui.dialog, Some(Dialog::ImportToBucket { .. })), "the dialog opens with the paths");
    let ok = r.h.request("ui.dialog.confirm", json!({}), T);
    assert_eq!(ok["ok"], true, "{ok}");
    assert!(r.h.app.ui.dialog.is_none(), "the dialog closes: the import goes on in the background");
    assert!(r.h.settle(T), "the import's file work ends");
}

/// The Smart Previews of the originals that arrived are built (or failed): nothing listed, read or building, so the
/// originals are no longer held for them.
fn arrivals_done(h: &mut Headless) -> bool {
    h.step_until(T, |h| {
        !h.app.ui.bucket.arrivals_checking
            && !h.app.session.bucket.as_ref().is_some_and(|b| b.has_arrivals())
            && !h.app.session.preview_build.as_ref().is_some_and(|b| b.running())
    })
}

fn wait_uploads(r: &Rig) -> bool {
    r.h.app.session.bucket_uploads.as_ref().unwrap().wait(None, T)
}

#[test]
fn import_to_bucket_adds_the_photos_at_once_and_info_follows_the_upload_until_it_is_in_the_bucket() {
    let mut r = rig("import", 3, Some("upload"));
    r.fake.hold_uploads.store(true, Ordering::Relaxed);
    import_folder(&mut r);
    let ids = photos(&r.h);
    assert_eq!(ids.len(), 3, "the photos are in the library before any upload is done");
    assert!(r.h.app.session.catalog.photo(ids[0]).unwrap().file_name.starts_with("IMG_"), "named as their files were");
    for id in &ids {
        let st = r.store.state(&path_of(&r.h, *id));
        assert!(matches!(st, BucketState::PendingUpload | BucketState::Uploading { .. }), "{st:?}");
    }
    // (their Smart Previews are built by themselves, from the copies waiting for their upload)
    let built = r.h.step_until(T, |h| ids.iter().all(|id| lightcraft_engine::cmd::previews::has_smart_preview(&h.app.session, *id)));
    assert!(built, "each imported photo has its Smart Preview before any upload is done");
    // (an upload being sent shows its progress on the badge)
    let uploading = r.h.step_until(T, |h| {
        h.app
            .session
            .catalog
            .photos()
            .filter_map(|p| crate::bucket::path_of(p))
            .any(|p| matches!(h.app.session.bucket.as_ref().unwrap().state(p), BucketState::Uploading { done, .. } if done > 0))
    });
    assert!(uploading, "an upload reports its bytes");
    for id in &ids {
        assert!(has(&r.h, &format!("badge:bucket:{}", id.0)), "each has its badge while not in the bucket");
    }

    // Info says where the original is, and Remove Download is not on offer for it
    run(&mut r.h, "library.select", json!({"ids": [ids[0].0]}));
    run(&mut r.h, "panel.info", json!({}));
    r.h.step();
    r.h.step();
    assert!(has(&r.h, "text:infoBucketOnlyHere"), "the original is said to be on this computer only");
    assert!(has(&r.h, "button:infoBucketEvict"), "Remove Download shows, off, with its reason");
    let _ = r.h.request("ui.clickWidget", json!({"id": "button:infoBucketEvict"}), T);
    r.h.step();
    assert!(r.store.is_local(&path_of(&r.h, ids[0])), "a click on it removes nothing");
    // nor by Clear Downloads (the engine keeps it; Settings says why)
    let evicted = run(&mut r.h, "bucket.evict", json!({}));
    assert_eq!(evicted["evicted"], 0, "{evicted}");

    r.fake.hold_uploads.store(false, Ordering::Relaxed);
    assert!(wait_uploads(&r), "the uploads end");
    r.h.step();
    r.h.step();
    for id in &ids {
        assert_eq!(r.store.state(&path_of(&r.h, *id)), BucketState::Local, "uploaded: a downloaded original like any other");
        assert!(!has(&r.h, &format!("badge:bucket:{}", id.0)), "no badge once it is in the bucket");
        assert!(r.fake.has(lightcraft_engine::bucket::Location::parse(&path_of(&r.h, *id)).unwrap().key.as_str()));
    }
    assert!(!has(&r.h, "text:infoBucketOnlyHere"), "Info no longer warns");
    assert!(has(&r.h, "button:infoBucketEvict"), "and Remove Download is offered");
    assert!(!has(&r.h, "source:bucket:uploads"), "nothing waits: no uploads row in Buckets");
}

#[test]
fn a_failed_upload_says_why_and_try_again_in_bucket_uploads_sends_it() {
    let mut r = rig("failed", 2, Some("upload"));
    r.fake.fail_uploads.store(true, Ordering::Relaxed);
    import_folder(&mut r);
    assert!(wait_uploads(&r));
    let ids = photos(&r.h);
    assert_eq!(ids.len(), 2);
    r.h.step();
    r.h.step();
    assert!(has(&r.h, "source:bucket:uploads"), "Buckets counts the uploads that wait");
    // the badge tells a stopped upload from one waiting its turn
    assert!(
        ids.iter()
            .all(|id| crate::bucket::state_of(&r.h.app, r.h.app.session.catalog.photo(*id).unwrap()) == Some(crate::bucket::Where::UploadStopped))
    );

    run(&mut r.h, "library.select", json!({"ids": [ids[0].0]}));
    run(&mut r.h, "panel.info", json!({}));
    r.h.step();
    r.h.step();
    assert!(r.h.painted_text().iter().any(|t| t.starts_with("Upload failed")), "Info says the upload failed");
    assert!(has(&r.h, "button:infoBucketRetry"), "with Try Again");

    click(&mut r.h, "source:bucket:uploads");
    assert!(matches!(r.h.app.ui.dialog, Some(Dialog::BucketUploads)), "the row opens Bucket Uploads");
    let first = path_of(&r.h, ids[0]);
    assert!(has(&r.h, &format!("text:bucketUpload:{first}")), "each original is listed");
    assert!(has(&r.h, &format!("button:bucketUploadRetry:{first}")), "a failed one can be tried again");
    let text = r.h.painted_text();
    assert!(text.iter().any(|t| t.contains("folder of originals waiting to upload")), "where the only copy is: {text:?}");
    assert!(!text.iter().any(|t| t.contains("download folder")), "not the download cache: {text:?}");

    // Try Again for one sends that one only
    r.fake.fail_uploads.store(false, Ordering::Relaxed);
    click(&mut r.h, &format!("button:bucketUploadRetry:{first}"));
    assert!(wait_uploads(&r));
    assert_eq!(r.store.state(&first), BucketState::Local);
    assert_eq!(crate::bucket::pending_originals(&r.h.app).len(), 1, "the other still waits");
    // Try Again for All the rest
    r.h.step();
    click(&mut r.h, "button:bucketUploadsRetryAll");
    assert!(wait_uploads(&r));
    assert!(crate::bucket::pending_originals(&r.h.app).is_empty());
    r.h.step();
    assert!(r.h.painted_text().iter().any(|t| t.contains("is in it")), "the list says everything is in the bucket");
}

#[test]
fn import_is_off_with_the_reason_without_an_upload_profile_on_this_computer() {
    // no upload profile at all: the command is off, and refuses with the reason
    let mut r = rig("noprofile", 1, None);
    assert!(!crate::menus::ui_enabled(&r.h.app, "dialog.importToBucket"));
    let refused = r.h.request("engine.execute", json!({"command": "dialog.importToBucket", "params": {}}), T);
    assert_eq!(refused["ok"], false);
    assert!(refused.to_string().contains("upload profile"), "{refused}");
    drop(r);

    // an upload profile this computer's credentials file doesn't have: the dialog says so and Import does nothing
    let mut r = rig("elsewhere", 1, Some("upload-at-work"));
    let card = r.card.to_string_lossy().into_owned();
    run(&mut r.h, "dialog.importToBucket", json!({"paths": [card]}));
    r.h.step();
    r.h.step();
    assert!(has(&r.h, "text:importBucketRefProblem"), "the reason under the bucket");
    let d = r.h.app.ui.dialog.clone().unwrap();
    assert!(!crate::dialogs::import_to_bucket::can_confirm(&r.h.app, &d), "Import can't be pressed");
    let r2 = r.h.request("ui.dialog.confirm", json!({}), T);
    assert_eq!(r2["ok"], false, "{r2}");
    assert!(matches!(r.h.app.ui.dialog, Some(Dialog::ImportToBucket { .. })), "the dialog stays open");
    assert!(photos(&r.h).is_empty(), "nothing imported");
    assert!(r.store.pending_uploads().is_empty(), "nothing pinned");
    drop(r);

    // an upload profile that reaches another bucket than the one browsed: Import is refused with the reason, before
    // anything is copied
    let mut r = rig("otherbucket", 1, Some("upload"));
    let other = lightcraft_engine::bucket::fake::FakeBucket::new();
    *other.identity.lock().unwrap() =
        Some(lightcraft_engine::bucket::Destination { bucket: "photos-2".into(), ..lightcraft_engine::bucket::fake::FakeBucket::default_identity() });
    let (w, rd) = (other.clone(), r.fake.clone());
    r.store.set_connector(std::sync::Arc::new(move |b: &lightcraft_engine::bucket::BucketRef, _| {
        Ok(if b.read_profile == "upload" { w.clone() } else { rd.clone() } as std::sync::Arc<dyn lightcraft_engine::bucket::ObjectStore>)
    }));
    let card = r.card.to_string_lossy().into_owned();
    run(&mut r.h, "dialog.importToBucket", json!({"ref": "main", "paths": [card]}));
    let refused = r.h.request("ui.dialog.confirm", json!({}), T);
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(refused.to_string().contains("photos-2"), "{refused}");
    assert!(matches!(r.h.app.ui.dialog, Some(Dialog::ImportToBucket { .. })), "the dialog stays open with the reason");
    assert!(r.h.settle(T));
    assert!(photos(&r.h).is_empty() && r.store.pending_uploads().is_empty(), "nothing imported or copied");
}

#[test]
fn an_upload_that_cant_start_waits_with_its_reason_and_disconnect_names_the_uploads_left() {
    let mut r = rig("waiting", 2, Some("upload"));
    // imported with the upload profile here; it is gone (the credentials file changed) before the uploads start
    r.fake.hold_uploads.store(true, Ordering::Relaxed);
    import_folder(&mut r);
    let activity = r.h.app.session.activity.clone();
    let row = (0..2000)
        .find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            activity.list().into_iter().find(|t| t.kind == "bucketUpload")
        })
        .expect("an upload row");
    activity.cancel(row.id).unwrap();
    assert!(wait_uploads(&r));
    r.write_ok.store(false, Ordering::Relaxed);
    r.fake.hold_uploads.store(false, Ordering::Relaxed);
    run(&mut r.h, "bucket.uploads", json!({"retry": true}));
    assert!(wait_uploads(&r));
    let pending = crate::bucket::pending_originals(&r.h.app);
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().all(|o| matches!(&o.state, crate::bucket::Upload::Waiting(_))), "{pending:?}");
    // an upload that can't start waits, said as such in Buckets, on its badge and in Info (never "stopped")
    let ids = photos(&r.h);
    let state = |r: &Rig, id: PhotoId| crate::bucket::state_of(&r.h.app, r.h.app.session.catalog.photo(id).unwrap());
    assert!(ids.iter().all(|id| state(&r, *id) == Some(crate::bucket::Where::UploadWaiting)));
    r.h.step();
    let text = r.h.painted_text();
    assert!(text.iter().any(|t| t == "2 Uploads Waiting"), "{text:?}");
    assert!(!text.iter().any(|t| t.contains("Stopped")), "{text:?}");
    run(&mut r.h, "library.select", json!({"ids": [ids[0].0]}));
    run(&mut r.h, "panel.info", json!({}));
    r.h.step();
    r.h.step();
    let text = r.h.painted_text();
    assert!(text.iter().any(|t| t.starts_with("Waiting: ")), "Info says what it waits for: {text:?}");
    assert!(!text.iter().any(|t| t.contains("Upload stopped")), "{text:?}");
    run(&mut r.h, "dialog.bucketUploads", json!({}));
    r.h.step();
    r.h.step();
    assert!(r.h.painted_text().iter().any(|t| t.contains("its upload profile isn't on this computer")), "the reason, in the window's words");
    r.h.request("ui.dialog.cancel", json!({}), T);
    r.h.step();

    // Disconnect… says how many originals would be left waiting
    r.h.step();
    assert_eq!(r.h.request("ui.clickWidget", json!({"id": "source:bucket:main:lib/", "button": "right"}), T)["ok"], true);
    for _ in 0..4 {
        r.h.step();
    }
    click(&mut r.h, "bucketMenu:disconnect:main");
    assert!(matches!(r.h.app.ui.dialog, Some(Dialog::DisconnectBucket { uploads: 2, .. })), "{:?}", r.h.app.ui.dialog);
    r.h.step();
    assert!(has(&r.h, "text:disconnectBucketUploads"), "the warning names them");
    let painted = r.h.painted_text();
    assert!(painted.iter().any(|t| t.contains("still upload to this bucket in the background")), "the warning says the uploads go on: {painted:?}");
    let ok = r.h.request("ui.dialog.confirm", json!({}), T);
    assert_eq!(ok["ok"], true, "{ok}");
    assert!(r.h.app.session.bucket_refs.is_empty());
    // disconnected: still pinned and listed, waiting for the bucket; nothing lost
    let paths: Vec<String> = crate::bucket::pending_originals(&r.h.app).into_iter().map(|o| o.path).collect();
    assert_eq!(paths.len(), 2, "still waiting");
    assert!(paths.iter().all(|p| r.store.is_local(p)), "the originals are still on this computer");

    // not connected again: with the profile here now, the uploads go on to the bucket each was imported into
    r.write_ok.store(true, Ordering::Relaxed);
    run(&mut r.h, "bucket.uploads", json!({"retry": true}));
    assert!(wait_uploads(&r));
    assert!(crate::bucket::pending_originals(&r.h.app).is_empty(), "uploaded with the reference disconnected");
    assert!(paths.iter().all(|p| r.fake.has(&lightcraft_engine::bucket::Location::parse(p).unwrap().key)));
}

#[test]
fn chosen_paths_join_an_open_dialog() {
    let mut r = rig("join", 2, Some("upload"));
    let path = |n: &str| Path::new(&r.card).join(n).to_string_lossy().into_owned();
    let (one, two) = (path("IMG_0000.PNG"), path("IMG_0001.PNG"));
    run(&mut r.h, "dialog.importToBucket", json!({"paths": one}));
    run(&mut r.h, "dialog.importToBucket", json!({"paths": two}));
    match &r.h.app.ui.dialog {
        Some(Dialog::ImportToBucket { paths, reference }) => {
            assert_eq!(paths.lines().collect::<Vec<_>>(), [one.as_str(), two.as_str()], "a chosen path joins what the field holds");
            assert_eq!(reference, "main", "the bucket that can take it is chosen");
        }
        other => panic!("{other:?}"),
    }
}

/// No bucket request runs on the window's thread while a person goes through the window's bucket flows: imports whose
/// uploads and manifests are still to do when the references are loaded again (as a library opened), approving,
/// connecting, listing, Try Again, the Bucket Uploads dialog, Settings changes, Disconnect, and develop tools that read
/// the picture of a photo whose original is only in the bucket (from a picture in memory, else refused as not
/// downloaded: never downloaded).
#[test]
fn no_bucket_request_runs_on_the_window_thread() {
    let mut r = rig("window-thread", 2, Some("upload"));
    let before = lightcraft_engine::bucket::window_violations();
    // imported while the bucket can't be reached: the uploads and the manifest wait
    r.fake.offline.store(true, Ordering::Relaxed);
    import_folder(&mut r);
    r.fake.offline.store(false, Ordering::Relaxed);
    // the references loaded again (a library opened, an approval): the waiting uploads and manifest go on off it
    run(&mut r.h, "bucket.approve", json!({"ref": "main"}));
    run(&mut r.h, "bucket.uploads", json!({"retry": true}));
    assert!(r.h.settle(T));
    run(&mut r.h, "bucket.uploads", json!({"wait": true, "timeoutS": 30}));
    // connecting and listing (the control channel's, as an agent's)
    run(&mut r.h, "bucket.connect", json!({"id": "second", "readProfile": "read", "prefix": "other"}));
    run(&mut r.h, "bucket.list", json!({"ref": "main", "recursive": true}));
    // the Bucket Uploads dialog, and Settings with its changes
    run(&mut r.h, "dialog.bucketUploads", json!({}));
    assert!(r.h.settle(T));
    r.h.app.ui.dialog = Some(Dialog::Settings { tab: "performance".into() });
    for _ in 0..4 {
        r.h.step();
    }
    run(&mut r.h, "bucket.cache", json!({"limitMb": 5000}));
    run(&mut r.h, "bucket.cache", json!({"maxUnpromptedDownloadPerFolderMb": 250}));
    r.h.app.ui.dialog = None;
    // develop tools on a photo whose original is only in the bucket: refused as not downloaded, nothing requested
    run(&mut r.h, "bucket.evict", json!({}));
    let id = photos(&r.h)[0];
    assert!(!r.store.is_local(&path_of(&r.h, id)), "only in the bucket now");
    run(&mut r.h, "library.select", json!({"ids": [id.0]}));
    r.fake.clear_calls();
    for (command, params) in
        [("develop.wb", json!({"mode": "auto"})), ("develop.autoBwMix", json!({})), ("develop.wbPick", json!({"x": 0.5, "y": 0.5}))]
    {
        // (answered from a picture in memory, or refused as not downloaded: either way, nothing is requested)
        let answer = r.h.request("engine.execute", json!({"command": command, "params": params}), T);
        assert!(answer["ok"] == true || answer["error"].as_str().is_some_and(|e| e.contains("bucket")), "{command}: {answer}");
    }
    assert_eq!(r.fake.whole_downloads(), 0, "{:?}", r.fake.calls());
    run(&mut r.h, "bucket.disconnect", json!({"ref": "second"}));
    assert!(r.h.settle(T));
    assert_eq!(lightcraft_engine::bucket::window_violations() - before, 0, "requests tried on the window's thread");
}

/// While the folder of originals waiting to upload can't be read (a drive unplugged, no permission), the window never
/// says everything is uploaded: Bucket Uploads says the folder can't be read and keeps what it knew, the Buckets
/// section keeps a row for it, Settings says so, and a photo not downloaded is "unknown", not "in the bucket".
#[cfg(unix)]
#[test]
fn a_folder_of_waiting_originals_that_cant_be_read_is_never_all_uploaded() {
    use std::os::unix::fs::PermissionsExt;
    let mut r = rig("unreadable", 2, Some("upload"));
    // one photo already in the bucket, not downloaded
    r.fake.put("lib/x.png", png(9));
    run(&mut r.h, "bucket.add", json!({"ref": "main", "keys": ["lib/x.png"]}));
    // (once the Smart Preview the add's download leaves is built: the original is held until then)
    assert!(arrivals_done(&mut r.h));
    run(&mut r.h, "bucket.evict", json!({}));
    let added = photos(&r.h)[0];
    assert_eq!(r.store.state(&path_of(&r.h, added)), BucketState::Remote);
    // two waiting to upload, held
    r.fake.hold_uploads.store(true, Ordering::Relaxed);
    import_folder(&mut r);
    let folder = r.store.pending_dir().unwrap().dir().to_path_buf();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).unwrap();
    let read = run(&mut r.h, "bucket.uploads", json!({}));
    assert!(read["error"].as_str().is_some_and(|e| e.contains("can't be read")), "{read}");
    assert_eq!(read["pending"], 2, "what was read before is kept: {read}");
    assert_eq!(r.store.state(&path_of(&r.h, added)), BucketState::Unknown, "never said to be in the bucket");
    for _ in 0..3 {
        r.h.step();
    }
    assert!(has(&r.h, "source:bucket:uploads"), "Buckets keeps its uploads row");
    run(&mut r.h, "dialog.bucketUploads", json!({}));
    for _ in 0..3 {
        r.h.step();
    }
    let said = r.h.painted_text().join("\n");
    assert!(said.contains("can't be read"), "{said}");
    assert!(!said.contains("Every original imported into a bucket is in it"), "{said}");
    let cache = run(&mut r.h, "bucket.cache", json!({}));
    assert!(cache["pendingUnreadable"].is_string(), "{cache}");
    // back: read again, and the uploads go on
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    let read = run(&mut r.h, "bucket.uploads", json!({}));
    assert!(read["error"].is_null(), "{read}");
    r.fake.hold_uploads.store(false, Ordering::Relaxed);
    assert!(wait_uploads(&r));
}

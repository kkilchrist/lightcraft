//! Originals in a bucket, in the window (`docs/bucket-originals.md`), against the engine's in-memory bucket: the
//! Buckets section lists a bucket off the UI thread and adds a folder, an unreachable bucket offers Try Again, the
//! Connect Bucket dialog connects or keeps its refusal under the field, the badges, the Info panel's Download
//! Original, the loupe's download and its cancel, the features a photo in a bucket can't use, and the filter.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lightcraft_catalog::PhotoId;
use lightcraft_engine::bucket::fake::FakeBucket;
use lightcraft_engine::bucket::{BUCKET_CANCELLED, BucketRef, BucketState, BucketStore};
use serde_json::json;

use crate::headless::Headless;
use crate::render::Slot;
use crate::{LightcraftApp, Services};

const T: Duration = Duration::from_secs(60);

/// A library on disk reading reference `main` (S3 bucket `photos-1`) from an in-memory bucket, its cache in the
/// library's folder, and a credentials file with profile `test` (no real key).
struct Rig {
    h: Headless,
    fake: Arc<FakeBucket>,
    store: Arc<BucketStore>,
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
        (0..w * h).map(|p| [((p * 3 + seed * 40) % 256) as u8, ((p / w) * 6 % 256) as u8, (seed * 70 % 256) as u8, 255]).collect();
    let img = lightcraft_raster::Rgba8 { width: w, height: h, data };
    lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&img), &lightcraft_codecs::EncodeMeta::default()).unwrap()
}

/// The rig, with `keys` in the bucket and `added` of them in the library (added where they are, then their downloads
/// removed: only in the bucket). The Smart Previews the add made by itself, from the originals it downloaded, are
/// discarded: these are photos that have none, as one added by ranged reads and never downloaded.
fn rig(tag: &str, keys: &[&str], added: &[&str], offline: bool) -> Rig {
    let dir = std::env::temp_dir().join(format!("lc-ui-bucket-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let creds = dir.join("credentials");
    std::fs::write(&creds, "[test]\nprovider = s3\nregion = us-east-1\nbucket = photos-1\nkey_id = TEST-NOT-A-KEY\nsecret = test-not-a-secret\n")
        .unwrap();
    let mut s = lightcraft_engine::Session::new().with_fs();
    s.open_library(dir.join("Library"), false).unwrap();
    let fake = FakeBucket::new();
    for (i, k) in keys.iter().enumerate() {
        fake.put(k, png(i));
    }
    let store = Arc::new(BucketStore::with_connector(s.activity.clone(), fake.connector()));
    // (the file first: choosing it starts from the real connector, which the fake then replaces)
    store.set_credentials_file(creds);
    store.set_connector(fake.connector());
    s.install_bucket(store.clone());
    s.bucket_refs = vec![BucketRef {
        id: "main".into(),
        provider: "s3".into(),
        bucket: "photos-1".into(),
        region: Some("us-east-1".into()),
        read_profile: "test".into(),
        ..Default::default()
    }];
    s.bucket_cache_dir = Some(dir.join("cache"));
    s.reload_buckets();
    if !added.is_empty() {
        let v = s.execute("bucket.add", &json!({"ref": "main", "keys": added, "wait": true})).unwrap();
        s.execute("library.smartPreviews", &json!({"ids": v["imported"], "discard": true})).unwrap();
    }
    let mut app = LightcraftApp::new(s, Services { png: None, ..Default::default() });
    app.ui.left_panel = true;
    // (the grid: a photo open in the loupe would download its original as the rig makes it remote)
    app.ui.view = crate::state::ViewMode::PhotoGrid;
    let mut h = Headless::new(app, [1400.0, 1400.0], 1.0);
    assert!(h.settle(T), "{tag}: settles");
    // (once the first renders are done with them: only in the bucket from here)
    let evicted = h.request("engine.execute", json!({"command": "bucket.evict", "params": {}}), T);
    assert_eq!(evicted["result"]["kept"], json!([]), "{tag}: {evicted}");
    crate::bucket::originals_changed(&mut h.app);
    fake.offline.store(offline, Ordering::Relaxed);
    if offline {
        // (what was listed while it answered is listed again, and finds it gone)
        crate::panels::left::forget_bucket_listings(&h.view.ctx, None);
    }
    assert!(h.settle(T), "{tag}: settles");
    Rig { h, fake, store, dir }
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

fn run(h: &mut Headless, command: &str, params: serde_json::Value) -> serde_json::Value {
    let r = h.request("engine.execute", json!({"command": command, "params": params}), T);
    assert_eq!(r["ok"], true, "{command}: {r}");
    r["result"].clone()
}

fn photos(h: &Headless) -> Vec<PhotoId> {
    let mut ids: Vec<PhotoId> = h.app.session.catalog.photos().map(|p| p.id).collect();
    ids.sort();
    ids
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

fn state(r: &Rig, id: PhotoId) -> BucketState {
    let p = r.h.app.session.catalog.photo(id).unwrap();
    let lightcraft_catalog::Source::File { path } = &p.source else { panic!("a file") };
    r.store.state(path)
}

#[test]
fn the_buckets_section_lists_a_bucket_off_the_ui_thread_and_adds_a_folder() {
    let mut r = rig("sidebar", &["shoots/a.png", "shoots/b.png", "top.png"], &[], false);
    let h = &mut r.h;
    // the listing ran on a worker, which settling waited for
    assert!(has(h, "source:bucket:main:"), "the connection's row");
    assert!(has(h, "source:bucket:main:shoots/"), "its folder, listed");
    assert!(has(h, "source:bucketAdd:main:"), "its own photo, waiting to be added");
    assert!(!has(h, "source:bucketAdd:main:shoots/"), "a folded folder's photos aren't offered yet");
    click(h, "bucketToggle:main:shoots/");
    assert!(h.settle(T));
    assert!(has(h, "source:bucketAdd:main:shoots/"), "an open folder offers its photos");

    click(h, "source:bucketAdd:main:shoots/");
    assert!(h.settle(T), "the import runs in the background, and ends");
    assert_eq!(photos(h).len(), 2, "the folder's two photos are in the library");
    assert!(!has(h, "source:bucketAdd:main:shoots/"), "nothing left there to add");

    // a folder with photos in the library shows them
    click(h, "source:bucket:main:shoots/");
    assert!(h.settle(T));
    assert_eq!(h.app.session.visible_cloned().len(), 2, "{:?}", h.app.session.source);
}

#[test]
fn an_unreachable_bucket_offers_try_again_and_lists_once_it_is_back() {
    let mut r = rig("offline", &["shoots/a.png"], &[], true);
    assert!(has(&r.h, "source:bucketRetry:main:"), "Try Again under the connection");
    assert!(!has(&r.h, "source:bucket:main:shoots/"), "nothing listed");
    r.fake.offline.store(false, Ordering::Relaxed);
    click(&mut r.h, "source:bucketRetry:main:");
    assert!(r.h.settle(T));
    assert!(has(&r.h, "source:bucket:main:shoots/"), "listed once it answers");
    assert!(!has(&r.h, "source:bucketRetry:main:"), "and Try Again is gone");
}

#[test]
fn the_connect_dialog_connects_or_keeps_the_refusal_under_its_field() {
    let mut r = rig("connect", &["a.png"], &[], false);
    let h = &mut r.h;
    // a name the engine wouldn't take: said under the name, and the dialog stays
    run(h, "dialog.connectBucket", json!({"name": "Bad Name!", "readProfile": "test"}));
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    assert!(matches!(h.app.ui.dialog, Some(crate::state::Dialog::ConnectBucket { .. })), "still open");
    assert!(
        has(h, "text:bucketNameError")
            || h.app.ui.bucket.connect.error.as_ref().is_some_and(|(f, _)| *f == crate::dialogs::connect_bucket::Field::Name)
    );

    // the bucket can't be reached: the dialog stays, the reason under the credentials
    r.fake.offline.store(true, Ordering::Relaxed);
    let h = &mut r.h;
    run(h, "dialog.connectBucket", json!({"name": "second", "readProfile": "test"}));
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    assert!(matches!(h.app.ui.dialog, Some(crate::state::Dialog::ConnectBucket { .. })), "still open");
    h.step();
    assert!(has(h, "text:bucketReadError"), "the reason is under the credentials");
    assert!(h.app.session.bucket_refs.iter().all(|b| b.id != "second"), "not connected");

    // reachable: connected, the dialog closes, and Buckets shows it
    r.fake.offline.store(false, Ordering::Relaxed);
    let h = &mut r.h;
    if let Some(store) = &h.app.session.bucket {
        store.try_again("second");
    }
    run(h, "dialog.connectBucket", json!({"name": "second", "readProfile": "test"}));
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    assert!(h.app.ui.dialog.is_none(), "closed on success");
    assert!(h.app.session.bucket_refs.iter().any(|b| b.id == "second"), "connected");
    assert!(has(h, "source:bucket:second:"), "its row in Buckets");
}

fn type_into(h: &mut Headless, id: &str, text: &str) {
    click(h, id);
    assert_eq!(h.request("ui.text", json!({"text": text}), T)["ok"], true, "{id}");
    for _ in 0..3 {
        h.step();
    }
}

/// Everything the window can be asked to show of itself while it is open: its saved state, `ui.inspect`, the widgets
/// it registered, the text it painted, and the dialog's own state as `Debug` prints it.
fn dumps(h: &mut Headless) -> String {
    let mut all = serde_json::to_string(&h.app.ui).unwrap();
    all.push_str(&h.request("ui.inspect", json!({}), T).to_string());
    all.push_str(&h.request("ui.widgets", json!({}), T).to_string());
    all.push_str(&h.painted_text().join("\n"));
    all.push_str(&format!("{:?} {:#?} {:?}", h.app.ui.bucket, h.app.ui.bucket.connect, h.app.ui.dialog));
    all
}

/// Every file under `dir` but `except`, read as text.
fn files_text(dir: &std::path::Path, except: &std::path::Path, out: &mut String) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_text(&path, except, out);
        } else if path != except {
            out.push_str(&String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default()));
        }
    }
}

const TYPED_KEY: &str = "TYPED-NOT-A-KEY";
const TYPED_SECRET: &str = "typed-not-a-secret";
const ACCOUNT: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn new_credentials_are_checked_before_they_are_saved_and_the_secret_shows_nowhere() {
    let mut r = rig("typed", &["a.png"], &[], false);
    r.store.set_profile_connector(r.fake.profile_connector());
    let creds = r.dir.join("credentials");
    let before = std::fs::read_to_string(&creds).unwrap();
    let h = &mut r.h;
    // the connection takes the name of a profile that is already there
    let opened = run(h, "dialog.connectBucket", json!({"name": "test", "newCredentials": true, "provider": "r2"}));
    assert_eq!(opened["newCredentials"], true);
    h.step();
    for field in ["field:bucketAccount", "field:bucketKeyId", "field:bucketSecret", "field:bucketBucket"] {
        assert!(has(h, field), "Cloudflare R2 asks for {field}");
    }
    assert!(!has(h, "field:bucketRegion") && !has(h, "field:bucketEndpoint") && !has(h, "combo:bucketReadProfile"), "and for nothing else");

    // the address pasted whole, and keys with the white space a paste brings
    type_into(h, "field:bucketAccount", &format!("https://{ACCOUNT}.r2.cloudflarestorage.com/photos-1"));
    type_into(h, "field:bucketKeyId", &format!(" {TYPED_KEY} "));
    type_into(h, "field:bucketSecret", &format!(" {TYPED_SECRET} "));
    type_into(h, "field:bucketBucket", "photos-1");
    let typed = h.app.ui.bucket.connect.typed.as_ref().expect("the form");
    assert!(!typed.secret.is_empty() && typed.key_id.contains(TYPED_KEY), "typed into the form");
    let shown = dumps(h);
    assert!(!shown.contains(TYPED_SECRET), "the secret is in nothing the window shows or reports of itself");
    assert!(shown.contains("photos-1"), "(the dumps do hold the dialog)");

    // the bucket refuses the key: said under the secret, nothing saved, and the refusal holds nothing typed
    let refusal = refused_by_the_service("SignatureDoesNotMatch", "The request signature we calculated does not match the signature you provided.");
    *r.fake.list_error.lock().unwrap() = Some(refusal);
    let h = &mut r.h;
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    h.step();
    assert!(matches!(h.app.ui.dialog, Some(crate::state::Dialog::ConnectBucket { .. })), "still open");
    assert!(has(h, "text:bucketSecretError"), "{:?}", h.app.ui.bucket.connect.error);
    assert_eq!(std::fs::read_to_string(&creds).unwrap(), before, "a refused key is not saved");
    let typed_at = r.fake.typed.lock().unwrap().clone();
    assert_eq!(typed_at, [("r2".to_string(), format!("https://{ACCOUNT}.r2.cloudflarestorage.com"), "auto".to_string(), "photos-1".to_string())]);
    let h = &mut r.h;
    let shown = dumps(h);
    assert!(!shown.contains(TYPED_SECRET) && shown.contains("refused the credentials"), "the refusal shows, the secret doesn't");
    assert!(!format!("{:?}", h.app.ui.bucket.connect).contains(TYPED_KEY), "nor the key in the refusal");
    assert!(h.app.session.bucket_refs.iter().all(|b| b.id != "test"), "not connected");

    // the bucket answers: saved as a new profile beside the one of that name, connected with it, and forgotten
    *r.fake.list_error.lock().unwrap() = None;
    let h = &mut r.h;
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    assert!(h.app.ui.dialog.is_none(), "closed on success: {:?}", h.app.ui.bucket.connect.error);
    assert!(h.app.ui.bucket.connect.typed.is_none(), "what was typed is gone with the dialog");
    let connected = h.app.session.bucket_refs.iter().find(|b| b.id == "test").expect("connected").clone();
    assert_eq!((connected.read_profile.as_str(), connected.provider.as_str()), ("test-2", "r2"), "the profile [test] was not overwritten");
    assert_eq!(connected.write_profile, None);
    let after = std::fs::read_to_string(&creds).unwrap();
    assert!(after.starts_with(&before), "the file as it was, then the new section");
    assert!(after.contains(&format!("key_id = {TYPED_KEY}\nsecret = {TYPED_SECRET}\n")), "trimmed, and only here");
    let profile = run(h, "bucket.profile", json!({"name": "test-2"}));
    assert_eq!(profile["endpoint"], format!("https://{ACCOUNT}.r2.cloudflarestorage.com"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(std::fs::metadata(&creds).unwrap().permissions().mode() & 0o777, 0o600, "the file is its owner's alone");
    }
    // nowhere else: not the library, its catalog or prefs, the cache, nor what the window reports
    let mut elsewhere = dumps(&mut r.h);
    files_text(&r.dir, &creds, &mut elsewhere);
    assert!(!elsewhere.contains(TYPED_SECRET) && !elsewhere.contains(TYPED_KEY), "the keys are in the credentials file only");
}

fn refused_by_the_service(code: &str, message: &str) -> lightcraft_engine::bucket::fake::ListError {
    lightcraft_engine::bucket::fake::ListError::AccessDenied { code: Some(code.into()), message: Some(message.into()) }
}

#[test]
fn with_no_profile_the_dialog_takes_new_credentials_and_says_what_is_missing_under_each_field() {
    let mut r = rig("typed-empty", &["a.png"], &[], false);
    r.store.set_profile_connector(r.fake.profile_connector());
    let creds = r.dir.join("credentials");
    std::fs::write(&creds, "# no profile yet\n").unwrap();
    let h = &mut r.h;
    let opened = run(h, "dialog.connectBucket", json!({"name": "second"}));
    assert_eq!(opened["newCredentials"], true, "nothing to pick: the form is what opens");
    h.step();
    // Amazon S3 first, with its own fields
    for field in ["combo:bucketProvider", "field:bucketKeyId", "field:bucketSecret", "field:bucketRegion", "field:bucketBucket"] {
        assert!(has(h, field), "{field}");
    }
    assert!(!has(h, "button:bucketSavedProfile"), "no saved profile to go back to");

    // Connect with nothing typed: each field says so, and nothing is asked of any bucket
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    h.step();
    for reason in ["text:bucketKeyIdError", "text:bucketSecretError", "text:bucketRegionError", "text:bucketBucketError"] {
        assert!(has(h, reason), "{reason}");
    }
    assert!(!h.app.ui.bucket.connect.checking);
    // a field that is typed into stops saying so
    type_into(h, "field:bucketRegion", "us-east-1");
    h.step();
    assert!(!has(h, "text:bucketRegionError") && has(h, "text:bucketBucketError"));
    assert!(r.fake.typed.lock().unwrap().is_empty(), "no request");

    // closed with a secret typed: it goes with the dialog, and the file is as it was
    let h = &mut r.h;
    type_into(h, "field:bucketSecret", TYPED_SECRET);
    assert!(h.app.ui.bucket.connect.typed.as_ref().is_some_and(|t| !t.secret.is_empty()));
    h.request("ui.dialog.cancel", json!({}), T);
    h.step();
    assert!(h.app.ui.bucket.connect.typed.is_none(), "forgotten on cancel");
    assert_eq!(std::fs::read_to_string(&creds).unwrap(), "# no profile yet\n");
    // opened again: a new form, nothing of the last one
    run(h, "dialog.connectBucket", json!({"name": "second"}));
    h.step();
    assert!(h.app.ui.bucket.connect.typed.as_ref().is_some_and(|t| t.secret.is_empty()));
}

#[test]
fn a_saved_profile_or_new_credentials_can_be_chosen_in_the_dialog() {
    let mut r = rig("typed-switch", &["a.png"], &[], false);
    let h = &mut r.h;
    run(h, "dialog.connectBucket", json!({"name": "second"}));
    h.step();
    assert!(has(h, "combo:bucketReadProfile") && !has(h, "field:bucketSecret"), "a profile is there: it is offered first");
    click(h, "button:bucketNewCredentials");
    assert!(has(h, "field:bucketSecret") && !has(h, "combo:bucketReadProfile"));
    type_into(h, "field:bucketSecret", TYPED_SECRET);
    click(h, "button:bucketSavedProfile");
    assert!(has(h, "combo:bucketReadProfile") && !has(h, "field:bucketSecret"));
    assert!(h.app.ui.bucket.connect.typed.is_none(), "what was typed is forgotten when a saved profile is chosen instead");
}

/// The rig's library as a second computer finds it: the connection is there, and the credentials file is `creds`
/// (`None`: there is none). No connection made yet, nothing listed, and no picture of the photos kept.
fn on_a_second_computer(r: &mut Rig, creds: Option<&str>) {
    let file = r.dir.join("credentials");
    match creds {
        Some(text) => std::fs::write(&file, text).unwrap(),
        None => std::fs::remove_file(&file).unwrap(),
    }
    r.store.set_connector(r.fake.connector());
    r.store.set_profile_connector(r.fake.profile_connector());
    r.store.set_keys_checked(true);
    run(&mut r.h, "library.clearPreviews", json!({}));
    crate::panels::left::forget_bucket_listings(&r.h.view.ctx, None);
    r.fake.clear_calls();
    r.fake.typed.lock().unwrap().clear();
    assert!(r.h.settle(T));
    r.h.step();
}

/// A library opened on a computer that has no keys for its bucket: Buckets, the photo's cell, Info and the loupe say
/// so and offer Add Keys…, nothing is asked of the bucket, and the form opens for that connection with its service
/// and bucket set. The keys are checked, saved as the profile the connection reads with, and the photos load, with
/// no restart; the secret is in nothing the window shows, reports or writes but the credentials file.
#[test]
fn a_connection_without_keys_says_so_and_takes_them_in_the_window() {
    let mut r = rig("no-keys", &["a.png", "b.png"], &["a.png", "b.png"], false);
    let creds = r.dir.join("credentials");
    let ids = photos(&r.h);
    on_a_second_computer(&mut r, None);
    the_window_says_there_are_no_keys(&mut r, ids[0]);
    the_form_is_set_for_the_connection(&mut r, ids[0]);

    // the bucket refuses the key: said under the secret, and nothing is saved
    let refusal = refused_by_the_service("SignatureDoesNotMatch", "The request signature we calculated does not match the signature you provided.");
    *r.fake.list_error.lock().unwrap() = Some(refusal);
    let h = &mut r.h;
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    h.step();
    assert!(has(h, "text:bucketSecretError"), "{:?}", h.app.ui.bucket.connect.error);
    assert!(!creds.exists(), "a refused key is not saved");
    let shown = dumps(h);
    assert!(!shown.contains(TYPED_SECRET) && shown.contains("refused the credentials"), "the refusal shows, the secret doesn't");
    assert_eq!(state(&r, ids[0]), BucketState::NoKeys);
    the_keys_are_saved_and_the_photo_loads(&mut r, ids[0]);
}

/// Buckets, the photo's cell, Info and the loupe say this computer has no keys for the bucket, with Add Keys…, and
/// nothing is asked of the bucket.
fn the_window_says_there_are_no_keys(r: &mut Rig, id: PhotoId) {
    let ids = [id];
    // Buckets: the state under the connection, and the way on; nothing listed, nothing asked
    assert!(has(&r.h, "source:bucketKeys:main"), "Add Keys… under the connection");
    assert!(!has(&r.h, "source:bucketRetry:main:"), "not Try Again: the bucket was never asked");
    assert!(r.h.painted_text().iter().any(|t| t.starts_with("No keys on this computer")), "{:?}", r.h.painted_text());
    assert!(r.fake.calls().is_empty(), "no request without keys: {:?}", r.fake.calls());
    assert_eq!(run(&mut r.h, "bucket.references", json!({}))["references"][0]["keys"], "noFile");
    let status = run(&mut r.h, "bucket.status", json!({"ids": [ids[0].0]}));
    assert_eq!(status["photos"][0]["state"], "noKeys", "{status}");

    // the photo: its state, said to a screen reader, and in Info with the button
    assert_eq!(state(r, ids[0]), BucketState::NoKeys);
    let p = r.h.app.session.catalog.photo(ids[0]).unwrap().clone();
    assert!(crate::panels::grid::cell_description(&r.h.app, &p).contains("no keys for the bucket on this computer"));
    run(&mut r.h, "library.select", json!({"ids": [ids[0].0]}));
    run(&mut r.h, "panel.info", json!({}));
    assert!(r.h.settle(T));
    r.h.step();
    assert!(has(&r.h, "text:infoBucketState") && has(&r.h, "button:infoBucketAddKeys"), "Info says it, with Add Keys…");
    assert!(!has(&r.h, "button:infoBucketDownload"), "nothing to download with");
    let said = r.h.painted_text().join("\n");
    assert!(said.contains("This computer has no keys for the bucket “main”"), "{said}");
    assert!(!said.contains("os error") && !said.contains("credentials:"), "no raw error: {said}");

    // the loupe: the same, on the photo
    r.h.app.ui.view = crate::state::ViewMode::Detail;
    let told = r.h.step_until(T, |h| {
        h.app.renderer.failure_of(Slot::Main, ids[0]) == Some(lightcraft_engine::bucket::BUCKET_NO_KEYS) && has(h, "loupe:bucket")
    });
    assert!(told, "{:?}", r.h.app.renderer.failure_of(Slot::Main, ids[0]));
    assert!(r.h.painted_text().iter().any(|t| t.contains("Add Keys…")), "{:?}", r.h.painted_text());
    assert!(r.fake.calls().is_empty(), "still nothing asked: {:?}", r.fake.calls());
}

/// Add Keys… on the photo opens the form for its connection: the service and bucket are the connection's, the region
/// it records is filled in, and the keys are typed.
fn the_form_is_set_for_the_connection(r: &mut Rig, _id: PhotoId) {
    // Add Keys…: the form for this connection, its service and bucket not asked for
    click(&mut r.h, "loupe:bucket");
    let h = &mut r.h;
    assert!(matches!(h.app.ui.dialog, Some(crate::state::Dialog::ConnectBucket { .. })), "the form opens");
    assert_eq!(crate::dialogs::connect_bucket::adding_keys(&h.app).map(|b| b.id.as_str()), Some("main"));
    for field in ["field:bucketKeyId", "field:bucketSecret", "field:bucketRegion", "text:bucketFact:bucket", "text:bucketKeysFor"] {
        assert!(has(h, field), "{field}");
    }
    for field in ["field:bucketBucket", "combo:bucketProvider", "field:bucketName", "field:bucketPrefix", "button:bucketSavedProfile"] {
        assert!(!has(h, field), "{field} is the connection's, not asked for");
    }
    assert!(!has(h, "check:bucketAddressMine") && !has(h, "text:bucketKeysAddress"), "Amazon's own address: nothing to confirm");
    let form = h.app.ui.bucket.connect.typed.as_ref().unwrap();
    assert_eq!((form.bucket.as_str(), form.region.as_str()), ("photos-1", "us-east-1"), "filled from the connection");
    assert!(h.painted_text().iter().any(|t| t.contains("s3://photos-1/")), "the bucket, read only: {:?}", h.painted_text());

    type_into(h, "field:bucketKeyId", TYPED_KEY);
    type_into(h, "field:bucketSecret", TYPED_SECRET);
    assert!(!dumps(h).contains(TYPED_SECRET), "the secret is in nothing the window shows or reports of itself");
}

/// The bucket answers: the keys are saved as the profile the connection reads with, the photo loads with no restart,
/// and the keys are nowhere but the credentials file.
fn the_keys_are_saved_and_the_photo_loads(r: &mut Rig, id: PhotoId) {
    let ids = [id];
    let creds = r.dir.join("credentials");
    *r.fake.list_error.lock().unwrap() = None;
    let h = &mut r.h;
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    assert!(h.app.ui.dialog.is_none(), "closed on success: {:?}", h.app.ui.bucket.connect.error);
    assert!(h.app.ui.bucket.connect.typed.is_none(), "what was typed is gone with the dialog");
    let saved = std::fs::read_to_string(&creds).unwrap();
    assert!(saved.contains("[test]") && saved.contains(&format!("key_id = {TYPED_KEY}\nsecret = {TYPED_SECRET}\n")), "saved as [test]");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(std::fs::metadata(&creds).unwrap().permissions().mode() & 0o777, 0o600, "the file is its owner's alone");
    }
    assert_eq!(run(h, "bucket.references", json!({}))["references"][0]["keys"], "present");
    let loaded = h.step_until(T, |h| h.app.renderer.failure_of(Slot::Main, ids[0]).is_none() && !h.busy());
    assert!(loaded, "the photo loads without a restart: {:?}", r.h.app.renderer.failure_of(Slot::Main, ids[0]));
    assert_ne!(state(r, ids[0]), BucketState::NoKeys);
    r.h.app.ui.view = crate::state::ViewMode::PhotoGrid;
    assert!(r.h.settle(T));
    r.h.step();
    assert!(!has(&r.h, "source:bucketKeys:main"), "Add Keys… is gone");
    assert!(!r.h.painted_text().iter().any(|t| t.starts_with("No keys on this computer")));

    // there is nothing to add now: the form isn't offered over a profile that is there
    let again = r.h.request("engine.execute", json!({"command": "dialog.connectBucket", "params": {"reference": "main"}}), T);
    assert_eq!(again["ok"], false, "{again}");
    assert!(again.to_string().contains("already has a profile") && r.h.app.ui.dialog.is_none(), "{again}");
    // the keys are nowhere else: not the library, its catalog or prefs, the cache, nor what the window reports
    let mut elsewhere = dumps(&mut r.h);
    files_text(&r.dir, &creds, &mut elsewhere);
    assert!(!elsewhere.contains(TYPED_SECRET) && !elsewhere.contains(TYPED_KEY), "the keys are in the credentials file only");
}

/// A credentials file without the connection's profile is the same state; keys for another address than the
/// connection records are refused before anything is asked of a bucket or saved; and a profile put in the file by hand
/// is found without a restart.
#[test]
fn keys_must_reach_the_connections_bucket_and_a_file_edited_by_hand_is_noticed() {
    let mut r = rig("no-keys-r2", &["a.png"], &[], false);
    let creds = r.dir.join("credentials");
    let endpoint = format!("https://{ACCOUNT}.r2.cloudflarestorage.com");
    // (a second connection, to a Cloudflare R2 bucket: the library records its address)
    r.h.app.session.bucket_refs.push(BucketRef {
        id: "films".into(),
        provider: "r2".into(),
        endpoint: Some(endpoint.clone()),
        region: Some("auto".into()),
        bucket: "films-1".into(),
        read_profile: "r2-read".into(),
        ..Default::default()
    });
    r.h.app.session.reload_buckets();
    let before = "# mine\n[test]\nprovider = s3\nregion = us-east-1\nbucket = photos-1\nkey_id = TEST-NOT-A-KEY\nsecret = test-not-a-secret\n";
    on_a_second_computer(&mut r, Some(before));
    assert!(has(&r.h, "source:bucketKeys:films"), "the connection without its profile");
    assert!(!has(&r.h, "source:bucketKeys:main"), "the other has its keys");
    let listed = run(&mut r.h, "bucket.references", json!({}));
    let keys = |id: &str| listed["references"].as_array().unwrap().iter().find(|v| v["id"] == id).map(|v| v["keys"].clone());
    assert_eq!((keys("films"), keys("main")), (Some(json!("noSection")), Some(json!("present"))), "{listed}");

    click(&mut r.h, "source:bucketKeys:films");
    let h = &mut r.h;
    assert_eq!(crate::dialogs::connect_bucket::adding_keys(&h.app).map(|b| b.id.as_str()), Some("films"));
    assert!(has(h, "field:bucketAccount") && !has(h, "field:bucketBucket") && !has(h, "check:bucketUploadSame"));
    assert!(!has(h, "check:bucketAddressMine"), "Cloudflare's own address needs no such word");
    assert_eq!(h.app.ui.bucket.connect.typed.as_ref().unwrap().account, endpoint, "the address the library records");
    // (the address is the library's word: said in full, as something to check, before any key is typed)
    assert!(has(h, "text:bucketKeysAddress"));
    assert!(h.painted_text().join(" ").contains("check that it is yours"), "{:?}", h.painted_text());
    type_into(h, "field:bucketKeyId", TYPED_KEY);
    type_into(h, "field:bucketSecret", TYPED_SECRET);

    // another account: not the connection's bucket, so nothing is asked and nothing saved
    h.app.ui.bucket.connect.typed.as_mut().unwrap().account = "f".repeat(32);
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    h.step();
    assert!(has(h, "text:bucketReadError"), "{:?}", h.app.ui.bucket.connect.error);
    assert!(h.painted_text().iter().any(|t| t.contains("isn't where the connection's bucket is")), "{:?}", h.painted_text());
    // (the other connection lists its own folder meanwhile: what counts is that nothing was asked with what was typed)
    assert!(r.fake.typed.lock().unwrap().is_empty(), "refused before any request");
    assert_eq!(std::fs::read_to_string(&creds).unwrap(), before);
    assert!(!dumps(&mut r.h).contains(TYPED_SECRET));

    // the connection's own address: checked, then saved under its profile's name beside the rest of the file
    let h = &mut r.h;
    h.app.ui.bucket.connect.typed.as_mut().unwrap().account = endpoint.clone();
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    assert!(h.app.ui.dialog.is_none(), "{:?}", h.app.ui.bucket.connect.error);
    let after = std::fs::read_to_string(&creds).unwrap();
    assert!(after.starts_with(before) && after.contains("[r2-read]"), "the file as it was, then the section");
    assert_eq!(run(h, "bucket.profile", json!({"name": "r2-read"}))["endpoint"], endpoint);
    assert_eq!(r.fake.typed.lock().unwrap().len(), 1, "checked once, with what was typed");
    h.step();
    assert!(!has(h, "source:bucketKeys:films"));

    // the file loses the profile again, then gets it back by hand: noticed, with no restart and no dialog
    on_a_second_computer(&mut r, Some(before));
    assert!(has(&r.h, "source:bucketKeys:films"));
    std::fs::write(&creds, &after).unwrap();
    r.h.app.ui.bucket.keys_looked = None;
    assert!(r.h.step_until(T, |h| !has(h, "source:bucketKeys:films")), "the keys are found in the file");
    assert!(r.store.without_keys("films").is_none());
}

/// Add Keys… for a connection to another server (an address that is no known service's own, and the library's word):
/// Connect is off and nothing is sent to the address, saved or approved until the person ticks that it is their
/// server; editing the address unticks it, and an address that is no longer the connection's is refused before any
/// request. Connections to S3, R2 and B2 have no such box (the other tests).
#[test]
fn another_servers_address_must_be_confirmed_before_anything_is_sent_to_it() {
    let mut r = rig("no-keys-other", &["a.png"], &[], false);
    let creds = r.dir.join("credentials");
    let address = "https://storage.example.com";
    r.h.app.session.bucket_refs = vec![BucketRef {
        id: "vault".into(),
        provider: "other".into(),
        endpoint: Some(address.into()),
        region: Some("us-east-1".into()),
        bucket: "vault-1".into(),
        read_profile: "vault-read".into(),
        ..Default::default()
    }];
    r.h.app.session.bucket_unapproved = vec!["vault".into()];
    r.h.app.session.reload_buckets();
    on_a_second_computer(&mut r, None);
    click(&mut r.h, "source:bucketApprove:vault");
    let h = &mut r.h;
    assert_eq!(crate::dialogs::connect_bucket::adding_keys(&h.app).map(|b| b.id.as_str()), Some("vault"));
    assert!(has(h, "check:bucketAddressMine") && has(h, "text:bucketKeysAddress"), "the box, and the caution");
    assert!(h.painted_text().iter().any(|t| t.contains("This address is my server: storage.example.com")), "{:?}", h.painted_text());
    type_into(h, "field:bucketKeyId", TYPED_KEY);
    type_into(h, "field:bucketSecret", TYPED_SECRET);

    // unticked: Connect is off, and pressed anyway (automation) it is refused; nothing sent, saved or approved
    let nothing_happened = |r: &Rig, what: &str| {
        assert!(r.fake.calls().is_empty() && r.fake.typed.lock().unwrap().is_empty(), "{what}: no request: {:?}", r.fake.calls());
        assert!(!creds.exists(), "{what}: nothing saved");
        assert_eq!(r.h.app.session.bucket_unapproved, ["vault"], "{what}: not approved");
    };
    let dlg = h.app.ui.dialog.clone().unwrap();
    assert!(!crate::dialogs::connect_bucket::can_confirm(&h.app, &dlg), "Connect is off until the box is ticked");
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    h.step();
    assert!(matches!(h.app.ui.dialog, Some(crate::state::Dialog::ConnectBucket { .. })), "still open");
    nothing_happened(&r, "unticked");

    // ticked, then the address edited: unticked again, and still nothing sent
    click(&mut r.h, "check:bucketAddressMine");
    let h = &mut r.h;
    let dlg = h.app.ui.dialog.clone().unwrap();
    assert!(h.app.ui.bucket.connect.typed.as_ref().unwrap().address_confirmed());
    assert!(crate::dialogs::connect_bucket::can_confirm(&h.app, &dlg), "Connect is on once it is ticked");
    type_into(h, "field:bucketEndpoint", "x");
    let form = h.app.ui.bucket.connect.typed.as_ref().unwrap();
    assert_ne!(form.endpoint, address, "(the address was edited)");
    assert!(!form.address_confirmed() && !crate::dialogs::connect_bucket::can_confirm(&h.app, &dlg), "an edit unticks it");
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    nothing_happened(&r, "edited");

    // the edited address ticked as theirs: it isn't the connection's, so it is refused before any request
    click(&mut r.h, "check:bucketAddressMine");
    let h = &mut r.h;
    assert!(h.app.ui.bucket.connect.typed.as_ref().unwrap().address_confirmed());
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    h.step();
    assert!(h.painted_text().iter().any(|t| t.contains("isn't where the connection's bucket is")), "{:?}", h.painted_text());
    nothing_happened(&r, "another address");

    // the connection's address again, ticked: checked once, saved, and approved for that address
    r.h.app.ui.bucket.connect.typed.as_mut().unwrap().endpoint = address.into();
    r.h.step();
    assert!(!r.h.app.ui.bucket.connect.typed.as_ref().unwrap().address_confirmed(), "the tick was for the other address");
    click(&mut r.h, "check:bucketAddressMine");
    let h = &mut r.h;
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    assert!(h.app.ui.dialog.is_none(), "{:?}", h.app.ui.bucket.connect.error);
    let typed_at = r.fake.typed.lock().unwrap().clone();
    assert_eq!(typed_at.len(), 1, "one check, of the confirmed address: {typed_at:?}");
    assert_eq!((typed_at[0].0.as_str(), typed_at[0].1.as_str()), ("other", address));
    assert!(r.h.app.session.bucket_unapproved.is_empty(), "approved");
    assert_eq!(run(&mut r.h, "bucket.profile", json!({"name": "vault-read"}))["endpoint"], address, "saved for the confirmed address");
}

/// A connection a copied library brought, on a computer with neither its approval nor its keys: Connect on This
/// Computer… opens the form for its keys, nothing is asked of the bucket before they are typed and checked, and
/// typing them there is this computer's approval of it.
#[test]
fn an_unapproved_connection_without_keys_takes_them_and_is_approved_by_the_person() {
    let mut r = rig("no-keys-approve", &["a.png"], &[], false);
    let creds = r.dir.join("credentials");
    r.h.app.session.bucket_unapproved = vec!["main".into()];
    r.h.app.session.reload_buckets();
    on_a_second_computer(&mut r, None);
    assert!(has(&r.h, "source:bucketApprove:main"), "Connect on This Computer…");
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());

    click(&mut r.h, "source:bucketApprove:main");
    let h = &mut r.h;
    assert_eq!(h.app.session.bucket_unapproved, ["main"], "not approved by the click: there are no keys to check it against");
    assert_eq!(crate::dialogs::connect_bucket::adding_keys(&h.app).map(|b| b.id.as_str()), Some("main"), "the form for its keys");
    type_into(h, "field:bucketKeyId", TYPED_KEY);
    type_into(h, "field:bucketSecret", TYPED_SECRET);
    assert!(r.fake.calls().is_empty() && r.fake.typed.lock().unwrap().is_empty(), "nothing asked while they are typed");
    assert!(!creds.exists());

    let h = &mut r.h;
    h.request("ui.dialog.confirm", json!({}), T);
    assert!(h.settle(T));
    assert!(h.app.ui.dialog.is_none(), "{:?}", h.app.ui.bucket.connect.error);
    assert!(h.app.session.bucket_unapproved.is_empty(), "approved by the person who typed its keys");
    assert!(creds.exists());
    h.step();
    assert!(!has(h, "source:bucketApprove:main") && !has(h, "source:bucketKeys:main"));
    assert!(has(h, "source:bucketAdd:main:") || !r.fake.calls().is_empty(), "listed once it has its keys: {:?}", r.fake.calls());
}

#[test]
fn a_photo_in_a_bucket_has_its_badge_its_info_and_no_file_features() {
    let mut r = rig("badges", &["a.png", "b.png"], &["a.png", "b.png"], false);
    let ids = photos(&r.h);
    assert_eq!(ids.len(), 2);
    for id in &ids {
        assert_eq!(state(&r, *id), BucketState::Remote);
        assert!(has(&r.h, &format!("badge:bucket:{}", id.0)), "a remote photo's badge");
    }
    let p = r.h.app.session.catalog.photo(ids[0]).unwrap().clone();
    assert!(crate::panels::grid::cell_description(&r.h.app, &p).contains("original in the bucket"), "said to a screen reader");

    // what needs a file on this computer is off, with the reason
    run(&mut r.h, "library.select", json!({"ids": [ids[0].0]}));
    for id in ["dialog.rename", "app.showInFinder", "app.showInFolders", "photo.locate"] {
        assert!(!crate::menus::ui_enabled(&r.h.app, id), "{id} is off");
    }
    let entries = crate::menus::menu_entries(&r.h.app);
    assert!(entries.iter().filter(|e| e.id == "photo.moveToFolder").all(|e| !e.enabled), "Move to Folder is off in the menu bar");
    assert!(crate::bucket::refused_for_selection(&r.h.app, "dialog.rename").is_some_and(|why| why.contains("bucket")), "the reason names the bucket");

    // Info ▸ Download Original: the original comes down, the badge goes (shown only when every badge is)
    run(&mut r.h, "panel.info", json!({}));
    assert!(r.h.settle(T));
    assert!(has(&r.h, "text:infoBucketState"), "the state line");
    click(&mut r.h, "button:infoBucketDownload");
    assert!(r.h.settle(T), "the download ends");
    assert_eq!(state(&r, ids[0]), BucketState::Local);
    r.h.step();
    assert!(!has(&r.h, &format!("badge:bucket:{}", ids[0].0)), "a downloaded original has no badge by default");
    assert!(has(&r.h, &format!("badge:bucket:{}", ids[1].0)), "the other is still only in the bucket");
    assert!(has(&r.h, "button:infoBucketEvict"), "and can be removed");
}

#[test]
fn the_loupe_shows_the_download_and_offers_it_again_once_cancelled() {
    let mut r = rig("loupe", &["a.png"], &["a.png"], false);
    let id = photos(&r.h)[0];
    // (no picture of it kept either: the previews made while it was here go; its grid cell downloads nothing
    // meanwhile, so the original is still only in the bucket when the loupe opens)
    r.store.set_max_unprompted_download(0, 0);
    run(&mut r.h, "library.clearPreviews", json!({}));
    assert!(r.h.settle(T));
    // (and none later: only the loupe's loads download it here, as agreed to)
    let _agreed = r.store.allow_downloads(&[lightcraft_engine::bucket::Location::new("main", "a.png").to_path()]);
    r.fake.hold_downloads.store(true, Ordering::Relaxed);
    run(&mut r.h, "library.select", json!({"ids": [id.0]}));
    r.h.app.ui.view = crate::state::ViewMode::Detail;
    // opening the photo downloads its original, with its row on the activity stack and the pill over the photo
    let downloading = r.h.step_until(T, |h| has(h, "loupe:bucket") && h.app.session.activity.list().iter().any(|t| t.kind == "bucketDownload"));
    assert!(
        downloading,
        "the download shows in the loupe and on the activity stack: {:?} {:?} {:?} {:?}",
        has(&r.h, "loupe:bucket"),
        r.h.app.session.activity.list().iter().map(|t| t.kind).collect::<Vec<_>>(),
        r.h.app.renderer.failure_of(Slot::Main, id),
        r.fake.calls()
    );
    assert!(matches!(state(&r, id), BucketState::Downloading { .. }));
    // (each load that waits for the original has its row: all of them are stopped, as ✕ on each would)
    for row in r.h.app.session.activity.list().into_iter().filter(|t| t.kind == "bucketDownload") {
        run(&mut r.h, "activity.cancel", json!({"id": row.id}));
    }
    let cancelled = r.h.step_until(T, |h| h.app.renderer.failure_of(Slot::Main, id) == Some(BUCKET_CANCELLED) && has(h, "loupe:bucket"));
    assert!(
        cancelled,
        "the cancel is said, with the way on: {:?} rows {:?} pill {} calls {:?}",
        r.h.app.renderer.failure_of(Slot::Main, id),
        r.h.app.session.activity.list().iter().map(|t| t.kind).collect::<Vec<_>>(),
        has(&r.h, "loupe:bucket"),
        r.fake.calls()
    );
    r.fake.hold_downloads.store(false, Ordering::Relaxed);

    // the pill's Download Original: downloaded this time, and the photo renders
    click(&mut r.h, "loupe:bucket");
    assert!(r.h.step_until(T, |h| h.app.renderer.failure_of(Slot::Main, id).is_none() && !h.busy()), "rendered");
    assert_eq!(state(&r, id), BucketState::Local);
}

#[test]
fn the_filter_tells_photos_in_a_bucket_from_the_others() {
    let mut r = rig("filter", &["a.png"], &["a.png"], false);
    // a photo on this computer's disk beside it (the filter reads the location only: the file needn't exist)
    let local = r.h.app.session.catalog.alloc_photo_id();
    let photo = lightcraft_catalog::Photo::new(
        local,
        lightcraft_catalog::Source::File { path: r.dir.join("here.png").to_string_lossy().into_owned() },
        "here.png",
        "PNG",
        48,
        32,
        "2026-01-01T10:00:00",
    );
    r.h.app.session.catalog.apply(lightcraft_catalog::Op::AddPhoto { photo: Box::new(photo) }).unwrap();
    let h = &mut r.h;
    run(h, "library.filter", json!({"inBucket": true}));
    assert_eq!(h.app.session.visible_cloned().len(), 1);
    assert!(!h.app.session.visible_cloned().contains(&local));
    run(h, "library.filter", json!({"inBucket": false}));
    assert_eq!(h.app.session.visible_cloned(), vec![local]);
    run(h, "library.filter", json!({"inBucket": null}));
    assert_eq!(h.app.session.visible_cloned().len(), 2);
}

/// Requests to a bucket never hold the window (review finding 3): from the control channel `bucket.fetch`,
/// `bucket.add` and `bucket.uploads {wait}` answer once their work is done on a worker while frames keep running;
/// and All Metadata of a photo whose original is only in the bucket downloads it off the UI thread first.
#[test]
fn requests_to_a_bucket_never_hold_the_window() {
    let mut r = rig("no-ui-wait", &["a.png", "b.png", "c.png"], &["a.png"], false);
    let ids = photos(&r.h);
    // a download held by the bucket: the request is answered later, and frames run meanwhile
    r.fake.hold_downloads.store(true, Ordering::Relaxed);
    let rx = r.h.send("engine.execute", json!({"command": "bucket.fetch", "params": {"ids": [ids[0].0]}})).unwrap();
    let t0 = std::time::Instant::now();
    let mut frames = 0;
    while frames < 30 && t0.elapsed() < T {
        r.h.step();
        frames += 1;
        assert!(rx.try_recv().is_err(), "not answered while the bucket holds it");
    }
    assert_eq!(frames, 30, "the window kept running frames");
    r.fake.hold_downloads.store(false, Ordering::Relaxed);
    let t0 = std::time::Instant::now();
    let answer = loop {
        r.h.step();
        if let Ok(v) = rx.try_recv() {
            break v;
        }
        assert!(t0.elapsed() < T, "answered once the download ends");
    };
    assert_eq!(answer["result"]["fetched"].as_array().map(Vec::len), Some(1), "{answer}");

    // bucket.add lists and reads off the UI thread, and answers as the engine does
    let added = r.h.request("engine.execute", json!({"command": "bucket.add", "params": {"ref": "main", "keys": ["b.png"]}}), T);
    assert_eq!(added["result"]["imported"].as_array().map(Vec::len), Some(1), "{added}");
    let waited = r.h.request("engine.execute", json!({"command": "bucket.uploads", "params": {"wait": true, "timeoutS": 5}}), T);
    assert_eq!(waited["result"]["finished"], true, "{waited}");

    // All Metadata of a photo only in the bucket: downloaded on a worker, then the dialog
    // (once the Smart Previews of what was downloaded are built: the originals are held until then)
    assert!(arrivals_done(&mut r.h));
    crate::bucket::originals_changed(&mut r.h.app);
    run(&mut r.h, "bucket.evict", json!({}));
    run(&mut r.h, "library.select", json!({"ids": [ids[0].0]}));
    r.fake.clear_calls();
    r.fake.hold_downloads.store(true, Ordering::Relaxed);
    let opened = run(&mut r.h, "dialog.allMetadata", json!({}));
    assert_eq!(opened["downloading"], true, "{opened}");
    assert!(r.h.app.ui.dialog.is_none(), "no dialog until the original is here");
    r.fake.hold_downloads.store(false, Ordering::Relaxed);
    assert!(r.h.step_until(T, |h| matches!(h.app.ui.dialog, Some(crate::state::Dialog::AllMetadata { .. }))), "the dialog opens once it is here");
    r.h.app.ui.dialog = None;

    // (Connect's single listing is the engine's: `bucket.connect` after a check takes it, see the engine's tests)
}

/// The grid's thumbnail of a photo only in its bucket, with nothing kept and no ranged route (a PNG's pixels),
/// downloads its original once, in the background, when it is no larger than this computer downloads without asking,
/// and shows; a larger one keeps the in-the-bucket failure and nothing is downloaded.
#[test]
fn a_grid_thumbnail_downloads_an_original_within_the_limit() {
    let mut r = rig("thumb-whole", &["a.png"], &["a.png"], false);
    let id = photos(&r.h)[0];
    let size = r.fake.meta_size("a.png");
    r.store.set_max_unprompted_download(size - 1, u64::MAX);
    run(&mut r.h, "library.clearPreviews", json!({}));
    assert!(r.h.settle(T));
    r.h.app.renderer.retry_bucket(None);
    assert!(r.h.settle(T));
    assert_eq!(r.h.app.renderer.thumb_failure(id), Some(lightcraft_engine::bucket::BUCKET_REMOTE), "larger than the limit: none");
    assert_eq!(r.fake.whole_downloads(), 1, "only the add's: {:?}", r.fake.calls());
    assert!(r.h.app.ui.dialog.is_none(), "a cell never asks");

    r.store.set_max_unprompted_download(size, 0);
    r.h.app.renderer.retry_bucket(None);
    assert!(r.h.step_until(T, |h| h.app.renderer.thumb(id).is_some() && h.app.renderer.thumb_failure(id).is_none() && !h.busy()), "shown");
    assert_eq!(r.fake.whole_downloads(), 2, "downloaded once for it: {:?}", r.fake.calls());
    assert_eq!(state(&r, id), BucketState::Local, "into the cache of originals");
}

fn asks(h: &Headless) -> Option<(usize, u64, crate::state::DownloadsThen)> {
    match &h.app.ui.dialog {
        Some(crate::state::Dialog::ConfirmDownloads { files, bytes, then, .. }) => Some((*files, *bytes, then.clone())),
        _ => None,
    }
}

fn confirm(h: &mut Headless) {
    let ok = h.request("ui.dialog.confirm", json!({}), T);
    assert_eq!(ok["ok"], true, "{ok}");
}

/// Add N Photos in the Buckets section asks before it downloads more whole originals than this computer does without
/// asking: nothing is downloaded or added until Download, which adds them.
#[test]
fn adding_a_folder_asks_before_downloading_past_the_limit() {
    let mut r = rig("add-asks", &["shoots/a.png", "shoots/b.png"], &[], false);
    let (a, b) = (r.fake.meta_size("shoots/a.png"), r.fake.meta_size("shoots/b.png"));
    r.store.set_max_unprompted_download(u64::MAX, a.max(b));
    click(&mut r.h, "bucketToggle:main:shoots/");
    assert!(r.h.settle(T));
    click(&mut r.h, "source:bucketAdd:main:shoots/");
    assert!(r.h.step_until(T, |h| asks(h).is_some()), "the question opens");
    let (files, bytes, then) = asks(&r.h).unwrap();
    assert_eq!((files, bytes), (2, a + b));
    assert!(matches!(then, crate::state::DownloadsThen::Add { .. }), "{then:?}");
    assert_eq!((photos(&r.h).len(), r.fake.whole_downloads()), (0, 0), "nothing added or downloaded: {:?}", r.fake.calls());
    r.h.step();
    let painted = r.h.painted_text();
    assert!(painted.iter().any(|t| t.contains("2 originals need to be downloaded in full")), "{painted:?}");
    assert!(painted.iter().any(|t| t.contains("before an action downloads more than")), "the limit it is past is named: {painted:?}");
    assert!(has(&r.h, "button:dialogOk") && has(&r.h, "button:dialogCancel"));

    confirm(&mut r.h);
    assert!(r.h.step_until(T, |h| photos(h).len() == 2 && !h.busy()), "Download adds them");
    assert!(r.h.app.ui.dialog.is_none());
    assert_eq!(r.fake.whole_downloads(), 2, "{:?}", r.fake.calls());
}

/// A command the window runs that would download past the limit opens the question and runs again with the
/// agreement on Download; the same command from the control channel is answered with the refusal and no dialog.
/// Download Original for several photos asks the same way.
#[test]
fn the_window_asks_before_downloads_past_the_limit() {
    let mut r = rig("asks", &["a.png", "b.png"], &["a.png", "b.png"], false);
    let ids: Vec<u64> = photos(&r.h).iter().map(|p| p.0).collect();
    let (a, b) = (r.fake.meta_size("a.png"), r.fake.meta_size("b.png"));
    r.store.set_max_unprompted_download(u64::MAX, a.max(b));
    let before = r.fake.whole_downloads();

    // from the control channel: the refusal, with the sentinel, and nothing opened
    let refused = r.h.request("engine.execute", json!({"command": "library.smartPreviews", "params": {"ids": ids}}), T);
    assert_eq!(refused["ok"], false, "{refused}");
    let need =
        lightcraft_engine::bucket::ConfirmNeed { files: 2, bytes: a + b, unknown: 0, limit: lightcraft_engine::bucket::DownloadLimit::PerFolder };
    assert_eq!(
        lightcraft_engine::bucket::confirm_of_command("library.smartPreviews", refused["error"].as_str().unwrap_or_default()),
        Some(need),
        "{refused}"
    );
    assert!(r.h.app.ui.dialog.is_none());

    // from the window: the question; Cancel leaves everything as it was
    assert!(r.h.app.run("library.smartPreviews", json!({"ids": ids, "background": true})).is_err());
    let (files, bytes, _) = asks(&r.h).expect("the question");
    assert_eq!((files, bytes), (2, a + b));
    let cancelled = r.h.request("ui.dialog.cancel", json!({}), T);
    assert_eq!(cancelled["ok"], true, "{cancelled}");
    assert!(r.h.settle(T));
    assert_eq!(r.fake.whole_downloads(), before, "{:?}", r.fake.calls());

    // Download Original for both: asked, then downloaded
    let photos_ = photos(&r.h);
    let ctx = r.h.view.ctx.clone();
    crate::bucket::download(&mut r.h.app, &ctx, &photos_);
    assert!(matches!(asks(&r.h), Some((2, _, crate::state::DownloadsThen::Download { .. }))), "{:?}", r.h.app.ui.dialog);
    assert_eq!(r.fake.whole_downloads(), before);
    confirm(&mut r.h);
    assert!(r.h.step_until(T, |h| !h.busy() && h.app.ui.bucket.fetching.is_empty()), "downloaded");
    assert!(photos_.iter().all(|id| state(&r, *id) == BucketState::Local));

    // the build, agreed to in the question, runs (of photos without the Smart Previews the downloads left)
    assert!(arrivals_done(&mut r.h));
    run(&mut r.h, "library.smartPreviews", json!({"ids": ids, "discard": true}));
    run(&mut r.h, "bucket.evict", json!({}));
    crate::bucket::originals_changed(&mut r.h.app);
    assert!(r.h.app.run("library.smartPreviews", json!({"ids": ids, "background": true})).is_err());
    assert!(asks(&r.h).is_some());
    confirm(&mut r.h);
    assert!(r.h.step_until(T, |h| !h.busy() && h.app.session.preview_build.as_ref().is_none_or(|b| !b.running())), "the build ends");
    let have = run(&mut r.h, "photo.smartPreview", json!({"id": ids[0]}));
    assert_eq!(have["smartPreview"], true, "{have}");
}

/// An error that only holds the text of a refusal, with numbers of its own (here in an object's key and in a
/// reference's name, which a bucket or a file can make anything), is an ordinary error to the window: no question
/// is asked, and nothing is run again with `allowDownloads`.
#[test]
fn text_that_holds_a_refusal_asks_nothing() {
    let need = lightcraft_engine::bucket::ConfirmNeed { files: 9, bytes: 5, unknown: 0, limit: lightcraft_engine::bucket::DownloadLimit::PerFile };
    let spoof = need.text();
    let key = format!("{spoof}.png");
    let mut r = rig("spoof", &[key.as_str()], &[key.as_str()], false);
    let id = photos(&r.h)[0];
    r.fake.remove(&key);
    let (before, downloads) = (r.fake.calls().len(), r.fake.whole_downloads());

    for (command, params) in [
        ("bucket.list", json!({"ref": spoof})),
        ("bucket.add", json!({"ref": spoof, "keys": [key]})),
        ("photo.allMetadata", json!({"id": id.0})),
        ("library.smartPreviews", json!({"ids": [id.0]})),
    ] {
        let _ = r.h.app.run(command, params);
        assert!(r.h.settle(T));
        assert!(r.h.app.ui.dialog.is_none(), "{command}: {:?}", r.h.app.ui.dialog);
    }
    assert!(r.h.step_until(T, |h| !h.busy()));
    assert!(r.h.app.ui.dialog.is_none(), "{:?}", r.h.app.ui.dialog);
    // (the object is gone: whatever was tried for it, within the limits, got nothing, and nothing was agreed to)
    assert!(
        r.fake.whole_downloads() >= downloads && !r.store.is_local(&lightcraft_engine::bucket::Location::new("main", &key).to_path()),
        "{:?}",
        &r.fake.calls()[before..]
    );
    // the text alone, and after its command's name, is one; anything around it is not
    let other = |message: String| crate::CommandError { message, kind: lightcraft_engine::ErrorKind::Other };
    assert_eq!(crate::bucket::confirm_need("app.export", &other(format!("app.export: {spoof}"))), Some(need));
    for text in [format!("app.export: no object {spoof}"), format!("bucket.list: {spoof}"), format!("app.export: {spoof} (x)")] {
        assert_eq!(crate::bucket::confirm_need("app.export", &other(text.clone())), None, "{text}");
    }
    let bad = crate::CommandError { message: format!("app.export: {spoof}"), kind: lightcraft_engine::ErrorKind::BadParams };
    assert_eq!(crate::bucket::confirm_need("app.export", &bad), None, "another kind of error is never a refusal");
}

/// Opening a photo in the loupe with the limits as this computer has them by default (nothing set, nothing agreed
/// to beforehand): a small original downloads by itself, nobody is asked, and the photo renders; one larger than the
/// default per-file limit isn't downloaded, and its Download Original asks first, naming that limit.
#[test]
fn the_loupe_downloads_a_small_original_and_asks_for_a_large_one_by_default() {
    let mut r = rig("loupe-default", &["a.png", "b.png"], &["a.png", "b.png"], false);
    let (per_file, per_folder) = r.store.max_unprompted_download();
    let default = lightcraft_engine::bucket::MAX_UNPROMPTED_DOWNLOAD_PER_FILE;
    assert_eq!(per_file, default, "the default limits: {per_file} {per_folder}");
    let at = |key: &str| lightcraft_engine::bucket::Location::new("main", key).to_path();
    let by_key = |r: &Rig, key: &str| {
        let path = at(key);
        photos(&r.h)
            .into_iter()
            .find(|id| r.h.app.session.catalog.photo(*id).is_some_and(|p| crate::bucket::path_of(p) == Some(path.as_str())))
            .unwrap()
    };
    let (small, large) = (by_key(&r, "a.png"), by_key(&r, "b.png"));
    // (b.png is said to be larger than the limit: a listing tells this computer so, as browsing its folder does)
    r.fake.claim_size("b.png", default + 1);
    let listed = r.h.request("engine.execute", json!({"command": "bucket.list", "params": {"ref": "main"}}), T);
    assert_eq!(listed["ok"], true, "{listed}");
    assert!(matches!(state(&r, small), BucketState::Remote) && matches!(state(&r, large), BucketState::Remote));

    // the small one, open in the loupe with no picture of it kept: downloaded, no question
    let before = r.fake.whole_downloads();
    run(&mut r.h, "library.select", json!({"ids": [small.0]}));
    r.h.app.ui.view = crate::state::ViewMode::Detail;
    run(&mut r.h, "library.clearPreviews", json!({}));
    let shown = r.h.step_until(T, |h| {
        !h.busy() && h.app.renderer.failure_of(Slot::Main, small).is_none() && h.app.session.bucket.as_ref().is_some_and(|b| b.is_local(&at("a.png")))
    });
    assert!(shown, "{:?} {:?}", r.h.app.renderer.failure_of(Slot::Main, small), r.fake.calls());
    assert_eq!(state(&r, small), BucketState::Local);
    assert!(r.fake.whole_downloads() > before && r.h.app.ui.dialog.is_none(), "downloaded without asking: {:?}", r.h.app.ui.dialog);

    // the large one: not downloaded; the pill's Download Original asks, and names the per-file limit
    let before = r.fake.whole_downloads();
    run(&mut r.h, "library.select", json!({"ids": [large.0]}));
    let refused = r.h.step_until(T, |h| {
        has(h, "loupe:bucket") && h.app.renderer.failure_of(Slot::Main, large).is_some_and(|e| lightcraft_engine::bucket::confirm_of(e).is_some())
    });
    assert!(refused, "{:?}", r.h.app.renderer.failure_of(Slot::Main, large));
    assert!(r.h.settle(T));
    assert_eq!(r.fake.whole_downloads(), before, "not downloaded: {:?}", r.fake.calls());
    assert!(r.h.app.ui.dialog.is_none(), "opening a photo doesn't open a dialog by itself");
    click(&mut r.h, "loupe:bucket");
    match &r.h.app.ui.dialog {
        Some(crate::state::Dialog::ConfirmDownloads { files, bytes, limit, .. }) => {
            assert_eq!((*files, *bytes, *limit), (1, default + 1, lightcraft_engine::bucket::DownloadLimit::PerFile));
        }
        other => panic!("the question: {other:?}"),
    }
    let cancelled = r.h.request("ui.dialog.cancel", json!({}), T);
    assert_eq!(cancelled["ok"], true, "{cancelled}");
    assert!(r.h.settle(T));
    assert_eq!(r.fake.whole_downloads(), before, "{:?}", r.fake.calls());
    assert_eq!(state(&r, large), BucketState::Remote);
}

/// A photo opened in the loupe whose original is larger than this computer downloads without asking isn't
/// downloaded: the pill says its size, and its Download Original asks first.
#[test]
fn the_loupe_asks_before_downloading_a_large_original() {
    let mut r = rig("loupe-asks", &["a.png"], &["a.png"], false);
    let id = photos(&r.h)[0];
    r.store.set_max_unprompted_download(r.fake.meta_size("a.png") - 1, u64::MAX);
    run(&mut r.h, "library.clearPreviews", json!({}));
    assert!(r.h.settle(T));
    let before = r.fake.whole_downloads();
    run(&mut r.h, "library.select", json!({"ids": [id.0]}));
    r.h.app.ui.view = crate::state::ViewMode::Detail;
    let refused = r.h.step_until(T, |h| {
        has(h, "loupe:bucket") && h.app.renderer.failure_of(Slot::Main, id).is_some_and(|e| lightcraft_engine::bucket::confirm_of(e).is_some())
    });
    assert!(refused, "{:?}", r.h.app.renderer.failure_of(Slot::Main, id));
    assert!(r.h.settle(T));
    assert_eq!(r.fake.whole_downloads(), before, "not downloaded: {:?}", r.fake.calls());
    assert!(r.h.app.ui.dialog.is_none(), "opening a photo doesn't open a dialog by itself");

    click(&mut r.h, "loupe:bucket");
    assert!(matches!(asks(&r.h), Some((1, _, _))), "{:?}", r.h.app.ui.dialog);
    r.h.step();
    let painted = r.h.painted_text();
    assert!(painted.iter().any(|t| t.contains("before downloading a file larger than")), "the limit it is past is named: {painted:?}");
    confirm(&mut r.h);
    assert!(r.h.step_until(T, |h| h.app.renderer.failure_of(Slot::Main, id).is_none() && !h.busy()), "rendered");
    assert_eq!(state(&r, id), BucketState::Local);
}

/// A reference the library brought that this computer hasn't approved: Buckets says so with Connect on This
/// Computer…, and nothing is asked of the bucket until it is chosen; then the folder is listed.
#[test]
fn a_reference_this_computer_hasnt_approved_asks_before_any_request() {
    let mut r = rig("approve", &["a.png"], &[], false);
    r.h.app.session.bucket_unapproved = vec!["main".into()];
    r.h.app.session.reload_buckets();
    crate::panels::left::forget_bucket_listings(&r.h.view.ctx, None);
    r.fake.clear_calls();
    assert!(r.h.settle(T));
    r.h.step();
    assert!(has(&r.h, "source:bucketApprove:main"), "Connect on This Computer…");
    assert!(r.h.painted_text().iter().any(|t| t.starts_with("Not connected")), "{:?}", r.h.painted_text());
    assert!(r.fake.calls().is_empty(), "no request before it is approved: {:?}", r.fake.calls());

    click(&mut r.h, "source:bucketApprove:main");
    assert!(r.h.app.session.bucket_unapproved.is_empty(), "approved");
    assert!(r.h.settle(T));
    r.h.step();
    assert!(!has(&r.h, "source:bucketApprove:main"));
    assert!(!r.fake.calls().is_empty(), "listed once approved");
}

/// Settings ▸ Performance sets when this computer asks before whole downloads: the size of one file and what one
/// action may add up to (`bucket.cache {maxUnpromptedDownloadPerFileMb, maxUnpromptedDownloadPerFolderMb}`).
#[test]
fn settings_set_when_downloads_are_asked_about() {
    let mut r = rig("settings-unprompted", &["a.png"], &[], false);
    r.h.app.ui.dialog = Some(crate::state::Dialog::Settings { tab: "performance".into() });
    r.h.step();
    r.h.step();
    assert!(has(&r.h, "button:settingsBucketAskFile-0") && has(&r.h, "button:settingsBucketAskFolder-0"), "both choices are there");
    assert!(!has(&r.h, "button:settingsBucketThumbs-0") && !has(&r.h, "button:settingsBucketThumbBudget-0"), "the old limits are gone");
    // (scrolled to it: the bucket section is far down the page)
    let window = r.h.app.widgets.iter().find(|(w, _)| w == "dialog:window").map(|(_, r)| *r).unwrap();
    r.h.request("ui.move", json!({"x": window.center().x, "y": window.center().y}), T);
    for _ in 0..8 {
        r.h.request("ui.scroll", json!({"dy": -400.0}), T);
        r.h.step();
    }
    assert!(r.h.settle(T));
    let default = run(&mut r.h, "bucket.cache", json!({}));
    assert_eq!(
        (default["maxUnpromptedDownloadPerFileFrom"].as_str(), default["maxUnpromptedDownloadPerFolderFrom"].as_str()),
        (Some("default"), Some("default"))
    );
    for (widget, key, from) in [
        ("settingsBucketAskFile", "maxUnpromptedDownloadPerFileMb", "maxUnpromptedDownloadPerFileFrom"),
        ("settingsBucketAskFolder", "maxUnpromptedDownloadPerFolderMb", "maxUnpromptedDownloadPerFolderFrom"),
    ] {
        click(&mut r.h, &format!("button:{widget}-1"));
        let report = run(&mut r.h, "bucket.cache", json!({}));
        let chosen = report[key].as_u64().unwrap();
        assert_eq!(report[from], "settings", "{report}");
        assert!(chosen > 0 && chosen < default[key].as_u64().unwrap(), "{key}: {report}");
        click(&mut r.h, &format!("button:{widget}-0"));
        let report = run(&mut r.h, "bucket.cache", json!({}));
        assert_eq!(report[key], 0, "always ask: {report}");
    }
    assert_eq!(r.store.max_unprompted_download(), (0, 0), "the store keeps the rule");
}

/// The row of an add from a bucket says how much has been read for it so far beside its count, and can be stopped.
#[test]
fn the_add_row_says_how_much_was_read() {
    use lightcraft_engine::activity::{TaskInfo, Unit};
    let mut r = rig("add-row", &["shoots/a.png", "shoots/b.png"], &[], false);
    // the row as the engine reports it while the add runs: held at its downloads, after both were looked at
    r.fake.hold_downloads.store(true, Ordering::Relaxed);
    click(&mut r.h, "bucketToggle:main:shoots/");
    assert!(r.h.settle(T));
    click(&mut r.h, "source:bucketAdd:main:shoots/");
    let row = |h: &Headless| h.app.session.activity.list().into_iter().find(|t| t.kind == "bucketAdd");
    assert!(r.h.step_until(T, |h| row(h).is_some_and(|t| t.total == 2)), "the row counts the two: {:?}", row(&r.h));
    assert!(row(&r.h).unwrap().cancellable, "the row stops the add");
    r.fake.hold_downloads.store(false, Ordering::Relaxed);
    assert!(r.h.step_until(T, |h| photos(h).len() == 2 && !h.busy()));

    // what the row says for a count with bytes read
    let task = TaskInfo {
        id: 1,
        kind: "bucketAdd",
        label: "Adding photos from a bucket".into(),
        done: 312,
        total: 1000,
        unit: Unit::Count,
        detail: String::new(),
        bytes_read: 3 << 29,
        cancellable: true,
        cancelling: false,
        age_ms: 0,
        waiting: false,
        place: 0,
        lane: None,
    };
    assert_eq!(crate::panels::activity::detail_line(&task), "312 of 1000 · 1.5 GB read");
    assert_eq!(crate::panels::activity::detail_line(&TaskInfo { bytes_read: 0, ..task }), "312 of 1000", "nothing read: nothing said");
}

/// An original that comes onto this computer gets its Smart Preview by itself, with nobody asking: after Download
/// Original the window builds it (the files read and the preview built off the window's thread), and `bucket.fetch`
/// with `wait`, from the control channel, answers once it is there. The photo then shows with its original removed
/// and no request to the bucket.
#[test]
fn a_downloaded_original_leaves_its_smart_preview() {
    use lightcraft_engine::cmd::previews::has_smart_preview;
    let mut r = rig("arrivals", &["a.png", "b.png"], &["a.png", "b.png"], false);
    let ids = photos(&r.h);
    assert!(ids.iter().all(|id| !has_smart_preview(&r.h.app.session, *id)), "the rig's photos have none");
    let violations = lightcraft_engine::bucket::window_violations();

    let ctx = r.h.view.ctx.clone();
    crate::bucket::download(&mut r.h.app, &ctx, &ids[..1]);
    assert!(r.h.step_until(T, |h| has_smart_preview(&h.app.session, ids[0])), "built by itself after the download");
    assert!(!has_smart_preview(&r.h.app.session, ids[1]), "only of the original that arrived");

    let got = r.h.request("engine.execute", json!({"command": "bucket.fetch", "params": {"ids": [ids[1].0], "wait": true}}), T);
    // (built for this answer, or by the window a moment before it looked)
    let said = &got["result"]["smartPreviews"];
    let there: Vec<&serde_json::Value> = ["built", "existing"].iter().flat_map(|k| said[*k].as_array().into_iter().flatten()).collect();
    assert_eq!((there, &said["failed"]), (vec![&json!(ids[1].0)], &json!([])), "{got}");
    assert!(has_smart_preview(&r.h.app.session, ids[1]), "there when the command answers");
    assert_eq!(lightcraft_engine::bucket::window_violations(), violations, "nothing read on the window's thread");

    // only in the bucket again: shown from the Smart Previews, nothing asked of the bucket
    assert!(arrivals_done(&mut r.h) && r.h.settle(T));
    // (removed as Remove Download does: the renderer is told in the same frame, so no load still takes them for here)
    let evicted = r.h.app.run("bucket.evict", json!({})).unwrap();
    assert_eq!(evicted["kept"], json!([]), "{evicted}");
    crate::bucket::originals_changed(&mut r.h.app);
    run(&mut r.h, "library.clearPreviews", json!({}));
    r.fake.clear_calls();
    run(&mut r.h, "library.select", json!({"ids": [ids[0].0]}));
    r.h.app.ui.view = crate::state::ViewMode::Detail;
    assert!(r.h.step_until(T, |h| h.app.renderer.failure_of(Slot::Main, ids[0]).is_none() && !h.busy()), "rendered");
    assert!(r.h.settle(T));
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
}

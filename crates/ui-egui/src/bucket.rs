//! Originals in a bucket, as the window shows them (`docs/bucket-originals.md`): where a photo's original is now (the
//! grid and filmstrip badges, the Info panel, the loupe), the words for it, the refusals of features that need a file
//! on this computer, and downloading or removing an original from the Info panel.
//!
//! The state of a photo is read from the session's bucket store in memory ([`state_of`]: no request, no command per
//! frame), as `bucket.status` answers it. Native builds only: on the web nothing is in a bucket here.

use std::collections::HashMap;

use lightcraft_catalog::{Photo, PhotoId, Source};

use crate::LightcraftApp;

/// Where a photo's original is now: `bucket.status`'s `state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Where {
    /// Downloaded into the cache of originals.
    Local,
    /// Only in the bucket.
    Remote,
    /// Being downloaded: bytes done of total (0: not known yet).
    Downloading { done: u64, total: u64 },
    /// In the cache, waiting to be uploaded.
    PendingUpload,
    /// Being uploaded: bytes done of total.
    Uploading { done: u64, total: u64 },
    /// On this computer, waiting to be uploaded, and its upload can't start here yet (no upload profile, the bucket
    /// isn't connected or approved on this computer: [`upload_of`] says why). It starts by itself once it can.
    UploadWaiting,
    /// On this computer, waiting to be uploaded, and its upload stopped: it failed or was cancelled ([`upload_of`] says
    /// why); Try Again in Info or Bucket Uploads.
    UploadStopped,
    /// Not downloaded, and the bucket couldn't be reached a moment ago.
    Unreachable,
    /// Not downloaded, and this computer has no keys for its bucket (a library opened on a second computer): Add
    /// Keys… takes them ([`supply_keys`]).
    NoKeys,
    /// Not downloaded, and the folder of originals waiting to upload can't be read: it may wait there.
    Unknown,
}

/// What the window keeps of the downloads it started (Info ▸ Download Original): the reason the last one of a photo
/// failed, until the next try or a success. Session only.
#[derive(Clone, Debug, Default)]
pub struct BucketUi {
    pub(crate) failed: HashMap<PhotoId, String>,
    /// The photos the window is downloading now (one worker each run).
    pub(crate) fetching: Vec<PhotoId>,
    /// A worker is reading the originals that arrived ([`arrivals_tick`]): one at a time.
    pub(crate) arrivals_checking: bool,
    /// When the credentials file was last looked at for the connections without keys ([`keys_tick`]), and whether
    /// a worker is looking now.
    pub(crate) keys_looked: Option<std::time::Instant>,
    pub(crate) keys_looking: bool,
    /// The Connect Bucket dialog's state besides its fields.
    pub(crate) connect: crate::dialogs::connect_bucket::ConnectState,
    /// The Import to Bucket dialog's state besides its fields, and whether such an import is running.
    pub(crate) import: crate::dialogs::import_to_bucket::ImportState,
    /// A command from the control channel is running: a refusal that needs a person's agreement is its answer, and no
    /// dialog is opened for it.
    pub(crate) from_control: bool,
    /// Folders being added from the Buckets section (reference and prefix), until their add ends.
    pub(crate) adding: usize,
}

/// The photo's `bucket://` location, when its original is in a bucket.
pub(crate) fn path_of(photo: &Photo) -> Option<&str> {
    match &photo.source {
        Source::File { path } if lightcraft_catalog::is_remote_path(path) => Some(path),
        _ => None,
    }
}

/// Whether the photo's original is in a bucket (from its location: no request).
pub(crate) fn in_bucket(photo: &Photo) -> bool {
    path_of(photo).is_some()
}

/// Whether any of `ids` is a photo in a bucket.
pub(crate) fn any_in_bucket(app: &LightcraftApp, ids: &[PhotoId]) -> bool {
    ids.iter().filter_map(|id| app.session.catalog.photo(*id)).any(|p| in_bucket(p))
}

/// Whether this session reads buckets at all (the desktop app, the CLI's snapshot: yes; the web: no).
pub(crate) fn reads_buckets(app: &LightcraftApp) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        app.session.bucket.is_some()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = app;
        false
    }
}

/// Why the folder of originals waiting to upload can't be read now, when it can't: then what waits is unknown, and the
/// window never says every original is in its bucket.
pub(crate) fn pending_unreadable(app: &LightcraftApp) -> Option<String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        app.session.bucket.as_ref()?.pending_unreadable()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = app;
        None
    }
}

/// Where the photo's original is now, when it is in a bucket: from memory, as `bucket.status` answers.
pub(crate) fn state_of(app: &LightcraftApp, photo: &Photo) -> Option<Where> {
    let path = path_of(photo)?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        use lightcraft_engine::bucket::BucketState as S;
        let store = app.session.bucket.as_ref()?;
        Some(match store.state(path) {
            S::Local => Where::Local,
            S::Remote => Where::Remote,
            S::Downloading { done, total } => Where::Downloading { done, total },
            S::PendingUpload => match upload_of(app, path) {
                Some(Upload::Waiting(_)) => Where::UploadWaiting,
                Some(u) if u.retryable() => Where::UploadStopped,
                _ => Where::PendingUpload,
            },
            S::Uploading { done, total } => Where::Uploading { done, total },
            S::Unreachable => Where::Unreachable,
            S::NoKeys => Where::NoKeys,
            S::Unknown => Where::Unknown,
        })
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (app, path);
        None
    }
}

/// The state a thumbnail's badge shows, if any: a photo in a bucket whose surface shows badges (`shown`), and a
/// downloaded one only when every badge is asked for (`always`: Settings ▸ Display ▸ Badges ▸ Always).
pub(crate) fn badge_state(app: &LightcraftApp, photo: &Photo, shown: bool, always: bool) -> Option<Where> {
    if !shown {
        return None;
    }
    state_of(app, photo).filter(|s| always || *s != Where::Local)
}

/// The photo's original as people see it (`s3://bucket/key`), when it is in a bucket: never a URL or anything signed.
pub(crate) fn location_of(app: &LightcraftApp, photo: &Photo) -> Option<String> {
    path_of(photo).map(|path| lightcraft_engine::bucket::display_path(&app.session.bucket_refs, path))
}

/// A `bucket://` location as people see it (`s3://bucket/key`).
pub(crate) fn location_text(app: &LightcraftApp, path: &str) -> String {
    lightcraft_engine::bucket::display_path(&app.session.bucket_refs, path)
}

/// The share of `done` in `total` (0 to 1), when the total is known.
pub(crate) fn fraction(done: u64, total: u64) -> Option<f32> {
    (total > 0).then(|| (done as f64 / total as f64).clamp(0.0, 1.0) as f32)
}

/// `n` bytes in MB with one decimal ("12.5").
pub(crate) fn mb(n: u64) -> String {
    format!("{:.1}", n as f64 / 1_048_576.0)
}

/// `n` bytes for people: "850 MB", "1.2 GB".
pub(crate) fn size_text(n: u64) -> String {
    crate::panels::notices::size_words(n)
}

/// Why the window asks before a download: which of this computer's limits it is past, with the limit when the
/// session reads buckets.
pub(crate) fn limit_text(app: &LightcraftApp, limit: lightcraft_engine::bucket::DownloadLimit) -> String {
    use lightcraft_engine::bucket::DownloadLimit;
    #[cfg(not(target_arch = "wasm32"))]
    let limits = app.session.bucket.as_ref().map(|s| s.max_unprompted_download());
    #[cfg(target_arch = "wasm32")]
    let limits: Option<(u64, u64)> = {
        let _ = app;
        None
    };
    match (limit, limits) {
        (DownloadLimit::PerFile, Some((per_file, _))) => {
            crate::i18n::tr_format!("LightCraft asks before downloading a file larger than {size}.", size = size_text(per_file))
        }
        (DownloadLimit::PerFile, None) => crate::i18n::tr("LightCraft asks before downloading a file this large.").to_string(),
        (DownloadLimit::PerFolder, Some((_, per_folder))) => {
            crate::i18n::tr_format!("LightCraft asks before an action downloads more than {size}.", size = size_text(per_folder))
        }
        (DownloadLimit::PerFolder, None) => crate::i18n::tr("LightCraft asks before an action downloads this much.").to_string(),
        (DownloadLimit::UnknownSize, _) => {
            crate::i18n::tr("LightCraft asks before downloading originals whose size this computer doesn't know.").to_string()
        }
    }
}

/// What command `id`'s error `e` says it would download, when it is the refusal that asks first. An engine command's
/// refusal is told by its kind ([`lightcraft_engine::ErrorKind::ConfirmDownloads`]). A command of the window's own
/// (an export) carries text only: there the whole message, after the command's name, must be exactly a refusal, so
/// text that merely holds one (an object's key, a file's name, a server's answer) never asks or agrees to anything.
pub(crate) fn confirm_need(id: &str, e: &crate::CommandError) -> Option<lightcraft_engine::bucket::ConfirmNeed> {
    match e.kind {
        lightcraft_engine::ErrorKind::ConfirmDownloads(need) => Some(need),
        lightcraft_engine::ErrorKind::Other => lightcraft_engine::bucket::confirm_of_command(id, &e.message),
        _ => None,
    }
}

/// What the window asks before a download past this computer's limit: "3 originals need to be downloaded in full
/// (1.2 GB)."
pub(crate) fn downloads_question(files: usize, bytes: u64, unknown: usize) -> String {
    if unknown > 0 && unknown == files {
        if files == 1 {
            crate::i18n::tr("1 original of unknown size needs to be downloaded in full.").to_string()
        } else {
            crate::i18n::tr_format!("{n} originals of unknown size need to be downloaded in full.", n = files)
        }
    } else if unknown > 0 {
        crate::i18n::tr_format!(
            "{n} originals need to be downloaded in full (at least {size}; {m} of unknown size).",
            n = files,
            size = size_text(bytes),
            m = unknown
        )
    } else if files == 1 {
        crate::i18n::tr_format!("1 original needs to be downloaded in full ({size}).", size = size_text(bytes))
    } else {
        crate::i18n::tr_format!("{n} originals need to be downloaded in full ({size}).", n = files, size = size_text(bytes))
    }
}

/// Download was chosen in the question ([`crate::state::Dialog::ConfirmDownloads`]): go on with what was asked for,
/// with the person's agreement.
pub(crate) fn downloads_confirmed(app: &mut LightcraftApp, then: &crate::state::DownloadsThen) -> Result<serde_json::Value, String> {
    use crate::state::DownloadsThen;
    match then {
        DownloadsThen::Command { id, params } => {
            let mut params = params.clone();
            if !params.is_object() {
                params = serde_json::json!({});
            }
            params["allowDownloads"] = serde_json::json!(true);
            app.run(id, params)
        }
        DownloadsThen::Download { ids } => {
            let ids: Vec<PhotoId> = ids.iter().map(|i| PhotoId(*i)).collect();
            start_downloads(app, &ids, true).map(|()| serde_json::json!({"downloading": ids.len()}))
        }
        DownloadsThen::Add { reference, keys } => add_keys(app, reference, keys.clone(), true),
    }
}

/// What the badge and the cell say of a state: a short headline and, on hover, what can be done.
pub(crate) fn headline(state: Where) -> String {
    use crate::i18n::{tr, tr_format};
    match state {
        Where::Local => tr("Original downloaded").to_string(),
        Where::Remote => tr("Original in the bucket").to_string(),
        Where::Downloading { done, total } if total > 0 => {
            tr_format!("Downloading original… {done} of {total} MB", done = mb(done), total = mb(total))
        }
        Where::Downloading { .. } => tr("Downloading original…").to_string(),
        Where::PendingUpload => tr("Waiting to upload").to_string(),
        Where::UploadWaiting => tr("Upload waiting").to_string(),
        Where::UploadStopped => tr("Upload stopped").to_string(),
        Where::Uploading { done, total } if total > 0 => tr_format!("Uploading original… {done} of {total} MB", done = mb(done), total = mb(total)),
        Where::Uploading { .. } => tr("Uploading original…").to_string(),
        Where::Unreachable => tr("Bucket can't be reached").to_string(),
        Where::NoKeys => tr("No keys for the bucket on this computer").to_string(),
        Where::Unknown => tr("Upload unknown").to_string(),
    }
}

/// The second line of a badge's tooltip: what the state means for working on the photo.
pub(crate) fn hint(state: Where) -> &'static str {
    crate::i18n::tr(match state {
        Where::Local => "Opening and exporting use the downloaded original.",
        Where::Remote => "Opening the photo downloads its original; the Smart Preview is used meanwhile.",
        Where::Downloading { .. } => "The Smart Preview is used until the download finishes.",
        Where::PendingUpload | Where::Uploading { .. } => {
            "Not in the bucket yet: the original is only on this computer until its upload is verified."
        }
        Where::UploadWaiting => {
            "Not in the bucket yet: the original is only on this computer, and its upload starts once it can. Info and Bucket Uploads say what it waits for."
        }
        Where::UploadStopped => "Not in the bucket yet: the original is only on this computer. Info and Bucket Uploads say why and try again.",
        Where::Unreachable => "Photos with a Smart Preview can still be edited; LightCraft tries the bucket again shortly.",
        Where::NoKeys => "Photos with a Smart Preview can still be edited. Add Keys… in Info or in the Buckets section takes the bucket's keys.",
        Where::Unknown => {
            "The folder of originals waiting to upload can't be read, so whether this original is in the bucket yet is unknown: it may be only in that folder. Keep the card until the folder is back."
        }
    })
}

/// What a screen reader adds to a photo's name for its state (", original in the bucket").
pub(crate) fn spoken(state: Where) -> String {
    format!(", {}", headline(state).to_lowercase())
}

/// What the engine refuses command `id` with for a photo in a bucket (its `what`, an English key), when it needs a
/// file on this computer (`docs/bucket-originals.md`, "What a photo in a bucket can't do").
pub(crate) fn refused_what(id: &str) -> Option<&'static str> {
    Some(match id {
        "dialog.rename" | "photo.rename" | "photo.renameBatch" => "Renaming the file",
        "photo.moveToFolder" => "Moving the file to another folder",
        "photo.duplicate" => "Duplicating the file",
        "photo.locate" => "Locating the original on disk",
        "photo.saveMetadataToFile" => "Saving metadata to an XMP sidecar",
        "photo.readMetadataFromFile" => "Reading metadata from an XMP sidecar",
        "app.showInFinder" | "app.showInFolders" | "photo.openOriginalInExternal" => {
            "Opening the original in another application or showing it in the file manager"
        }
        _ => return None,
    })
}

/// Why command `id` can't run on the selection (the photo menu's tooltip), when a selected photo is in a bucket and
/// the command needs a file on this computer.
pub(crate) fn refused_for_selection(app: &LightcraftApp, id: &str) -> Option<String> {
    let what = refused_what(id)?;
    let ids = app.session.selected();
    let ids = if ids.is_empty() { app.session.active().into_iter().collect() } else { ids };
    any_in_bucket(app, &ids).then(|| refusal(what))
}

/// The refusal of a feature that needs a file on this computer, worded as the engine's
/// ([`lightcraft_engine::bucket::refusal`]) and translated: `what` is an English key ("Renaming the file").
pub(crate) fn refusal(what: &str) -> String {
    crate::i18n::tr_format!("{what} isn't available for a photo in a bucket", what = crate::i18n::tr(what))
}

/// The bucket's own errors, matched as the whole error string (the engine's constants).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sentinel {
    /// The original is in the bucket and isn't downloaded in the background.
    Remote,
    /// The bucket can't be reached.
    Offline,
    /// This computer has no keys for the bucket.
    NoKeys,
    /// The download was cancelled.
    Cancelled,
    /// More than this computer downloads without asking: how many originals and bytes.
    Confirm { files: usize, bytes: u64, unknown: usize, limit: lightcraft_engine::bucket::DownloadLimit },
}

pub(crate) fn sentinel(error: &str) -> Option<Sentinel> {
    use lightcraft_engine::bucket::{BUCKET_CANCELLED, BUCKET_NO_KEYS, BUCKET_OFFLINE, BUCKET_REMOTE};
    if error == BUCKET_REMOTE {
        Some(Sentinel::Remote)
    } else if error == BUCKET_OFFLINE {
        Some(Sentinel::Offline)
    } else if error == BUCKET_NO_KEYS {
        Some(Sentinel::NoKeys)
    } else if error == BUCKET_CANCELLED {
        Some(Sentinel::Cancelled)
    } else {
        lightcraft_engine::bucket::confirm_of(error).map(|n| Sentinel::Confirm { files: n.files, bytes: n.bytes, unknown: n.unknown, limit: n.limit })
    }
}

/// An error for people: a sentinel in the window's words, anything else as it came.
pub(crate) fn error_text(error: &str) -> String {
    match sentinel(error) {
        Some(Sentinel::Remote) => crate::i18n::tr("The original is in the bucket").to_string(),
        Some(Sentinel::Offline) => crate::i18n::tr("The bucket can't be reached").to_string(),
        Some(Sentinel::NoKeys) => crate::i18n::tr("This computer has no keys for the bucket").to_string(),
        Some(Sentinel::Cancelled) => crate::i18n::tr("Download cancelled").to_string(),
        Some(Sentinel::Confirm { files, bytes, unknown, .. }) => downloads_question(files, bytes, unknown),
        None => error.to_string(),
    }
}

/// Download the originals of `ids` (those in a bucket and not downloaded) into the cache on a worker thread, as
/// `bucket.fetch` does: each has its `bucketDownload` row on the activity stack, which cancels it. When done, the
/// renderer is told the originals are here, and a failure is kept for the Info panel and the loupe.
/// The Smart Previews of the photos downloaded are built after, by themselves ([`arrivals_tick`]).
/// More than this computer downloads without asking is asked about first ([`crate::state::Dialog::ConfirmDownloads`]).
pub(crate) fn download(app: &mut LightcraftApp, ctx: &egui::Context, ids: &[PhotoId]) {
    if let Err(e) = start_downloads(app, ids, false) {
        app.toast(ctx, e);
    }
}

/// [`download`]; `agreed`: the person said Download to the question, so nothing is asked.
fn start_downloads(app: &mut LightcraftApp, ids: &[PhotoId], agreed: bool) -> Result<(), String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(store) = app.session.bucket.clone() else { return Ok(()) };
        let todo: Vec<(PhotoId, String)> = ids
            .iter()
            .filter(|id| !app.ui.bucket.fetching.contains(id))
            .filter_map(|id| app.session.catalog.photo(*id).and_then(|p| path_of(p).map(|path| (*id, path.to_string()))))
            .filter(|(_, path)| !store.is_local(path))
            .collect();
        if todo.is_empty() {
            return Ok(());
        }
        let paths: Vec<String> = todo.iter().map(|(_, path)| path.clone()).collect();
        // (sized from what this computer knows of the objects, else from the catalog: no request on this thread)
        let (_, sizes) = lightcraft_engine::bucket::catalog_sizes(&app.session, &todo.iter().map(|(id, _)| *id).collect::<Vec<_>>());
        let need = store.download_need(&paths, &|path| sizes.get(path).copied());
        if let Some(limit) = store.limit_hit(&need).filter(|_| !agreed) {
            let then = crate::state::DownloadsThen::Download { ids: todo.iter().map(|(id, _)| id.0).collect() };
            let (files, bytes, unknown) = (need.files.len(), need.bytes, need.unknown());
            app.ui.dialog = Some(crate::state::Dialog::ConfirmDownloads { files, bytes, unknown, limit, then });
            return Ok(());
        }
        let allowed = agreed.then(|| store.allow_downloads(&paths));
        for (id, path) in &todo {
            // (asked for: the reference is tried at once, even while it waits after an unreachable answer)
            if let Some(r) = ref_id(path) {
                store.try_again(&r);
            }
            app.ui.bucket.failed.remove(id);
            app.ui.bucket.fetching.push(*id);
        }
        let work = move || {
            let results = todo.into_iter().map(|(id, path)| (id, store.fetch(&path).map(|_| ()))).collect::<Vec<_>>();
            drop(allowed);
            results
        };
        let done = move |app: &mut LightcraftApp, _: &egui::Context, results: Vec<(PhotoId, Result<(), String>)>| {
            for (id, r) in results {
                app.ui.bucket.fetching.retain(|f| *f != id);
                if let Err(e) = r {
                    app.ui.bucket.failed.insert(id, e);
                }
            }
            originals_changed(app);
        };
        if let Err(e) = crate::tasks::spawn(app, crate::i18n::tr("Downloading originals"), None, work, done) {
            app.ui.bucket.fetching.retain(|f| !ids.contains(f));
            return Err(e);
        }
        Ok(())
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (app, ids, agreed);
        Ok(())
    }
}

/// Add objects `keys` of bucket reference `reference` to the library where they are, as `bucket.add` does, in its
/// steps: the requests on a worker (every object described by ranged reads first; its `bucketAdd` row on the activity
/// stack counts them and stops it), the photos added on this thread, their thumbnails kept on a worker. The objects
/// that can only be described from the whole file are downloaded when they add up to no more than this computer
/// downloads without asking; otherwise the rest is added and the person is asked about those
/// ([`crate::state::Dialog::ConfirmDownloads`]). `agreed`: they said Download.
pub(crate) fn add_keys(app: &mut LightcraftApp, reference: &str, keys: Vec<String>, agreed: bool) -> Result<serde_json::Value, String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use lightcraft_engine::bucket::BucketAdd;
        let n = keys.len();
        let generation = app.session.library_generation();
        let reference = reference.to_string();
        let params = serde_json::json!({"ref": reference, "keys": keys, "allowDownloads": agreed});
        let mut job = BucketAdd::new(&mut app.session, &params).map_err(|e| e.to_string())?;
        let work = move || {
            job.prepare();
            job
        };
        let done = move |app: &mut LightcraftApp, ctx: &egui::Context, job: BucketAdd| {
            app.ui.bucket.adding = app.ui.bucket.adding.saturating_sub(1);
            if app.session.library_generation() != generation {
                return job.abandon();
            }
            let r = app.session.execute_fn("bucket.add", |s| job.finish(s)).map_err(|e| e.to_string());
            originals_changed(app);
            match r {
                Ok(v) => {
                    let held: Vec<String> =
                        v["needsDownload"]["files"].as_array().into_iter().flatten().filter_map(|f| f["key"].as_str().map(str::to_string)).collect();
                    if !held.is_empty() {
                        let bytes = v["needsDownload"]["bytes"].as_u64().unwrap_or(0);
                        let unknown = v["needsDownload"]["unknown"].as_u64().unwrap_or(0) as usize;
                        let limit = match v["needsDownload"]["limit"].as_str() {
                            Some("perFile") => lightcraft_engine::bucket::DownloadLimit::PerFile,
                            Some("unknownSize") => lightcraft_engine::bucket::DownloadLimit::UnknownSize,
                            _ => lightcraft_engine::bucket::DownloadLimit::PerFolder,
                        };
                        let then = crate::state::DownloadsThen::Add { reference: reference.clone(), keys: held.clone() };
                        app.ui.dialog = Some(crate::state::Dialog::ConfirmDownloads { files: held.len(), bytes, unknown, limit, then });
                    }
                    if v["cancelled"] == true {
                        app.toast(ctx, crate::i18n::tr("Adding photos was stopped"));
                    } else if let Some(f) = v["failed"].as_array().filter(|f| !f.is_empty()) {
                        app.toast(ctx, crate::i18n::tr_format!("{n} photo(s) couldn't be added", n = f.len()));
                    }
                    crate::bucket_control::keep_thumbnails(app, &v);
                }
                Err(e) => app.toast(ctx, error_text(e.strip_prefix("bucket.add: ").unwrap_or(&e))),
            }
            ctx.request_repaint();
        };
        crate::tasks::spawn(app, crate::i18n::tr("Adding photos from a bucket"), None, work, done)?;
        app.ui.bucket.adding += 1;
        Ok(serde_json::json!({"adding": n}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (app, reference, keys, agreed);
        Err(crate::i18n::tr("This window doesn't read buckets").to_string())
    }
}

/// When the photo `p` names (`id`, else the active one) is in a bucket and its original isn't on this computer:
/// download it on a worker thread (its `bucketDownload` row on the activity stack cancels it), then run `then` with `p`
/// again on the UI thread. Whether it did (then `then` must not run now: it would download on the UI thread). One
/// larger than this computer downloads without asking is asked about first (`p`'s `allowDownloads`: agreed).
pub(crate) fn download_then(app: &mut LightcraftApp, _ctx: &egui::Context, p: &serde_json::Value, then: &'static str) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let id = p.get("id").and_then(serde_json::Value::as_u64).map(PhotoId).or_else(|| app.session.active());
        let Some(path) = id.and_then(|id| app.session.catalog.photo(id)).and_then(|p| path_of(p)).map(str::to_string) else { return false };
        let Some(store) = app.session.bucket.clone() else { return false };
        if store.is_local(&path) {
            return false;
        }
        let agreed = lightcraft_engine::bucket::downloads_agreed(p);
        let (_, sizes) = lightcraft_engine::bucket::catalog_sizes(&app.session, &id.into_iter().collect::<Vec<_>>());
        let need = store.download_need(std::slice::from_ref(&path), &|path| sizes.get(path).copied());
        if let Some(limit) = store.limit_hit(&need).filter(|_| !agreed) {
            let then = crate::state::DownloadsThen::Command { id: then.to_string(), params: p.clone() };
            let (files, bytes, unknown) = (need.files.len(), need.bytes, need.unknown());
            app.ui.dialog = Some(crate::state::Dialog::ConfirmDownloads { files, bytes, unknown, limit, then });
            return true;
        }
        let allowed = agreed.then(|| store.allow_downloads(std::slice::from_ref(&path)));
        if let Some(r) = ref_id(&path) {
            store.try_again(&r);
        }
        let p = p.clone();
        // (the download's lease is held until `then` has run: the original can't leave the cache in between, which
        // would leave `then` without it on the UI thread)
        let work = move || {
            let r = store.fetch(&path).map(|(_, lease)| lease);
            drop(allowed);
            r
        };
        let done = move |app: &mut LightcraftApp, ctx: &egui::Context, r: Result<lightcraft_engine::bucket::Lease, String>| match r {
            Ok(lease) => {
                originals_changed(app);
                if let Err(e) = app.run(then, p) {
                    app.toast(ctx, e);
                }
                drop(lease);
            }
            Err(e) => app.toast(ctx, error_text(&e)),
        };
        if let Err(e) = crate::tasks::spawn(app, crate::i18n::tr("Downloading originals"), None, work, done) {
            app.toast(_ctx, e);
        }
        true
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (app, p, then);
        false
    }
}

/// The cached originals came or went: what the availability probe answered for them is stale (as `bucket.fetch` and
/// `bucket.evict` do), so the loupe renders from the original or the Smart Preview as it now should.
pub(crate) fn originals_changed(app: &mut LightcraftApp) {
    let probe = app.session.media.availability.probe();
    app.session.media.availability.set_probe(probe);
    app.renderer.retry_bucket(None);
    app.renderer.forget(crate::render::Slot::Main);
}

/// Every frame: when originals came onto this computer whole (a download, whoever asked for it; an import into a
/// bucket), give those photos their content hash and their Smart Preview (`lightcraft_engine::bucket::arrivals`). The
/// files are read on a worker; the build is the Smart Preview one, with its row. While a Smart Preview build runs or
/// waits, what arrives stays listed and is built after it, together.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn arrivals_tick(app: &mut LightcraftApp) {
    use lightcraft_engine::bucket::arrivals;
    if app.ui.bucket.arrivals_checking || !arrivals::ready(&app.session) {
        return;
    }
    let Some(mut arrived) = arrivals::collect(&mut app.session, &[]) else { return };
    let library = app.session.library_generation();
    let work = move || {
        arrived.work();
        arrived
    };
    let done = move |app: &mut LightcraftApp, _: &egui::Context, arrived: arrivals::Arrivals| {
        app.ui.bucket.arrivals_checking = false;
        if app.session.library_generation() != library {
            return;
        }
        if let Err(e) = arrived.apply(&mut app.session, false) {
            log::warn!("smart previews of downloaded originals: {e}");
        }
    };
    match crate::tasks::spawn(app, crate::i18n::tr("Checking downloaded originals"), None, work, done) {
        Ok(()) => app.ui.bucket.arrivals_checking = true,
        Err(e) => log::warn!("{e}"),
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn arrivals_tick(_app: &mut LightcraftApp) {}

/// How often the credentials file is looked at while a connection has no keys ([`keys_tick`]).
#[cfg(not(target_arch = "wasm32"))]
const KEYS_LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// While a connection has no keys on this computer: look at the credentials file every couple of seconds, on a
/// worker (its date and length; it is read only when they changed), so keys put there by hand are found without a
/// restart. Nothing runs while every connection has its keys.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn keys_tick(app: &mut LightcraftApp, ctx: &egui::Context) {
    let Some(store) = app.session.bucket.clone() else { return };
    if app.ui.bucket.keys_looking || !store.any_without_keys() {
        return;
    }
    if app.ui.bucket.keys_looked.is_some_and(|at| at.elapsed() < KEYS_LOOK_EVERY) {
        ctx.request_repaint_after(KEYS_LOOK_EVERY);
        return;
    }
    let done = |app: &mut LightcraftApp, ctx: &egui::Context, found: bool| {
        app.ui.bucket.keys_looking = false;
        app.ui.bucket.keys_looked = Some(std::time::Instant::now());
        if found {
            keys_arrived(app, ctx, None);
        }
    };
    match crate::tasks::spawn(app, crate::i18n::tr("Looking for the bucket's keys"), None, move || store.refresh_keys(), done) {
        Ok(()) => app.ui.bucket.keys_looking = true,
        Err(e) => log::warn!("{e}"),
    }
}

/// A connection's keys are on this computer now (`id`; `None`: whichever): its folders are listed again and its
/// photos asked for again.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn keys_arrived(app: &mut LightcraftApp, ctx: &egui::Context, id: Option<&str>) {
    crate::panels::left::forget_bucket_listings(ctx, id);
    originals_changed(app);
    app.renderer.retry_bucket(None);
    app.renderer.forget(crate::render::Slot::Main);
    ctx.request_repaint();
}

/// Why this computer has no keys for connection `id`, when it has none (from memory: found when the connection was
/// first asked for).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn without_keys(app: &LightcraftApp, id: &str) -> Option<lightcraft_engine::bucket::KeysMissing> {
    app.session.bucket.as_ref()?.without_keys(id)
}

/// The headline of a connection without keys: "This computer has no keys for the bucket “main”".
pub(crate) fn no_keys_headline(id: &str) -> String {
    crate::i18n::tr_format!("This computer has no keys for the bucket “{name}”", name = id)
}

/// Where the keys of connection `id` were looked for (a tooltip's second line: the file and the profile's name, never
/// a value of the file).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn no_keys_detail(app: &LightcraftApp, id: &str) -> Option<String> {
    use lightcraft_engine::bucket::NoKeys;
    let k = without_keys(app, id)?;
    let file = k.file.to_string_lossy().into_owned();
    Some(match k.why {
        NoKeys::NoFile => crate::i18n::tr_format!("There is no credentials file at {file}", file = file),
        NoKeys::NoSection => crate::i18n::tr_format!("{file} has no profile “{profile}”", file = file, profile = k.profile),
    })
}

/// Add Keys…: open the form that takes the keys of connection `id` (`dialog.connectBucket {reference}`).
pub(crate) fn supply_keys(app: &mut LightcraftApp, ctx: &egui::Context, id: &str) {
    if let Err(e) = app.run("dialog.connectBucket", serde_json::json!({"reference": id})) {
        app.toast(ctx, e);
    }
}

/// The connection a photo's original is under, when it is in a bucket.
pub(crate) fn connection_of(photo: &Photo) -> Option<String> {
    path_of(photo).and_then(ref_id)
}

/// Try the photo again now (the loupe's Try Again and Download Original): its reference is asked again at once even
/// in its backoff, and its render is requested again: opening a photo downloads its original, with its row on the
/// activity stack that cancels it.
pub(crate) fn try_again(app: &mut LightcraftApp, photo: &Photo) {
    #[cfg(not(target_arch = "wasm32"))]
    if let (Some(store), Some(r)) = (app.session.bucket.as_ref(), path_of(photo).and_then(ref_id)) {
        store.try_again(&r);
    }
    app.ui.bucket.failed.remove(&photo.id);
    app.renderer.retry_bucket(Some(photo.id));
    app.renderer.forget(crate::render::Slot::Main);
}

/// Whether the window is downloading this photo's original (a download it started, or the loupe's).
pub(crate) fn downloading(app: &LightcraftApp, id: PhotoId) -> bool {
    app.ui.bucket.fetching.contains(&id)
}

/// Where the upload of an original imported into a bucket is (`bucket.uploads`' `state`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Upload {
    /// Waiting for its turn.
    Queued,
    /// Being sent: bytes done of total.
    Uploading { done: u64, total: u64 },
    /// It can't start on this computer now: why (the engine's words).
    Waiting(String),
    /// It was tried and failed: the error.
    Failed(String),
    /// Stopped from its activity row.
    Cancelled,
    /// Another LightCraft process on this computer (the app, the CLI, an agent) is uploading it.
    Elsewhere,
}

impl Upload {
    /// It stopped, and Try Again queues it again.
    pub(crate) fn retryable(&self) -> bool {
        matches!(self, Upload::Waiting(_) | Upload::Failed(_) | Upload::Cancelled)
    }
}

/// An original that isn't in its bucket yet, as the upload queue has it.
#[derive(Clone, Debug)]
pub(crate) struct PendingOriginal {
    /// Its `bucket://` location (what Try Again names).
    pub path: String,
    /// The file's own name.
    pub name: String,
    pub size: u64,
    pub state: Upload,
}

#[cfg(not(target_arch = "wasm32"))]
fn upload_from(state: lightcraft_engine::bucket::JobState) -> Upload {
    use lightcraft_engine::bucket::JobState as J;
    match state {
        J::Queued => Upload::Queued,
        J::Uploading { done, total } => Upload::Uploading { done, total },
        J::Waiting { reason } => Upload::Waiting(reason),
        J::Failed { error } => Upload::Failed(error),
        J::Cancelled => Upload::Cancelled,
        J::Elsewhere => Upload::Elsewhere,
    }
}

/// The upload of the original at `path`, read from the queue in memory (no request, no command): `None` when it has
/// none (in the bucket already, or never imported with upload).
pub(crate) fn upload_of(app: &LightcraftApp, path: &str) -> Option<Upload> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        app.session.bucket_uploads.as_ref()?.state_of(path).map(upload_from)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (app, path);
        None
    }
}

/// Every original not yet in its bucket, from the queue in memory (as `bucket.uploads` lists them).
pub(crate) fn pending_originals(app: &LightcraftApp) -> Vec<PendingOriginal> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(q) = app.session.bucket_uploads.as_ref() else { return Vec::new() };
        q.list()
            .into_iter()
            .map(|(path, info, state)| PendingOriginal { path, name: info.record.name, size: info.record.size, state: upload_from(state) })
            .collect()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = app;
        Vec::new()
    }
}

/// The engine's reason an upload waits or failed, in the window's words where it is a common one; the engine's own
/// text otherwise (it names no secret). The whole text is the tooltip.
pub(crate) fn upload_reason(reason: &str) -> String {
    use crate::i18n::tr;
    let lower = reason.to_lowercase();
    if lower.contains("has no write profile") {
        tr("this bucket has no upload profile").to_string()
    } else if lower.contains("credentials") && lower.contains("no profile") {
        tr("its upload profile isn't on this computer").to_string()
    } else if lower.contains("has no bucket reference") || lower.contains("no bucket reference") {
        tr("its bucket isn't connected to this library").to_string()
    } else if lower.contains("imported for") {
        tr("the upload profile now points at another bucket").to_string()
    } else if lower.contains("isn't recorded") {
        tr("the bucket it was imported for isn't recorded").to_string()
    } else {
        reason.to_string()
    }
}

/// What an upload's state is, for people: "Uploading… 3.1 of 20.0 MB", "Upload failed: …".
pub(crate) fn upload_text(u: &Upload) -> String {
    use crate::i18n::{tr, tr_format};
    match u {
        Upload::Queued => tr("Waiting to upload").to_string(),
        Upload::Uploading { done, total } if *total > 0 => tr_format!("Uploading… {done} of {total} MB", done = mb(*done), total = mb(*total)),
        Upload::Uploading { .. } => tr("Uploading…").to_string(),
        Upload::Waiting(why) => tr_format!("Waiting: {reason}", reason = upload_reason(why)),
        Upload::Failed(e) => tr_format!("Upload failed: {reason}", reason = upload_reason(e)),
        Upload::Cancelled => tr("Upload cancelled").to_string(),
        Upload::Elsewhere => tr("Uploading in another LightCraft process").to_string(),
    }
}

/// How many originals wait for their upload under reference `id` (all references with `None`).
pub(crate) fn pending_under(app: &LightcraftApp, id: Option<&str>) -> usize {
    pending_originals(app).iter().filter(|o| id.is_none_or(|id| ref_id(&o.path).as_deref() == Some(id))).count()
}

/// The reference id of a `bucket://<ref>/<key>` location.
pub(crate) fn ref_id(path: &str) -> Option<String> {
    lightcraft_engine::bucket::Location::parse(path).map(|l| l.reference)
}

/// Try the stopped uploads again: those of `paths`, or all of them (`bucket.uploads {retry}`).
pub(crate) fn retry_uploads(app: &mut LightcraftApp, ctx: &egui::Context, paths: Option<Vec<String>>) {
    let retry = paths.map_or(serde_json::json!(true), |p| serde_json::json!(p));
    if let Err(e) = app.run("bucket.uploads", serde_json::json!({"retry": retry})) {
        app.toast(ctx, e);
    }
    ctx.request_repaint();
}

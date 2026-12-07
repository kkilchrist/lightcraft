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
    /// Not downloaded, and the bucket couldn't be reached a moment ago.
    Unreachable,
}

/// What the window keeps of the downloads it started (Info ▸ Download Original): the reason the last one of a photo
/// failed, until the next try or a success. Session only.
#[derive(Clone, Debug, Default)]
pub struct BucketUi {
    pub(crate) failed: HashMap<PhotoId, String>,
    /// The photos the window is downloading now (one worker each run).
    pub(crate) fetching: Vec<PhotoId>,
    /// The Connect Bucket dialog's state besides its fields.
    pub(crate) connect: crate::dialogs::connect_bucket::ConnectState,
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
            S::PendingUpload => Where::PendingUpload,
            S::Uploading { done, total } => Where::Uploading { done, total },
            S::Unreachable => Where::Unreachable,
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

/// The share of `done` in `total` (0 to 1), when the total is known.
pub(crate) fn fraction(done: u64, total: u64) -> Option<f32> {
    (total > 0).then(|| (done as f64 / total as f64).clamp(0.0, 1.0) as f32)
}

/// `n` bytes in MB with one decimal ("12.5").
pub(crate) fn mb(n: u64) -> String {
    format!("{:.1}", n as f64 / 1_048_576.0)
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
        Where::Uploading { done, total } if total > 0 => tr_format!("Uploading original… {done} of {total} MB", done = mb(done), total = mb(total)),
        Where::Uploading { .. } => tr("Uploading original…").to_string(),
        Where::Unreachable => tr("Bucket can't be reached").to_string(),
    }
}

/// The second line of a badge's tooltip: what the state means for working on the photo.
pub(crate) fn hint(state: Where) -> &'static str {
    crate::i18n::tr(match state {
        Where::Local => "Opening and exporting use the downloaded original.",
        Where::Remote => "Opening the photo downloads its original; the Smart Preview is used meanwhile.",
        Where::Downloading { .. } => "The Smart Preview is used until the download finishes.",
        Where::PendingUpload | Where::Uploading { .. } => "The original is kept on this computer until its upload is verified.",
        Where::Unreachable => "Photos with a Smart Preview can still be edited; LightCraft tries the bucket again shortly.",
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
    /// The download was cancelled.
    Cancelled,
}

pub(crate) fn sentinel(error: &str) -> Option<Sentinel> {
    use lightcraft_engine::bucket::{BUCKET_CANCELLED, BUCKET_OFFLINE, BUCKET_REMOTE};
    if error == BUCKET_REMOTE {
        Some(Sentinel::Remote)
    } else if error == BUCKET_OFFLINE {
        Some(Sentinel::Offline)
    } else if error == BUCKET_CANCELLED {
        Some(Sentinel::Cancelled)
    } else {
        None
    }
}

/// An error for people: a sentinel in the window's words, anything else as it came.
pub(crate) fn error_text(error: &str) -> String {
    match sentinel(error) {
        Some(Sentinel::Remote) => crate::i18n::tr("The original is in the bucket").to_string(),
        Some(Sentinel::Offline) => crate::i18n::tr("The bucket can't be reached").to_string(),
        Some(Sentinel::Cancelled) => crate::i18n::tr("Download cancelled").to_string(),
        None => error.to_string(),
    }
}

/// Download the originals of `ids` (those in a bucket and not downloaded) into the cache on a worker thread, as
/// `bucket.fetch` does: each has its `bucketDownload` row on the activity stack, which cancels it. When done, the
/// renderer is told the originals are here, and a failure is kept for the Info panel and the loupe.
/// With `then_smart`, the Smart Previews of the photos downloaded are built after (in the background).
pub(crate) fn download(app: &mut LightcraftApp, ctx: &egui::Context, ids: &[PhotoId], then_smart: bool) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(store) = app.session.bucket.clone() else { return };
        let todo: Vec<(PhotoId, String)> = ids
            .iter()
            .filter(|id| !app.ui.bucket.fetching.contains(id))
            .filter_map(|id| app.session.catalog.photo(*id).and_then(|p| path_of(p).map(|path| (*id, path.to_string()))))
            .filter(|(_, path)| !store.is_local(path))
            .collect();
        if todo.is_empty() {
            return;
        }
        for (id, path) in &todo {
            // (asked for: the reference is tried at once, even while it waits after an unreachable answer)
            if let Some(r) = ref_of(path) {
                store.try_again(r);
            }
            app.ui.bucket.failed.remove(id);
            app.ui.bucket.fetching.push(*id);
        }
        let work = move || todo.into_iter().map(|(id, path)| (id, store.fetch(&path).map(|_| ()))).collect::<Vec<_>>();
        let done = move |app: &mut LightcraftApp, ctx: &egui::Context, results: Vec<(PhotoId, Result<(), String>)>| {
            let mut fetched = Vec::new();
            for (id, r) in results {
                app.ui.bucket.fetching.retain(|f| *f != id);
                match r {
                    Ok(()) => fetched.push(id.0),
                    Err(e) => {
                        app.ui.bucket.failed.insert(id, e);
                    }
                }
            }
            originals_changed(app);
            if then_smart
                && !fetched.is_empty()
                && let Err(e) = app.run("library.smartPreviews", serde_json::json!({"ids": fetched, "background": true}))
            {
                app.toast(ctx, e);
            }
        };
        if let Err(e) = crate::tasks::spawn(app, crate::i18n::tr("Downloading originals"), None, work, done) {
            app.ui.bucket.fetching.retain(|f| !ids.contains(f));
            app.toast(ctx, e);
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (app, ctx, ids, then_smart);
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

/// The reference a `bucket://<ref>/<key>` location is under.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn ref_of(path: &str) -> Option<&str> {
    path.strip_prefix(lightcraft_catalog::REMOTE_PREFIX)?.split('/').next().filter(|r| !r.is_empty())
}

/// Try the photo again now (the loupe's Try Again and Download Original): its reference is asked again at once even
/// in its backoff, and its render is requested again: opening a photo downloads its original, with its row on the
/// activity stack that cancels it.
pub(crate) fn try_again(app: &mut LightcraftApp, photo: &Photo) {
    #[cfg(not(target_arch = "wasm32"))]
    if let (Some(store), Some(r)) = (app.session.bucket.as_ref(), path_of(photo).and_then(ref_of)) {
        store.try_again(r);
    }
    app.ui.bucket.failed.remove(&photo.id);
    app.renderer.retry_bucket(Some(photo.id));
    app.renderer.forget(crate::render::Slot::Main);
}

/// Whether the window is downloading this photo's original (a download it started, or the loupe's).
pub(crate) fn downloading(app: &LightcraftApp, id: PhotoId) -> bool {
    app.ui.bucket.fetching.contains(&id)
}

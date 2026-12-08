//! [`crate::Session::with_bucket`]: each file hook is wrapped so a `bucket://` path goes to the session's
//! [`BucketStore`] and every other path to the hook installed before (the file system's, from
//! [`crate::Session::with_fs`]). A cached original is read by the file system's own hooks, from its cache file.

use std::path::Path;
use std::sync::Arc;

use super::{BUCKET_OFFLINE, BUCKET_REMOTE, BucketStore, Location, is_bucket_path};
use crate::media::{FileLoader, FileProbe, HeaderProbe, PairLoader, PreviewLoader, RangeOpener, ReducedLoader};

/// `e` with the cache file's path put back as the photo's location, and a sentinel the error carries as the sentinel
/// alone (frontends match on the whole string).
fn worded(e: String, file: &Path, path: &str) -> String {
    // (a refusal is the whole error, exactly: text that only holds one, as an object's key can, is not one)
    if super::confirm_of(&e).is_some() {
        return e;
    }
    for sentinel in [BUCKET_OFFLINE, BUCKET_REMOTE, super::BUCKET_CANCELLED, super::BUCKET_NO_KEYS] {
        if e.contains(sentinel) {
            return sentinel.to_string();
        }
    }
    e.replace(&*file.to_string_lossy(), path)
}

fn label(kind: &str, path: &str) -> String {
    format!("{kind}:{}", Location::parse(path).map(|l| l.extension()).unwrap_or_default())
}

impl crate::Session {
    /// Read originals from buckets: install a [`BucketStore`] (reaching buckets through the per-machine credentials
    /// file) and wrap the file hooks for `bucket://` paths. Call after [`crate::Session::with_fs`]. The library's
    /// references are loaded when a library opens ([`crate::Session::reload_buckets`]).
    pub fn with_bucket(mut self) -> Self {
        let store = Arc::new(BucketStore::new(self.activity.clone()));
        self.install_bucket(store);
        self
    }

    /// [`crate::Session::with_bucket`] with a store of the caller's (tests: one over an in-memory bucket).
    pub fn install_bucket(&mut self, store: Arc<BucketStore>) {
        let (fs_loader, fs_probe) = crate::files::fs_hooks();
        let fs_reduced = crate::files::fs_reduced_loader();
        let fs_preview = crate::files::fs_preview_loader();
        let fs_pair = crate::files::fs_pair_loader();
        let media = &mut self.media;

        // availability: a bucket original is "there" when it is in the cache; one in the bucket only reads as offline,
        // which is what has the renderer use the photo's smart preview
        let prev = media.availability.probe();
        let st = store.clone();
        media.availability.set_probe(Arc::new(move |path: &str| if is_bucket_path(path) { st.is_local(path) } else { prev(path) }));
        // (and known at once, from memory: a photo whose original is not here never waits for the background check to
        // learn it, which would have its original tried, and so downloaded, before its smart preview)
        let st = store.clone();
        media.availability.set_instant(Arc::new(move |path: &str| is_bucket_path(path).then(|| st.is_local(path))));

        let prev = media.range_opener.clone();
        let st = store.clone();
        let opener: RangeOpener = Arc::new(move |path: &str| {
            if is_bucket_path(path) {
                return st.open_range(path);
            }
            match &prev {
                Some(p) => p(path),
                None => crate::files::fs_range_opener()(path),
            }
        });
        media.range_opener = Some(opener.clone());

        // embedded previews: ranged (the header and the JPEG), in the background too
        let prev = media.preview_loader.clone();
        let st = store.clone();
        let bucket_preview = crate::files::preview_loader_over(opener.clone());
        media.preview_loader = Some(Arc::new(move |path: &str, edge: usize| -> Option<lightcraft_raster::Rgba8> {
            if !is_bucket_path(path) {
                return prev.as_ref().and_then(|p| p(path, edge));
            }
            if let Some((file, _lease)) = st.local_file(path) {
                return fs_preview(&file.to_string_lossy(), edge);
            }
            let read = || st.labelled(&label("preview", path), || bucket_preview(path, edge));
            // (read with what this computer kept of an older version of the object, replaced since: read again)
            // (no ranged route: no embedded preview from here. A grid thumbnail then runs its render job, which loads
            // the photo's smart preview when it has one and only otherwise downloads the original whole, within this
            // computer's limits: the reduced loader below. Downloading it here would come before the smart preview.)
            read().or_else(|| if st.take_refreshed(path) { read() } else { None })
        }) as PreviewLoader);

        // grid thumbnails: a HEIF's own thumbnail by ranges; anything else needs the original
        let prev = media.reduced_loader.clone();
        let st = store.clone();
        let bucket_reduced = crate::files::reduced_loader_over(opener.clone());
        media.reduced_loader = Some(Arc::new(move |path: &str, edge: usize, with: crate::media::RawDecode<'_>| {
            if !is_bucket_path(path) {
                return match &prev {
                    Some(p) => p(path, edge, with),
                    None => Err(format!("no decoder available for {path}")),
                };
            }
            if let Some((file, _lease)) = st.local_file(path) {
                return fs_reduced(&file.to_string_lossy(), edge, with).map_err(|e| worded(e, &file, path));
            }
            if crate::files::is_heif_name(path) {
                let read = || st.labelled(&label("thumbnail", path), || bucket_reduced(path, edge, with));
                // (as the preview above: once more when what this computer kept of the object was out of date)
                return read().or_else(|e| if st.take_refreshed(path) { read() } else { Err(e) }).map_err(|e| worded(e, Path::new(""), path));
            }
            let (file, _lease) = st.thumbnail_original(path)?;
            fs_reduced(&file.to_string_lossy(), edge, with).map_err(|e| worded(e, &file, path))
        }) as ReducedLoader);

        // full decodes: the cached original, else downloaded on an interactive thread, else BUCKET_REMOTE
        let prev = media.file_loader.clone();
        let st = store.clone();
        let loader = fs_loader.clone();
        media.file_loader = Some(Arc::new(move |path: &str, edge: usize, with: crate::media::RawDecode<'_>| {
            if !is_bucket_path(path) {
                return match &prev {
                    Some(p) => p(path, edge, with),
                    None => Err(format!("no decoder available for {path}")),
                };
            }
            let (file, _lease) = st.original(path)?;
            loader(&file.to_string_lossy(), edge, with).map_err(|e| worded(e, &file, path))
        }) as FileLoader);

        let prev = media.denoise.loader.clone();
        let st = store.clone();
        media.denoise.loader = Some(Arc::new(move |path: &str, edge: usize, spec: &crate::media::DenoiseSpec, with: crate::media::RawDecode<'_>| {
            if !is_bucket_path(path) {
                return match &prev {
                    Some(p) => p(path, edge, spec, with),
                    None => Err(format!("no decoder available for {path}")),
                };
            }
            let (file, _lease) = st.original(path)?;
            fs_pair(&file.to_string_lossy(), edge, spec, with).map_err(|e| worded(e, &file, path))
        }) as PairLoader);

        // bytes of the whole file (export of the original, Convert to DNG, Photo Merge, all metadata): as a full decode
        let prev = media.file_bytes.clone();
        let st = store.clone();
        media.file_bytes = Some(Arc::new(move |path: &str| {
            if !is_bucket_path(path) {
                return match &prev {
                    Some(p) => p(path),
                    None => crate::read_file::read_regular(path, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}")),
                };
            }
            let (file, _lease) = st.original(path)?;
            crate::read_file::read_regular(&file, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}"))
        }));

        // import: part of the file when the ranged probe can describe it, else the whole original (downloaded: an
        // import is asked for, whatever thread probes)
        let prev = media.header_probe.clone();
        let st = store.clone();
        media.header_probe = Some(Arc::new(move |path: &str| {
            if is_bucket_path(path) {
                return st.ranged_probe(path);
            }
            prev.as_ref().and_then(|p| p(path))
        }) as HeaderProbe);

        let prev = media.file_probe.clone();
        let st = store.clone();
        media.file_probe = Some(Arc::new(move |path: &str| {
            if !is_bucket_path(path) {
                return match &prev {
                    Some(p) => p(path),
                    None => Err(format!("{path}: no file system")),
                };
            }
            let was_local = st.is_local(path);
            let (file, _lease) = st.labelled(&label("probe", path), || st.fetch(path))?;
            let mut info = fs_probe(&file.to_string_lossy()).map_err(|e| worded(e, &file, path))?;
            // the object's time, not the cache file's
            info.file_modified = st.modified_of(path);
            st.note_whole_probe(path, if was_local { 0 } else { info.file_size }, info.file_size);
            Ok(info)
        }) as FileProbe);

        let uploads = super::Uploads::new(store.clone(), self.activity.clone());
        store.register_upload_queue(Arc::new(uploads.clone()));
        self.bucket_uploads = Some(uploads);
        self.bucket = Some(store);
        self.reload_buckets();
    }

    /// The approvals file of this computer ([`super::approvals`]).
    pub fn bucket_approvals_file(&self) -> Option<std::path::PathBuf> {
        self.bucket_machine().0.map(|d| super::approvals::file_in(&d))
    }

    /// The ids of the library's references this computer hasn't approved as they are now.
    pub fn unapproved_bucket_refs(&self) -> Vec<String> {
        // (a library not on disk has no approvals in the file: each is given in its session)
        let library = super::approvals::library_key(self);
        let file = self.bucket_approvals_file();
        self.bucket_refs
            .iter()
            .filter(|r| !file.as_deref().zip(library.as_deref()).is_some_and(|(f, l)| super::approvals::is_approved(f, l, r)))
            .map(|r| r.id.clone())
            .collect()
    }

    /// Record `r` (one of the library's references) as approved on this computer and use it.
    pub fn approve_bucket_ref(&mut self, r: &super::BucketRef) -> Result<(), String> {
        // (a library not on disk: approved for this session only)
        if let Some(library) = super::approvals::library_key(self) {
            let file = self.bucket_approvals_file().ok_or("no settings folder on this computer to keep the approval in")?;
            super::approvals::approve(&file, &library, r)?;
        }
        self.bucket_unapproved.retain(|id| *id != r.id);
        Ok(())
    }

    /// This computer's folder for its own bucket files, and whether the host chose it ([`super::machine::machine_dir`]).
    pub fn bucket_machine(&self) -> (Option<std::path::PathBuf>, bool) {
        super::machine::machine_dir(self.bucket_machine_dir.as_deref(), self.bucket_cache_dir.as_deref())
    }

    /// Hand the library's bucket references and cache settings to the session's store (after a library opened, or a
    /// reference or setting changed). No effect without [`crate::Session::with_bucket`].
    pub fn reload_buckets(&mut self) {
        let Some(store) = &self.bucket else { return };
        let approved: Vec<super::BucketRef> = self.bucket_refs.iter().filter(|r| !self.bucket_unapproved.contains(&r.id)).cloned().collect();
        store.set_references(&approved);
        store.set_unapproved(&self.bucket_unapproved);
        let dir = self.bucket_cache_dir.clone().or_else(super::cache_root);
        let (machine, host) = self.bucket_machine();
        store.configure_cache(dir, super::machine::cache_limit_mb(machine.as_deref(), host).0);
        let (per_file, per_folder) = super::machine::max_unprompted_download_mb(machine.as_deref());
        store.set_max_unprompted_download(per_file.0.saturating_mul(1 << 20), per_folder.0.saturating_mul(1 << 20));
        store.configure_pending_in(
            super::pending::pending_root(machine.as_deref(), host),
            machine.as_deref().map(|m| m.join(super::pending::MADE_LIST)),
        );
        // originals pinned for their upload resume (or wait, saying why) with this library's references
        if let Some(u) = &self.bucket_uploads {
            u.reload(true);
        }
        // what was answered before is stale: ask the probe again
        let probe = self.media.availability.probe();
        self.media.availability.set_probe(probe);
    }
}

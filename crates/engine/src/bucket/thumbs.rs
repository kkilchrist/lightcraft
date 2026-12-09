//! Grid thumbnails kept when photos are added from a bucket or imported into one, while the bytes are in hand: so a
//! photo whose original later leaves the cache of originals still has its thumbnail without a request
//! ([`KeepThumbnails`]). They go into the library's thumbnail cache, the one the grid reads, at every grid size.

use std::collections::BTreeMap;
use std::sync::Arc;

use lightcraft_catalog::PhotoId;
use lightcraft_preview::PreviewCache;
use serde_json::{Value, json};

use super::BucketStore;
use crate::Session;
use crate::media::{QuickJob, QuickSource, RenderJob, THUMB_SIZES};

/// One photo's thumbnail to make: the largest grid size's job (and its quick job, for an unedited raw), and where
/// each grid size is kept.
struct One {
    id: PhotoId,
    path: String,
    quick: Option<QuickJob>,
    job: RenderJob,
    /// Per grid size: its long edge, the cache, the render's key and the embedded preview's key.
    sizes: Vec<(usize, Arc<PreviewCache>, lightcraft_preview::Hash128, lightcraft_preview::Hash128)>,
}

/// The thumbnails of photos just added or imported. [`KeepThumbnails::new`] sets them up on the session's thread (no
/// file is read); [`KeepThumbnails::run`] makes and keeps them on any thread.
pub struct KeepThumbnails {
    store: Arc<BucketStore>,
    photos: Vec<One>,
}

impl KeepThumbnails {
    /// For photos `ids` of the session's catalog whose originals are in a bucket. Photos in no bucket, videos and
    /// photos without a thumbnail cache are left out.
    pub fn new(s: &mut Session, ids: &[u64]) -> Option<KeepThumbnails> {
        let store = s.bucket.clone()?;
        let mut photos = Vec::new();
        for &raw in ids {
            let id = PhotoId(raw);
            let Some(path) = s.catalog.photo(id).and_then(|p| match &p.source {
                lightcraft_catalog::Source::File { path } if super::is_bucket_path(path) => Some(path.clone()),
                _ => None,
            }) else {
                continue;
            };
            let mut sizes = Vec::new();
            for &b in THUMB_SIZES.iter() {
                if let Some((cache, key)) = s.thumb_job(id, b).and_then(|j| j.cache) {
                    sizes.push((b, cache, key, crate::media::embedded_thumb_key(key)));
                }
            }
            let largest = THUMB_SIZES[THUMB_SIZES.len() - 1];
            // (made here, not kept-only: the thumbnail is being made)
            let Some(job) = s.thumb_job(id, largest).map(|j| RenderJob { cache_only: None, ..j }) else { continue };
            if sizes.is_empty() {
                continue;
            }
            let quick = s.quick_thumb_job(&job);
            photos.push(One { id, path, quick, job, sizes });
        }
        Some(KeepThumbnails { store, photos })
    }

    /// Make and keep each thumbnail: from the original on this computer when it is here (no request), else from ranged
    /// reads only (a raw's embedded preview, a HEIF's thumbnail; never a whole download). Per photo id:
    /// `{stored, source?: cached|embedded|rendered, bytesDown, error?}`.
    pub fn run(self) -> BTreeMap<u64, Value> {
        let mut out = BTreeMap::new();
        for one in self.photos {
            let local = self.store.is_local(&one.path);
            let before = self.store.stats(false).0.total.bytes_down;
            let make = move || match one.quick {
                Some(q) => q.run(),
                None => one.job.run(),
            };
            let r = if local { make() } else { super::without_downloads(|| crate::memory::in_background(make)) };
            let bytes = self.store.stats(false).0.total.bytes_down.saturating_sub(before);
            // (the add's readers of this object are done: its fetched bytes go)
            self.store.release_shared(std::slice::from_ref(&one.path));
            let v = match r.rendered {
                Ok(img) => {
                    let source = match r.quick {
                        Some(QuickSource::Cached) => "cached",
                        Some(QuickSource::Embedded) => "embedded",
                        Some(QuickSource::Small) | None => "rendered",
                    };
                    // every grid size, under the key the grid looks for: the camera's JPEG as the grid keeps it, a
                    // render as a render (what was already kept stays)
                    if source != "cached" {
                        for (edge, cache, render, embedded) in &one.sizes {
                            // (a picture smaller than the size is kept as it is, as the grid shows it)
                            let fit = crate::media::fit_cached(&img.image, *edge, *edge).unwrap_or_else(|| img.image.clone());
                            let key = if source == "embedded" { *embedded } else { *render };
                            cache.put_deferred_at(cache.generation(), key, Arc::new(fit));
                        }
                    }
                    json!({"stored": true, "source": source, "bytesDown": bytes})
                }
                Err(e) => json!({"stored": false, "bytesDown": bytes, "error": e}),
            };
            out.insert(one.id.0, v);
        }
        // (what the add learned of its objects is kept for later sessions)
        self.store.flush_objects();
        out
    }
}

/// Put each file's thumbnail report (`thumbs`, from [`KeepThumbnails::run`]) into `result["files"]` as `thumbnail`,
/// matched by photo id.
pub fn merge_thumbnails(result: &mut Value, thumbs: &BTreeMap<u64, Value>) {
    if let Some(files) = result.get_mut("files").and_then(Value::as_array_mut) {
        for f in files {
            if let Some(t) = f["id"].as_u64().and_then(|id| thumbs.get(&id)) {
                f["thumbnail"] = t.clone();
            }
        }
    }
}

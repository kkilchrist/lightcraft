//! Smart Previews made by themselves whenever a bucket original is on this computer whole, so it never has to be
//! downloaded again just to be looked at or edited. Every whole download ends in [`BucketStore::fetch_as`], which
//! lists the arrival ([`BucketStore::note_arrival`]) and does no more; an import into a bucket lists the copies
//! waiting for their upload. Whoever drains the list gives the photo its content hash when it has none (a photo added
//! by ranged reads) and then its Smart Preview, written once, under the name that hash gives.
//!
//! In three steps, as [`crate::cmd::recheck`]: [`collect`] says what to look at (the session's thread, no file-system
//! call), [`Arrivals::work`] reads the files (any thread but the window's, never downloading), and [`Arrivals::apply`]
//! fills the hashes (LightCraft's own bookkeeping: journaled, not an undo step) and starts the build. The window
//! drains on its frame tick; `bucket.fetch`, `bucket.add` and `bucket.import` drain as they end ([`drain`]), for
//! sessions without a window.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use lightcraft_catalog::{Op, Photo, PhotoId, Source};
use serde_json::{Value, json};

use super::{BucketStore, Lease, is_bucket_path};
use crate::cmd::previews::{self, LocalSmartBuild};
use crate::{Result, Session};

/// What [`Arrivals::work`] found for one original.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Found {
    /// Not looked at, or no longer on this computer (evicted before its turn): nothing is done, nothing downloaded.
    Gone,
    /// A complete Smart Preview of this content is there already (made here before, or from another file of the
    /// same bytes).
    Existing,
    /// Its Smart Preview was under the name its location gave: moved to the name its content gives.
    Renamed,
    /// It has none: to build.
    Build,
}

struct Item {
    path: String,
    /// The photo as it was collected (a virtual copy's original when there is one).
    photo: Photo,
    /// Every photo of this original that has no content hash yet.
    hashless: Vec<PhotoId>,
    hash: Option<String>,
    lease: Option<Lease>,
    found: Found,
    /// Where the photo's denoised picture would be and the model it is by, and the same for its AI Defringe
    /// correction: files named by the photo's content key, which the hash fill changes.
    denoise: Option<(PathBuf, String)>,
    defringe: Option<(PathBuf, String)>,
    /// A file named by the content key was kept under the new name.
    moved: bool,
}

/// Originals on this computer to look at: see the module.
pub struct Arrivals {
    store: Arc<BucketStore>,
    smart_dir: Option<PathBuf>,
    items: Vec<Item>,
}

fn file_of(p: &Photo) -> Option<&str> {
    match &p.source {
        Source::File { path } => Some(path),
        _ => None,
    }
}

/// Whether the window should drain now: something arrived, and a Smart Preview build would start at once (while one
/// runs or waits the arrivals stay listed, so they are built together, with one row).
/// (Nor while a denoised picture is being made: it will be named by the photo's content key as it was when that
/// work started, so the hash is filled after, and the picture moved with it.)
pub fn ready(s: &Session) -> bool {
    s.bucket.as_ref().is_some_and(|b| b.has_arrivals()) && previews::smart_slot_free(s) && !s.denoise_running()
}

/// The arrivals listed, and `ids`' originals that are on this computer (for a command that waits for theirs), taken
/// off the list. No file-system call. `None`: nothing to look at.
pub fn collect(s: &mut Session, ids: &[PhotoId]) -> Option<Arrivals> {
    let store = s.bucket.clone()?;
    let mut paths: HashSet<String> = store.take_arrivals().into_iter().collect();
    for id in ids {
        if let Some(path) = s.catalog.photo(*id).and_then(|p| file_of(p))
            && is_bucket_path(path)
            && store.is_local(path)
        {
            paths.insert(path.to_string());
        }
    }
    if paths.is_empty() {
        return None;
    }
    let mut items: HashMap<&str, Item> = HashMap::new();
    for p in s.catalog.photos() {
        let Source::File { path } = &p.source else { continue };
        let Some(known) = paths.get(path.as_str()) else { continue };
        let item = items.entry(known.as_str()).or_insert_with(|| Item {
            path: path.clone(),
            photo: Photo::clone(p),
            hashless: Vec::new(),
            hash: None,
            lease: None,
            found: Found::Gone,
            denoise: None,
            defringe: None,
            moved: false,
        });
        // (the photo itself rather than a copy of it or one in the trash, when there is one)
        if p.copy_of.is_none() && !p.deleted && (item.photo.copy_of.is_some() || item.photo.deleted) {
            item.photo = Photo::clone(p);
        }
        if p.content_hash.is_none() {
            item.hashless.push(p.id);
        }
    }
    // (an original no photo is of yet, a probe's before its add, is listed again by the add)
    let mut items: Vec<Item> = items.into_values().collect();
    items.sort_by_key(|i| i.photo.id);
    let defringe = s.aidefringe_kept();
    for it in items.iter_mut().filter(|it| it.photo.content_hash.is_none()) {
        it.denoise = s.denoise_product_of(&it.photo);
        it.defringe = defringe.clone();
    }
    (!items.is_empty()).then(|| Arrivals { store, smart_dir: s.media.smart_dir.clone(), items })
}

impl Arrivals {
    /// Tests: have every photo that gets its hash keep a denoised picture by the model with `fingerprint` in `dir`
    /// (as a session with a denoiser and a raw it can denoise plans by itself in [`collect`]).
    #[cfg(test)]
    pub(crate) fn with_denoise_products(mut self, dir: &std::path::Path, fingerprint: &str) -> Self {
        for it in self.items.iter_mut().filter(|it| it.photo.content_hash.is_none()) {
            it.denoise = Some((dir.to_path_buf(), fingerprint.to_string()));
        }
        self
    }

    /// Read each original that is still here: its content hash when the photo has none (the hash an import
    /// computes; the SHA-256 of the object was checked as it was downloaded, [`BucketStore::fetch_as`], so the file is
    /// read once here), and whether its Smart Preview is there. Never on the window's thread, never downloading; the
    /// originals are held in the cache from here until the build ends.
    pub fn work(&mut self) {
        if super::off_window_thread("reading an original that arrived").is_err() {
            return;
        }
        super::without_downloads(|| {
            for it in &mut self.items {
                let Some((file, lease)) = self.store.local_file(&it.path) else { continue };
                it.lease = Some(lease);
                // (the file the photo describes: another size is another version, which Reload from Disk takes)
                let same = std::fs::metadata(&file).is_ok_and(|m| m.len() == it.photo.file_size);
                if !it.hashless.is_empty() && same {
                    it.hash = crate::cmd::missing::file_hash(&file.to_string_lossy());
                }
                let mut named = it.photo.clone();
                if named.content_hash.is_none() {
                    named.content_hash = it.hash.clone();
                }
                // what else is a file named by the photo's content key, and can only be made again from the
                // original (a denoised picture, an AI Defringe correction): kept under the new name, like the Smart
                // Preview below
                if named.content_hash != it.photo.content_hash {
                    if let Some((dir, fingerprint)) = &it.denoise {
                        it.moved |= crate::denoise::move_product(dir, fingerprint, &it.photo, &named);
                    }
                    if let Some((dir, model)) = &it.defringe {
                        it.moved |= crate::aidefringe::move_correction(dir, model, &it.photo, &named);
                    }
                }
                let Some(dir) = &self.smart_dir else { continue };
                it.found = if crate::smart::is_valid(&crate::smart::file_path(dir, &named)) {
                    Found::Existing
                } else if previews::move_smart(dir, &it.photo, &named) {
                    Found::Renamed
                } else {
                    Found::Build
                };
            }
        });
    }

    /// Fill the content hashes found (a photo that changed meanwhile is left), then build the Smart Previews that
    /// are missing: in the background, on the Smart Preview row of the activity stack, or with `wait` as a
    /// [`LocalSmartBuild`] for the caller to run off the window's thread and add to the answer ([`built`]).
    /// → `{hashed, existing, renamed, building, failed}` (ids).
    pub fn apply(self, s: &mut Session, wait: bool) -> Result<(Value, Option<LocalSmartBuild>)> {
        let ids = |v: &[PhotoId]| v.iter().map(|i| i.0).collect::<Vec<_>>();
        let (mut ops, mut hashed) = (Vec::new(), Vec::new());
        let (mut existing, mut renamed, mut build, mut held, mut again) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut moved = Vec::new();
        for it in self.items {
            if it.moved {
                moved.push(it.photo.id);
            }
            let current = |p: &Photo| file_of(p) == Some(it.path.as_str()) && p.file_size == it.photo.file_size;
            if let Some(hash) = &it.hash {
                for id in &it.hashless {
                    let Some(p) = s.catalog.photo(*id).filter(|p| p.content_hash.is_none() && current(p)) else { continue };
                    ops.push(Op::SetContent {
                        id: *id,
                        width: p.width,
                        height: p.height,
                        file_size: p.file_size,
                        content_hash: Some(hash.clone()),
                        preview_only: p.preview_only.clone(),
                        preview_checked: p.preview_checked.clone(),
                    });
                    hashed.push(*id);
                }
            }
            if !s.catalog.photo(it.photo.id).is_some_and(|p| current(p)) {
                continue;
            }
            match it.found {
                Found::Gone => {}
                Found::Existing => existing.push(it.photo.id),
                Found::Renamed => renamed.push(it.photo.id),
                Found::Build => {
                    build.push(it.photo.id);
                    held.extend(it.lease);
                    again.push(it.path);
                }
            }
        }
        if !ops.is_empty() {
            // (bookkeeping: the same file, now named by its content. Not `Session::apply`, whose SetContent means
            // "the file was replaced" and drops the photo's faces and decoded sources)
            s.apply_system(Op::Batch { ops })?;
        }
        // (the denoised pictures and corrections kept under their photos' new names are found there from now on)
        if !moved.is_empty() {
            s.denoise_products_changed();
            for id in &moved {
                s.aidefringe_forget(*id);
            }
        }
        let mut v = json!({"hashed": ids(&hashed), "existing": ids(&existing), "renamed": ids(&renamed), "building": ids(&build), "failed": []});
        if !moved.is_empty() {
            v["productsKept"] = json!(ids(&moved));
        }
        if build.is_empty() {
            return Ok((v, None));
        }
        if wait {
            return Ok((v, LocalSmartBuild::new(s, &build, held)));
        }
        // (should a build that is asked for take this one's place, what it didn't build is listed again: the next
        // drain finds the ones it did build there, and builds the rest)
        let (store, relist) = (self.store.clone(), again.clone());
        let listed_again = Box::new(move || relist.iter().for_each(|path| store.note_arrival(path)));
        if let Err(e) = previews::smart_local(s, &build, held, listed_again) {
            // (a build started meanwhile: they wait on the list for the next drain)
            log::info!("smart previews of arrived originals wait: {e}");
            for path in &again {
                self.store.note_arrival(path);
            }
            v["building"] = json!([]);
            v["waiting"] = json!(ids(&build));
        }
        Ok((v, None))
    }
}

/// Add what a waited-for build answered ([`LocalSmartBuild::run`]) to [`Arrivals::apply`]'s answer:
/// → `{hashed, existing, renamed, built, failed}`.
pub fn built(v: &mut Value, run: &Value) {
    let failed: HashSet<u64> = run["failed"].as_array().into_iter().flatten().filter_map(|f| f[0].as_u64()).collect();
    let all_failed = run["failed"].as_array().is_some_and(|f| f.iter().any(|f| f[0].is_null()));
    let built: Vec<Value> = v["building"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|id| !all_failed && !id.as_u64().is_some_and(|i| failed.contains(&i)))
        .cloned()
        .collect();
    v["built"] = json!(built);
    v["failed"] = run["failed"].clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("building");
    }
}

/// All three steps at once, for a session without a window (the CLI, MCP, tests), at the end of a command that
/// brought originals here: `ids` are that command's photos. With `wait` the answer comes once the Smart Previews are
/// there; else they are built in the background. `Null` when there was nothing to do; never on the window's thread
/// (the window drains on its frame tick).
pub fn drain(s: &mut Session, ids: &[PhotoId], wait: bool) -> Value {
    if super::on_window_thread() {
        return Value::Null;
    }
    let Some(mut arrivals) = collect(s, ids) else { return Value::Null };
    arrivals.work();
    match arrivals.apply(s, wait) {
        Ok((mut v, build)) => {
            if let Some(b) = build {
                built(&mut v, &b.run());
            } else if wait {
                built(&mut v, &json!({"failed": []}));
            }
            v
        }
        Err(e) => json!({"error": e.to_string()}),
    }
}

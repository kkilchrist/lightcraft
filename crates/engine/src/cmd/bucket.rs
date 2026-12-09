//! Bucket commands (`docs/bucket-originals.md`): connect a library to a bucket, list it, add its photos without
//! downloading them, and look after the local cache of originals. Everything a panel does with a bucket goes through
//! these, so the CLI and MCP can do it too.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use lightcraft_catalog::{PhotoId, Source};
use serde_json::{Value, json};

use super::{CommandSpec, bad, cmd, str_param};
use crate::bucket::{BucketRef, BucketStore, Location, valid_prefix, valid_ref_id};
use crate::{EngineError, Result, Session};

/// The most objects `bucket.list` and `bucket.add` take from one listing.
const MAX_OBJECTS: usize = 10_000;

/// Enabled when the session reads buckets ([`Session::with_bucket`]).
fn has_bucket(s: &Session) -> std::result::Result<(), String> {
    if s.bucket.is_some() { Ok(()) } else { Err("this session doesn't read buckets".into()) }
}

fn store(s: &Session, c: &str) -> Result<Arc<BucketStore>> {
    s.bucket.clone().ok_or_else(|| bad(c, "this session doesn't read buckets"))
}

/// The reference named by `ref` (or `id`).
fn reference(s: &Session, p: &Value, c: &str) -> Result<BucketRef> {
    let id = str_param(p, "ref").or_else(|| str_param(p, "id")).ok_or_else(|| bad(c, "missing `ref` (a bucket reference id: bucket.references)"))?;
    s.bucket_refs.iter().find(|r| r.id == id).cloned().ok_or_else(|| bad(c, format!("no bucket reference `{id}` in this library")))
}

/// Save the library's prefs; when that fails, put back what `undo` restores (nothing half-changed stays in memory).
fn save_or_restore(s: &mut Session, undo: impl FnOnce(&mut Session)) -> Result<()> {
    match s.save_prefs() {
        Ok(()) => Ok(()),
        Err(e) => {
            undo(s);
            Err(e)
        }
    }
}

/// A bucket that couldn't be reached, refused the request or doesn't have what was asked for: not the caller's
/// parameters ([`crate::ErrorKind::Other`], or `Cancelled`), with the bucket's own words (the sentinels, such as
/// [`crate::bucket::BUCKET_OFFLINE`], stay whole in the message).
fn bucket_error(cmd: &str, e: String) -> EngineError {
    if e == crate::bucket::BUCKET_CANCELLED { EngineError::Cancelled(format!("{cmd}: {e}")) } else { EngineError::Other(format!("{cmd}: {e}")) }
}

fn mb(bytes: u64) -> f64 {
    (bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0
}

use crate::bucket::downloads_agreed;

/// What reading the originals of photos `ids` would download whole now (those in a bucket and not on this computer):
/// how many and how many bytes, and which of this computer's limits that is over, if any. For a window, which asks
/// before it starts such an action; on its thread a size not known yet counts as 0 (no request there).
pub fn download_need_of(s: &Session, ids: &[PhotoId]) -> (usize, u64, Option<crate::bucket::DownloadLimit>) {
    let Some(store) = s.bucket.as_ref() else { return (0, 0, None) };
    let (paths, sizes) = crate::bucket::catalog_sizes(s, ids);
    let need = store.download_need(&paths, &|path| sizes.get(path).copied());
    (need.files.len(), need.bytes, store.limit_hit(&need))
}

/// The photos of the library whose original is under reference `id`.
fn photos_of(s: &Session, id: &str) -> usize {
    s.catalog.photos().filter(|p| matches!(&p.source, Source::File { path } if Location::parse(path).is_some_and(|l| l.reference == id))).count()
}

/// What `bucket.connect` with `p` checks by listing (its id, read profile and prefix), and the store that lists: a
/// window lists with it on a worker first ([`BucketStore::check_reference`]), so the command then lists nothing on the
/// window's thread.
pub fn connect_check(s: &Session, p: &Value) -> Result<(Arc<BucketStore>, BucketRef)> {
    const C: &str = "bucket.connect";
    let store = store(s, C)?;
    let id = str_param(p, "id").map(str::trim).ok_or_else(|| bad(C, "missing `id`"))?;
    let read_profile = str_param(p, "readProfile").map(str::trim).filter(|v| !v.is_empty()).ok_or_else(|| bad(C, "missing `readProfile`"))?;
    let mut prefix = str_param(p, "prefix").map(|v| v.trim().trim_start_matches('/').to_string()).unwrap_or_default();
    if !prefix.is_empty() && !prefix.ends_with('/') {
        prefix.push('/');
    }
    Ok((store, BucketRef { id: id.to_string(), read_profile: read_profile.to_string(), prefix, ..Default::default() }))
}

fn connect(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.connect";
    let store = store(s, C)?;
    let id = str_param(p, "id").map(str::trim).ok_or_else(|| bad(C, "missing `id`"))?;
    if !valid_ref_id(id) {
        return Err(bad(C, "`id` must be 1 to 32 of a-z, 0-9 and -"));
    }
    let read_profile = str_param(p, "readProfile").map(str::trim).filter(|v| !v.is_empty()).ok_or_else(|| bad(C, "missing `readProfile`"))?;
    let text = |k: &str| str_param(p, k).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
    let mut r = BucketRef {
        id: id.to_string(),
        provider: text("provider").unwrap_or_default(),
        endpoint: text("endpoint"),
        region: text("region"),
        bucket: text("bucket").unwrap_or_default(),
        prefix: str_param(p, "prefix").map(|v| v.trim().trim_start_matches('/').to_string()).unwrap_or_default(),
        read_profile: read_profile.to_string(),
        write_profile: text("writeProfile"),
    };
    if !r.prefix.is_empty() && !r.prefix.ends_with('/') {
        r.prefix.push('/');
    }
    // The read profile on this computer says where the bucket is; the reference records it (for display and for the
    // check when the library is opened elsewhere). What the call states is only checked against the profile.
    if !valid_prefix(&r.prefix) {
        return Err(bad(C, "`prefix` must not start with `/` or hold `.`, `..` or control characters"));
    }
    let file = store.credentials_file().ok_or_else(|| bad(C, "no credentials file: set LIGHTCRAFT_BUCKET_CREDENTIALS"))?;
    let profile = lightcraft_bucket::load_profile(Some(&file), read_profile).map_err(|e| bad(C, format!("credentials: {e}")))?;
    let stated = r.clone();
    r.provider = profile.provider.name().to_string();
    r.bucket = profile.bucket.clone();
    r.region = Some(profile.region.clone()).filter(|v| !v.is_empty());
    r.endpoint = profile.endpoint.clone();
    let checked = BucketRef {
        // (what the call doesn't state is the profile's, recorded as such)
        provider: Some(stated.provider.clone()).filter(|v| !v.is_empty()).unwrap_or_else(|| r.provider.clone()),
        bucket: Some(stated.bucket.clone()).filter(|v| !v.is_empty()).unwrap_or_else(|| r.bucket.clone()),
        // (an endpoint the call doesn't state isn't checked)
        endpoint: stated.endpoint.clone().or_else(|| r.endpoint.clone()),
        ..r.clone()
    };
    crate::bucket::check_against_profile(&checked, &file).map_err(|e| bad(C, e))?;
    if stated.region.as_deref().is_some_and(|g| Some(g) != r.region.as_deref()) {
        return Err(bad(C, format!("bucket reference '{}' doesn't match the credentials profile '{read_profile}' on this computer (region)", r.id)));
    }
    if let Some(w) = &r.write_profile {
        lightcraft_bucket::load_profile(Some(&file), w).map_err(|e| bad(C, format!("credentials (writeProfile): {e}")))?;
    }
    // (listed already when a window checked it a moment ago, off its UI thread)
    let (folders, objects) = match store.take_recent_check(&r) {
        Some(seen) => seen,
        None => store.check_reference(&r).map(|page| (page.common_prefixes.len(), page.objects.len())).map_err(|e| bucket_error(C, e))?,
    };
    let before = s.bucket_refs.clone();
    s.bucket_refs.retain(|o| o.id != r.id);
    s.bucket_refs.push(r.clone());
    s.bucket_refs.sort_by(|a, b| a.id.cmp(&b.id));
    save_or_restore(s, |s| s.bucket_refs = before)?;
    // connecting on this computer is its approval of the reference
    s.approve_bucket_ref(&r).map_err(|e| EngineError::Other(format!("{C}: {e}")))?;
    s.reload_buckets();
    Ok(json!({
        "reference": r,
        "display": r.display(&r.prefix),
        "folders": folders,
        "objects": objects,
    }))
}

fn disconnect(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.disconnect";
    let r = reference(s, p, C)?;
    let before = s.bucket_refs.clone();
    s.bucket_refs.retain(|o| o.id != r.id);
    save_or_restore(s, |s| s.bucket_refs = before)?;
    if let Some(file) = s.bucket_approvals_file()
        && let Some(library) = crate::bucket::approvals::library_key(s)
        && let Err(e) = crate::bucket::approvals::forget(&file, &library, &r.id)
    {
        log::warn!("bucket.disconnect: {e}");
    }
    s.bucket_unapproved.retain(|id| *id != r.id);
    s.reload_buckets();
    Ok(json!({"removed": r.id, "photos": photos_of(s, &r.id)}))
}

/// Approve one of the library's references on this computer as it is recorded (a library opened here for the first
/// time, or one whose prefs.json changed): checked against the credentials profiles it names, without a request.
fn approve(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.approve";
    let r = reference(s, p, C)?;
    let file =
        s.bucket.as_ref().and_then(|st| st.credentials_file()).ok_or_else(|| bad(C, "no credentials file: set LIGHTCRAFT_BUCKET_CREDENTIALS"))?;
    crate::bucket::check_against_profile(&r, &file).map_err(|e| bad(C, e))?;
    // (an upload profile that isn't on this computer at all doesn't stand in the way of reading: uploads wait, saying
    // so, until it is; one that is here and can't be used is refused as before)
    if let Some(w) = r.write_profile.as_deref().filter(|w| crate::bucket::missing_keys(&file, w).is_none()) {
        lightcraft_bucket::load_profile(Some(&file), w).map_err(|e| bad(C, format!("credentials (writeProfile): {e}")))?;
    }
    s.approve_bucket_ref(&r).map_err(|e| EngineError::Other(format!("{C}: {e}")))?;
    s.reload_buckets();
    Ok(json!({"approved": r.id, "reference": r, "display": r.display(&r.prefix)}))
}

fn references(s: &mut Session, _: &Value) -> Result<Value> {
    let store = s.bucket.clone();
    let refs: Vec<Value> = s
        .bucket_refs
        .iter()
        .map(|r| {
            let mut v = serde_json::to_value(r).unwrap_or_default();
            v["display"] = json!(r.display(&r.prefix));
            v["photos"] = json!(photos_of(s, &r.id));
            v["offline"] = json!(store.as_ref().is_some_and(|st| st.in_backoff(&r.id)));
            v["needsApproval"] = json!(s.bucket_unapproved.contains(&r.id));
            // (read from the credentials file now, without a request: `present`, or why this computer has none)
            let keys = store.as_ref().and_then(|st| st.look_for_keys(r));
            v["keys"] = keys.map_or(json!("present"), |k| json!(k));
            v
        })
        .collect();
    let file = store.as_ref().and_then(|st| st.credentials_file()).or_else(crate::bucket::credentials_path);
    // section names only: never a value of the file
    let profiles: Vec<String> =
        file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()).and_then(|t| lightcraft_bucket::profile_names(&t).ok()).unwrap_or_default();
    Ok(json!({
        "references": refs,
        "credentialsFile": file.map(|f| f.to_string_lossy().into_owned()),
        "profiles": profiles,
    }))
}

/// Where a credentials profile sends requests, for a connect form to show before anything is saved: the profile is the
/// only authority on it (see `bucket.connect`). Names and addresses only: never a key or a secret.
fn profile(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.profile";
    let name =
        str_param(p, "name").map(str::trim).filter(|v| !v.is_empty()).ok_or_else(|| bad(C, "missing `name` (a section of the credentials file)"))?;
    let file = s.bucket.as_ref().and_then(|st| st.credentials_file()).or_else(crate::bucket::credentials_path);
    let file = file.ok_or_else(|| bad(C, "no credentials file: set LIGHTCRAFT_BUCKET_CREDENTIALS"))?;
    let profile = lightcraft_bucket::load_profile(Some(&file), name).map_err(|e| bad(C, format!("credentials: {e}")))?;
    let r = BucketRef {
        provider: profile.provider.name().to_string(),
        bucket: profile.bucket.clone(),
        region: Some(profile.region.clone()).filter(|v| !v.is_empty()),
        endpoint: profile.endpoint.clone(),
        ..Default::default()
    };
    Ok(json!({
        "name": name,
        "provider": r.provider,
        "bucket": r.bucket,
        "region": r.region,
        "endpoint": r.endpoint,
        "display": r.display(""),
    }))
}

/// Whether an object key names a photo LightCraft imports (by its extension).
fn is_photo_key(key: &str) -> bool {
    crate::import::is_supported(Path::new(key.rsplit('/').next().unwrap_or(key)))
}

fn list(s: &mut Session, p: &Value) -> Result<Value> {
    let mut job = BucketList::new(s, p)?;
    job.run();
    job.finish(s)
}

/// `bucket.list` in steps, for a window: [`Self::new`] (the session's part), [`Self::run`] (the listing, on a worker)
/// and [`Self::finish`] (the answer, with what the library holds).
pub struct BucketList {
    store: Arc<BucketStore>,
    r: BucketRef,
    prefix: String,
    recursive: bool,
    max: usize,
    listed: Option<std::result::Result<(lightcraft_bucket::ListPage, bool), String>>,
}

impl BucketList {
    pub fn new(s: &mut Session, p: &Value) -> Result<BucketList> {
        const C: &str = "bucket.list";
        let store = store(s, C)?;
        let r = reference(s, p, C)?;
        let prefix = str_param(p, "prefix").map(|v| v.trim_start_matches('/').to_string()).unwrap_or_else(|| r.prefix.clone());
        let recursive = p.get("recursive").and_then(Value::as_bool).unwrap_or(false);
        let max = p.get("max").and_then(Value::as_u64).map_or(MAX_OBJECTS, |m| (m as usize).clamp(1, MAX_OBJECTS));
        Ok(BucketList { store, r, prefix, recursive, max, listed: None })
    }

    /// List (the requests): on any thread but the window's.
    pub fn run(&mut self) {
        self.listed = Some(self.store.list_all(&self.r.id, &self.prefix, (!self.recursive).then_some('/'), self.max));
        self.store.flush_objects();
    }

    /// The answer, from the listing [`Self::run`] made.
    pub fn finish(self, s: &mut Session) -> Result<Value> {
        const C: &str = "bucket.list";
        let BucketList { store, r, prefix, listed, .. } = self;
        let (page, truncated) = listed.unwrap_or_else(|| Err("not listed".into())).map_err(|e| bucket_error(C, e))?;
        list_json(s, &store, &r, &prefix, &page, truncated)
    }
}

fn list_json(s: &Session, store: &BucketStore, r: &BucketRef, prefix: &str, page: &lightcraft_bucket::ListPage, truncated: bool) -> Result<Value> {
    let in_library: std::collections::HashMap<String, u64> = s
        .catalog
        .photos()
        .filter(|ph| !ph.deleted)
        .filter_map(|ph| match &ph.source {
            Source::File { path } if crate::bucket::is_bucket_path(path) => Some((path.clone(), ph.id.0)),
            _ => None,
        })
        .collect();
    let objects: Vec<Value> = page
        .objects
        .iter()
        .map(|o| {
            let path = Location::new(&r.id, &o.key).to_path();
            json!({
                "key": o.key,
                "name": o.key.rsplit('/').next().unwrap_or(&o.key),
                "size": o.size,
                "photo": is_photo_key(&o.key),
                "inLibrary": in_library.get(&path),
                "local": store.is_local(&path),
            })
        })
        .collect();
    Ok(json!({
        "ref": r.id,
        "prefix": prefix,
        "display": r.display(prefix),
        "folders": page.common_prefixes,
        "objects": objects,
        "truncated": truncated,
        "skippedKeys": page.skipped_keys,
    }))
}

fn add(s: &mut Session, p: &Value) -> Result<Value> {
    let mut job = BucketAdd::new(s, p)?;
    job.prepare();
    let mut v = job.finish(s)?;
    keep_thumbnails(s, &mut v);
    smart_previews(s, &mut v, &["imported", "restored"], waits(p));
    Ok(v)
}

fn waits(p: &Value) -> bool {
    p.get("wait").and_then(Value::as_bool) == Some(true)
}

/// The ids under `keys` of a bucket command's answer `v` (plain ids, or `{id}` objects).
pub fn answer_ids(v: &Value, keys: &[&str]) -> Vec<PhotoId> {
    keys.iter().flat_map(|k| v[*k].as_array().into_iter().flatten()).filter_map(|x| x.as_u64().or_else(|| x["id"].as_u64())).map(PhotoId).collect()
}

/// At the end of a command that brought originals onto this computer, in a session without a window: the Smart
/// Previews of those (and of any other original that arrived) are made ([`crate::bucket::arrivals::drain`]), in the
/// background, or before the answer with `wait`; said under `smartPreviews`.
fn smart_previews(s: &mut Session, v: &mut Value, keys: &[&str], wait: bool) {
    let r = crate::bucket::arrivals::drain(s, &answer_ids(v, keys), wait);
    if !r.is_null() {
        v["smartPreviews"] = r;
    }
}

/// Make and keep the grid thumbnails of the photos `result` (of `bucket.add` or `bucket.import`) added, each file
/// with its `thumbnail` report ([`crate::bucket::KeepThumbnails`]). A window runs the two steps itself, the second
/// off its UI thread.
pub fn keep_thumbnails(s: &mut Session, result: &mut Value) {
    let ids: Vec<u64> = result["imported"].as_array().map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default();
    if let Some(k) = crate::bucket::KeepThumbnails::new(s, &ids) {
        crate::bucket::merge_thumbnails(result, &k.run());
    }
}

/// `bucket.add` in three steps, so a window can do the requests off its UI thread: [`BucketAdd::new`] checks the
/// request and sets the import up (the session's thread, no request), [`BucketAdd::prepare`] lists the prefix when no
/// keys were given and reads each object's description (any thread: it holds no session), and [`BucketAdd::finish`]
/// adds the photos (the session's thread), answering what `bucket.add` answers. [`BucketAdd::abandon`]: another
/// library was opened meanwhile. The `bucketAdd` row on the activity stack lasts from `new` to the end and stops it.
pub struct BucketAdd {
    store: Arc<BucketStore>,
    r: BucketRef,
    /// The keys asked for, or `None` to list `prefix`.
    keys: Option<Vec<String>>,
    prefix: String,
    recursive: bool,
    job: crate::import::ImportJob,
    task: Option<crate::activity::TaskGuard>,
    cancel: Arc<AtomicBool>,
    /// The keys to add, once known, and the paths they are at.
    listed: std::result::Result<Vec<String>, EngineError>,
    import: Option<crate::import::Prepared>,
    /// `allowDownloads`: the person agreed to the whole downloads the add needs.
    agreed: bool,
    /// The library's photos in buckets when the add was set up (they are passed over, or restored, without a read).
    known: std::collections::HashSet<String>,
    /// The objects left out because they need a whole download nobody agreed to: key and size.
    needs_download: Vec<(String, Option<u64>)>,
    /// Paths that could not be read (the bucket wasn't reachable), with why: left out of the import, and failed.
    unread: Vec<(String, String)>,
    /// The limit that left them out.
    limit_hit: Option<crate::bucket::DownloadLimit>,
    /// The objects whose fetched bytes are kept between this add's readers.
    shared: SharedRanges,
}

/// The objects an add reads through one set of fetched bytes each ([`BucketStore::share_ranges`]): describing one and
/// making its thumbnail ask for no byte twice. Dropped, it lets go of the bytes of every path it still holds; the
/// photos an add made are handed on to their thumbnails ([`crate::bucket::KeepThumbnails`], which lets go of each).
struct SharedRanges {
    store: Arc<BucketStore>,
    paths: Vec<String>,
}

impl Drop for SharedRanges {
    fn drop(&mut self) {
        self.store.release_shared(&self.paths);
    }
}

impl BucketAdd {
    /// Check `p` (`bucket.add`'s params) and set the import up: no request yet.
    pub fn new(s: &mut Session, p: &Value) -> Result<BucketAdd> {
        const C: &str = "bucket.add";
        let store = store(s, C)?;
        let r = reference(s, p, C)?;
        let keys: Option<Vec<String>> = match p.get("keys") {
            Some(Value::Array(a)) => Some(
                a.iter()
                    .map(|k| {
                        k.as_str()
                            .map(|k| k.trim_start_matches('/').to_string())
                            .filter(|k| !k.is_empty())
                            .ok_or_else(|| bad(C, "`keys` must be object keys"))
                    })
                    .collect::<Result<_>>()?,
            ),
            Some(_) => return Err(bad(C, "`keys` must be a list of object keys")),
            None => None,
        };
        let prefix = str_param(p, "prefix").map(|v| v.trim_start_matches('/').to_string()).unwrap_or_else(|| r.prefix.clone());
        let recursive = p.get("recursive").and_then(Value::as_bool).unwrap_or(false);
        let preset = match str_param(p, "preset").filter(|x| !x.is_empty()) {
            Some(id) => Some(s.presets.iter().find(|x| x.id == id).cloned().ok_or_else(|| bad(C, format!("unknown preset `{id}`")))?),
            None => None,
        };
        let keywords: Vec<String> =
            p.get("keywords").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        let opts = crate::import::ImportOptions { mode: crate::import::ImportMode::Add, preset, keywords, ..Default::default() };
        let job = crate::import::ImportJob::new(s, opts)?;
        let task = s.activity.start("bucketAdd", "Adding photos from a bucket", crate::activity::Cancel::Yes);
        task.detail(&r.display(&r.prefix));
        let cancel = task.cancel_flag().unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let known = s
            .catalog
            .photos()
            .filter_map(|ph| match &ph.source {
                Source::File { path } if crate::bucket::is_bucket_path(path) => Some(path.clone()),
                _ => None,
            })
            .collect();
        Ok(BucketAdd {
            shared: SharedRanges { store: store.clone(), paths: Vec::new() },
            store,
            r,
            keys,
            prefix,
            recursive,
            job,
            task: Some(task),
            cancel,
            listed: Ok(Vec::new()),
            import: None,
            agreed: downloads_agreed(p),
            known,
            needs_download: Vec::new(),
            unread: Vec::new(),
            limit_hit: None,
        })
    }

    /// The requests, on any thread: list the prefix (when no keys were given), then read what the import needs of
    /// each object. Every object is described from part of it first (ranged reads); those that can only be described
    /// whole are downloaded after, when they add up to no more than this computer downloads without asking or the
    /// call agreed (`allowDownloads`), and are left out otherwise (`needsDownload`).
    pub fn prepare(&mut self) {
        const C: &str = "bucket.add";
        let Some(task) = self.task.as_ref() else { return };
        let keys = match self.keys.take() {
            Some(k) => Ok(k),
            None => {
                self.store.list_all(&self.r.id, &self.prefix, (!self.recursive).then_some('/'), MAX_OBJECTS).map_err(|e| bucket_error(C, e)).and_then(
                    |(page, truncated)| {
                        if truncated {
                            Err(bad(C, format!("more than {MAX_OBJECTS} objects under {}: add a narrower prefix", self.r.display(&self.prefix))))
                        } else {
                            Ok(page.objects.into_iter().map(|o| o.key).filter(|k| is_photo_key(k)).collect())
                        }
                    },
                )
            }
        };
        let keys = keys.map(|keys| {
            let paths: Vec<String> = keys.iter().map(|k| Location::new(&self.r.id, k).to_path()).collect();
            // (a photo the library has is not read)
            let fresh: Vec<String> = paths.iter().filter(|p| !self.known.contains(*p)).cloned().collect();
            let handle = task.handle();
            let total = fresh.len() as u64;
            // (each object's bytes are read once for the add: its description, then its thumbnail)
            self.store.share_ranges(&fresh);
            self.shared.paths = fresh.clone();
            // (the row counts the files and says how much was read for them so far, ranged reads and downloads)
            let read0 = self.store.bytes_read();
            let read = || handle.bytes_read(self.store.bytes_read().saturating_sub(read0));
            let (whole, unread) = self.store.probe_ahead(&fresh, &self.cancel, &|done| {
                handle.progress(done as u64, total);
                read();
            });
            // (nothing could be read of these: they are not handed to the import, whose reader would fetch each
            // whole, outside the total asked about below, once the bucket answers again. They are failed)
            let unreadable: std::collections::HashSet<String> = unread.iter().map(|(p, _)| p.clone()).collect();
            self.unread = unread;
            // (nothing in the catalog yet: an object's size is the bucket's word, asked for here)
            let need = self.store.download_need(&whole, &|_| None);
            let mut held: std::collections::HashSet<&str> = std::collections::HashSet::new();
            let _agreed = if self.agreed {
                Some(self.store.allow_downloads(&whole))
            } else {
                let (per_file, _) = self.store.max_unprompted_download();
                self.limit_hit = self.store.limit_hit(&need);
                held = match self.limit_hit {
                    // (more in all than one action downloads: every whole download waits for the answer)
                    Some(crate::bucket::DownloadLimit::PerFolder) => need.files.iter().map(|(p, _)| p.as_str()).collect(),
                    // (only the files larger than one file may be: the others are added)
                    Some(crate::bucket::DownloadLimit::PerFile) => {
                        need.files.iter().filter(|(_, size)| size.is_none_or(|n| n > per_file)).map(|(p, _)| p.as_str()).collect()
                    }
                    // (the files nothing is known of)
                    Some(crate::bucket::DownloadLimit::UnknownSize) => {
                        need.files.iter().filter(|(_, size)| size.is_none()).map(|(p, _)| p.as_str()).collect()
                    }
                    None => std::collections::HashSet::new(),
                };
                None
            };
            let (mut kept_keys, mut kept_paths) = (Vec::new(), Vec::new());
            for (key, path) in keys.into_iter().zip(&paths) {
                if unreadable.contains(path) {
                    continue;
                }
                if held.contains(path.as_str()) {
                    let size = need.files.iter().find(|(p, _)| p == path).and_then(|(_, n)| *n);
                    self.needs_download.push((key, size));
                } else {
                    kept_keys.push(key);
                    kept_paths.push(path.clone());
                }
            }
            if !kept_paths.is_empty() {
                self.import = Some(crate::import::prepare_watched(&mut self.job, &kept_paths, &self.cancel, &handle));
                read();
            }
            // (what the import didn't take: a cancelled add's)
            self.store.forget_probed(&paths);
            kept_keys
        });
        // (what was learned of the objects is kept for later sessions)
        self.store.flush_objects();
        self.listed = keys;
    }

    /// The import goes no further (another library was opened meanwhile).
    pub fn abandon(mut self) {
        self.task = None;
    }

    /// Add the photos, on the session's thread: `bucket.add`'s answer.
    pub fn finish(mut self, s: &mut Session) -> Result<Value> {
        let store = self.store.clone();
        let keys = std::mem::replace(&mut self.listed, Ok(Vec::new()))?;
        let needs_download = json!({
            "files": self.needs_download.iter().map(|(key, size)| json!({"key": key, "size": size})).collect::<Vec<_>>(),
            "bytes": self.needs_download.iter().filter_map(|(_, size)| *size).sum::<u64>(),
            "unknown": self.needs_download.iter().filter(|(_, size)| size.is_none()).count(),
            "limit": self.limit_hit.filter(|_| !self.needs_download.is_empty()).map(crate::bucket::DownloadLimit::name),
        });
        let unread: Vec<Value> = self.unread.iter().map(|(path, e)| json!({"path": path, "location": store.display(path), "error": e})).collect();
        let Some(prepared) = self.import.take() else {
            self.task = None;
            return Ok(json!({"imported": [], "duplicates": [], "failed": unread, "files": [], "routes": {}, "needsDownload": needs_download}));
        };
        let paths: Vec<String> = keys.iter().map(|k| Location::new(&self.r.id, k).to_path()).collect();
        let undo0 = s.undo.len();
        let report = crate::import::commit_job(s, &mut self.job, prepared);
        let cancelled = self.cancel.load(Ordering::Relaxed);
        self.task = None;
        let report = report?;
        let mut failed: Vec<Value> =
            report.failed.iter().map(|(path, e)| json!({"path": path, "location": store.display(path), "error": e})).collect();
        failed.extend(unread);
        let report_json = super::library::import::import_batch_done(s, report, None, None)?;
        let imported: Vec<u64> = report_json["imported"].as_array().map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default();
        let n = s.undo.len().saturating_sub(undo0);
        s.merge_undo(n, &format!("Add {} Photo{}", imported.len(), if imported.len() == 1 { "" } else { "s" }));
        // as an import: the first new photo is selected
        if let Some(f) = imported.first() {
            s.selection = crate::Selection::single(PhotoId(*f));
        }
        let by_path = photos_by_path(s);
        // (an original downloaded whole to describe it is here: its Smart Preview is made from it)
        for path in &paths {
            if by_path.get(path).is_some_and(|id| imported.contains(&id.0)) && store.is_local(path) {
                store.note_arrival(path);
            }
        }
        // (the photos added keep their fetched bytes for their thumbnails, made next; the rest let go of theirs now)
        self.shared.paths.retain(|p| !by_path.get(p).is_some_and(|id| imported.contains(&id.0)));
        let mut routes: std::collections::BTreeMap<&'static str, (u64, u64, u64)> = std::collections::BTreeMap::new();
        let files: Vec<Value> = paths
            .iter()
            .zip(&keys)
            .map(|(path, key)| {
                let route = store.probe_route(path);
                if let Some(rt) = &route {
                    let e = routes.entry(rt.route).or_default();
                    e.0 += 1;
                    e.1 += rt.bytes;
                    e.2 += rt.size;
                }
                let (sha256, warning) = store.sha256_of(path);
                let mut file = json!({
                    "key": key,
                    "path": path,
                    "location": store.display(path),
                    "id": by_path.get(path).map(|i| i.0),
                    "route": route.as_ref().map(|r| r.route),
                    "bytes": route.as_ref().map(|r| r.bytes),
                    "size": route.as_ref().map(|r| r.size),
                    "sha256": sha256.map(|s| s.json()),
                });
                if let Some(w) = warning {
                    file["sha256Warning"] = json!(w);
                }
                file
            })
            .collect();
        let routes: serde_json::Map<String, Value> = routes
            .into_iter()
            .map(|(k, (files, bytes, size))| (k.to_string(), json!({"files": files, "bytes": bytes, "objectBytes": size})))
            .collect();
        Ok(json!({
            "imported": imported,
            "duplicates": report_json["duplicates"],
            "restored": report_json.get("restored").cloned().unwrap_or(json!([])),
            "failed": failed,
            "files": files,
            "routes": routes,
            "needsDownload": needs_download,
            "cancelled": cancelled,
        }))
    }
}

/// `bucket.fetch` in three steps, so a window can download off its UI thread: [`BucketFetch::new`] picks the photos
/// (the session's thread), [`BucketFetch::run`] downloads (any thread), [`BucketFetch::finish`] answers (the session's
/// thread). The `bucketFetch` row on the activity stack stops it.
pub struct BucketFetch {
    store: Arc<BucketStore>,
    inside: Vec<(PhotoId, String)>,
    outside: Vec<u64>,
    task: Option<crate::activity::TaskGuard>,
    cancel: Arc<AtomicBool>,
    fetched: Vec<Value>,
    local: Vec<u64>,
    failed: Vec<Value>,
    /// `allowDownloads`: the person agreed to the downloads.
    agreed: bool,
    /// Why nothing was downloaded: more than this computer downloads without asking, and nobody agreed.
    refused: Option<crate::bucket::ConfirmNeed>,
    /// What the catalog records as each original's size, by path.
    sizes: std::collections::HashMap<String, u64>,
}

impl BucketFetch {
    pub fn new(s: &mut Session, p: &Value) -> Result<BucketFetch> {
        const C: &str = "bucket.fetch";
        let store = store(s, C)?;
        let (inside, outside) = bucket_targets(s, p)?;
        let (_, sizes) = crate::bucket::catalog_sizes(s, &inside.iter().map(|(id, _)| *id).collect::<Vec<_>>());
        let task = s.activity.start("bucketFetch", "Downloading originals", crate::activity::Cancel::Yes);
        let cancel = task.cancel_flag().unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        Ok(BucketFetch {
            store,
            inside,
            outside,
            task: Some(task),
            cancel,
            fetched: Vec::new(),
            local: Vec::new(),
            failed: Vec::new(),
            agreed: downloads_agreed(p),
            refused: None,
            sizes,
        })
    }

    /// The downloads, on any thread.
    pub fn run(&mut self) {
        let Some(task) = self.task.as_ref() else { return };
        let paths: Vec<String> = self.inside.iter().map(|(_, path)| path.clone()).collect();
        let _agreed = match self.store.confirm_downloads(&paths, &|path| self.sizes.get(path).copied(), self.agreed) {
            Ok(a) => a,
            Err(e) => {
                self.refused = Some(e);
                return;
            }
        };
        let n = self.inside.len() as u64;
        for (i, (id, path)) in self.inside.iter().enumerate() {
            if self.cancel.load(Ordering::Relaxed) {
                self.failed.push(json!({"id": id.0, "error": crate::bucket::BUCKET_CANCELLED}));
                continue;
            }
            task.progress(i as u64, n);
            if self.store.is_local(path) {
                self.local.push(id.0);
                continue;
            }
            let start = web_time::Instant::now();
            match self.store.fetch(path) {
                Ok((file, _lease)) => {
                    let bytes = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
                    // (its SHA-256 as now known: the bucket's own, else what this download was hashed to)
                    let sha256 = self.store.sha256_of(path).0.map(|s| s.json());
                    self.fetched.push(json!({"id": id.0, "bytes": bytes, "ms": start.elapsed().as_millis() as u64, "sha256": sha256}));
                }
                Err(e) => self.failed.push(json!({"id": id.0, "error": e})),
            }
        }
    }

    /// `bucket.fetch`'s answer, on the session's thread; its refusal when the downloads need the person's agreement.
    pub fn finish(mut self, s: &mut Session) -> Result<Value> {
        self.task = None;
        if let Some(need) = self.refused.take() {
            return Err(need.refusal("bucket.fetch"));
        }
        // (what the availability probe answered for them is stale now)
        let probe = s.media.availability.probe();
        s.media.availability.set_probe(probe);
        Ok(json!({"fetched": self.fetched, "alreadyLocal": self.local, "failed": self.failed, "notInBucket": self.outside}))
    }
}

/// What undoing `bucket.import` does, said in its result.
const IMPORT_UNDO: &str = "undo removes the photos from the library only: uploads already queued go on, and nothing in the bucket is ever deleted";

/// The longest `bucket.import` / `bucket.uploads` waits for uploads with `wait`, unless `timeoutS` says otherwise.
const WAIT_DEFAULT_S: u64 = 3600;

/// One local file of `bucket.import`, once read.
struct Local {
    source: String,
    name: String,
    /// Copied into the folder of pending uploads (hashed as it was copied), or why not.
    staged: std::result::Result<crate::bucket::pending::Staged, String>,
}

/// Copy `files` into the folder of pending uploads for `r`'s bucket at `destination`, hashing each as it is copied,
/// four at a time, counting on `task`.
/// Where [`stage_all`] stages: the reference, its bucket, the library (for people) and the import's claims.
struct StageTo<'a> {
    r: &'a BucketRef,
    destination: &'a crate::bucket::Destination,
    library: &'a str,
    claim: &'a crate::bucket::pending::Claim,
}

fn stage_all(store: &BucketStore, to: &StageTo, files: &[String], cancel: &AtomicBool, task: &crate::activity::TaskGuard) -> Vec<Local> {
    let slots: Vec<std::sync::Mutex<Option<Local>>> = files.iter().map(|_| std::sync::Mutex::new(None)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done = std::sync::atomic::AtomicUsize::new(0);
    let handle = task.handle();
    std::thread::scope(|sc| {
        for _ in 0..crate::bucket::UPLOAD_PARALLEL.min(files.len().max(1)) {
            sc.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let (Some(f), Some(slot)) = (files.get(i), slots.get(i)) else { break };
                    let name = Path::new(f).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let staged = if cancel.load(Ordering::Relaxed) {
                        Err(crate::bucket::BUCKET_CANCELLED.to_string())
                    } else {
                        store.stage_pending(Path::new(f), to.r, to.destination, to.library, to.claim, cancel)
                    };
                    *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Local { source: f.clone(), name, staged });
                    handle.progress(done.fetch_add(1, Ordering::Relaxed) as u64 + 1, files.len() as u64);
                }
            });
        }
    });
    slots
        .into_iter()
        .zip(files)
        .map(|(s, f)| {
            s.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner).unwrap_or_else(|| Local {
                source: f.clone(),
                name: String::new(),
                staged: Err(crate::bucket::BUCKET_CANCELLED.to_string()),
            })
        })
        .collect()
}

/// The non-deleted photo at each catalog path.
fn photos_by_path(s: &Session) -> std::collections::HashMap<String, PhotoId> {
    s.catalog
        .photos()
        .filter(|ph| !ph.deleted)
        .filter_map(|ph| match &ph.source {
            Source::File { path } => Some((path.clone(), ph.id)),
            _ => None,
        })
        .collect()
}

fn wait_limit(p: &Value) -> std::time::Duration {
    std::time::Duration::from_secs(p.get("timeoutS").and_then(Value::as_u64).unwrap_or(WAIT_DEFAULT_S))
}

/// One upload as `bucket.uploads` and `bucket.import` report it.
fn upload_json(store: &BucketStore, path: &str, item: &crate::bucket::pending::Item, state: &crate::bucket::JobState) -> Value {
    let mut v = serde_json::to_value(state).unwrap_or_default();
    v["path"] = json!(path);
    v["location"] = json!(store.display(path));
    v["name"] = json!(item.record.name);
    v["size"] = json!(item.record.size);
    v["batch"] = json!(item.record.batch);
    v["file"] = json!(item.file.to_string_lossy());
    v
}

fn import_upload(s: &mut Session, p: &Value) -> Result<Value> {
    let mut job = UploadImport::new(s, p)?;
    job.prepare();
    let mut v = job.finish(s)?;
    keep_thumbnails(s, &mut v);
    // (`smartPreviews: true`, from before they were made by themselves: wait for them)
    let wait = waits(p) || p.get("smartPreviews").and_then(Value::as_bool) == Some(true);
    smart_previews(s, &mut v, &["imported", "restored"], wait);
    Ok(v)
}

/// What [`UploadImport::prepare`] found and did: the files read, where each goes, what it staged, and what the import
/// read of the staged copies.
#[derive(Default)]
struct UploadPrepared {
    unreadable: usize,
    unsupported: usize,
    locals: Vec<Local>,
    /// Catalog path → the index of its local file.
    targets: Vec<(String, usize)>,
    /// The originals this import staged (and claims) in the folder of pending uploads.
    staged: Vec<crate::bucket::pending::Item>,
    failed: Vec<Value>,
    duplicates: Vec<Value>,
    /// `None`: nothing to import (cancelled, or no file to add).
    import: Option<crate::import::Prepared>,
}

/// `bucket.import` in three steps, so a window can do the slow part off its UI thread: [`UploadImport::new`] checks
/// the request and sets the import up (the session's thread), [`UploadImport::prepare`] walks the folders, copies each
/// file into this computer's folder of pending uploads (hashing it as it is read) and reads the copies for the import
/// (any thread: it holds no session), and [`UploadImport::finish`] adds the photos and queues their uploads (the
/// session's thread), answering what `bucket.import` answers. [`UploadImport::abandon`] takes the copies back when the
/// import goes no further (another library was opened meanwhile). The `bucketImport` row on the activity stack lasts
/// from `new` to the import's end and its ✕ stops the reading.
pub struct UploadImport {
    params: Value,
    store: Arc<BucketStore>,
    uploads: crate::bucket::Uploads,
    r: BucketRef,
    paths: Vec<String>,
    lib_dir: Option<std::path::PathBuf>,
    destination: crate::bucket::Destination,
    /// The library's photos by path when the import was set up.
    before: std::collections::HashMap<String, PhotoId>,
    job: crate::import::ImportJob,
    task: Option<crate::activity::TaskGuard>,
    cancel: Arc<AtomicBool>,
    prepared: UploadPrepared,
    /// Its claims on the originals it staged, until it keeps or takes back each one.
    claim: crate::bucket::pending::Claim,
}

impl UploadImport {
    /// Check `p` (`bucket.import`'s params) and set the import up: nothing is read or copied yet.
    pub fn new(s: &mut Session, p: &Value) -> Result<UploadImport> {
        const C: &str = "bucket.import";
        let store = store(s, C)?;
        let uploads = s.bucket_uploads.clone().ok_or_else(|| bad(C, "this session doesn't upload to buckets"))?;
        let r = reference(s, p, C)?;
        if r.write_profile.as_deref().is_none_or(|w| w.trim().is_empty()) {
            return Err(bad(C, format!("bucket reference '{}' has no writeProfile: connect it again with one (bucket.connect)", r.id)));
        }
        let paths: Vec<String> =
            p.get("paths").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        if paths.is_empty() {
            return Err(bad(C, "no paths (local files or folders)"));
        }
        if paths.iter().any(|x| x.trim_start().starts_with(crate::bucket::SCHEME)) {
            return Err(bad(C, "`paths` are local files or folders (bucket.add adds objects already in a bucket)"));
        }
        if store.pending_dir().is_none() {
            let why = store.pending_error().unwrap_or_default();
            return Err(bad(C, format!("no folder on this computer for originals waiting for their upload: {why} (bucket.cache tells more)")));
        }
        let preset = match str_param(p, "preset").filter(|x| !x.is_empty()) {
            Some(id) => Some(s.presets.iter().find(|x| x.id == id).cloned().ok_or_else(|| bad(C, format!("unknown preset `{id}`")))?),
            None => None,
        };
        let keywords: Vec<String> =
            p.get("keywords").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        let lib_dir = s.library.as_ref().map(|l| l.dir.clone());
        // the bucket these originals are for, recorded with each of them: an upload never goes anywhere else; one the
        // write profile can't reach from here is refused now
        let destination = store.upload_destination(&r).map_err(|e| bad(C, e))?;
        let opts = crate::import::ImportOptions { mode: crate::import::ImportMode::Add, preset, keywords, ..Default::default() };
        let job = crate::import::ImportJob::new(s, opts)?;
        let claim = store.claim_pending().map_err(|e| bad(C, e))?;
        let task = s.activity.start("bucketImport", "Importing photos into a bucket", crate::activity::Cancel::Yes);
        task.detail(&r.display(&r.prefix));
        let cancel = task.cancel_flag().unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let before = photos_by_path(s);
        Ok(UploadImport {
            params: p.clone(),
            store,
            uploads,
            r,
            paths,
            lib_dir,
            destination,
            before,
            job,
            task: Some(task),
            cancel,
            prepared: UploadPrepared::default(),
            claim,
        })
    }

    /// The file work, on any thread: walk the folders, copy each file into the folder of pending uploads as the object
    /// it will be (hashed as it is copied: the copy is what is uploaded, whatever happens to the source meanwhile), and
    /// read the copies for the import. No request to the bucket.
    pub fn prepare(&mut self) {
        let Some(task) = self.task.as_ref() else { return };
        let cancel = &self.cancel;
        let expansion = crate::import::expand_report(&self.paths, self.lib_dir.as_deref(), crate::walk::Limits::default());
        let library = self.lib_dir.as_deref().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
        let to = StageTo { r: &self.r, destination: &self.destination, library: &library, claim: &self.claim };
        let locals = stage_all(&self.store, &to, &expansion.files, cancel, task);
        let out = &mut self.prepared;
        out.unreadable = expansion.unreadable;
        out.unsupported = expansion.unsupported;
        for (i, local) in locals.iter().enumerate() {
            let st = match &local.staged {
                Ok(st) => st,
                Err(e) => {
                    out.failed.push(json!({"source": local.source, "error": e}));
                    continue;
                }
            };
            let path = st.item.record.path();
            if !out.staged.iter().any(|i| i.id == st.item.id) {
                out.staged.push(st.item.clone());
            }
            if let Some((_, first)) = out.targets.iter().find(|(t, _)| *t == path) {
                out.duplicates
                    .push(json!({"source": local.source, "path": path, "existing": null, "reason": "content", "sameAs": locals[*first].source}));
                continue;
            }
            out.targets.push((path, i));
        }
        out.locals = locals;
        if !cancel.load(Ordering::Relaxed) && !out.targets.is_empty() {
            let bucket_paths: Vec<String> = out.targets.iter().map(|(p, _)| p.clone()).collect();
            out.import = Some(crate::import::prepare_watched(&mut self.job, &bucket_paths, cancel, &task.handle()));
        }
    }

    /// Take back the originals this import staged whose photo it didn't add (removed only when still staging and no
    /// other import claims them: one waiting for an earlier import's photo is that import's), and have the
    /// availability probe asked again. The ones kept.
    fn settle(&self, s: &mut Session) -> Vec<crate::bucket::pending::Item> {
        let now = photos_by_path(s);
        let mut keep = Vec::new();
        for item in &self.prepared.staged {
            let path = item.record.path();
            if now.contains_key(&path) && !self.before.contains_key(&path) {
                keep.push(item.clone());
            } else {
                self.store.take_back_pending(item, &self.claim);
            }
        }
        let probe = s.media.availability.probe();
        s.media.availability.set_probe(probe);
        keep
    }

    /// The import goes no further (another library was opened while the files were read): its originals are taken
    /// back (removed unless another import claims them).
    pub fn abandon(mut self, s: &mut Session) {
        self.task = None;
        for item in &self.prepared.staged {
            self.store.take_back_pending(item, &self.claim);
        }
        let probe = s.media.availability.probe();
        s.media.availability.set_probe(probe);
    }

    /// Record the import of the originals kept (their batch, for the manifest; their capture dates) and queue their
    /// uploads. Their catalog paths.
    fn queue(&self, s: &Session, kept: &[crate::bucket::pending::Item], batch: &str) -> Vec<String> {
        let Some(dir) = self.store.pending_dir() else { return Vec::new() };
        let after = photos_by_path(s);
        let captured = |item: &crate::bucket::pending::Item| {
            after.get(&item.record.path()).and_then(|id| s.catalog.photo(*id)).and_then(|ph| ph.captured.clone())
        };
        if !kept.is_empty() {
            // the batch first: an original another process uploads from now on counts for its manifest
            let b = crate::bucket::pending::BatchRecord {
                reference: self.r.id.clone(),
                prefix: self.r.prefix.clone(),
                destination: Some(self.destination.clone()),
                read_profile: Some(self.r.read_profile.clone()),
                write_profile: self.r.write_profile.clone(),
                ids: kept.iter().map(|i| i.id.clone()).collect(),
                files: kept
                    .iter()
                    .map(|i| crate::bucket::pending::DoneRecord {
                        key: i.record.key.clone(),
                        name: i.record.name.clone(),
                        size: i.record.size,
                        sha256: i.record.sha256.clone(),
                        captured: captured(i),
                        uploaded: false,
                    })
                    .collect(),
            };
            if let Err(e) = dir.write_batch(batch, &b) {
                log::warn!("bucket import: the record of import {batch}: {e}");
            }
        }
        let mut items = Vec::new();
        for item in kept {
            if let Some(crate::bucket::pending::Kept::Waiting(i)) = self.store.keep_pending(item, &self.claim, batch, captured(item)) {
                items.push(*i);
            }
        }
        let paths = kept.iter().map(|i| i.record.path()).collect();
        self.uploads.enqueue(items);
        paths
    }

    /// Add the photos to the library and queue their uploads, on the session's thread: `bucket.import`'s answer. The
    /// uploads are queued as soon as the library has the photos, whatever happens after: a photo the library has is
    /// never left without its upload (even when adding them reports an error after committing some); what fails after
    /// that is reported in `errors`.
    pub fn finish(mut self, s: &mut Session) -> Result<Value> {
        let p = &self.params.clone();
        let cancel = self.cancel.load(Ordering::Relaxed);
        let Some(prepared) = self.prepared.import.take() else {
            self.task = None;
            self.settle(s);
            let out = &self.prepared;
            return Ok(
                json!({"imported": [], "duplicates": out.duplicates, "restored": [], "failed": out.failed, "files": [], "cancelled": cancel, "undo": IMPORT_UNDO}),
            );
        };
        let undo0 = s.undo.len();
        #[allow(unused_mut)]
        let mut committed = crate::import::commit_job(s, &mut self.job, prepared);
        #[cfg(test)]
        if crate::bucket::IMPORT_FAIL_AT.with(std::cell::Cell::get) == Some("import") {
            // (as a commit that applied part of its batch and then failed)
            committed = Err(crate::EngineError::NotSaved("test".into()));
        }
        let batch = format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default());
        let kept = self.settle(s);
        let queued_paths = self.queue(s, &kept, &batch);
        let report = match committed {
            Ok(r) => r,
            Err(e) => {
                self.task = None;
                return Err(e);
            }
        };
        let cancelled = self.cancel.load(Ordering::Relaxed);
        self.task = None;
        let mut errors: Vec<String> = Vec::new();
        let store = self.store.clone();
        let out = &mut self.prepared;
        let locals = &out.locals;
        let source_of: std::collections::HashMap<&str, &str> = out.targets.iter().map(|(p, i)| (p.as_str(), locals[*i].source.as_str())).collect();
        let mut failed = std::mem::take(&mut out.failed);
        failed.extend(
            report
                .failed
                .iter()
                .map(|(path, e)| json!({"source": source_of.get(path.as_str()), "path": path, "location": store.display(path), "error": e})),
        );
        let mut duplicates = std::mem::take(&mut out.duplicates);
        let report_json = match super::library::import::import_batch_done(s, report, None, None) {
            Ok(v) => v,
            Err(e) => {
                errors.push(e.to_string());
                json!({})
            }
        };
        for d in report_json["duplicates"].as_array().into_iter().flatten() {
            let mut d = d.clone();
            d["source"] = json!(d["path"].as_str().and_then(|x| source_of.get(x)));
            duplicates.push(d);
        }
        let ids = |k: &str| -> Vec<u64> { report_json[k].as_array().map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default() };
        let (imported, restored) = (ids("imported"), ids("restored"));
        let after = photos_by_path(s);
        // the photos are named as their files were, not after their objects
        let renames: Vec<lightcraft_catalog::Op> = out
            .targets
            .iter()
            .filter_map(|(path, i)| {
                let l = &locals[*i];
                let id = after.get(path)?;
                (imported.contains(&id.0) && !l.name.is_empty()).then(|| lightcraft_catalog::Op::SetFile {
                    id: *id,
                    file_name: l.name.clone(),
                    source: Source::File { path: path.clone() },
                })
            })
            .collect();
        #[allow(unused_mut)]
        let mut named = if renames.is_empty() { Ok(()) } else { s.commit("Name Imported Photos", lightcraft_catalog::Op::Batch { ops: renames }) };
        #[cfg(test)]
        if crate::bucket::IMPORT_FAIL_AT.with(std::cell::Cell::get) == Some("rename") {
            named = Err(crate::EngineError::NotSaved("test".into()));
        }
        if let Err(e) = named {
            errors.push(e.to_string());
        }
        let n = s.undo.len().saturating_sub(undo0);
        s.merge_undo(n, &format!("Import {} Photo{} into a Bucket", imported.len(), if imported.len() == 1 { "" } else { "s" }));
        if let Some(f) = imported.first().or(restored.first()) {
            s.selection = crate::Selection::single(PhotoId(*f));
        }
        let (out, uploads, before) = (&self.prepared, &self.uploads, &self.before);
        let locals = &out.locals;

        // (the copies waiting for their upload are the originals, whole: their Smart Previews are made from them)
        for (path, _) in &out.targets {
            if after.get(path).is_some_and(|id| imported.contains(&id.0) || restored.contains(&id.0)) {
                store.note_arrival(path);
            }
        }

        let waited = (p.get("wait").and_then(Value::as_bool) == Some(true)).then(|| uploads.wait(Some(&queued_paths), wait_limit(p)));

        let files: Vec<Value> = out
            .targets
            .iter()
            .map(|(path, i)| {
                let l = &locals[*i];
                let upload = match uploads.state_of(path) {
                    Some(st) => serde_json::to_value(&st).unwrap_or_default(),
                    None if queued_paths.contains(path) => json!({"state": "inBucket"}),
                    None if after.contains_key(path) && before.contains_key(path) => json!({"state": "duplicate"}),
                    None if after.contains_key(path) => json!({"state": "inBucket"}),
                    None => json!({"state": "notImported"}),
                };
                let key = Location::parse(path).map(|x| x.key).unwrap_or_default();
                let st = l.staged.as_ref().ok();
                json!({
                    "source": l.source,
                    "path": path,
                    "key": key,
                    "location": store.display(path),
                    "id": after.get(path).map(|i| i.0),
                    "size": st.map(|h| h.item.record.size),
                    "sha256": st.map(|h| h.item.record.sha256.clone()),
                    "upload": upload,
                })
            })
            .collect();
        let mut result = json!({
            "imported": imported,
            "duplicates": duplicates,
            "restored": restored,
            "failed": failed,
            "files": files,
            "skipped": {"unreadable": out.unreadable, "unsupported": out.unsupported},
            "uploads": {"batch": batch, "queued": queued_paths.len()},
            "cancelled": cancelled,
            "undo": IMPORT_UNDO,
        });
        if !errors.is_empty() {
            result["errors"] = json!(errors);
        }
        if let Some(all_done) = waited {
            result["uploads"]["finished"] = json!(all_done);
            result["uploads"]["report"] = json!(uploads.reports().into_iter().rev().find(|b| b.batch == batch));
        }
        Ok(result)
    }
}

/// `bucket.import`'s answer once its uploads were waited for elsewhere (a window waits off its UI thread): `finished`,
/// the import's report, and each file's upload as it is now.
pub fn import_waited(s: &Session, result: &mut Value, finished: bool) {
    let Some(uploads) = s.bucket_uploads.as_ref() else { return };
    let batch = result["uploads"]["batch"].as_str().unwrap_or_default().to_string();
    result["uploads"]["finished"] = json!(finished);
    result["uploads"]["report"] = json!(uploads.reports().into_iter().rev().find(|b| b.batch == batch));
    for f in result["files"].as_array_mut().into_iter().flatten() {
        let Some(path) = f["path"].as_str().map(str::to_string) else { continue };
        let was = f["upload"]["state"].as_str().unwrap_or_default().to_string();
        f["upload"] = match uploads.state_of(&path) {
            Some(st) => serde_json::to_value(&st).unwrap_or_default(),
            None if matches!(was.as_str(), "duplicate" | "notImported" | "inBucket") => continue,
            None => json!({"state": "inBucket"}),
        };
    }
}

fn uploads_cmd(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.uploads";
    let store = store(s, C)?;
    let uploads = s.bucket_uploads.clone().ok_or_else(|| bad(C, "this session doesn't upload to buckets"))?;
    let mut out = json!({});
    // `confirm`: a reference id. Its waiting originals with no recorded bucket get the one it resolves to now
    if let Some(id) = p.get("confirm").filter(|v| !v.is_null()) {
        let id = id.as_str().ok_or_else(|| bad(C, "`confirm` is a bucket reference id"))?;
        let r = store.reference(id).ok_or_else(|| bad(C, format!("unknown bucket reference `{id}`")))?;
        let d = store.destination_for(&r).map_err(|e| bad(C, e))?;
        out["confirmed"] = json!(store.confirm_pending(id, &d));
        uploads.reload(false);
    }
    match p.get("retry") {
        None | Some(Value::Bool(false)) | Some(Value::Null) => uploads.reload(false),
        Some(Value::Bool(true)) => {
            uploads.reload(false);
            out["retried"] = json!(uploads.retry(None));
        }
        Some(Value::Array(a)) => {
            let paths: Vec<String> = a.iter().filter_map(Value::as_str).map(str::to_string).collect();
            uploads.reload(false);
            out["retried"] = json!(uploads.retry(Some(&paths)));
        }
        Some(_) => return Err(bad(C, "`retry` is true or a list of catalog paths")),
    }
    if p.get("wait").and_then(Value::as_bool) == Some(true) {
        out["finished"] = json!(uploads.wait(None, wait_limit(p)));
    }
    let list: Vec<Value> = uploads.list().iter().map(|(path, item, st)| upload_json(&store, path, item, st)).collect();
    let (_, missing) = store.pending_items();
    out["pending"] = json!(list.len());
    out["uploads"] = json!(list);
    // records whose original file is gone: never uploaded, never removed (a person decides)
    out["missing"] = json!(missing.iter().map(|i| json!({"path": i.record.path(), "location": store.display(&i.record.path()), "name": i.record.name, "file": i.file.to_string_lossy()})).collect::<Vec<_>>());
    out["folder"] = json!(store.pending_dir().map(|d| d.dir().to_string_lossy().into_owned()));
    // the folder can't be read now: what was read before is listed, and more may wait there (never "all uploaded")
    out["error"] = json!(store.pending_unreadable().map(|e| format!("the folder of originals waiting to upload can't be read: {e}")));
    out["imports"] = json!(uploads.reports());
    Ok(out)
}

/// The photos `p` names (`ids`, `id`, else the selection), split into those in a bucket and the rest.
fn bucket_targets(s: &Session, p: &Value) -> Result<(Vec<(PhotoId, String)>, Vec<u64>)> {
    let mut inside = Vec::new();
    let mut outside = Vec::new();
    for id in s.targets(p)? {
        match s.catalog.photo(id).map(|ph| &ph.source) {
            Some(Source::File { path }) if crate::bucket::is_bucket_path(path) => inside.push((id, path.clone())),
            _ => outside.push(id.0),
        }
    }
    Ok((inside, outside))
}

fn status(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.status";
    let store = store(s, C)?;
    let (inside, outside) = bucket_targets(s, p)?;
    let photos: Vec<Value> = inside
        .iter()
        .map(|(id, path)| {
            let mut v = serde_json::to_value(store.state(path)).unwrap_or_default();
            let l = Location::parse(path);
            let smart = super::previews::has_smart_preview(s, *id);
            v["id"] = json!(id.0);
            v["path"] = json!(path);
            v["location"] = json!(store.display(path));
            v["ref"] = json!(l.as_ref().map(|l| l.reference.clone()));
            v["key"] = json!(l.as_ref().map(|l| l.key.clone()));
            v["smartPreview"] = json!(smart);
            let (sha256, warning) = store.sha256_of(path);
            v["sha256"] = json!(sha256.map(|s| s.json()));
            if let Some(w) = warning {
                v["sha256Warning"] = json!(w);
            }
            v
        })
        .collect();
    Ok(json!({"photos": photos, "notInBucket": outside}))
}

fn fetch(s: &mut Session, p: &Value) -> Result<Value> {
    let mut job = BucketFetch::new(s, p)?;
    job.run();
    let mut v = job.finish(s)?;
    smart_previews(s, &mut v, &["fetched", "alreadyLocal"], waits(p));
    Ok(v)
}

fn evict(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.evict";
    let store = store(s, C)?;
    let paths: Vec<String> = if p.get("ids").is_some() || p.get("id").is_some() {
        bucket_targets(s, p)?.0.into_iter().map(|(_, path)| path).collect()
    } else {
        // (originals waiting for their upload are listed as kept: nothing evicts them)
        store.cached_paths().into_iter().chain(store.pending_uploads()).collect()
    };
    let mut evicted = 0usize;
    let mut bytes = 0u64;
    let mut kept = Vec::new();
    for path in paths {
        if !store.is_local(&path) {
            continue;
        }
        match store.evict(&path) {
            Some(b) => {
                evicted += 1;
                bytes += b;
            }
            None => {
                let waiting = matches!(store.state(&path), crate::bucket::BucketState::PendingUpload | crate::bucket::BucketState::Uploading { .. });
                kept.push(json!({"path": path, "reason": if waiting { "pendingUpload" } else { "inUse" }}))
            }
        }
    }
    let probe = s.media.availability.probe();
    s.media.availability.set_probe(probe);
    Ok(json!({"evicted": evicted, "bytes": bytes, "kept": kept}))
}

fn cache(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.cache";
    let store = store(s, C)?;
    if p.get("dir").is_some() {
        return Err(bad(C, "the cache's folder is set per machine (LIGHTCRAFT_BUCKET_CACHE_DIR), not by a library"));
    }
    let (machine, host) = s.bucket_machine();
    let mut changed: Option<Option<u64>> = None;
    if let Some(v) = p.get("limitMb") {
        changed = Some(Some(v.as_u64().ok_or_else(|| bad(C, "`limitMb` must be a whole number of MB"))?));
    }
    if p.get("reset").and_then(Value::as_bool) == Some(true) {
        changed = Some(None);
    }
    let limit_param = |key: &str| -> Result<Option<Option<u64>>> {
        match p.get(key) {
            None => Ok(None),
            Some(v) if v.is_null() => Ok(Some(None)),
            Some(v) => Ok(Some(Some(v.as_u64().ok_or_else(|| bad(C, format!("`{key}` must be a whole number of MB, or null")))?))),
        }
    };
    let per_file = limit_param("maxUnpromptedDownloadPerFileMb")?;
    let per_folder = limit_param("maxUnpromptedDownloadPerFolderMb")?;
    if changed.is_some() || per_file.is_some() || per_folder.is_some() {
        // this computer's setting, never the library's (a shared library must not empty other libraries' downloads)
        let dir = machine.as_deref().ok_or_else(|| bad(C, "no settings folder on this computer to keep the limit in"))?;
        let mut settings = crate::bucket::machine::read_settings(dir);
        if let Some(mb) = changed {
            settings.cache_mb = mb;
        }
        if let Some(mb) = per_file {
            settings.max_unprompted_download_per_file_mb = mb;
        }
        if let Some(mb) = per_folder {
            settings.max_unprompted_download_per_folder_mb = mb;
        }
        crate::bucket::machine::write_settings(dir, &settings).map_err(|e| EngineError::Other(format!("{C}: {e}")))?;
        s.reload_buckets();
    }
    let r = store.cache_report();
    let mut v = serde_json::to_value(&r).unwrap_or_default();
    v["limitMb"] = json!(r.limit_bytes / (1 << 20));
    v["limitFrom"] = json!(crate::bucket::machine::cache_limit_mb(machine.as_deref(), host).1);
    v["usedMb"] = json!(mb(r.used_bytes));
    let (per_file, per_folder) = crate::bucket::machine::max_unprompted_download_mb(machine.as_deref());
    v["maxUnpromptedDownloadPerFileMb"] = json!(per_file.0);
    v["maxUnpromptedDownloadPerFileFrom"] = json!(per_file.1);
    v["maxUnpromptedDownloadPerFolderMb"] = json!(per_folder.0);
    v["maxUnpromptedDownloadPerFolderFrom"] = json!(per_folder.1);
    Ok(v)
}

fn record_json(r: &lightcraft_bucket::Record) -> Value {
    json!({
        "op": r.op.map(|o| o.name()),
        "label": r.label,
        "requests": r.requests,
        "retries": r.retries,
        "errors": r.errors,
        "bytesDown": r.bytes_down,
        "bytesUp": r.bytes_up,
        "wallMs": r.wall.as_millis() as u64,
    })
}

fn stats(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.stats";
    let store = store(s, C)?;
    let reset = p.get("reset").and_then(Value::as_bool).unwrap_or(false);
    let (snap, ranged) = store.stats(reset);
    let mut total = record_json(&snap.total);
    if let Some(o) = total.as_object_mut() {
        o.remove("op");
        o.remove("label");
    }
    let ranged: Vec<Value> = ranged
        .into_iter()
        .map(|(label, t)| {
            let mut v = serde_json::to_value(&t).unwrap_or_default();
            v["label"] = json!(label);
            v
        })
        .collect();
    Ok(json!({"total": total, "byOp": snap.by_op.iter().map(record_json).collect::<Vec<_>>(), "ranged": ranged, "reset": reset}))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            query "bucket.connect",
            "Connect a Bucket",
            [],
            None,
            "{id: reference id (1-32 of a-z 0-9 -), readProfile: credentials profile name, writeProfile?: profile name (uploads; checked to exist), provider?: s3|r2|b2|other, bucket?, region?, endpoint?, prefix?: where this library's photos are (`photos/`; default the whole bucket)} — omitted provider/bucket/region/endpoint come from the read profile; checks the bucket by listing one page at the prefix, then saves the reference in the library's prefs.json (replacing one with the same id) → {reference: {id, provider, endpoint, region, bucket, prefix, readProfile, writeProfile}, display: e.g. s3://bucket/prefix, folders: n, objects: n (in that first page)}",
            has_bucket,
            connect
        ),
        cmd!(
            query "bucket.disconnect",
            "Disconnect a Bucket",
            [],
            None,
            "{ref} — removes the reference from the library's prefs.json only: nothing in the bucket, the cache or the catalog changes; its photos stay (they can't load their originals until the reference is connected again with the same id) → {removed: id, photos: photos still under it}",
            has_bucket,
            disconnect
        ),
        cmd!(
            query "bucket.approve",
            "Connect a Bucket on This Computer",
            [],
            None,
            "{ref} — approves one of the library's bucket references on this computer as the library records it (a library from elsewhere, or one whose prefs.json changed: bucket.references says needsApproval). Its read profile must match the bucket it records in this computer's credentials file (a write profile that is there must be readable; one that isn't there at all leaves uploads waiting); no request is made. Recorded in bucket-approvals.json in this computer's settings folder, never in the library → {approved: id, reference, display}",
            has_bucket,
            approve
        ),
        cmd!(
            read "bucket.references",
            "Bucket References",
            [],
            None,
            "{} → {references: [{id, provider, endpoint, region, bucket, prefix, readProfile, writeProfile, display, photos: n in the library, offline: bool (in the backoff after an unreachable answer), needsApproval: bool (found in the library's prefs.json, not approved on this computer: no request until bucket.approve or bucket.connect), keys: present|noFile|noSection (whether this computer's credentials file has the read profile: noFile, no credentials file; noSection, no section of that name; read now, no request; the window's Add Keys… takes them, dialog.connectBucket {reference})}], credentialsFile: path | null, profiles: [section names of the credentials file]}",
            super::always,
            references
        ),
        cmd!(
            read "bucket.profile",
            "Credentials Profile",
            [],
            None,
            "{name: a section of the credentials file (bucket.references lists them)} → {name, provider: s3|r2|b2|other, bucket, region | null, endpoint | null, display: e.g. s3://bucket/} — where requests signed with that profile go, read from the credentials file on this computer; never a key or a secret",
            super::always,
            profile
        ),
        cmd!(
            read "bucket.list",
            "List a Bucket",
            [],
            None,
            "{ref, prefix?: default the reference's prefix, recursive?: false (one level: folders by `/`), max?: 10000} → {ref, prefix, display, folders: [prefix ending in /], objects: [{key, name, size, photo: bool (an extension LightCraft imports), inLibrary: photo id | null, local: bool (in the cache)}], truncated: bool (more than max objects or folders, or more than 200 pages), skippedKeys: n (keys with a `.`/`..` segment or a control character, left out: no request can name them)}",
            has_bucket,
            list
        ),
        cmd!(
            "bucket.add",
            "Add Photos from a Bucket",
            [],
            None,
            "{ref, keys?: [object key], prefix?: default the reference's prefix, recursive?: false, preset?: presetId, keywords?: [..], allowDownloads?: bool} — adds the named objects (else the photo objects under prefix, one level unless recursive, at most 10000) as photos at bucket://<ref>/<key>, in place (import mode add: duplicates by path skipped, presets and keywords applied, one undo step), each described from part of it where possible (ranged reads, done first for every object): `header` (HEIF boxes) or `planned` (a raw's headers), else `whole` (the original downloaded into the cache). Without allowDownloads: true, when the objects that need a whole download add up to more than one action downloads without asking (bucket.cache maxUnpromptedDownloadPerFolderMb, default 1024 MB) none of them is downloaded or added; else the ones larger than a single file may be (maxUnpromptedDownloadPerFileMb, default 250 MB) aren't: they come back in needsDownload and the rest is added; activity row bucketAdd (count and bytes read so far, cancellable) → {imported: [id], duplicates: [{path, existing, reason}], restored: [id], failed: [{path, location, error}], files: [{key, path, location, id | null, route: header|planned|whole|null, bytes: fetched | null, size | null, sha256: {value, source: provider|download|metadata|name, verified: bool}|null, sha256Warning?}], routes: {header|planned|whole: {files, bytes, objectBytes}}, needsDownload: {files: [{key, size}], bytes, limit: perFile|perFolder|null} (left out, and the limit that did it: call again with these keys and allowDownloads: true), cancelled: bool}",
            has_bucket,
            add
        ),
        cmd!(
            "bucket.import",
            "Import Photos into a Bucket",
            [],
            None,
            "{ref: a reference with a writeProfile, paths: [local file or folder (recursive, as library.import)], preset?: presetId, keywords?: [..], smartPreviews?: bool (build them now, from the local files), wait?: bool (return once the uploads are done), timeoutS?: 3600} — each file is hashed (SHA-256) and added as a photo at bucket://<ref>/<prefix>originals/<2 hex>/<sha256>.<ext> (import mode add: one undo step; the photo keeps its file name); its thumbnails, metadata and smart preview are read from the local file, copied into the cache of originals and pinned (pendingUpload) until its upload is verified: no request to the bucket. Uploads run in the background (activity row bucketUpload, bytes, cancellable; at most 4 at once; resumed when the library opens). A file already in the library (same content, so the same object) is a duplicate and isn't uploaded again. Undo removes the photos from the library only: queued uploads go on, and nothing in the bucket is ever deleted. → {imported: [id], duplicates: [{source, path, existing, reason}], restored: [id], failed: [{source, path?, error}], files: [{source, path, key, location, id, size, sha256, upload: {state: queued|uploading|waiting|failed|cancelled|inBucket|duplicate|notImported, done?, total?, reason?, error?}}], skipped: {unreadable, unsupported}, uploads: {batch, queued: n, finished?: bool (wait), report?: {batch, uploaded, skipped, manifest, manifestError}}, smartPreviews?: library.smartPreviews' result, cancelled, undo: text}",
            has_bucket,
            import_upload
        ),
        cmd!(
            query "bucket.uploads",
            "Bucket Uploads",
            [],
            None,
            "{retry?: true | [catalog path] (queue failed, cancelled and waiting uploads again), wait?: bool (return once none is queued or running), timeoutS?: 3600} → {uploads: [{path, location, name, size, batch, state: queued|uploading|waiting|failed|cancelled, done?, total? (uploading), reason? (waiting: e.g. no write profile on this computer), error? (failed)}], pending: n, imports: [{batch, uploaded, skipped, manifest: key | null, manifestError}] (imports whose files were all tried, this session), retried?: n, finished?: bool} — an upload leaves the list once its object is verified in the bucket",
            has_bucket,
            uploads_cmd
        ),
        cmd!(
            read "bucket.status",
            "Bucket Status of Photos",
            [],
            None,
            "{ids?: default the selection} → {photos: [{id, path, location: s3://bucket/key, ref, key, state: local|remote|downloading|pendingUpload|uploading|unreachable|noKeys (this computer has no keys for its bucket, as found when it was last asked for or by bucket.references), done?, total? (downloading, uploading: bytes), smartPreview: bool, sha256: {value, source: provider|download|metadata|name, verified: bool}|null (what the bucket holds of the object's SHA-256, as known here: no request), sha256Warning?}], notInBucket: [id]} — answered from memory and the smart previews folder: no request to the bucket",
            has_bucket,
            status
        ),
        cmd!(
            query "bucket.fetch",
            "Download Originals",
            [],
            None,
            "{ids?: default the selection, allowDownloads?: bool} — downloads the originals of the photos in a bucket into the local cache now, one after another (each with an activity row bucketDownload in bytes, cancellable; an outer row bucketFetch counts photos); waits until done. When one of those not on this computer is larger than a single file downloaded without asking (bucket.cache maxUnpromptedDownloadPerFileMb, default 250 MB), or several add up to more than one action downloads so (maxUnpromptedDownloadPerFolderMb, default 1024 MB), and allowDownloads isn't true, nothing is downloaded and the error is `bucket.fetch: the originals need to be downloaded in full first: confirm the download (N originals, B bytes, limit perFile|perFolder)` → {fetched: [{id, bytes, ms, sha256: {value, source, verified}|null (as bucket.status; `download`: hashed as this download came, for an object the bucket says nothing of)}], alreadyLocal: [id], failed: [{id, error}], notInBucket: [id]}",
            has_bucket,
            fetch
        ),
        cmd!(
            query "bucket.evict",
            "Remove Downloaded Originals",
            [],
            None,
            "{ids?} — removes the cached originals of these photos (no ids: every cached original); the originals stay in the bucket. A file waiting for its upload or open by a load is kept → {evicted: n, bytes, kept: [{path, reason: pendingUpload|inUse}]}",
            has_bucket,
            evict
        ),
        cmd!(
            query "bucket.cache",
            "Originals Cache",
            [],
            None,
            "{limitMb?: whole MB (default 20000), reset?: bool (the default limit), maxUnpromptedDownloadPerFileMb?: whole MB | null (the largest single original downloaded whole without the person agreeing first, in any action: opening a photo, bucket.fetch, each file of bucket.add, an export or a build; a grid thumbnail with no stored thumbnail and no ranged route downloads its original in the background only when it is no larger; default 250, 0 = always ask, null = the default), maxUnpromptedDownloadPerFolderMb?: whole MB | null (the most bytes of whole originals one action on several files may start downloading without agreement: bucket.add of a prefix or keys, bucket.fetch, an export or a build over several photos; default 1024, 0 = always ask, null = the default; ranged reads count for neither)} — with any, saved as this computer's setting (bucket-settings.json in its settings folder; never in a library: $LIGHTCRAFT_BUCKET_CACHE_MB overrides limitMb) and applied (downloaded originals over the limit are evicted, least recently used first). The folder is this machine's ($LIGHTCRAFT_BUCKET_CACHE_DIR, else bucket-originals in its cache folder), never a library's; one with other files in it is refused (error) → {dir: path | null, limitBytes, usedBytes, files, pinned, limitMb, usedMb, limitFrom: env|settings|default, maxUnpromptedDownloadPerFileMb, maxUnpromptedDownloadPerFileFrom: settings|default, maxUnpromptedDownloadPerFolderMb, maxUnpromptedDownloadPerFolderFrom: settings|default, error?: why the folder is not in use}",
            has_bucket,
            cache
        ),
        cmd!(
            read "bucket.stats",
            "Bucket Request Counts",
            [],
            None,
            "{reset?: bool (return the counts, then start from zero)} → {total: {requests, retries, errors, bytesDown, bytesUp, wallMs}, byOp: [{op: list|head|get-range|get-file|put, label: list|probe:<ext>|thumbnail:<ext>|preview:<ext>|original:<ext>|other | null, requests, retries, errors, bytesDown, bytesUp, wallMs}], ranged: [{label, opens, requests, bytesFetched, objectBytes (the opened objects' sizes added up)}], reset}",
            has_bucket,
            stats
        ),
    ]
}

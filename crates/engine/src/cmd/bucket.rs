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
use crate::{Result, Session};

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

fn mb(bytes: u64) -> f64 {
    (bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0
}

/// The photos of the library whose original is under reference `id`.
fn photos_of(s: &Session, id: &str) -> usize {
    s.catalog.photos().filter(|p| matches!(&p.source, Source::File { path } if Location::parse(path).is_some_and(|l| l.reference == id))).count()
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
    let page = store.check_reference(&r).map_err(|e| bad(C, e))?;
    let before = s.bucket_refs.clone();
    s.bucket_refs.retain(|o| o.id != r.id);
    s.bucket_refs.push(r.clone());
    s.bucket_refs.sort_by(|a, b| a.id.cmp(&b.id));
    save_or_restore(s, |s| s.bucket_refs = before)?;
    // connecting on this computer is its approval of the reference
    s.approve_bucket_ref(&r).map_err(|e| bad(C, e))?;
    s.reload_buckets();
    Ok(json!({
        "reference": r,
        "display": r.display(&r.prefix),
        "folders": page.common_prefixes.len(),
        "objects": page.objects.len(),
    }))
}

fn disconnect(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.disconnect";
    let r = reference(s, p, C)?;
    let before = s.bucket_refs.clone();
    s.bucket_refs.retain(|o| o.id != r.id);
    save_or_restore(s, |s| s.bucket_refs = before)?;
    if let Some(file) = s.bucket_approvals_file()
        && let Err(e) = crate::bucket::approvals::forget(&file, &crate::bucket::approvals::library_key(s), &r.id)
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
    if let Some(w) = &r.write_profile {
        lightcraft_bucket::load_profile(Some(&file), w).map_err(|e| bad(C, format!("credentials (writeProfile): {e}")))?;
    }
    s.approve_bucket_ref(&r).map_err(|e| bad(C, e))?;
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
    const C: &str = "bucket.list";
    let store = store(s, C)?;
    let r = reference(s, p, C)?;
    let prefix = str_param(p, "prefix").map(|v| v.trim_start_matches('/').to_string()).unwrap_or_else(|| r.prefix.clone());
    let recursive = p.get("recursive").and_then(Value::as_bool).unwrap_or(false);
    let max = p.get("max").and_then(Value::as_u64).map_or(MAX_OBJECTS, |m| (m as usize).clamp(1, MAX_OBJECTS));
    let (page, truncated) = store.list_all(&r.id, &prefix, (!recursive).then_some('/'), max).map_err(|e| bad(C, e))?;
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
        "display": r.display(&prefix),
        "folders": page.common_prefixes,
        "objects": objects,
        "truncated": truncated,
        "skippedKeys": page.skipped_keys,
    }))
}

fn add(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.add";
    let store = store(s, C)?;
    let r = reference(s, p, C)?;
    let keys: Vec<String> = match p.get("keys") {
        Some(Value::Array(a)) => a
            .iter()
            .map(|k| {
                k.as_str()
                    .map(|k| k.trim_start_matches('/').to_string())
                    .filter(|k| !k.is_empty())
                    .ok_or_else(|| bad(C, "`keys` must be object keys"))
            })
            .collect::<Result<_>>()?,
        Some(_) => return Err(bad(C, "`keys` must be a list of object keys")),
        None => {
            let prefix = str_param(p, "prefix").map(|v| v.trim_start_matches('/').to_string()).unwrap_or_else(|| r.prefix.clone());
            let recursive = p.get("recursive").and_then(Value::as_bool).unwrap_or(false);
            let (page, truncated) = store.list_all(&r.id, &prefix, (!recursive).then_some('/'), MAX_OBJECTS).map_err(|e| bad(C, e))?;
            if truncated {
                return Err(bad(C, format!("more than {MAX_OBJECTS} objects under {}: add a narrower prefix", r.display(&prefix))));
            }
            page.objects.into_iter().map(|o| o.key).filter(|k| is_photo_key(k)).collect()
        }
    };
    if keys.is_empty() {
        return Ok(json!({"imported": [], "duplicates": [], "failed": [], "files": [], "routes": {}}));
    }
    let paths: Vec<String> = keys.iter().map(|k| Location::new(&r.id, k).to_path()).collect();
    let preset = match str_param(p, "preset").filter(|x| !x.is_empty()) {
        Some(id) => Some(s.presets.iter().find(|x| x.id == id).cloned().ok_or_else(|| bad(C, format!("unknown preset `{id}`")))?),
        None => None,
    };
    let keywords: Vec<String> =
        p.get("keywords").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let opts = crate::import::ImportOptions { mode: crate::import::ImportMode::Add, preset, keywords, ..Default::default() };
    let task = s.activity.start("bucketAdd", "Adding photos from a bucket", crate::activity::Cancel::Yes);
    task.detail(&r.display(&r.prefix));
    let cancel = task.cancel_flag().unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let undo0 = s.undo.len();
    let report = crate::import::import_watched(s, &paths, &opts, &cancel, &task.handle())?;
    let cancelled = cancel.load(Ordering::Relaxed);
    drop(task);
    let failed: Vec<Value> = report.failed.iter().map(|(path, e)| json!({"path": path, "location": store.display(path), "error": e})).collect();
    let report_json = super::library::import::import_batch_done(s, report, None, None)?;
    let imported: Vec<u64> = report_json["imported"].as_array().map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default();
    let n = s.undo.len().saturating_sub(undo0);
    s.merge_undo(n, &format!("Add {} Photo{}", imported.len(), if imported.len() == 1 { "" } else { "s" }));
    // as an import: the first new photo is selected
    if let Some(f) = imported.first() {
        s.selection = crate::Selection::single(PhotoId(*f));
    }
    let by_path: std::collections::HashMap<String, u64> = s
        .catalog
        .photos()
        .filter(|ph| !ph.deleted)
        .filter_map(|ph| match &ph.source {
            Source::File { path } => Some((path.clone(), ph.id.0)),
            _ => None,
        })
        .collect();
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
            json!({
                "key": key,
                "path": path,
                "location": store.display(path),
                "id": by_path.get(path),
                "route": route.as_ref().map(|r| r.route),
                "bytes": route.as_ref().map(|r| r.bytes),
                "size": route.as_ref().map(|r| r.size),
            })
        })
        .collect();
    let routes: serde_json::Map<String, Value> =
        routes.into_iter().map(|(k, (files, bytes, size))| (k.to_string(), json!({"files": files, "bytes": bytes, "objectBytes": size}))).collect();
    Ok(json!({
        "imported": imported,
        "duplicates": report_json["duplicates"],
        "restored": report_json.get("restored").cloned().unwrap_or(json!([])),
        "failed": failed,
        "files": files,
        "routes": routes,
        "cancelled": cancelled,
    }))
}

/// What undoing `bucket.import` does, said in its result.
const IMPORT_UNDO: &str = "undo removes the photos from the library only: uploads already queued go on, and nothing in the bucket is ever deleted";

/// The longest `bucket.import` / `bucket.uploads` waits for uploads with `wait`, unless `timeoutS` says otherwise.
const WAIT_DEFAULT_S: u64 = 3600;

/// One local file of `bucket.import`, once read.
struct Local {
    source: String,
    name: String,
    hashed: std::result::Result<lightcraft_bucket_upload::Hashed, String>,
}

/// Hash `files` (size, SHA-256, MD5), four at a time, counting on `task`.
fn hash_all(files: &[String], cancel: &AtomicBool, task: &crate::activity::TaskGuard) -> Vec<Local> {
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
                    let hashed = lightcraft_bucket_upload::hash_file(Path::new(f), cancel).map_err(|e| e.to_string());
                    *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Local { source: f.clone(), name, hashed });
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
                hashed: Err(crate::bucket::BUCKET_CANCELLED.to_string()),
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
fn upload_json(store: &BucketStore, path: &str, info: &crate::bucket::UploadInfo, state: &crate::bucket::JobState) -> Value {
    let mut v = serde_json::to_value(state).unwrap_or_default();
    v["path"] = json!(path);
    v["location"] = json!(store.display(path));
    v["name"] = json!(info.name);
    v["size"] = json!(info.size);
    v["batch"] = json!(info.batch);
    v
}

fn import_upload(s: &mut Session, p: &Value) -> Result<Value> {
    let mut job = UploadImport::new(s, p)?;
    job.prepare();
    job.finish(s)
}

/// What [`UploadImport::prepare`] found and did: the files read, where each goes, what it pinned, and what the import
/// read of the pinned copies.
#[derive(Default)]
struct UploadPrepared {
    unreadable: usize,
    unsupported: usize,
    locals: Vec<Local>,
    /// Catalog path → the index of its local file.
    targets: Vec<(String, usize)>,
    /// The pins this import made (given back for files the import doesn't add).
    pinned_now: Vec<String>,
    failed: Vec<Value>,
    duplicates: Vec<Value>,
    /// `None`: nothing to import (cancelled, or no file to add).
    import: Option<crate::import::Prepared>,
}

/// `bucket.import` in three steps, so a window can do the slow part off its UI thread: [`UploadImport::new`] checks
/// the request and sets the import up (the session's thread), [`UploadImport::prepare`] walks the folders, reads and
/// hashes each file, pins it into the cache and reads it for the import (any thread: it holds no session), and
/// [`UploadImport::finish`] adds the photos and queues their uploads (the session's thread), answering what
/// `bucket.import` answers. [`UploadImport::abandon`] gives the pins back when the import goes no further (another
/// library was opened meanwhile). The `bucketImport` row on the activity stack lasts from `new` to the import's end
/// and its ✕ stops the reading.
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
}

impl UploadImport {
    /// Check `p` (`bucket.import`'s params) and set the import up: nothing is read or pinned yet.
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
        if store.cache_dir().is_none() {
            return Err(bad(C, "no folder for the bucket cache on this machine (bucket.cache tells why)"));
        }
        let preset = match str_param(p, "preset").filter(|x| !x.is_empty()) {
            Some(id) => Some(s.presets.iter().find(|x| x.id == id).cloned().ok_or_else(|| bad(C, format!("unknown preset `{id}`")))?),
            None => None,
        };
        let keywords: Vec<String> =
            p.get("keywords").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        let lib_dir = s.library.as_ref().map(|l| l.dir.clone());
        // the bucket these originals are for, recorded in each pin: an upload never goes anywhere else
        let destination = store.destination_for(&r).map_err(|e| bad(C, e))?;
        let opts = crate::import::ImportOptions { mode: crate::import::ImportMode::Add, preset, keywords, ..Default::default() };
        let job = crate::import::ImportJob::new(s, opts)?;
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
        })
    }

    /// The file work, on any thread: walk the folders, hash each file, pin it into the cache of originals as the
    /// object it will be, and read the pinned copies for the import. No request to the bucket.
    pub fn prepare(&mut self) {
        let Some(task) = self.task.as_ref() else { return };
        let cancel = &self.cancel;
        let expansion = crate::import::expand_report(&self.paths, self.lib_dir.as_deref(), crate::walk::Limits::default());
        let locals = hash_all(&expansion.files, cancel, task);
        let out = &mut self.prepared;
        out.unreadable = expansion.unreadable;
        out.unsupported = expansion.unsupported;
        // where each file goes; pinned into the cache (the import reads it there: no request to the bucket)
        for (i, local) in locals.iter().enumerate() {
            let h = match &local.hashed {
                Ok(h) => h,
                Err(e) => {
                    out.failed.push(json!({"source": local.source, "error": e}));
                    continue;
                }
            };
            let key = lightcraft_bucket_upload::object_key(&self.r.prefix, &h.sha256, &local.name);
            let path = Location::new(&self.r.id, &key).to_path();
            if let Some((_, first)) = out.targets.iter().find(|(t, _)| *t == path) {
                out.duplicates
                    .push(json!({"source": local.source, "path": path, "existing": null, "reason": "content", "sameAs": locals[*first].source}));
                continue;
            }
            let pending = matches!(self.store.state(&path), crate::bucket::BucketState::PendingUpload);
            if pending {
                // importing it again confirms where a pin with no recorded bucket goes (one recorded is never changed)
                self.store.confirm_upload_destination(&path, self.destination.clone());
            }
            if !self.before.contains_key(&path) && !pending {
                if let Err(e) = self.store.pin_pending_upload_to(&path, Path::new(&local.source), self.destination.clone()) {
                    out.failed.push(json!({"source": local.source, "path": path, "error": e}));
                    continue;
                }
                out.pinned_now.push(path.clone());
            }
            out.targets.push((path, i));
        }
        out.locals = locals;
        if !cancel.load(Ordering::Relaxed) && !out.targets.is_empty() {
            let bucket_paths: Vec<String> = out.targets.iter().map(|(p, _)| p.clone()).collect();
            out.import = Some(crate::import::prepare_watched(&mut self.job, &bucket_paths, cancel, &task.handle()));
        }
    }

    /// Give back the pins this import made that the library doesn't hold (`keep`), and have the availability
    /// probe asked again.
    fn discard(&self, s: &mut Session, keep: &std::collections::HashMap<String, PhotoId>) {
        for path in &self.prepared.pinned_now {
            if !keep.contains_key(path) {
                self.store.discard_pending(path);
            }
        }
        let probe = s.media.availability.probe();
        s.media.availability.set_probe(probe);
    }

    /// The import goes no further (another library was opened while the files were read): its pins are given back.
    pub fn abandon(mut self, s: &mut Session) {
        self.task = None;
        let keep = std::collections::HashMap::new();
        self.discard(s, &keep);
    }

    /// Add the photos to the library and queue their uploads, on the session's thread: `bucket.import`'s answer.
    pub fn finish(mut self, s: &mut Session) -> Result<Value> {
        let p = &self.params.clone();
        let cancel = self.cancel.load(Ordering::Relaxed);
        let Some(prepared) = self.prepared.import.take() else {
            self.task = None;
            self.discard(s, &self.before.clone());
            let out = &self.prepared;
            return Ok(
                json!({"imported": [], "duplicates": out.duplicates, "restored": [], "failed": out.failed, "files": [], "cancelled": cancel, "undo": IMPORT_UNDO}),
            );
        };
        let undo0 = s.undo.len();
        let report = match crate::import::commit_job(s, &mut self.job, prepared) {
            Ok(r) => r,
            Err(e) => {
                self.discard(s, &self.before.clone());
                return Err(e);
            }
        };
        let cancelled = self.cancel.load(Ordering::Relaxed);
        self.task = None;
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
        let report_json = super::library::import::import_batch_done(s, report, None, None)?;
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
        if !renames.is_empty() {
            s.commit("Name Imported Photos", lightcraft_catalog::Op::Batch { ops: renames })?;
        }
        let n = s.undo.len().saturating_sub(undo0);
        s.merge_undo(n, &format!("Import {} Photo{} into a Bucket", imported.len(), if imported.len() == 1 { "" } else { "s" }));
        if let Some(f) = imported.first().or(restored.first()) {
            s.selection = crate::Selection::single(PhotoId(*f));
        }
        // files the import didn't take give their pins back
        self.discard(s, &after);
        let (out, r, uploads, before) = (&self.prepared, &self.r, &self.uploads, &self.before);
        let locals = &out.locals;

        let smart = if p.get("smartPreviews").and_then(Value::as_bool) == Some(true) && !imported.is_empty() {
            Some(s.execute("library.smartPreviews", &json!({"ids": imported}))?)
        } else {
            None
        };

        // queue the uploads of what this import pinned and the library now has
        let batch = format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default());
        let mut queued: Vec<(String, crate::bucket::UploadInfo)> = Vec::new();
        for (path, i) in &out.targets {
            let l = &locals[*i];
            let (Some(id), Ok(h)) = (after.get(path), &l.hashed) else { continue };
            if !out.pinned_now.contains(path) {
                continue;
            }
            let captured = s.catalog.photo(*id).and_then(|ph| ph.captured.clone());
            queued.push((
                path.clone(),
                crate::bucket::UploadInfo {
                    name: l.name.clone(),
                    captured,
                    size: h.size,
                    sha256: h.sha256.clone(),
                    batch: None,
                    bucket: r.display(""),
                },
            ));
        }
        let queued_paths: Vec<String> = queued.iter().map(|(p, _)| p.clone()).collect();
        uploads.enqueue(&batch, &r.id, queued);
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
                json!({
                    "source": l.source,
                    "path": path,
                    "key": key,
                    "location": store.display(path),
                    "id": after.get(path).map(|i| i.0),
                    "size": l.hashed.as_ref().ok().map(|h| h.size),
                    "sha256": l.hashed.as_ref().ok().map(|h| h.sha256.clone()),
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
        if let Some(sm) = smart {
            result["smartPreviews"] = sm;
        }
        if let Some(all_done) = waited {
            result["uploads"]["finished"] = json!(all_done);
            result["uploads"]["report"] = json!(uploads.reports().into_iter().rev().find(|b| b.batch == batch));
        }
        Ok(result)
    }
}

fn uploads_cmd(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.uploads";
    let store = store(s, C)?;
    let uploads = s.bucket_uploads.clone().ok_or_else(|| bad(C, "this session doesn't upload to buckets"))?;
    let mut out = json!({});
    // `confirm`: a reference id. Pins of that reference with no recorded bucket get the one it resolves to now
    if let Some(id) = p.get("confirm").filter(|v| !v.is_null()) {
        let id = id.as_str().ok_or_else(|| bad(C, "`confirm` is a bucket reference id"))?;
        let r = store.reference(id).ok_or_else(|| bad(C, format!("unknown bucket reference `{id}`")))?;
        let d = store.destination_for(&r).map_err(|e| bad(C, e))?;
        let n = store
            .pending_uploads()
            .iter()
            .filter(|path| Location::parse(path).is_some_and(|l| l.reference == id) && store.confirm_upload_destination(path, d.clone()))
            .count();
        out["confirmed"] = json!(n);
    }
    match p.get("retry") {
        None | Some(Value::Bool(false)) | Some(Value::Null) => {}
        Some(Value::Bool(true)) => out["retried"] = json!(uploads.retry(None)),
        Some(Value::Array(a)) => {
            let paths: Vec<String> = a.iter().filter_map(Value::as_str).map(str::to_string).collect();
            out["retried"] = json!(uploads.retry(Some(&paths)));
        }
        Some(_) => return Err(bad(C, "`retry` is true or a list of catalog paths")),
    }
    if p.get("wait").and_then(Value::as_bool) == Some(true) {
        out["finished"] = json!(uploads.wait(None, wait_limit(p)));
    }
    let list: Vec<Value> = uploads.list().iter().map(|(path, info, st)| upload_json(&store, path, info, st)).collect();
    out["pending"] = json!(list.len());
    out["uploads"] = json!(list);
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
            v
        })
        .collect();
    Ok(json!({"photos": photos, "notInBucket": outside}))
}

fn fetch(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.fetch";
    let store = store(s, C)?;
    let (inside, outside) = bucket_targets(s, p)?;
    let task = s.activity.start("bucketFetch", "Downloading originals", crate::activity::Cancel::Yes);
    let cancel = task.cancel_flag().unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let mut fetched = Vec::new();
    let mut local = Vec::new();
    let mut failed = Vec::new();
    for (i, (id, path)) in inside.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            failed.push(json!({"id": id.0, "error": crate::bucket::BUCKET_CANCELLED}));
            continue;
        }
        task.progress(i as u64, inside.len() as u64);
        if store.is_local(path) {
            local.push(id.0);
            continue;
        }
        let start = web_time::Instant::now();
        match store.fetch(path) {
            Ok((file, _lease)) => {
                let bytes = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
                fetched.push(json!({"id": id.0, "bytes": bytes, "ms": start.elapsed().as_millis() as u64}));
            }
            Err(e) => failed.push(json!({"id": id.0, "error": e})),
        }
    }
    // (what the availability probe answered for them is stale now)
    let probe = s.media.availability.probe();
    s.media.availability.set_probe(probe);
    Ok(json!({"fetched": fetched, "alreadyLocal": local, "failed": failed, "notInBucket": outside}))
}

fn evict(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "bucket.evict";
    let store = store(s, C)?;
    let paths: Vec<String> = if p.get("ids").is_some() || p.get("id").is_some() {
        bucket_targets(s, p)?.0.into_iter().map(|(_, path)| path).collect()
    } else {
        store.cached_paths()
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
    if let Some(mb) = changed {
        // this computer's setting, never the library's (a shared library must not empty other libraries' downloads)
        let dir = machine.as_deref().ok_or_else(|| bad(C, "no settings folder on this computer to keep the limit in"))?;
        let mut settings = crate::bucket::machine::read_settings(dir);
        settings.cache_mb = mb;
        crate::bucket::machine::write_settings(dir, &settings).map_err(|e| bad(C, e))?;
        s.reload_buckets();
    }
    let r = store.cache_report();
    let mut v = serde_json::to_value(&r).unwrap_or_default();
    v["limitMb"] = json!(r.limit_bytes / (1 << 20));
    v["limitFrom"] = json!(crate::bucket::machine::cache_limit_mb(machine.as_deref(), host).1);
    v["usedMb"] = json!(mb(r.used_bytes));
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
            "{ref} — approves one of the library's bucket references on this computer as the library records it (a library from elsewhere, or one whose prefs.json changed: bucket.references says needsApproval). Its read profile must match the bucket it records (and its write profile must exist) in this computer's credentials file; no request is made. Recorded in bucket-approvals.json in this computer's settings folder, never in the library → {approved: id, reference, display}",
            has_bucket,
            approve
        ),
        cmd!(
            read "bucket.references",
            "Bucket References",
            [],
            None,
            "{} → {references: [{id, provider, endpoint, region, bucket, prefix, readProfile, writeProfile, display, photos: n in the library, offline: bool (in the backoff after an unreachable answer), needsApproval: bool (found in the library's prefs.json, not approved on this computer: no request until bucket.approve or bucket.connect)}], credentialsFile: path | null, profiles: [section names of the credentials file]}",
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
            "{ref, keys?: [object key], prefix?: default the reference's prefix, recursive?: false, preset?: presetId, keywords?: [..]} — adds the named objects (else the photo objects under prefix, one level unless recursive, at most 10000) as photos at bucket://<ref>/<key>, in place (import mode add: duplicates by path skipped, presets and keywords applied, one undo step), each described from part of it where possible: `header` (HEIF boxes) or `planned` (a raw's headers), else `whole` (the original downloaded into the cache); activity row bucketAdd (count, cancellable) → {imported: [id], duplicates: [{path, existing, reason}], restored: [id], failed: [{path, location, error}], files: [{key, path, location, id | null, route: header|planned|whole|null, bytes: fetched | null, size | null}], routes: {header|planned|whole: {files, bytes, objectBytes}}, cancelled: bool}",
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
            "{ids?: default the selection} → {photos: [{id, path, location: s3://bucket/key, ref, key, state: local|remote|downloading|pendingUpload|uploading|unreachable, done?, total? (downloading, uploading: bytes), smartPreview: bool}], notInBucket: [id]} — answered from memory and the smart previews folder: no request to the bucket",
            has_bucket,
            status
        ),
        cmd!(
            query "bucket.fetch",
            "Download Originals",
            [],
            None,
            "{ids?: default the selection} — downloads the originals of the photos in a bucket into the local cache now, one after another (each with an activity row bucketDownload in bytes, cancellable; an outer row bucketFetch counts photos); waits until done → {fetched: [{id, bytes, ms}], alreadyLocal: [id], failed: [{id, error}], notInBucket: [id]}",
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
            "{limitMb?: whole MB (default 20000), reset?: bool (the default limit)} — with either, saved as this computer's setting (bucket-settings.json in its settings folder; never in a library: $LIGHTCRAFT_BUCKET_CACHE_MB overrides it) and applied (downloaded originals over the limit are evicted, least recently used first). The folder is this machine's ($LIGHTCRAFT_BUCKET_CACHE_DIR, else bucket-originals in its cache folder), never a library's; one with other files in it is refused (error) → {dir: path | null, limitBytes, usedBytes, files, pinned, limitMb, usedMb, limitFrom: env|settings|default, error?: why the folder is not in use}",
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

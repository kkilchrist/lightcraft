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
        provider: stated.provider.clone(),
        bucket: stated.bucket.clone(),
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
    s.reload_buckets();
    Ok(json!({"removed": r.id, "photos": photos_of(s, &r.id)}))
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
            None => kept.push(json!({"path": path, "reason": if matches!(store.state(&path), crate::bucket::BucketState::PendingUpload) { "pendingUpload" } else { "inUse" }})),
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
    let before = s.bucket_cache_mb;
    let mut changed = false;
    if let Some(v) = p.get("limitMb") {
        s.bucket_cache_mb = Some(v.as_u64().ok_or_else(|| bad(C, "`limitMb` must be a whole number of MB"))?);
        changed = true;
    }
    if p.get("reset").and_then(Value::as_bool) == Some(true) {
        s.bucket_cache_mb = None;
        changed = true;
    }
    if changed {
        save_or_restore(s, |s| s.bucket_cache_mb = before)?;
        s.reload_buckets();
    }
    let r = store.cache_report();
    let mut v = serde_json::to_value(&r).unwrap_or_default();
    v["limitMb"] = json!(r.limit_bytes / (1 << 20));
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
            read "bucket.references",
            "Bucket References",
            [],
            None,
            "{} → {references: [{id, provider, endpoint, region, bucket, prefix, readProfile, writeProfile, display, photos: n in the library, offline: bool (in the backoff after an unreachable answer)}], credentialsFile: path | null, profiles: [section names of the credentials file]}",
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
            "{ref, prefix?: default the reference's prefix, recursive?: false (one level: folders by `/`), max?: 10000} → {ref, prefix, display, folders: [prefix ending in /], objects: [{key, name, size, photo: bool (an extension LightCraft imports), inLibrary: photo id | null, local: bool (in the cache)}], truncated: bool}",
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
            "{limitMb?: whole MB (default 20000), reset?: bool (the default limit)} — with either, saved in the library's prefs.json (bucketCacheMb) and applied (files over the limit are evicted, least recently used first). The folder is this machine's ($LIGHTCRAFT_BUCKET_CACHE_DIR, else bucket-originals in its cache folder), never a library's; one with other files in it is refused (error) → {dir: path | null, limitBytes, usedBytes, files, pinned, limitMb, usedMb, error?: why the folder is not in use}",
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

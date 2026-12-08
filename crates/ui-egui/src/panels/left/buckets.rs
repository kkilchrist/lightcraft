//! The Buckets section: one row per bucket the library reads originals from (`bucket.references`), each a tree of
//! its folders listed from the bucket (by `/`) on a worker thread, with the state of the listing shown in the
//! section itself (loading, empty, the reason it failed with Try Again), and a Connect Bucket… row.
//!
//! A folder's photos join the library in place with Add to My Photos (the photos that folder holds directly, as
//! `bucket.add` takes them): the add runs in the background in `bucket.add`'s steps, with its row on the activity
//! stack, and asks before it downloads more whole originals than this computer does without asking. A folder that holds library photos shows them when it is chosen (the `libraryFolder` source
//! at its `bucket://` location); one that holds none opens instead, so its Add row is in reach.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::rows::{MenuAt, SideEvent, SideOut, SideRow, SideSpec, entry, host_menu, rule, set_tree_open, side_list, tree_open};
use super::{LibrarySource, LightcraftApp, json};

/// The key of the Connect Bucket… row.
const CONNECT: &str = "bucket:connect";

/// The key of the row that counts the originals waiting for their upload (it opens Bucket Uploads).
const UPLOADS: &str = "bucket:uploads";

/// The most objects a folder's listing takes (a folder with more says so and adds the first ones).
const LIST_MAX: usize = 5_000;

/// One folder level of a bucket, as listed.
#[derive(Clone, Debug, Default)]
pub(crate) struct Listing {
    /// The folders inside it (full prefixes ending in `/`).
    pub folders: Vec<String>,
    /// The keys of the photo objects it holds directly.
    pub photos: Vec<String>,
    /// There were more objects than [`LIST_MAX`].
    pub truncated: bool,
}

/// A listing as the section has it.
#[derive(Clone, Debug)]
pub(crate) enum Listed {
    Loading,
    Ready(Arc<Listing>),
    /// The reason it failed (the engine's text; [`crate::bucket::sentinel`] for the offline one).
    Failed(String),
}

#[derive(Default)]
struct Entry {
    value: Option<Result<Arc<Listing>, String>>,
    running: bool,
}

type Cache = Arc<Mutex<HashMap<(String, String), Entry>>>;

fn cache(ctx: &egui::Context) -> Cache {
    ctx.data_mut(|d| d.get_temp_mut_or_default::<Cache>(egui::Id::unique("bucket-listings")).clone())
}

fn running_counter(ctx: &egui::Context) -> Arc<std::sync::atomic::AtomicUsize> {
    ctx.data_mut(|d| d.get_temp_mut_or_default::<Arc<std::sync::atomic::AtomicUsize>>(egui::Id::unique("bucket-listings-running")).clone())
}

/// How many bucket listings are being read now: the headless driver waits for them, as for the file system's.
pub(crate) fn listings_running(ctx: &egui::Context) -> usize {
    running_counter(ctx).load(std::sync::atomic::Ordering::Acquire)
}

/// Forget what was listed of reference `id` (everything, with `None`): the next frame lists again.
pub(crate) fn forget_listings(ctx: &egui::Context, id: Option<&str>) {
    let c = cache(ctx);
    let mut map = c.lock().unwrap_or_else(PoisonError::into_inner);
    map.retain(|(r, _), e| e.running || id.is_some_and(|id| r != id));
}

/// The listing of `prefix` in reference `id`: listed once on a worker thread (never on the UI thread: a bucket can
/// take seconds to answer, or a timeout when it can't be reached), then kept until [`forget_listings`].
pub(crate) fn listing(ctx: &egui::Context, app: &LightcraftApp, id: &str, prefix: &str) -> Listed {
    let c = cache(ctx);
    let key = (id.to_string(), prefix.to_string());
    let start = {
        let mut map = c.lock().unwrap_or_else(PoisonError::into_inner);
        let e = map.entry(key.clone()).or_default();
        match &e.value {
            Some(Ok(l)) => return Listed::Ready(l.clone()),
            Some(Err(why)) => return Listed::Failed(why.clone()),
            None if e.running => return Listed::Loading,
            None => {
                e.running = true;
                true
            }
        }
    };
    if start {
        spawn_listing(ctx, app, c, key);
    }
    Listed::Loading
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_listing(ctx: &egui::Context, app: &LightcraftApp, c: Cache, key: (String, String)) {
    use std::sync::atomic::Ordering;
    let Some(store) = app.session.bucket.clone() else {
        if let Some(e) = c.lock().unwrap_or_else(PoisonError::into_inner).get_mut(&key) {
            e.running = false;
            e.value = Some(Err(crate::i18n::tr("This window doesn't read buckets").to_string()));
        }
        return;
    };
    let count = running_counter(ctx);
    count.fetch_add(1, Ordering::AcqRel);
    // settled however the work ends (a listing that panics must not stay running, nor keep the count up)
    struct Settle {
        cache: Cache,
        key: (String, String),
        value: Option<Result<Arc<Listing>, String>>,
        count: Arc<std::sync::atomic::AtomicUsize>,
        repaint: egui::Context,
    }
    impl Drop for Settle {
        fn drop(&mut self) {
            if let Some(e) = self.cache.lock().unwrap_or_else(PoisonError::into_inner).get_mut(&self.key) {
                e.running = false;
                e.value = Some(self.value.take().unwrap_or_else(|| Err(crate::i18n::tr("The listing stopped").to_string())));
            }
            self.count.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            self.repaint.request_repaint();
        }
    }
    let mut settle = Settle { cache: c, key: key.clone(), value: None, count, repaint: ctx.clone() };
    let work = move || {
        let (id, prefix) = &settle.key;
        settle.value = Some(store.list_all(id, prefix, Some('/'), LIST_MAX).map(|(page, truncated)| {
            let photos = page
                .objects
                .into_iter()
                .map(|o| o.key)
                .filter(|k| lightcraft_engine::import::is_supported(std::path::Path::new(k.rsplit('/').next().unwrap_or(k))))
                .collect();
            let mut folders = page.common_prefixes;
            folders.sort_by_key(|f| f.to_lowercase());
            Arc::new(Listing { folders, photos, truncated })
        }));
        drop(settle);
    };
    // (no thread to be had: the closure is dropped unrun, which settles it)
    let _ = std::thread::Builder::new().name("lc-bucket-list".into()).spawn(work);
}

#[cfg(target_arch = "wasm32")]
fn spawn_listing(_ctx: &egui::Context, _app: &LightcraftApp, c: Cache, key: (String, String)) {
    if let Some(e) = c.lock().unwrap_or_else(PoisonError::into_inner).get_mut(&key) {
        e.running = false;
        e.value = Some(Err(crate::i18n::tr("This window doesn't read buckets").to_string()));
    }
}

/// The `bucket://` locations of the library's photos in buckets, sorted, so the photos under a folder are counted by
/// two binary searches. Made again when the catalog changes.
fn library_paths(ui: &egui::Ui, app: &LightcraftApp) -> Arc<Vec<String>> {
    let rev = app.session.catalog.revision;
    let id = egui::Id::unique("bucket-library-paths");
    if let Some((r, v)) = ui.data(|d| d.get_temp::<(u64, Arc<Vec<String>>)>(id))
        && r == rev
    {
        return v;
    }
    let mut v: Vec<String> =
        app.session.catalog.photos().filter(|p| p.in_library()).filter_map(|p| crate::bucket::path_of(p).map(str::to_string)).collect();
    v.sort();
    let v = Arc::new(v);
    ui.data_mut(|d| d.insert_temp(id, (rev, v.clone())));
    v
}

/// How many of `paths` (sorted) start with `prefix`.
fn count_under(paths: &[String], prefix: &str) -> usize {
    let from = paths.partition_point(|p| p.as_str() < prefix);
    paths[from..].iter().take_while(|p| p.starts_with(prefix)).count()
}

/// The `bucket://` location of folder `prefix` of reference `id` (the `libraryFolder` source's path).
fn folder_path(id: &str, prefix: &str) -> String {
    format!("{}{id}/{prefix}", lightcraft_engine::bucket::SCHEME)
}

/// The last name of a folder prefix (`adopt/shots/` → `shots`).
fn folder_name(prefix: &str) -> &str {
    prefix.trim_end_matches('/').rsplit('/').next().unwrap_or(prefix)
}

/// What a row of the section stands for, by its key.
#[derive(Clone, Debug)]
enum Meta {
    /// A reference (its top folder is its prefix) or a folder in it.
    Folder { id: String, prefix: String, top: bool, display: String },
    /// Add the photos a folder holds directly to the library.
    Add { id: String, prefix: String },
    /// List the folder again (and try the bucket now, past its offline wait).
    Retry { id: String, prefix: String },
    /// Approve a reference the library brought (`bucket.approve`): until then nothing is asked of its bucket.
    Approve { id: String },
    /// Type the keys of a connection this computer has none for ([`crate::bucket::supply_keys`]).
    #[cfg(not(target_arch = "wasm32"))]
    Keys { id: String },
}

fn open_key(id: &str, prefix: &str) -> egui::Id {
    egui::Id::unique(("bucket-open", id.to_string(), prefix.to_string()))
}

struct Ctx<'a> {
    rows: Vec<SideRow>,
    meta: HashMap<String, Meta>,
    paths: &'a [String],
}

/// The rows of one folder (a reference's top folder at depth 0) and, while it is open, of what it holds.
fn folder_rows(app: &LightcraftApp, ui: &egui::Ui, cx: &mut Ctx<'_>, r: &lightcraft_engine::bucket::BucketRef, prefix: &str, depth: usize) {
    let top = depth == 0;
    let display = r.display(prefix);
    let open = tree_open(ui, open_key(&r.id, prefix), top, None);
    let key = format!("bucket:{}\u{1f}{prefix}", r.id);
    let in_library = count_under(cx.paths, &folder_path(&r.id, prefix));
    // (a connection by its name and bucket; the whole s3:// address is its tooltip)
    let label = if top { format!("{} · {}", r.id, r.bucket) } else { folder_name(prefix).to_string() };
    let mut row = SideRow::new(format!("bucket:{}:{prefix}", r.id), "folder", label)
        .key(key.clone())
        .depth(depth)
        .group(open, format!("bucketToggle:{}:{prefix}", r.id))
        .count(Some(in_library));
    // (not a second line under the name: the list's rows are all one height; the rows under it say it too)
    #[cfg(not(target_arch = "wasm32"))]
    let unreachable = top && app.session.bucket.as_ref().is_some_and(|s| s.in_backoff(&r.id));
    #[cfg(target_arch = "wasm32")]
    let unreachable = false;
    // (no keys on this computer: known once the connection was asked for something, from memory after that)
    #[cfg(not(target_arch = "wasm32"))]
    let keyless = top && crate::bucket::without_keys(app, &r.id).is_some();
    #[cfg(target_arch = "wasm32")]
    let keyless = false;
    row = row.tip(if keyless {
        format!("{display}\n{}", crate::bucket::no_keys_headline(&r.id))
    } else if unreachable {
        format!("{display}\n{}", crate::i18n::tr("Bucket can't be reached"))
    } else {
        display.clone()
    });
    cx.rows.push(row);
    cx.meta.insert(key, Meta::Folder { id: r.id.clone(), prefix: prefix.to_string(), top, display });
    if !open {
        return;
    }
    let inner = depth + 1;
    let note = |cx: &mut Ctx<'_>, what: &str, text: String, tip: Option<String>| {
        let mut row = SideRow::new(format!("bucket{what}:{}:{prefix}", r.id), "folder", text).no_icon().depth(inner);
        if let Some(t) = tip {
            row = row.tip(t);
        }
        cx.rows.push(row.key(format!("bucket{what}:{}\u{1f}{prefix}", r.id)));
    };
    // a reference this library brought that this computer hasn't approved: nothing is listed (no request) until it is
    if top && app.session.bucket_unapproved.contains(&r.id) {
        note(
            cx,
            "Unapproved",
            crate::i18n::tr("Not connected on this computer").to_string(),
            Some(
                crate::i18n::tr("This library names this bucket, but this computer hasn't connected to it yet: nothing is read from it until you do")
                    .to_string(),
            ),
        );
        let key = format!("bucketApprove:{}", r.id);
        cx.rows.push(
            SideRow::new(format!("bucketApprove:{}", r.id), "plus", crate::i18n::tr("Connect on This Computer…"))
                .key(key.clone())
                .depth(inner)
                .tip(crate::i18n::tr("Use this bucket on this computer with the credentials profile the library names")),
        );
        cx.meta.insert(key, Meta::Approve { id: r.id.clone() });
        return;
    }
    // a connection this computer has no keys for: nothing is listed (no request) until they are added
    #[cfg(not(target_arch = "wasm32"))]
    if keyless {
        note(cx, "NoKeys", crate::i18n::tr("No keys on this computer").to_string(), Some(no_keys_tip(app, &r.id)));
        let key = format!("bucketKeys:{}", r.id);
        cx.rows.push(
            SideRow::new(format!("bucketKeys:{}", r.id), "plus", crate::i18n::tr("Add Keys…"))
                .key(key.clone())
                .depth(inner)
                .tip(crate::i18n::tr("Type the bucket's keys: they are checked, then saved on this computer only")),
        );
        cx.meta.insert(key, Meta::Keys { id: r.id.clone() });
        return;
    }
    match listing(ui.ctx(), app, &r.id, prefix) {
        Listed::Loading => note(cx, "Loading", crate::i18n::tr("Listing…").to_string(), None),
        Listed::Failed(why) => {
            let text = match crate::bucket::sentinel(&why) {
                Some(crate::bucket::Sentinel::Offline) => crate::i18n::tr("Bucket can't be reached").to_string(),
                _ => crate::i18n::tr("Can't list this folder").to_string(),
            };
            note(cx, "Error", text, Some(crate::bucket::error_text(&why)));
            let key = format!("bucketRetry:{}\u{1f}{prefix}", r.id);
            cx.rows.push(
                SideRow::new(format!("bucketRetry:{}:{prefix}", r.id), "folder", crate::i18n::tr("Try Again"))
                    .no_icon()
                    .key(key.clone())
                    .depth(inner),
            );
            cx.meta.insert(key, Meta::Retry { id: r.id.clone(), prefix: prefix.to_string() });
        }
        Listed::Ready(l) => {
            for f in &l.folders {
                if inner < 8 {
                    folder_rows(app, ui, cx, r, f, inner);
                }
            }
            let waiting = l.photos.iter().filter(|k| !in_library_key(cx.paths, &r.id, k)).count();
            if waiting > 0 {
                // (short, so it fits the sidebar; the tooltip and the spoken name say where they go)
                let label = crate::i18n::tr_format!("Add {n} Photo{}", crate::i18n::plural_s(waiting), n = waiting);
                let key = format!("bucketAdd:{}\u{1f}{prefix}", r.id);
                cx.rows.push(
                    SideRow::new(format!("bucketAdd:{}:{prefix}", r.id), "plus", label)
                        .key(key.clone())
                        .depth(inner)
                        .tip(crate::i18n::tr(
                            "Add them to My Photos where they are: each is read as far as its preview needs (some raws whole), and the originals stay in the bucket",
                        )),
                );
                cx.meta.insert(key, Meta::Add { id: r.id.clone(), prefix: prefix.to_string() });
            }
            if l.truncated {
                note(cx, "Truncated", crate::i18n::tr_format!("Only the first {n} objects are listed", n = LIST_MAX), None);
            }
            if l.folders.is_empty() && l.photos.is_empty() {
                note(cx, "Empty", crate::i18n::tr("No photos in this folder").to_string(), None);
            }
        }
    }
}

fn in_library_key(paths: &[String], id: &str, key: &str) -> bool {
    let p = lightcraft_engine::bucket::Location::new(id, key).to_path();
    paths.binary_search(&p).is_ok()
}

/// The section's rows: each reference as a folder tree, then Connect Bucket….
pub(super) fn bucket_rows(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    let paths = library_paths(ui, app);
    let refs = app.session.bucket_refs.clone();
    let mut cx = Ctx { rows: Vec::new(), meta: HashMap::new(), paths: &paths };
    for r in &refs {
        folder_rows(app, ui, &mut cx, r, &r.prefix, 0);
    }
    // the originals not in their bucket yet: a row while there are any, so they are never out of sight
    let pending = crate::bucket::pending_originals(app);
    if crate::bucket::pending_unreadable(app).is_some() {
        // (what waits can't be read: never quiet, never "all uploaded")
        cx.rows.push(SideRow::new(UPLOADS, "clock", crate::i18n::tr("Uploads Unknown")).key(UPLOADS).tip(crate::i18n::tr(
            "The folder of originals waiting to upload can't be read: some originals may be only there. Opens Bucket Uploads.",
        )));
    } else if !pending.is_empty() {
        let n = pending.len();
        // (one that can't start yet waits; one that failed or was cancelled stopped)
        let stopped = pending.iter().filter(|o| matches!(o.state, crate::bucket::Upload::Failed(_) | crate::bucket::Upload::Cancelled)).count();
        // (short enough for the sidebar: the dialog has the rest)
        let label = if stopped == n {
            crate::i18n::tr_format!("{n} Upload{} Stopped", crate::i18n::plural_s(n), n = n)
        } else if stopped > 0 {
            crate::i18n::tr_format!("{n} Uploads · {stopped} Stopped", n = n, stopped = stopped)
        } else {
            crate::i18n::tr_format!("{n} Upload{} Waiting", crate::i18n::plural_s(n), n = n)
        };
        cx.rows.push(SideRow::new(UPLOADS, "clock", label).key(UPLOADS).tip(crate::i18n::tr(
            "Originals not in their bucket yet: until they are, LightCraft's only copy is on this computer. Opens Bucket Uploads.",
        )));
    }
    cx.rows.push(SideRow::new(CONNECT, "plus", crate::i18n::tr("Connect Bucket…")).key(CONNECT));
    let Ctx { rows, meta, .. } = cx;
    // the folder shown (the libraryFolder source at a bucket location) is the row chosen
    let shown = (app.session.source == LibrarySource::LibraryFolder).then(|| app.session.library_folder.clone()).flatten();
    let selected = shown.as_deref().and_then(|f| {
        meta.iter()
            .find(|(_, m)| matches!(m, Meta::Folder { id, prefix, .. } if folder_path(id, prefix).trim_end_matches('/') == f.trim_end_matches('/')))
            .map(|(k, _)| k.clone())
    });
    let spec = SideSpec::new("buckets", crate::i18n::tr("Buckets"), app.ui.show_counts).selected(selected.as_deref());
    let out = side_list(ui, spec, rows);
    let request = apply_events(app, ui, &out, &meta, &paths);
    host_menu(ui, "buckets", crate::i18n::tr("Buckets"), out.response.as_ref(), request, |ui, key| {
        if let Some(m) = meta.get(key) {
            folder_menu(app, ui, m);
        }
    });
}

fn apply_events(
    app: &mut LightcraftApp,
    ui: &mut egui::Ui,
    out: &SideOut,
    meta: &HashMap<String, Meta>,
    paths: &[String],
) -> Option<(String, MenuAt)> {
    let mut request = None;
    for event in &out.events {
        match event {
            SideEvent::Open { key, open } => {
                if let Some(Meta::Folder { id, prefix, .. }) = meta.get(key) {
                    set_tree_open(ui, open_key(id, prefix), *open);
                }
            }
            SideEvent::Activate(key) if key == UPLOADS => {
                if let Err(e) = app.run("dialog.bucketUploads", json!({})) {
                    app.toast(ui.ctx(), e);
                }
            }
            SideEvent::Activate(key) if key == CONNECT => {
                if let Err(e) = app.run("dialog.connectBucket", json!({})) {
                    app.toast(ui.ctx(), e);
                }
            }
            SideEvent::Activate(key) => match meta.get(key) {
                Some(Meta::Folder { id, prefix, .. }) => {
                    let path = folder_path(id, prefix);
                    if count_under(paths, &path) > 0 {
                        if let Err(e) = app.run("library.source", json!({"kind": "libraryFolder", "path": path})) {
                            app.toast(ui.ctx(), e);
                        }
                    } else {
                        // nothing of it in the library yet: it opens, so its folders and its Add row show
                        let open = tree_open(ui, open_key(id, prefix), false, None);
                        set_tree_open(ui, open_key(id, prefix), !open);
                    }
                }
                Some(Meta::Add { id, prefix }) => add_folder(app, ui.ctx(), id, prefix),
                Some(Meta::Retry { id, prefix }) => retry(app, ui.ctx(), id, Some(prefix)),
                Some(Meta::Approve { id }) => approve(app, ui.ctx(), id),
                #[cfg(not(target_arch = "wasm32"))]
                Some(Meta::Keys { id }) => crate::bucket::supply_keys(app, ui.ctx(), id),
                None => {}
            },
            SideEvent::Menu { key, at } => {
                if matches!(meta.get(key), Some(Meta::Folder { .. })) {
                    request = Some((key.clone(), MenuAt::Point(*at)));
                }
            }
        }
    }
    request
}

/// What the "No keys on this computer" row says on hover: the headline, then where the keys were looked for.
#[cfg(not(target_arch = "wasm32"))]
fn no_keys_tip(app: &LightcraftApp, id: &str) -> String {
    let head = crate::bucket::no_keys_headline(id);
    match crate::bucket::no_keys_detail(app, id) {
        Some(detail) => format!("{head}\n{detail}"),
        None => head,
    }
}

/// Approve reference `id` on this computer (`bucket.approve`: no request), then list it. A refusal (its profile isn't
/// in this computer's credentials file, or names another bucket) opens Connect Bucket for it, with the reason.
fn approve(app: &mut LightcraftApp, ctx: &egui::Context, id: &str) {
    match app.run("bucket.approve", json!({"ref": id})) {
        Ok(_) => {
            forget_listings(ctx, Some(id));
            crate::bucket::originals_changed(app);
            app.renderer.retry_bucket(None);
        }
        Err(e) => {
            // this computer has no keys for it at all (a library opened on a second computer): the form that takes them
            #[cfg(not(target_arch = "wasm32"))]
            {
                let known = app.session.bucket_refs.iter().find(|r| r.id == id).cloned();
                let keyless = known.zip(app.session.bucket.clone()).is_some_and(|(r, store)| store.look_for_keys(&r).is_some());
                if keyless {
                    crate::bucket::supply_keys(app, ctx, id);
                    return;
                }
            }
            let e = e.strip_prefix("bucket.approve: ").unwrap_or(&e).to_string();
            let r = app.session.bucket_refs.iter().find(|r| r.id == id).cloned();
            let params =
                r.map_or(json!({}), |r| json!({"name": r.id, "readProfile": r.read_profile, "writeProfile": r.write_profile, "prefix": r.prefix}));
            if app.run("dialog.connectBucket", params).is_err() {
                app.toast(ctx, e);
            } else {
                app.toast(ctx, crate::i18n::tr_format!("Can't connect on this computer: {e}", e = e));
            }
        }
    }
    ctx.request_repaint();
}

/// List again: the folder (or every folder of the reference), trying the bucket now even inside its offline wait.
fn retry(app: &mut LightcraftApp, ctx: &egui::Context, id: &str, prefix: Option<&str>) {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(store) = &app.session.bucket {
        store.try_again(id);
    }
    #[cfg(target_arch = "wasm32")]
    let _ = &app;
    match prefix {
        Some(prefix) => {
            let c = cache(ctx);
            c.lock().unwrap_or_else(PoisonError::into_inner).retain(|(r, p), e| e.running || !(r == id && p == prefix));
        }
        None => forget_listings(ctx, Some(id)),
    }
    // (the thumbnails that couldn't be read while it was unreachable are asked for again)
    app.renderer.retry_bucket(None);
    ctx.request_repaint();
}

/// Add the photos folder `prefix` holds directly (as listed) to the library where they are, in the background
/// ([`crate::bucket::add_keys`]): its row on the activity stack counts them and stops it. Photos already in the
/// library are left out.
pub(crate) fn add_folder(app: &mut LightcraftApp, ctx: &egui::Context, id: &str, prefix: &str) {
    let Listed::Ready(l) = listing(ctx, app, id, prefix) else {
        app.toast(ctx, crate::i18n::tr("The folder is still being listed"));
        return;
    };
    let have: std::collections::HashSet<String> =
        app.session.catalog.photos().filter(|p| p.in_library()).filter_map(|p| crate::bucket::path_of(p).map(str::to_string)).collect();
    let keys: Vec<String> = l.photos.iter().filter(|k| !have.contains(&lightcraft_engine::bucket::Location::new(id, k).to_path())).cloned().collect();
    if keys.is_empty() {
        app.toast(ctx, crate::i18n::tr("Every photo in this folder is in My Photos already"));
        return;
    }
    // (as `bucket.add`: every photo is described by ranged reads first, and the ones that need their whole original
    // are asked about when they add up to more than this computer downloads without asking)
    if let Err(e) = crate::bucket::add_keys(app, id, keys, false) {
        app.toast(ctx, e);
    }
}

/// The menu of a reference or folder row.
fn folder_menu(app: &mut LightcraftApp, ui: &mut egui::Ui, m: &Meta) {
    let Meta::Folder { id, prefix, top, display, .. } = m else { return };
    let ready = matches!(listing(ui.ctx(), app, id, prefix), Listed::Ready(_));
    let mut add = entry("bucket", crate::i18n::tr("Add to My Photos")).enabled(ready).widget(format!("bucketMenu:add:{id}:{prefix}"));
    let tip = crate::i18n::tr(
        "Adds the photos this folder holds where they are: each is read as far as its preview needs, and the originals stay in the bucket",
    );
    let listing_tip = crate::i18n::tr("The folder is still being listed, or couldn't be");
    add = add.tip(if ready { tip } else { listing_tip });
    if add.show(ui) {
        add_folder(app, ui.ctx(), id, prefix);
    }
    if entry("bucket", crate::i18n::tr("Refresh")).widget(format!("bucketMenu:refresh:{id}:{prefix}")).show(ui) {
        retry(app, ui.ctx(), id, if *top { None } else { Some(prefix) });
    }
    if *top {
        // importing local photos into it: only with an upload profile
        let no_upload =
            app.session.bucket_refs.iter().find(|r| r.id == *id).is_none_or(|r| r.write_profile.as_deref().is_none_or(|w| w.trim().is_empty()));
        let mut import =
            entry("bucket", crate::i18n::tr("Import Photos to This Bucket…")).enabled(!no_upload).widget(format!("bucketMenu:import:{id}"));
        import = import.tip(if no_upload {
            crate::i18n::tr("This bucket has no upload profile: connect it again with one (File → Connect Bucket…)")
        } else {
            crate::i18n::tr("Import photos from this computer; their originals are copied into this bucket")
        });
        if import.show(ui)
            && let Err(e) = app.run("dialog.importToBucket", json!({"ref": id}))
        {
            app.toast(ui.ctx(), e);
        }
        rule(ui);
        let photos = count_under(&library_paths(ui, app), &folder_path(id, ""));
        if entry("bucket", crate::i18n::tr("Disconnect…")).widget(format!("bucketMenu:disconnect:{id}")).show(ui) {
            let uploads = crate::bucket::pending_under(app, Some(id));
            app.ui.dialog = Some(crate::state::Dialog::DisconnectBucket { id: id.clone(), display: display.clone(), photos, uploads });
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn photos_are_counted_under_a_folder_and_not_beside_it() {
        let paths: Vec<String> =
            ["bucket://main/a/1.arw", "bucket://main/a/b/2.arw", "bucket://main/ab/3.arw", "bucket://other/a/4.arw"].map(String::from).to_vec();
        assert_eq!(super::count_under(&paths, "bucket://main/a/"), 2, "a folder counts what is inside it, not a folder whose name starts alike");
        assert_eq!(super::count_under(&paths, "bucket://main/"), 3);
        assert_eq!(super::count_under(&paths, "bucket://none/"), 0);
    }
}
